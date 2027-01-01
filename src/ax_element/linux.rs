use std::cell::RefCell;
use std::fmt;
use std::future::Future;
use std::rc::Rc;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::Result;
use atspi::connection::P2P;
use atspi::proxy::{accessible::AccessibleProxy, proxy_ext::ProxyExt};
use atspi::zbus::fdo::DBusProxy;
use atspi::zbus::names::BusName;
use atspi::zbus::zvariant::ObjectPath;
use atspi::{AccessibilityConnection, CoordType, ObjectRef, ObjectRefOwned, Role, State};
use tokio::runtime::Runtime;

#[derive(Clone, Debug)]
pub struct AXElement {
    object: ObjectRefOwned,
    pid: i32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AXError {
    NoValue,
    AttributeUnsupported(String),
    ParameterizedAttributeUnsupported(String),
    NotImplemented,
    InvalidUIElement,
    CannotComplete,
    ActionUnsupported(String),
    Failed(String),
}

impl fmt::Display for AXError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoValue => write!(formatter, "no value"),
            Self::AttributeUnsupported(name) => write!(formatter, "attribute unsupported: {name}"),
            Self::ParameterizedAttributeUnsupported(name) => {
                write!(formatter, "parameterized attribute unsupported: {name}")
            }
            Self::NotImplemented => write!(formatter, "not implemented"),
            Self::InvalidUIElement => write!(formatter, "invalid UI element"),
            Self::CannotComplete => write!(formatter, "cannot complete"),
            Self::ActionUnsupported(action) => write!(formatter, "action unsupported: {action}"),
            Self::Failed(message) => write!(formatter, "{message}"),
        }
    }
}

impl std::error::Error for AXError {}

impl From<atspi::AtspiError> for AXError {
    fn from(error: atspi::AtspiError) -> Self {
        let message = error.to_string().to_ascii_lowercase();
        if message.contains("not found") || message.contains("invalid") || message.contains("gone")
        {
            Self::InvalidUIElement
        } else {
            Self::Failed(error.to_string())
        }
    }
}

impl From<atspi::zbus::Error> for AXError {
    fn from(error: atspi::zbus::Error) -> Self {
        let message = error.to_string().to_ascii_lowercase();
        if message.contains("not found") || message.contains("invalid") || message.contains("gone")
        {
            Self::InvalidUIElement
        } else {
            Self::Failed(error.to_string())
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct AXPoint {
    pub x: f64,
    pub y: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct AXSize {
    pub width: f64,
    pub height: f64,
}

static RUNTIME: OnceLock<Runtime> = OnceLock::new();

/// registry 根节点的固定对象路径（org.a11y.atspi.Registry 的 root accessible）。
const REGISTRY_ROOT_PATH: &str = "/org/a11y/atspi/accessible/root";

thread_local! {
    static CONNECTION: RefCell<Option<AccessibilityConnection>> = const { RefCell::new(None) };
}

// 坐标命中检测（`topmost_pid_at_point`）专用 X11 连接的线程级缓存。
// X11 连接非线程安全，thread_local 保证同线程复用、跨线程隔离；
// `RustConnection` 不实现 Clone，同线程内用 Rc 共享。命中检测在录制点击
// （每次 `target_at_until`）与回放定位（每次坐标回退/hit_test）高频触发，
// 复用连接避免反复与 X server 握手放大开销。
thread_local! {
    static HIT_X11_CONNECTION: RefCell<Option<(Rc<x11rb::rust_connection::RustConnection>, usize)>> =
        const { RefCell::new(None) };
}

fn hit_x11_connection(
) -> std::result::Result<(Rc<x11rb::rust_connection::RustConnection>, usize), AXError> {
    let cached = HIT_X11_CONNECTION.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|(connection, screen_index)| (Rc::clone(connection), *screen_index))
    });
    if let Some(cached) = cached {
        return Ok(cached);
    }
    let (connection, screen_index) =
        x11rb::connect(None).map_err(|error| AXError::Failed(error.to_string()))?;
    let connection = Rc::new(connection);
    HIT_X11_CONNECTION.with(|slot| {
        *slot.borrow_mut() = Some((Rc::clone(&connection), screen_index));
    });
    Ok((connection, screen_index))
}

fn reset_hit_x11_connection() {
    HIT_X11_CONNECTION.with(|slot| {
        *slot.borrow_mut() = None;
    });
}

fn runtime() -> &'static Runtime {
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("创建 AT-SPI 运行时失败")
    })
}

fn with_connection<T, E, F, Fut>(operation: F) -> Result<T, E>
where
    E: From<atspi::AtspiError>,
    F: FnOnce(AccessibilityConnection) -> Fut,
    Fut: Future<Output = Result<T, E>>,
{
    with_connection_timeout(Duration::from_secs(2), operation)
}

fn with_connection_timeout<T, E, F, Fut>(timeout: Duration, operation: F) -> Result<T, E>
where
    E: From<atspi::AtspiError>,
    F: FnOnce(AccessibilityConnection) -> Fut,
    Fut: Future<Output = Result<T, E>>,
{
    let (result, timed_out) = CONNECTION.with(|slot| -> (Result<T, E>, bool) {
        let connection = {
            let mut slot = slot.borrow_mut();
            if slot.is_none() {
                match runtime().block_on(async move {
                    tokio::time::timeout(timeout, AccessibilityConnection::new()).await
                }) {
                    Ok(Ok(connection)) => *slot = Some(connection),
                    Ok(Err(error)) => return (Err(E::from(error)), false),
                    Err(_) => {
                        return (
                            Err(E::from(atspi::AtspiError::IO(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "AT-SPI connection timed out",
                            )))),
                            false,
                        );
                    }
                }
            }
            slot.as_ref()
                .expect("AT-SPI connection initialized")
                .clone()
        };
        let outcome = runtime()
            .block_on(async move { tokio::time::timeout(timeout, operation(connection)).await });
        match outcome {
            Ok(result) => (result, false),
            Err(_) => (
                Err(E::from(atspi::AtspiError::IO(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "AT-SPI operation timed out",
                )))),
                true,
            ),
        }
    });
    // 仅超时视为连接可能已失效（如 registry 重启）：在 RefCell 借用已释放后重置
    // 当前线程连接，下次调用重建；普通节点级错误不重连，避免遍历中频繁握手。
    if timed_out {
        CONNECTION.with(|slot| {
            *slot.borrow_mut() = None;
        });
    }
    result
}

fn stale_atspi(error: &atspi::AtspiError) -> bool {
    let message = error.to_string().to_ascii_lowercase();
    message.contains("not found") || message.contains("invalid") || message.contains("gone")
}

fn role_name(role: Role) -> &'static str {
    match role {
        Role::Application => "AXApplication",
        Role::Frame | Role::Window | Role::Dialog | Role::InternalFrame => "AXWindow",
        Role::Button | Role::ToggleButton => "AXButton",
        Role::CheckBox => "AXCheckBox",
        Role::RadioButton => "AXRadioButton",
        Role::Entry => "AXTextField",
        Role::PasswordText => "AXSecureTextField",
        Role::Text | Role::Static | Role::Label | Role::Paragraph => "AXStaticText",
        Role::List | Role::ListBox => "AXList",
        Role::Tree => "AXTree",
        Role::Table => "AXTable",
        Role::Panel | Role::Grouping | Role::Section | Role::Article | Role::Form => "AXGroup",
        Role::Image | Role::Icon => "AXImage",
        Role::Link => "AXLink",
        Role::DocumentWeb | Role::DocumentFrame => "AXDocument",
        Role::Menu => "AXMenu",
        Role::MenuBar => "AXMenuBar",
        Role::MenuItem | Role::CheckMenuItem | Role::RadioMenuItem => "AXMenuItem",
        Role::ToolBar => "AXToolbar",
        Role::PageTabList => "AXTabGroup",
        Role::PageTab => "AXTab",
        Role::ScrollBar => "AXScrollBar",
        Role::Slider => "AXSlider",
        Role::SpinButton => "AXStepper",
        Role::ComboBox => "AXPopUpButton",
        Role::SplitPane => "AXSplitGroup",
        Role::ScrollPane => "AXScrollArea",
        Role::StatusBar => "AXStatusBar",
        _ => "AXGroup",
    }
}

async fn accessible<'a>(
    connection: &'a AccessibilityConnection,
    object: &'a ObjectRefOwned,
) -> atspi::Result<AccessibleProxy<'a>> {
    connection.object_as_accessible(object).await
}

async fn pid_for_object(
    proxy: &atspi::zbus::fdo::DBusProxy<'_>,
    object: &ObjectRefOwned,
) -> atspi::Result<i32> {
    let name = object.name_as_str().ok_or_else(|| {
        atspi::AtspiError::IO(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "AT-SPI object has no bus name",
        ))
    })?;
    let unique = name.try_into().map_err(|_| {
        atspi::AtspiError::IO(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid AT-SPI bus name",
        ))
    })?;
    Ok(proxy.get_connection_unix_process_id(unique).await? as i32)
}

/// 焦点元素 DFS 的节点预算：大页面（如 Chromium 万节点树）逐节点查询
/// get_state+get_children（各一次 D-Bus 调用）会打满 2s 操作超时并触发连接
/// 重置，反而在最需要焦点守卫的场景下失效。超预算时返回 None，调用方按
/// "焦点查询不可用" 降级（PID 校验仍生效），不影响正确性。
const FOCUS_SEARCH_NODE_BUDGET: usize = 2_048;
/// from_point 命中搜索的节点预算：与 FOCUS_SEARCH_NODE_BUDGET 同款策略，
/// 超预算提前收敛，避免大页面打满外层 5s 超时后被误报为系统错误。
const POINT_SEARCH_NODE_BUDGET: usize = 2_048;

async fn find_focused_inner(
    connection: &AccessibilityConnection,
    object: &ObjectRefOwned,
    pid: i32,
    depth: usize,
    budget: &mut usize,
) -> atspi::Result<Option<AXElement>> {
    if depth > 64 || *budget == 0 {
        return Ok(None);
    }
    let node = accessible(connection, object).await?;
    if node.get_state().await?.contains(State::Focused) {
        return Ok(Some(AXElement {
            object: object.clone(),
            pid,
        }));
    }
    *budget -= 1;
    for child in node.get_children().await? {
        if child.is_null() {
            continue;
        }
        match Box::pin(find_focused_inner(
            connection,
            &child,
            pid,
            depth + 1,
            budget,
        ))
        .await
        {
            Ok(Some(found)) => return Ok(Some(found)),
            Ok(None) => {}
            Err(error) if stale_atspi(&error) => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

async fn find_focused(
    connection: &AccessibilityConnection,
    object: &ObjectRefOwned,
    pid: i32,
    depth: usize,
) -> atspi::Result<Option<AXElement>> {
    let mut budget = FOCUS_SEARCH_NODE_BUDGET;
    find_focused_inner(connection, object, pid, depth, &mut budget).await
}

async fn object_contains_point(
    connection: &AccessibilityConnection,
    object: &ObjectRefOwned,
    x: f64,
    y: f64,
) -> atspi::Result<Option<bool>> {
    let node = accessible(connection, object).await?;
    // 本函数只被 from_point 的应用级预过滤使用，语义必须是三态：
    // Some(true)=确认包含 / Some(false)=确认不包含 / None=无法判定。
    // AT-SPI application 根节点常驻 Visible=false 且 extents=(-1,-1,-1x-1)，
    // 但其子树（frame）可能可见且包含命中点——把这两种"无法判定"当否定返回，
    // 预过滤就会整树跳过该应用（2026-12-19 CI Linux 矩阵全挂的根因）。
    // 放行是安全的：find_at_point 对每个节点独立重查 Visible 与 extents。
    if !node.get_state().await?.contains(State::Visible) {
        return Ok(None);
    }
    let Ok(proxies) = node.proxies().await else {
        return Ok(None);
    };
    let Ok(component) = proxies.component().await else {
        return Ok(None);
    };
    let Ok((left, top, width, height)) = component.get_extents(CoordType::Screen).await else {
        return Ok(None);
    };
    // extents 无效（如 AT-SPI application 根节点常返回 (-1,-1,-1x-1)）时无法判定
    // 命中与否，必须返回 None 放行而不是 Some(false)：from_point 的应用级预过滤
    // 依赖 "== Some(false)" 跳过应用，把无法判定当否定会整树跳过该应用
    if width <= 0 || height <= 0 {
        return Ok(None);
    }
    Ok(Some(
        x >= left as f64
            && x <= (left + width) as f64
            && y >= top as f64
            && y <= (top + height) as f64,
    ))
}

/// 递归搜索命中点对应的 AT-SPI 节点。参数为定位/录制流程的直接状态传递，
/// 重构成结构体会改动热点递归路径，保持函数式更易阅读。
#[allow(clippy::too_many_arguments)]
async fn find_at_point(
    connection: &AccessibilityConnection,
    object: &ObjectRefOwned,
    pid: i32,
    x: f64,
    y: f64,
    depth: usize,
    best: &mut Option<(f64, AXElement)>,
    budget: &mut usize,
) -> atspi::Result<()> {
    if depth > 64 {
        return Ok(());
    }
    // 节点预算与 find_focused 同款策略：Chromium 万节点树逐节点多次 D-Bus
    // 调用会打满外层 5s 超时并把"预算耗尽"误报为系统错误。超预算时保留已
    // 找到的最小面积命中节点提前收敛（best 是累积最优，提前返回语义正确）。
    if *budget == 0 {
        return Ok(());
    }
    let node = accessible(connection, object).await?;
    let role = node.get_role().await?;
    *budget = budget.saturating_sub(1);
    if node.get_state().await?.contains(State::Visible) {
        if let Ok(proxies) = node.proxies().await {
            if let Ok(component) = proxies.component().await {
                if let Ok((left, top, width, height)) =
                    component.get_extents(CoordType::Screen).await
                {
                    let area = (width * height) as f64;
                    if width > 0
                        && height > 0
                        && x >= left as f64
                        && x <= (left + width) as f64
                        && y >= top as f64
                        && y <= (top + height) as f64
                        && best.as_ref().is_none_or(|(best_area, _)| area < *best_area)
                    {
                        *best = Some((
                            area,
                            AXElement {
                                object: object.clone(),
                                pid,
                            },
                        ));
                    }
                }
            }
        }
    }
    if matches!(role, Role::MenuBar | Role::Menu | Role::StatusBar) {
        return Ok(());
    }
    for child in node.get_children().await? {
        if !child.is_null() {
            match Box::pin(find_at_point(
                connection,
                &child,
                pid,
                x,
                y,
                depth + 1,
                best,
                budget,
            ))
            .await
            {
                Ok(()) => {}
                Err(error) if stale_atspi(&error) => continue,
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

fn topmost_pid_at_point(x: f64, y: f64) -> Result<Option<i32>, AXError> {
    use crate::app::property_pid;
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::ConnectionExt as _;
    let result = (|| -> Result<Option<i32>, AXError> {
        let (connection, screen_index) = hit_x11_connection()?;
        let screen = &connection.setup().roots[screen_index];
        let atom = connection
            .intern_atom(false, b"_NET_CLIENT_LIST_STACKING")
            .map_err(|error| AXError::Failed(error.to_string()))?
            .reply()
            .map_err(|error| AXError::Failed(error.to_string()))?
            .atom;
        let reply = connection
            .get_property(
                false,
                screen.root,
                atom,
                x11rb::protocol::xproto::Atom::from(33_u32),
                0,
                4096,
            )
            .map_err(|error| AXError::Failed(error.to_string()))?
            .reply()
            .map_err(|error| AXError::Failed(error.to_string()))?;
        // 属性缺失时 X server 不报错而是返回 type_=ATOM_NONE、value 为空。
        // 若不区分，无 EWMH WM（或无 WM 会话）下会被误报为"该坐标无 AX 元素"，
        // 掩盖真实原因（窗口管理器不提供 _NET_CLIENT_LIST_STACKING）。
        if reply.type_ == x11rb::NONE {
            return Err(AXError::Failed(
                "窗口管理器未提供 _NET_CLIENT_LIST_STACKING，无法进行坐标命中检测；请使用支持 EWMH 的窗口管理器".to_string(),
            ));
        }
        for bytes in reply.value.as_chunks::<4>().0.iter().rev() {
            let window = x11rb::protocol::xproto::Window::from(u32::from_le_bytes(*bytes));
            let attributes = connection
                .get_window_attributes(window)
                .map_err(|error| AXError::Failed(error.to_string()))?
                .reply()
                .map_err(|error| AXError::Failed(error.to_string()))?;
            if attributes.map_state != x11rb::protocol::xproto::MapState::VIEWABLE {
                continue;
            }
            // 跳过 InputOnly 覆盖层与 override-redirect 弹出层：它们不对应独立业务应用窗口。
            if attributes.class == x11rb::protocol::xproto::WindowClass::INPUT_ONLY
                || attributes.override_redirect
            {
                continue;
            }
            let geometry = connection
                .get_geometry(window)
                .map_err(|error| AXError::Failed(error.to_string()))?
                .reply()
                .map_err(|error| AXError::Failed(error.to_string()))?;
            let translated = connection
                .translate_coordinates(window, screen.root, 0, 0)
                .map_err(|error| AXError::Failed(error.to_string()))?
                .reply()
                .map_err(|error| AXError::Failed(error.to_string()))?;
            let left = f64::from(translated.dst_x);
            let top = f64::from(translated.dst_y);
            if x >= left
                && y >= top
                && x < left + f64::from(geometry.width)
                && y < top + f64::from(geometry.height)
            {
                let pid_atom = connection
                    .intern_atom(false, b"_NET_WM_PID")
                    .map_err(|error| AXError::Failed(error.to_string()))?
                    .reply()
                    .map_err(|error| AXError::Failed(error.to_string()))?
                    .atom;
                // 顶层命中窗口无 _NET_WM_PID（如桌面组件/壁纸窗）时继续向下层窗口查找，
                // 不立即返回 Ok(None) 放弃整个命中检测。
                if let Ok(pid_cookie) = connection.get_property(
                    false,
                    window,
                    pid_atom,
                    x11rb::protocol::xproto::Atom::from(6_u32),
                    0,
                    1,
                ) {
                    if let Ok(pid_reply) = pid_cookie.reply() {
                        if let Some(pid) = property_pid(&pid_reply) {
                            return Ok(Some(pid));
                        }
                    }
                }
            }
        }
        Ok(None)
    })();
    if result.is_err() {
        // 连接出错（如 X server 重启）后重置缓存，下次调用重建。
        reset_hit_x11_connection();
    }
    result
}

impl AXElement {
    pub fn system_wide() -> Result<Self, AXError> {
        with_connection(|connection| async move {
            // registry 根节点的 destination 是 WellKnown 名（org.a11y.atspi.Registry），
            // 而 ObjectRefOwned 要求 UniqueName（:1.x）；try_from(proxy) 在此必然报
            // "Expected UniqueName"，须先经 DBus 查询 registry 的当前 owner 再构造。
            let dbus = DBusProxy::new(connection.connection()).await?;
            let registry_name = BusName::try_from("org.a11y.atspi.Registry")
                .map_err(|error| AXError::Failed(error.to_string()))?;
            let owner = dbus
                .get_name_owner(registry_name)
                .await
                .map_err(|error| AXError::Failed(error.to_string()))?;
            let path = ObjectPath::try_from(REGISTRY_ROOT_PATH)
                .map_err(|error| AXError::Failed(error.to_string()))?;
            Ok(Self {
                object: ObjectRef::new_owned(owner, path),
                pid: 0,
            })
        })
    }

    pub fn from_pid(pid: i32) -> Result<Self, AXError> {
        with_connection(|connection| async move {
            let root = connection.root_accessible_on_registry().await?;
            let mut first_error = None;
            // 进程 PID 查询代理在循环外创建一次复用：循环内每次新建 DBusProxy
            // 涉及服务发现协商，多应用遍历时开销累积。
            let pid_proxy = atspi::zbus::fdo::DBusProxy::new(connection.connection()).await?;
            for app in root.get_children().await? {
                if app.is_null() {
                    continue;
                }
                match pid_for_object(&pid_proxy, &app).await {
                    Ok(app_pid) if app_pid == pid => return Ok(Self { object: app, pid }),
                    Ok(_) => {}
                    Err(error) if stale_atspi(&error) => continue,
                    Err(error) => {
                        first_error.get_or_insert(error);
                        continue;
                    }
                }
            }
            if let Some(error) = first_error {
                return Err(error);
            }
            Err(atspi::AtspiError::from(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "application not found",
            )))
        })
        .map_err(AXError::from)
    }

    pub fn from_point(x: f64, y: f64) -> Result<Option<Self>, AXError> {
        with_connection_timeout(Duration::from_secs(5), |connection| async move {
            let topmost_pid = topmost_pid_at_point(x, y)?;
            if topmost_pid.is_none() {
                return Ok(None);
            }
            let root = connection.root_accessible_on_registry().await?;
            let mut best = None;
            let mut first_error = None;
            // 与 find_focused 同款节点预算：超预算时保留已命中的最小面积节点，
            // 避免大页面打满 5s 外层超时后被误报为系统错误。
            let mut budget = POINT_SEARCH_NODE_BUDGET;
            let pid_proxy = atspi::zbus::fdo::DBusProxy::new(connection.connection()).await?;
            for app in root.get_children().await? {
                if app.is_null() {
                    continue;
                }
                let result: atspi::Result<()> = async {
                    if object_contains_point(&connection, &app, x, y).await? == Some(false) {
                        return Ok(());
                    }
                    let pid = pid_for_object(&pid_proxy, &app).await?;
                    if Some(pid) != topmost_pid {
                        return Ok(());
                    }
                    find_at_point(&connection, &app, pid, x, y, 0, &mut best, &mut budget).await
                }
                .await;
                match result {
                    Ok(()) => {}
                    Err(error) if stale_atspi(&error) => continue,
                    Err(error) => {
                        first_error.get_or_insert(error);
                        continue;
                    }
                }
            }
            if best.is_none() {
                if let Some(error) = first_error {
                    return Err(error.into());
                }
            }
            Ok(best.map(|(_, element)| element))
        })
    }

    pub fn set_timeout(&self, _seconds: f64) -> Result<(), AXError> {
        Ok(())
    }

    pub fn pid(&self) -> Result<i32, AXError> {
        Ok(self.pid)
    }

    pub fn string_attribute(&self, name: &str) -> Result<Option<String>, AXError> {
        let object = self.object.clone();
        with_connection(move |connection| {
            let object = object.clone();
            async move {
                let node = accessible(&connection, &object).await?;
                let value = match name {
                    "AXRole" => Some(role_name(node.get_role().await?).to_owned()),
                    "AXRoleDescription" => Some(role_name(node.get_role().await?).to_owned()),
                    // AT-SPI 无独立 Subrole 概念：不返回 role_name，避免污染硬过滤与焦点身份比对。
                    "AXSubrole" => None,
                    "AXTitle" | "AXName" => Some(node.name().await?),
                    "AXDescription" | "AXHelp" => Some(node.description().await?),
                    // AT-SPI 无独立的 identifier/domIdentifier 属性：用 name 兜底会
                    // 使同一个 name 在 title/identifier/domIdentifier 三处重复硬过滤
                    // 与加分（score 中 identifier+5、dom_identifier+5、title+3 实为
                    // 同一值的三重计数，权重失真，且跨窗口同名元素无法区分）。
                    // 因此对这两个字段返回无值，匹配由 role/title/path 承担，与
                    // macOS/Windows 的稳定标识语义保持正交，避免跨平台脚本复用歧义。
                    "AXIdentifier" | "AXDOMIdentifier" => None,
                    // AT-SPI 无独立 placeholder 属性：若用 description 兜底，同一
                    // 值会在 placeholder 与 description 两个字段重复硬过滤 + 重复
                    // 加分（与 AXIdentifier/AXDOMIdentifier 曾重复计数的问题同源）。
                    // 统一返回无值，匹配由 role/title/description/path 承担。
                    "AXPlaceholderValue" => None,
                    "AXWindowTitle" => {
                        let mut current_ref = object.clone();
                        for _ in 0..32 {
                            let current = accessible(&connection, &current_ref).await?;
                            if matches!(
                                current.get_role().await?,
                                Role::Frame | Role::Window | Role::Dialog
                            ) {
                                return Ok(Some(current.name().await?));
                            }
                            current_ref = current.parent().await?;
                        }
                        None
                    }
                    "AXValue" => {
                        if let Ok(proxies) = node.proxies().await {
                            if let Ok(value) = proxies.value().await {
                                return Ok(Some(value.current_value().await?.to_string()));
                            }
                            if let Ok(text) = proxies.text().await {
                                let count = text.character_count().await?;
                                return Ok(Some(text.get_text(0, count).await?));
                            }
                        }
                        None
                    }
                    _ => return Err(AXError::AttributeUnsupported(name.to_owned())),
                };
                Ok(value)
            }
        })
    }

    pub fn point_attribute(&self, name: &str) -> Result<Option<AXPoint>, AXError> {
        if name != "AXPosition" {
            return Err(AXError::AttributeUnsupported(name.to_owned()));
        }
        let object = self.object.clone();
        with_connection(move |connection| {
            let object = object.clone();
            async move {
                let node = accessible(&connection, &object).await?;
                let proxies = node.proxies().await?;
                let component = proxies.component().await?;
                let (x, y, _, _) = component.get_extents(CoordType::Screen).await?;
                Ok(Some(AXPoint {
                    x: x as f64,
                    y: y as f64,
                }))
            }
        })
    }

    pub fn size_attribute(&self, name: &str) -> Result<Option<AXSize>, AXError> {
        if name != "AXSize" {
            return Err(AXError::AttributeUnsupported(name.to_owned()));
        }
        let object = self.object.clone();
        with_connection(move |connection| {
            let object = object.clone();
            async move {
                let node = accessible(&connection, &object).await?;
                let proxies = node.proxies().await?;
                let component = proxies.component().await?;
                let (_, _, width, height) = component.get_extents(CoordType::Screen).await?;
                Ok(Some(AXSize {
                    width: width as f64,
                    height: height as f64,
                }))
            }
        })
    }

    pub fn element_attribute(&self, name: &str) -> Result<Option<Self>, AXError> {
        let object = self.object.clone();
        let pid = self.pid;
        with_connection::<Option<Self>, AXError, _, _>(move |connection| {
            let object = object.clone();
            async move {
                let node = accessible(&connection, &object).await?;
                match name {
                    "AXParent" => {
                        let parent = node.parent().await?;
                        Ok(Some(Self {
                            object: parent,
                            pid,
                        }))
                    }
                    "AXFocusedUIElement" => {
                        let target_pid = if pid == 0 {
                            crate::app::frontmost_pid().unwrap_or(0)
                        } else {
                            pid
                        };
                        if target_pid == 0 {
                            return Ok(None);
                        }
                        if pid != 0 {
                            return find_focused(&connection, &object, target_pid, 0)
                                .await
                                .map_err(AXError::from);
                        }
                        let root = connection.root_accessible_on_registry().await?;
                        let mut first_error = None;
                        let pid_proxy = atspi::zbus::fdo::DBusProxy::new(connection.connection())
                            .await
                            .map_err(AXError::from)?;
                        for app in root.get_children().await? {
                            if app.is_null() {
                                continue;
                            }
                            let app_pid = match pid_for_object(&pid_proxy, &app).await {
                                Ok(pid) => pid,
                                Err(error) if stale_atspi(&error) => continue,
                                Err(error) => {
                                    first_error.get_or_insert(error);
                                    continue;
                                }
                            };
                            if app_pid != target_pid {
                                continue;
                            }
                            if let Some(found) =
                                find_focused(&connection, &app, target_pid, 0).await?
                            {
                                return Ok(Some(found));
                            }
                        }
                        if let Some(error) = first_error {
                            return Err(error.into());
                        }
                        Ok(None)
                    }
                    "AXChildren" | "AXWindows" => {
                        Err(AXError::AttributeUnsupported(name.to_owned()))
                    }
                    _ => Err(AXError::AttributeUnsupported(name.to_owned())),
                }
            }
        })
    }

    pub fn attribute_value_count(&self, name: &str) -> Result<usize, AXError> {
        if name != "AXChildren" && name != "AXWindows" {
            return Err(AXError::AttributeUnsupported(name.to_owned()));
        }
        let object = self.object.clone();
        with_connection(move |connection| {
            let object = object.clone();
            async move {
                let node = accessible(&connection, &object).await?;
                Ok(node.get_children().await?.len())
            }
        })
    }

    pub fn element_array_attribute_range(
        &self,
        name: &str,
        start: usize,
        count: usize,
    ) -> Result<Vec<Self>, AXError> {
        if name != "AXChildren" && name != "AXWindows" {
            return Err(AXError::AttributeUnsupported(name.to_owned()));
        }
        let object = self.object.clone();
        let pid = self.pid;
        with_connection(move |connection| {
            let object = object.clone();
            async move {
                let node = accessible(&connection, &object).await?;
                Ok(node
                    .get_children()
                    .await?
                    .into_iter()
                    .skip(start)
                    .take(count)
                    .filter(|child| !child.is_null())
                    .map(|object| Self { object, pid })
                    .collect())
            }
        })
    }

    pub fn action_names(&self) -> Result<Vec<String>, AXError> {
        let object = self.object.clone();
        with_connection(move |connection| {
            let object = object.clone();
            async move {
                let node = accessible(&connection, &object).await?;
                let role = node.get_role().await?;
                // atk-bridge 2.44（jammy 实测）只在应用 root 实现标准 Properties 接口，
                // 子对象上任何 Properties.Get/GetAll 都会让应用直接崩溃（2026-12-20 本机
                // GetAll(Action) 实验复现 Aborted core dumped；CI 两批失败同源）。
                // GetActions 批量调用同样是崩溃源（第一批 CI 实测）。按钮的 action 信息
                // 在 2.44 上只有 Cache 异步缓存一条安全途径，时序不可靠。
                // 因此对可点击 role 直接按 AT-SPI 默认动作惯例（index 0 = click）返回
                // AXPress，零额外 D-Bus 调用；DoAction 是 atk-adaptor 实现的自有 method
                // （非 Properties 路径），CI 实测安全。其他 role 返回空，回放走坐标点击。
                let clickable = matches!(role, Role::Button | Role::ToggleButton);
                if clickable {
                    Ok(vec!["AXPress".to_owned()])
                } else {
                    Ok(Vec::new())
                }
            }
        })
    }

    pub fn perform_action(&self, action: &str) -> Result<(), AXError> {
        if action != "AXPress" {
            return Err(AXError::ActionUnsupported(action.to_owned()));
        }
        let object = self.object.clone();
        with_connection(move |connection| {
            let object = object.clone();
            async move {
                let node = accessible(&connection, &object).await?;
                let proxies = node.proxies().await?;
                let action = proxies.action().await?;
                // GetActions（批量读 action 列表）与 Properties.Get 同属 atk-bridge
                // 子对象崩溃路径（2026-12-20 CI 实测 AXPress 路径首次可达后，
                // 此处的 get_actions() 立即使 gnome-calculator Aborted）。
                // 因此不读 action 名单，直接执行默认动作：AT-SPI 规范约定
                // index 0 为默认动作，按钮类元素的默认动作即 click。
                if action.do_action(0).await? {
                    return Ok(());
                }
                Err(AXError::ActionUnsupported("AXPress".to_owned()))
            }
        })
    }

    pub fn attribute_names(&self) -> Result<Vec<String>, AXError> {
        Ok(vec![
            "AXRole".to_owned(),
            "AXTitle".to_owned(),
            "AXDescription".to_owned(),
            "AXPosition".to_owned(),
            "AXSize".to_owned(),
            "AXWindowTitle".to_owned(),
        ])
    }
}
