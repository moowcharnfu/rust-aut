use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::ax_element::{AXElement, AXError, AXPoint, AXSize};
use crate::script::{PathPart, Target, WindowFrame};
use anyhow::{anyhow, bail, Context, Result};

pub use crate::ax_element::AXElement as Element;

pub const ROLE: &str = "AXRole";
pub const SUBROLE: &str = "AXSubrole";
pub const TITLE: &str = "AXTitle";
pub const ROLE_DESCRIPTION: &str = "AXRoleDescription";
pub const IDENTIFIER: &str = "AXIdentifier";
pub const DESCRIPTION: &str = "AXDescription";
pub const PLACEHOLDER: &str = "AXPlaceholderValue";
pub const DOM_IDENTIFIER: &str = "AXDOMIdentifier";
pub const HELP: &str = "AXHelp";
pub const POSITION: &str = "AXPosition";
pub const SIZE: &str = "AXSize";
pub const PARENT: &str = "AXParent";
pub const CHILDREN: &str = "AXChildren";
pub const WINDOWS: &str = "AXWindows";
const MAX_CHILDREN: usize = 4_096;
const MAX_WINDOWS: usize = 128;
const MAX_DEPTH: usize = 64;
const SEARCH_TIMEOUT: Duration = Duration::from_secs(30);

/// 搜索预算耗尽类错误（时间预算或节点/队列上限）标记类型。可自愈的瞬态：
/// 大页面 AX 树惰性构建可能击穿单次预算，重试仍有机会命中；调用方据此决定
/// 退避重试。用类型而非错误文案匹配，避免文案改动静默破坏重试语义。
#[derive(Debug)]
pub struct SearchBudgetError(pub String);

impl std::fmt::Display for SearchBudgetError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

impl std::error::Error for SearchBudgetError {}

pub fn is_search_budget_error(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.downcast_ref::<SearchBudgetError>().is_some())
}

fn budget_bail(message: String) -> anyhow::Error {
    anyhow::Error::new(SearchBudgetError(message))
}
const ATTR_READ_ATTEMPTS: usize = 2;
const ATTR_READ_RETRY_DELAY: Duration = Duration::from_millis(10);
/// 无窗口参考系时的几何邻近半径，保持历史脚本的评分行为不变。
const FALLBACK_PROXIMITY_RADIUS: f64 = 300.0;
/// 邻近半径占窗口对角线的比例，使消歧信号随窗口尺寸同步伸缩。
const PROXIMITY_RADIUS_RATIO: f64 = 0.12;
const MIN_PROXIMITY_RADIUS: f64 = 60.0;
const MAX_PROXIMITY_RADIUS: f64 = 600.0;
/// 浏览器重排允许增删的匿名包裹层数量；超出则视为不同的目标。
const MAX_WRAPPER_DELTA: usize = 2;
const WRAPPER_PENALTY: f64 = 1.0;

#[derive(Clone, Debug)]
pub struct ElementInfo {
    pub role: String,
    pub subrole: Option<String>,
    pub role_description: Option<String>,
    pub title: Option<String>,
    pub identifier: Option<String>,
    pub description: Option<String>,
    pub placeholder: Option<String>,
    pub dom_identifier: Option<String>,
    pub help: Option<String>,
    pub point: Option<[f64; 2]>,
    pub size: Option<[f64; 2]>,
    pub window_title: Option<String>,
    pub path: Vec<PathPart>,
    pub path_truncated: bool,
}

pub struct Match {
    pub element: AXElement,
    pub score: f64,
    pub center: Option<[f64; 2]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FocusIdentity {
    pub pid: i32,
    pub role: String,
    pub subrole: Option<String>,
    pub role_description: Option<String>,
    pub identifier: Option<String>,
    pub title: Option<String>,
    pub placeholder: Option<String>,
    pub dom_identifier: Option<String>,
    pub help: Option<String>,
    pub description: Option<String>,
}

pub fn has_secure_semantics(values: &[&str]) -> bool {
    values.iter().any(|value| {
        let value = value.to_ascii_lowercase();
        [
            "secure",
            "password",
            "passcode",
            "passphrase",
            "secret",
            "one-time",
            "one time",
            "verification code",
            "verify code",
            "auth code",
            "authentication code",
            "security code",
            "two-factor",
            "two factor",
            "2fa",
            "passkey",
            "token",
            "密码",
            "口令",
            "验证码",
            "认证码",
            "动态码",
            "校验码",
            "安全码",
            "支付码",
            "私钥",
        ]
        .iter()
        .any(|keyword| value.contains(keyword))
            // pin/otp 必须整词命中：无边界子串会让 Shipping/Shopping 命中 pin、
            // "capital" 命中 otp，把普通按钮/标签误判成密码框。
            || value.split(|character: char| !character.is_ascii_alphanumeric())
                .any(|word| matches!(word, "pin" | "otp"))
    })
}

/// 安全字段判据的唯一数据源：四处调用方共用同一份字段集合与关键词表，
/// 避免出现“录制侧判非安全、回放侧判安全”的明文落盘组合。
pub fn is_secure_field(values: SecureFieldValues<'_>) -> bool {
    has_secure_semantics(&values.as_slice())
}

pub struct SecureFieldValues<'a> {
    role: &'a str,
    subrole: &'a str,
    role_description: &'a str,
    identifier: &'a str,
    title: &'a str,
    placeholder: &'a str,
    dom_identifier: &'a str,
    help: &'a str,
    description: &'a str,
}

impl<'a> SecureFieldValues<'a> {
    #[allow(clippy::too_many_arguments)]
    pub const fn new(
        role: &'a str,
        subrole: &'a str,
        role_description: &'a str,
        identifier: &'a str,
        title: &'a str,
        placeholder: &'a str,
        dom_identifier: &'a str,
        help: &'a str,
        description: &'a str,
    ) -> Self {
        Self {
            role,
            subrole,
            role_description,
            identifier,
            title,
            placeholder,
            dom_identifier,
            help,
            description,
        }
    }

    fn as_slice(&self) -> [&'a str; 9] {
        [
            self.role,
            self.subrole,
            self.role_description,
            self.identifier,
            self.title,
            self.placeholder,
            self.dom_identifier,
            self.help,
            self.description,
        ]
    }
}

pub fn system_wide() -> Result<AXElement> {
    let element = AXElement::system_wide().context("无法创建 AXSystemWide 对象")?;
    element.set_timeout(0.5).context("设置 AX 超时失败")?;
    Ok(element)
}

pub fn from_pid(pid: i32) -> Result<AXElement> {
    let element =
        AXElement::from_pid(pid).with_context(|| format!("无法创建应用 AXElement，PID={pid}"))?;
    element.set_timeout(0.5).context("设置 AX 超时失败")?;
    Ok(element)
}

pub fn hit_test(x: f64, y: f64) -> Result<Option<AXElement>> {
    #[cfg(target_os = "macos")]
    {
        let system = system_wide()?;
        let element = system
            .element_at_position(x as f32, y as f32)
            .context("AX 坐标命中失败")?;
        if let Some(element) = &element {
            element.set_timeout(0.5).context("设置 AX 超时失败")?;
        }
        Ok(element)
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(AXElement::from_point(x, y)?)
    }
}

fn ignorable_error(error: &AXError) -> bool {
    matches!(
        error,
        AXError::NoValue
            | AXError::AttributeUnsupported(_)
            | AXError::ParameterizedAttributeUnsupported(_)
            | AXError::NotImplemented
    )
}

/// 瞬时错误：稍后重试有意义（目标进程繁忙、精度不足）。
#[cfg(target_os = "macos")]
fn transient_attr_error(error: &AXError) -> bool {
    matches!(error, AXError::CannotComplete | AXError::NotEnoughPrecision)
}

#[cfg(not(target_os = "macos"))]
fn transient_attr_error(error: &AXError) -> bool {
    matches!(error, AXError::CannotComplete)
}

/// 致命错误：元素已失效或权限缺失，不能降级为"属性无值"。
#[cfg(target_os = "macos")]
fn fatal_attr_error(error: &AXError) -> bool {
    matches!(
        error,
        AXError::InvalidUIElement
            | AXError::InvalidUIElementObserver
            | AXError::APIDisabled
            | AXError::IllegalArgument(_)
    )
}

#[cfg(not(target_os = "macos"))]
fn fatal_attr_error(error: &AXError) -> bool {
    matches!(error, AXError::InvalidUIElement)
}

fn skip_ax_subtree(role: &str) -> bool {
    role.starts_with("AXMenu") || matches!(role, "AXStatusItem" | "AXSystemMenuBar")
}

fn stale_error(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<AXError>()
        .is_some_and(|error| matches!(error, AXError::InvalidUIElement))
}

/// 属性值无法确认（既不是"无值"也不是"不支持"），例如 Safari 工具栏按钮对
/// `AXIdentifier` 持续返回 `kAXErrorFailure`。调用方可按目标约束决定是否降级。
#[derive(Debug)]
pub struct UnreadableAttribute(pub String);

impl std::fmt::Display for UnreadableAttribute {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "属性 {} 不可读", self.0)
    }
}

impl std::error::Error for UnreadableAttribute {}

fn unreadable_error(error: &anyhow::Error) -> bool {
    error.downcast_ref::<UnreadableAttribute>().is_some()
}

fn unreadable_failure(name: &str) -> anyhow::Error {
    anyhow::Error::new(UnreadableAttribute(name.to_owned()))
        .context(format!("读取 AX 属性 {name} 失败"))
}

enum AttrRead<T> {
    Value(Option<T>),
    Unreadable,
    Fatal(AXError),
}

fn read_attr<T>(mut read: impl FnMut() -> Result<Option<T>, AXError>) -> AttrRead<T> {
    for attempt in 0..ATTR_READ_ATTEMPTS {
        match read() {
            Ok(value) => return AttrRead::Value(value),
            Err(error) if ignorable_error(&error) => return AttrRead::Value(None),
            Err(error) if fatal_attr_error(&error) => return AttrRead::Fatal(error),
            Err(error) if transient_attr_error(&error) && attempt + 1 < ATTR_READ_ATTEMPTS => {
                thread::sleep(ATTR_READ_RETRY_DELAY);
            }
            // 其余错误（如 kAXErrorFailure）只说明"读不出来"，属性本身可能存在。
            Err(_) => return AttrRead::Unreadable,
        }
    }
    AttrRead::Unreadable
}

fn read_string_attr(element: &AXElement, name: &str) -> AttrRead<String> {
    read_attr(|| element.string_attribute(name))
}

pub fn try_string_attr(element: &AXElement, name: &str) -> Result<Option<String>> {
    match read_string_attr(element, name) {
        AttrRead::Value(value) => Ok(value),
        AttrRead::Unreadable => Err(unreadable_failure(name)),
        AttrRead::Fatal(error) => Err(error).with_context(|| format!("读取 AX 属性 {name} 失败")),
    }
}

fn try_optional_string_attr(element: &AXElement, name: &str) -> Result<Option<String>> {
    match read_string_attr(element, name) {
        AttrRead::Value(value) => Ok(value.filter(|value| !value.is_empty())),
        AttrRead::Unreadable => Err(unreadable_failure(name)),
        AttrRead::Fatal(error) => Err(error).with_context(|| format!("读取 AX 属性 {name} 失败")),
    }
}

pub fn optional_string_attr(element: &AXElement, name: &str) -> Option<String> {
    try_optional_string_attr(element, name).ok().flatten()
}

pub fn string_attr(element: &AXElement, name: &str) -> Option<String> {
    try_string_attr(element, name).ok().flatten()
}

/// 按目标约束读取属性：目标未用于过滤的属性不可读时降级为无值，避免单个
/// 异常节点中断整棵树的定位；目标真正依赖的属性不可读则保持失败。
struct AttrReader<'a> {
    required: &'a dyn Fn(&str) -> bool,
}

impl AttrReader<'_> {
    fn string(&self, element: &AXElement, name: &str) -> Result<Option<String>> {
        match read_string_attr(element, name) {
            AttrRead::Value(value) => Ok(value.filter(|value| !value.is_empty())),
            AttrRead::Unreadable if (self.required)(name) => Err(unreadable_failure(name)),
            AttrRead::Unreadable => Ok(None),
            AttrRead::Fatal(error) => {
                Err(error).with_context(|| format!("读取 AX 属性 {name} 失败"))
            }
        }
    }

    fn point(&self, element: &AXElement) -> Result<Option<[f64; 2]>> {
        match read_attr(|| {
            element
                .point_attribute(POSITION)
                .map(|value| value.map(|AXPoint { x, y }| [x, y]))
        }) {
            AttrRead::Value(value) => Ok(value),
            AttrRead::Unreadable if (self.required)(POSITION) => Err(unreadable_failure(POSITION)),
            AttrRead::Unreadable => Ok(None),
            AttrRead::Fatal(error) => Err(error).context("读取 AXPosition 失败"),
        }
    }

    fn size(&self, element: &AXElement) -> Result<Option<[f64; 2]>> {
        match read_attr(|| {
            element
                .size_attribute(SIZE)
                .map(|value| value.map(|AXSize { width, height }| [width, height]))
        }) {
            AttrRead::Value(value) => Ok(value),
            AttrRead::Unreadable if (self.required)(SIZE) => Err(unreadable_failure(SIZE)),
            AttrRead::Unreadable => Ok(None),
            AttrRead::Fatal(error) => Err(error).context("读取 AXSize 失败"),
        }
    }
}

fn ancestry_until(element: &AXElement, deadline: Option<Instant>) -> Result<(Vec<PathPart>, bool)> {
    let chain = ancestors_until(element, deadline).context("读取目标祖先失败")?;
    let parts = chain
        .parts
        .into_iter()
        .rev()
        .map(|ancestor| PathPart {
            role: ancestor.role,
            title: ancestor.title,
        })
        .collect();
    Ok((parts, !chain.reached_root))
}

pub fn element_info(element: &AXElement) -> Result<ElementInfo> {
    element_info_until(element, None)
}

pub(crate) fn element_info_until(
    element: &AXElement,
    deadline: Option<Instant>,
) -> Result<ElementInfo> {
    // AXRoleDescription 仅用于弱匹配与展示；读取失败按无值处理（保持历史容错，
    // 避免单个节点返回 kAXErrorFailure 中断录制、inspect 与安全焦点确认）。
    element_info_with(element, deadline, None, &|name| name != ROLE_DESCRIPTION)
}

/// 定位搜索专用：目标脚本没有引用的属性读不出来时按无值处理，
/// 单个异常节点（如 Safari 工具栏按钮的 AXIdentifier）不再中断整次定位。
fn element_info_for_target(
    element: &AXElement,
    deadline: Option<Instant>,
    target: &Target,
    stop: Option<&AtomicBool>,
) -> Result<ElementInfo> {
    element_info_with(element, deadline, stop, &|name| attr_required(target, name))
}

fn element_info_with(
    element: &AXElement,
    deadline: Option<Instant>,
    stop: Option<&AtomicBool>,
    required: &dyn Fn(&str) -> bool,
) -> Result<ElementInfo> {
    let reader = AttrReader { required };
    check_ax_progress_or_stop(deadline, stop)?;
    let role = try_string_attr(element, ROLE)?.unwrap_or_else(|| "AXUnknown".to_owned());
    check_ax_progress_or_stop(deadline, stop)?;
    let (path, path_truncated) = ancestry_until(element, deadline)?;
    let window_title = path
        .iter()
        .filter(|part| part.role == "AXWindow")
        .find_map(|part| part.title.clone());
    check_ax_progress_or_stop(deadline, stop)?;
    let subrole = reader.string(element, SUBROLE)?;
    check_ax_progress_or_stop(deadline, stop)?;
    let role_description = reader.string(element, ROLE_DESCRIPTION)?;
    check_ax_progress_or_stop(deadline, stop)?;
    let title = reader.string(element, TITLE)?;
    check_ax_progress_or_stop(deadline, stop)?;
    let identifier = reader.string(element, IDENTIFIER)?;
    check_ax_progress_or_stop(deadline, stop)?;
    let description = reader.string(element, DESCRIPTION)?;
    check_ax_progress_or_stop(deadline, stop)?;
    let placeholder = reader.string(element, PLACEHOLDER)?;
    check_ax_progress_or_stop(deadline, stop)?;
    let dom_identifier = reader.string(element, DOM_IDENTIFIER)?;
    check_ax_progress_or_stop(deadline, stop)?;
    let help = reader.string(element, HELP)?;
    check_ax_progress_or_stop(deadline, stop)?;
    let point = reader.point(element)?;
    check_ax_progress_or_stop(deadline, stop)?;
    let size = reader.size(element)?;
    check_ax_progress_or_stop(deadline, stop)?;
    let info = ElementInfo {
        subrole,
        role_description,
        title,
        identifier,
        description,
        placeholder,
        dom_identifier,
        help,
        point,
        size,
        window_title,
        path,
        path_truncated,
        role,
    };
    // 统一截断：录制端与回放端共用 element_info_*，两边比对同一份截断后的值，
    // 避免超长 AX 属性（如网页标题/URL）录制后保存校验必拒、回放定位必然失配。
    Ok(truncate_element_info(info))
}

/// 按 char 边界截断到 MAX_TARGET_FIELD_BYTES，保证 serde/validate 的字节上限成立。
fn truncate_element_info(mut info: ElementInfo) -> ElementInfo {
    let truncate = |value: Option<String>| -> Option<String> {
        value.map(|value| {
            crate::util::truncate_to_byte_limit(&value, crate::script::MAX_TARGET_FIELD_BYTES)
        })
    };
    info.role = crate::util::truncate_to_byte_limit(&info.role, 128);
    info.subrole = truncate(info.subrole);
    info.role_description = truncate(info.role_description);
    info.title = truncate(info.title);
    info.identifier = truncate(info.identifier);
    info.description = truncate(info.description);
    info.placeholder = truncate(info.placeholder);
    info.dom_identifier = truncate(info.dom_identifier);
    info.help = truncate(info.help);
    info.window_title = truncate(info.window_title);
    for part in &mut info.path {
        part.role =
            crate::util::truncate_to_byte_limit(&part.role, crate::script::MAX_TARGET_FIELD_BYTES);
        part.title = truncate(part.title.take());
    }
    info
}

/// 属性读取检查点：既检查时间预算，也检查停止标志。定位搜索在单节点全量
/// 属性读取（多次 D-Bus 调用）期间仅靠 BFS 顶层检查会形成停止盲区，把检查
/// 下沉到每个属性读取后，使停止请求在长耗时搜索中及时生效。`stop` 为 None
/// 时仅检查时间预算，与原 `check_ax_progress` 行为一致。
fn check_ax_progress_or_stop(deadline: Option<Instant>, stop: Option<&AtomicBool>) -> Result<()> {
    check_ax_progress(deadline)?;
    if stop.is_some_and(|stop| stop.load(Ordering::SeqCst)) {
        bail!("用户中断");
    }
    Ok(())
}

/// 目标是否把该属性当作硬过滤条件；是则必须真的读到值才能判断匹配。
/// 旧版本在 Windows/Linux 把 role_name 写进了 target.subrole（如 subrole == role），
/// 这类冗余 subrole 不提供额外区分度，按无 subrole 处理以兼容旧脚本回放。
fn effective_subrole(target: &Target) -> Option<&str> {
    target
        .subrole
        .as_deref()
        .filter(|value| !value.is_empty() && *value != target.role)
}

fn attr_required(target: &Target, name: &str) -> bool {
    match name {
        SUBROLE => effective_subrole(target).is_some(),
        ROLE_DESCRIPTION => target.role_description.is_some(),
        TITLE => target.title.is_some(),
        IDENTIFIER => target.identifier.is_some(),
        DESCRIPTION => target.description.is_some(),
        PLACEHOLDER => target.placeholder.is_some(),
        DOM_IDENTIFIER => target.dom_identifier.is_some(),
        HELP => target.help.is_some(),
        POSITION | SIZE => false,
        _ => true,
    }
}

fn focused_element() -> Result<AXElement> {
    let deadline = Some(Instant::now() + Duration::from_secs(1));
    check_ax_progress(deadline)?;
    let system = system_wide()?;
    check_ax_progress(deadline)?;
    let element = match system.element_attribute("AXFocusedUIElement") {
        Ok(Some(element)) => element,
        Ok(None) | Err(AXError::CannotComplete) | Err(AXError::NoValue) => {
            let pid = crate::app::frontmost_pid().context("无法确定前台应用")?;
            let application = from_pid(pid)?;
            match application.element_attribute("AXFocusedUIElement") {
                Ok(Some(element)) => element,
                Ok(None) | Err(AXError::NoValue) => {
                    bail!("无法确认前台应用的焦点元素，拒绝录制可能不安全的按键")
                }
                Err(error) => return Err(error).context("读取应用 AXFocusedUIElement 失败"),
            }
        }
        Err(error) => return Err(error).context("读取 AXFocusedUIElement 失败"),
    };
    element
        .set_timeout(0.2)
        .context("设置焦点元素 AX 超时失败")?;
    check_ax_progress(deadline)?;
    Ok(element)
}

pub fn focused_element_info() -> Result<Option<(i32, ElementInfo, bool)>> {
    let element = focused_element()?;
    let pid = element.pid().context("读取焦点元素 PID 失败")?;
    let info = element_info_until(&element, Some(Instant::now() + Duration::from_secs(1)))?;
    let secure = is_secure_field(SecureFieldValues::new(
        info.role.as_str(),
        info.subrole.as_deref().unwrap_or_default(),
        info.role_description.as_deref().unwrap_or_default(),
        info.identifier.as_deref().unwrap_or_default(),
        info.title.as_deref().unwrap_or_default(),
        info.placeholder.as_deref().unwrap_or_default(),
        info.dom_identifier.as_deref().unwrap_or_default(),
        info.help.as_deref().unwrap_or_default(),
        info.description.as_deref().unwrap_or_default(),
    ));
    Ok(Some((pid, info, secure)))
}

pub fn focused_element_status() -> Result<Option<(FocusIdentity, bool)>> {
    let deadline = Some(Instant::now() + Duration::from_secs(1));
    let element = focused_element()?;
    check_ax_progress(deadline)?;
    let role = try_string_attr(&element, ROLE)?.unwrap_or_else(|| "AXUnknown".to_owned());
    if role == "AXUnknown" {
        bail!("焦点元素角色未知，拒绝录制");
    }
    check_ax_progress(deadline)?;
    let pid = element.pid().context("读取焦点元素 PID 失败")?;
    check_ax_progress(deadline)?;
    let subrole = try_string_attr(&element, SUBROLE)?.filter(|value| !value.is_empty());
    check_ax_progress(deadline)?;
    let role_description =
        try_string_attr(&element, "AXRoleDescription")?.filter(|value| !value.is_empty());
    let role_lower = role.to_ascii_lowercase();
    let inspect_input_semantics = ["text", "field", "search", "secure"]
        .iter()
        .any(|keyword| role_lower.contains(keyword));
    let (identifier, title, placeholder, dom_identifier, help, description) =
        if inspect_input_semantics {
            let identifier =
                try_string_attr(&element, IDENTIFIER)?.filter(|value| !value.is_empty());
            check_ax_progress(deadline)?;
            let title = try_string_attr(&element, TITLE)?.filter(|value| !value.is_empty());
            check_ax_progress(deadline)?;
            let placeholder =
                try_string_attr(&element, PLACEHOLDER)?.filter(|value| !value.is_empty());
            check_ax_progress(deadline)?;
            let dom_identifier =
                try_string_attr(&element, DOM_IDENTIFIER)?.filter(|value| !value.is_empty());
            check_ax_progress(deadline)?;
            let help = try_string_attr(&element, HELP)?.filter(|value| !value.is_empty());
            check_ax_progress(deadline)?;
            let description =
                try_string_attr(&element, DESCRIPTION)?.filter(|value| !value.is_empty());
            (
                identifier,
                title,
                placeholder,
                dom_identifier,
                help,
                description,
            )
        } else {
            (None, None, None, None, None, None)
        };
    // AXGroup 不在白名单内：Windows 的 role_name 把所有未识别控件统一映射为
    // AXGroup，若列入白名单会让任意未知容器跳过 is_secure_field 直接判非密码，
    // 降低保守性。未知控件走完整关键词检查只增加保守性，不影响匹配。
    let known_non_input = matches!(
        role.as_str(),
        "AXButton"
            | "AXCheckBox"
            | "AXRadioButton"
            | "AXPopUpButton"
            | "AXTabGroup"
            | "AXToolbar"
            | "AXScrollArea"
            | "AXWebArea"
    );
    let secure = if inspect_input_semantics {
        is_secure_field(SecureFieldValues::new(
            role.as_str(),
            subrole.as_deref().unwrap_or_default(),
            role_description.as_deref().unwrap_or_default(),
            identifier.as_deref().unwrap_or_default(),
            title.as_deref().unwrap_or_default(),
            placeholder.as_deref().unwrap_or_default(),
            dom_identifier.as_deref().unwrap_or_default(),
            help.as_deref().unwrap_or_default(),
            description.as_deref().unwrap_or_default(),
        ))
    } else if known_non_input {
        false
    } else {
        let identifier = try_string_attr(&element, IDENTIFIER)?.filter(|value| !value.is_empty());
        check_ax_progress(deadline)?;
        let title = try_string_attr(&element, TITLE)?.filter(|value| !value.is_empty());
        check_ax_progress(deadline)?;
        let placeholder = try_string_attr(&element, PLACEHOLDER)?.filter(|value| !value.is_empty());
        check_ax_progress(deadline)?;
        let dom_identifier =
            try_string_attr(&element, DOM_IDENTIFIER)?.filter(|value| !value.is_empty());
        check_ax_progress(deadline)?;
        let help = try_string_attr(&element, HELP)?.filter(|value| !value.is_empty());
        check_ax_progress(deadline)?;
        let description = try_string_attr(&element, DESCRIPTION)?.filter(|value| !value.is_empty());
        let secure = is_secure_field(SecureFieldValues::new(
            role.as_str(),
            subrole.as_deref().unwrap_or_default(),
            role_description.as_deref().unwrap_or_default(),
            identifier.as_deref().unwrap_or_default(),
            title.as_deref().unwrap_or_default(),
            placeholder.as_deref().unwrap_or_default(),
            dom_identifier.as_deref().unwrap_or_default(),
            help.as_deref().unwrap_or_default(),
            description.as_deref().unwrap_or_default(),
        ));
        if !secure {
            bail!("焦点角色不是可识别的输入控件，拒绝录制文本");
        }
        return Ok(Some((
            FocusIdentity {
                pid,
                role,
                subrole,
                role_description,
                identifier,
                title,
                placeholder,
                dom_identifier,
                help,
                description,
            },
            true,
        )));
    };
    Ok(Some((
        FocusIdentity {
            pid,
            role,
            subrole,
            role_description,
            identifier,
            title,
            placeholder,
            dom_identifier,
            help,
            description,
        },
        secure,
    )))
}

fn check_ax_progress(deadline: Option<Instant>) -> Result<()> {
    if crate::util::interrupted() {
        bail!("用户中断");
    }
    if deadline.is_some_and(|value| Instant::now() >= value) {
        // 用 SearchBudgetError 类型而非普通 bail：调用方 is_search_budget_error
        // 依赖类型 downcast 判断，退避重试（locate_for_click）据此识别可自愈的
        // 搜索预算耗尽，而不是当作不可重试错误直接上抛。
        return Err(budget_bail("AX 查询超过时间预算".to_string()));
    }
    Ok(())
}

fn child_elements(
    element: &AXElement,
    role: &str,
    deadline: Option<Instant>,
) -> Result<Vec<AXElement>> {
    check_ax_progress(deadline)?;
    if role == "AXApplication" {
        let windows = (|| -> Result<Option<Vec<AXElement>>> {
            let count = match element.attribute_value_count(WINDOWS) {
                Ok(count) => count,
                Err(error) if ignorable_error(&error) => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            if count > MAX_WINDOWS {
                bail!("AXWindows 数量 {count} 超过上限 {MAX_WINDOWS}");
            }
            if count == 0 {
                return Ok(None);
            }
            let elements = element.element_array_attribute_range(WINDOWS, 0, count)?;
            if elements.len() != count {
                bail!("AXWindows 数量与读取结果不一致，无法安全确认目标");
            }
            Ok(Some(elements))
        })();
        match windows {
            Ok(Some(elements)) => return set_elements_timeout(elements),
            Ok(None) => {}
            Err(error)
                if matches!(
                    error.downcast_ref::<AXError>(),
                    Some(AXError::CannotComplete)
                ) => {}
            Err(error) => return Err(error).context("读取 AXWindows 失败"),
        }
    }
    let count = match element.attribute_value_count(CHILDREN) {
        Ok(count) => count,
        Err(error) if ignorable_error(&error) => 0,
        Err(error) => return Err(error).context("读取 AXChildren 数量失败"),
    };
    if count > MAX_CHILDREN {
        bail!("AXChildren 数量 {count} 超过上限 {MAX_CHILDREN}");
    }
    if count > 0 {
        let elements = match element.element_array_attribute_range(CHILDREN, 0, count) {
            Ok(elements) => elements,
            Err(error) => return Err(error).context("读取 AXChildren 失败"),
        };
        // 数量取自 attribute_value_count（含 null 子节点），而 element_array_
        // attribute_range 会过滤 null，故实际元素数恒 ≤ count。仅当实际数
        // 超过 count（树在两次 get_children 之间增长，计数失效）才拒绝，
        // 否则接受 null 被过滤后的更少数量，避免含 null 子节点直接中止 BFS。
        if elements.len() > count {
            bail!("AXChildren 数量与读取结果不一致，无法安全确认目标");
        }
        return set_elements_timeout(elements);
    }
    Ok(Vec::new())
}

fn set_elements_timeout(mut elements: Vec<AXElement>) -> Result<Vec<AXElement>> {
    for element in &mut elements {
        element.set_timeout(0.5).context("设置子元素 AX 超时失败")?;
    }
    Ok(elements)
}

fn stale_nodes_are_acceptable(target: &Target, has_match: bool) -> bool {
    has_match && (target.identifier.is_some() || target.dom_identifier.is_some())
}

/// 录制窗口与现场窗口的对应关系，用于把绝对屏幕坐标转换成窗口内比例坐标，
/// 使几何消歧信号不受窗口尺寸、分辨率缩放和窗口位置变化影响。
#[derive(Clone, Copy, Debug, Default)]
pub struct GeoReference {
    recorded: Option<WindowFrame>,
    live: Option<WindowFrame>,
}

impl GeoReference {
    /// 把录制坐标映射到当前窗口中的等效坐标；缺少参考系时原样返回。
    pub fn map_point(&self, point: [f64; 2]) -> [f64; 2] {
        let (Some(recorded), Some(live)) = (self.recorded, self.live) else {
            return point;
        };
        if recorded.size[0] <= 0.0 || recorded.size[1] <= 0.0 {
            return point;
        }
        let ratio = [
            (point[0] - recorded.origin[0]) / recorded.size[0],
            (point[1] - recorded.origin[1]) / recorded.size[1],
        ];
        [
            live.origin[0] + ratio[0] * live.size[0],
            live.origin[1] + ratio[1] * live.size[1],
        ]
    }

    fn effective_point(&self, target: &Target) -> Option<[f64; 2]> {
        target.point.map(|point| self.map_point(point))
    }

    fn proximity_radius(&self) -> f64 {
        let size = self
            .live
            .or(self.recorded)
            .filter(|frame| frame.size[0] > 0.0 && frame.size[1] > 0.0)
            .map(|frame| frame.size);
        let Some([width, height]) = size else {
            return FALLBACK_PROXIMITY_RADIUS;
        };
        (PROXIMITY_RADIUS_RATIO * width.hypot(height))
            .clamp(MIN_PROXIMITY_RADIUS, MAX_PROXIMITY_RADIUS)
    }
}

fn is_anonymous_wrapper(part: &PathPart) -> bool {
    part.title.is_none()
        && matches!(
            part.role.as_str(),
            "AXGroup" | "AXScrollArea" | "AXLayoutArea" | "AXUnknown"
        )
}

fn path_parts_compatible(expected: &PathPart, actual: &PathPart) -> bool {
    expected.role == actual.role
        && expected
            .title
            .as_ref()
            .is_none_or(|title| actual.title.as_ref() == Some(title))
}

/// 自元素向上对齐祖先链，容忍浏览器重排增删的匿名包裹层。
/// 返回跳过的包裹层数；`None` 表示存在角色或标题语义冲突，必须淘汰该候选。
fn align_path(expected: &[PathPart], actual: &[PathPart]) -> Option<usize> {
    let mut expected_index = expected.len();
    let mut actual_index = actual.len();
    let mut skipped = 0;
    while expected_index > 0 && actual_index > 0 {
        let left = &expected[expected_index - 1];
        let right = &actual[actual_index - 1];
        if path_parts_compatible(left, right) {
            expected_index -= 1;
            actual_index -= 1;
        } else if skipped < MAX_WRAPPER_DELTA && is_anonymous_wrapper(right) {
            skipped += 1;
            actual_index -= 1;
        } else if skipped < MAX_WRAPPER_DELTA && is_anonymous_wrapper(left) {
            skipped += 1;
            expected_index -= 1;
        } else {
            return None;
        }
    }
    for remaining in [&expected[..expected_index], &actual[..actual_index]] {
        for part in remaining {
            if skipped >= MAX_WRAPPER_DELTA || !is_anonymous_wrapper(part) {
                return None;
            }
            skipped += 1;
        }
    }
    Some(skipped)
}

fn frame_of(element: &AXElement) -> Option<WindowFrame> {
    let origin = optional_point_attr(element)?;
    let size = optional_size_attr(element)?;
    let usable = origin
        .iter()
        .chain(size.iter())
        .all(|value| value.is_finite())
        && size[0] > 0.0
        && size[1] > 0.0;
    usable.then_some(WindowFrame { origin, size })
}

fn optional_point_attr(element: &AXElement) -> Option<[f64; 2]> {
    element
        .point_attribute(POSITION)
        .ok()
        .flatten()
        .map(|AXPoint { x, y }| [x, y])
}

fn optional_size_attr(element: &AXElement) -> Option<[f64; 2]> {
    element
        .size_attribute(SIZE)
        .ok()
        .flatten()
        .map(|AXSize { width, height }| [width, height])
}

struct ElementAncestor {
    role: String,
    title: Option<String>,
    frame: Option<WindowFrame>,
}

struct ElementAncestors {
    parts: Vec<ElementAncestor>,
    reached_root: bool,
}

/// 统一祖先遍历：链从元素向根排列，`reached_root` 表示遇到平台约定的根节点。
fn ancestors_until(element: &AXElement, deadline: Option<Instant>) -> Result<ElementAncestors> {
    let mut ancestors = Vec::new();
    let mut current = element;
    let mut parent_holder: Option<AXElement> = None;
    let mut reached_root = false;
    for _ in 0..MAX_ANCESTORS {
        check_ax_progress(deadline)?;
        let role = try_string_attr(current, ROLE)?.unwrap_or_else(|| "AXUnknown".to_owned());
        let title = try_optional_string_attr(current, TITLE)?;
        let is_root = root_role(&role);
        let frame = (role == "AXWindow").then(|| frame_of(current)).flatten();
        ancestors.push(ElementAncestor { role, title, frame });
        if is_root {
            reached_root = true;
            break;
        }
        let parent = match current.element_attribute(PARENT) {
            Ok(parent) => parent,
            Err(error) if ignorable_error(&error) => break,
            Err(error) => return Err(error).context("读取 AXParent 失败"),
        };
        let Some(parent) = parent else {
            break;
        };
        parent.set_timeout(0.5).context("设置父元素 AX 超时失败")?;
        current = parent_holder.insert(parent);
    }
    Ok(ElementAncestors {
        parts: ancestors,
        reached_root,
    })
}

fn root_role(role: &str) -> bool {
    #[cfg(target_os = "windows")]
    {
        role == "AXWindow"
    }
    #[cfg(not(target_os = "windows"))]
    {
        role == "AXApplication"
    }
}

const MAX_ANCESTORS: usize = 16;

/// 录制阶段使用：向上找到目标所属的顶层窗口并记录其几何范围。
pub fn window_frame_until(element: &AXElement, deadline: Option<Instant>) -> Result<WindowFrame> {
    let chain = ancestors_until(element, deadline).context("读取窗口祖先失败")?;
    chain
        .parts
        .iter()
        .rev()
        .find(|ancestor| ancestor.role == "AXWindow")
        .and_then(|ancestor| ancestor.frame)
        .ok_or_else(|| anyhow!("未能确定点击目标所属窗口的几何范围"))
}

/// 回放阶段使用：读一次目标窗口的几何范围。优先按录制窗口标题匹配；
/// 浏览器标题会随导航变化，因此标题全部落空时只在"唯一一个窗口"时退回，不猜多选。
fn application_window_frame(
    application: &AXElement,
    window_title: Option<&str>,
    deadline: Option<Instant>,
) -> Result<Option<WindowFrame>> {
    // Windows 的 from_pid 返回"虚拟应用根"（role=AXApplication），AXWindows 会枚举
    // 该 PID 全部顶层窗口，因此正常走下方通用路径。此分支仅服务退化场景：
    // 调用方传入的是裸 AXWindow 元素（非 from_pid 产物）且自身无子节点，
    // 此时 application 自身就是窗口，按 AXWindowTitle / 自身 frame 判断。
    #[cfg(target_os = "windows")]
    if try_string_attr(application, ROLE)?.as_deref() == Some("AXWindow") {
        if let Ok(windows) = child_elements(application, "AXApplication", deadline) {
            if !windows.is_empty() {
                return application_window_frame_from_windows(&windows, window_title);
            }
        }
        let Some(frame) = frame_of(application) else {
            return Ok(None);
        };
        let title = try_string_attr(application, "AXWindowTitle")?;
        let matches = window_title.is_none_or(|expected| title.as_deref() == Some(expected));
        return Ok(matches.then_some(frame));
    }
    let windows = child_elements(application, "AXApplication", deadline)?;
    application_window_frame_from_windows(&windows, window_title)
}

fn application_window_frame_from_windows(
    windows: &[AXElement],
    window_title: Option<&str>,
) -> Result<Option<WindowFrame>> {
    let mut titled = Vec::new();
    let mut all = Vec::new();
    for window in &windows {
        let Some(frame) = frame_of(window) else {
            continue;
        };
        all.push(frame);
        let title = try_string_attr(window, TITLE)?;
        if window_title.is_some_and(|expected| title.as_deref() != Some(expected)) {
            continue;
        }
        titled.push(frame);
    }
    if titled.len() == 1 {
        return Ok(titled.into_iter().next());
    }
    if all.len() == 1 {
        return Ok(all.into_iter().next());
    }
    Ok(None)
}

pub fn geo_reference(
    application: &AXElement,
    target: &Target,
    deadline: Option<Instant>,
) -> GeoReference {
    if target.point.is_none() {
        return GeoReference::default();
    }
    let live = application_window_frame(application, target.window_title.as_deref(), deadline)
        .unwrap_or(None);
    GeoReference {
        recorded: target.window_frame,
        live,
    }
}

/// 目标的非路径硬过滤属性（identifier/title/subrole/description/placeholder/
/// dom_identifier/help/window_title）是否全部匹配。仅在评估路径截断威胁时调用：
/// 只有硬过滤属性全匹配的节点，其截断路径才可能是目标，需保守置 inconclusive；
/// 无关同角色节点的路径截断不置位，避免一票否决整次定位。
fn path_attributes_match(target: &Target, info: &ElementInfo) -> bool {
    let same = |expected: &str, actual: &Option<String>| {
        actual.as_ref().is_none_or(|value| value == expected)
    };
    same(
        target.identifier.as_deref().unwrap_or_default(),
        &info.identifier,
    ) && same(target.title.as_deref().unwrap_or_default(), &info.title)
        && same(effective_subrole(target).unwrap_or_default(), &info.subrole)
        && same(
            target.description.as_deref().unwrap_or_default(),
            &info.description,
        )
        && same(
            target.placeholder.as_deref().unwrap_or_default(),
            &info.placeholder,
        )
        && same(
            target.dom_identifier.as_deref().unwrap_or_default(),
            &info.dom_identifier,
        )
        && same(target.help.as_deref().unwrap_or_default(), &info.help)
        && same(
            target.window_title.as_deref().unwrap_or_default(),
            &info.window_title,
        )
}

fn secure_role_matches(target: &Target, role: &str) -> bool {
    target.role == "AXUnknown"
        || target.role == role
        || (target.role == "AXSecureTextField" && role == "AXTextField")
}

fn score(target: &Target, info: &ElementInfo, geo: &GeoReference) -> f64 {
    if info.path_truncated {
        return f64::NEG_INFINITY;
    }
    if !secure_role_matches(target, &info.role) {
        return f64::NEG_INFINITY;
    }
    if let Some(expected) = &target.identifier {
        if info.identifier.as_ref() != Some(expected) {
            return f64::NEG_INFINITY;
        }
    }
    if let Some(expected) = &target.title {
        if info.title.as_ref() != Some(expected) {
            return f64::NEG_INFINITY;
        }
    }
    let effective_subrole = effective_subrole(target);
    if let Some(expected) = effective_subrole {
        let secure_dual_representation = target.role == "AXSecureTextField"
            && info.role == "AXTextField"
            && info.subrole.as_deref() == Some("AXSecureTextField");
        if info.subrole.as_deref() != Some(expected) && !secure_dual_representation {
            return f64::NEG_INFINITY;
        }
    }
    if let Some(expected) = &target.description {
        if info.description.as_ref() != Some(expected) {
            return f64::NEG_INFINITY;
        }
    }
    if let Some(expected) = &target.placeholder {
        if info.placeholder.as_ref() != Some(expected) {
            return f64::NEG_INFINITY;
        }
    }
    if let Some(expected) = &target.dom_identifier {
        if info.dom_identifier.as_ref() != Some(expected) {
            return f64::NEG_INFINITY;
        }
    }
    if let Some(expected) = &target.help {
        if info.help.as_ref() != Some(expected) {
            return f64::NEG_INFINITY;
        }
    }
    if let Some(expected) = &target.window_title {
        if info.window_title.as_ref() != Some(expected) {
            return f64::NEG_INFINITY;
        }
    }
    let wrappers = if target.path.is_empty() {
        0
    } else {
        match align_path(&target.path, &info.path) {
            Some(skipped) => skipped,
            None => return f64::NEG_INFINITY,
        }
    };

    let mut score = 1.0;
    if target.identifier.is_some() {
        score += 5.0;
    }
    if target.title.is_some() {
        score += 3.0;
    }
    if target.window_title.is_some() {
        score += 2.0;
    }
    if effective_subrole.is_some() {
        score += 1.0;
    }
    if target.description.is_some() {
        score += 1.0;
    }
    if target.placeholder.is_some() {
        score += 2.0;
    }
    if target.dom_identifier.is_some() {
        score += 5.0;
    }
    if target.help.is_some() {
        score += 1.0;
    }
    score += target.path.len() as f64 * 0.5;

    if let (Some([x, y]), Some([left, top]), Some([width, height])) =
        (geo.effective_point(target), info.point, info.size)
    {
        if width > 0.0 && height > 0.0 {
            let center_x = left + width / 2.0;
            let center_y = top + height / 2.0;
            let distance = (center_x - x).hypot(center_y - y);
            let proximity = (1.0 - distance / geo.proximity_radius()).max(0.0);
            let contains = x >= left && x <= left + width && y >= top && y <= top + height;
            score += if contains { 4.0 + proximity } else { proximity };
        }
    }
    score - WRAPPER_PENALTY * wrappers as f64
}

pub fn target_matches(target: &Target, info: &ElementInfo, geo: &GeoReference) -> bool {
    let score = score(target, info, geo);
    score.is_finite()
        && score >= 1.0
        && (target.role != "AXSecureTextField"
            || info.role == "AXSecureTextField"
            || is_secure_field(SecureFieldValues::new(
                &info.role,
                info.subrole.as_deref().unwrap_or_default(),
                info.role_description.as_deref().unwrap_or_default(),
                info.identifier.as_deref().unwrap_or_default(),
                info.title.as_deref().unwrap_or_default(),
                info.placeholder.as_deref().unwrap_or_default(),
                info.dom_identifier.as_deref().unwrap_or_default(),
                info.help.as_deref().unwrap_or_default(),
                info.description.as_deref().unwrap_or_default(),
            )))
}

pub fn identifier_fallback_target(target: &Target) -> Option<Target> {
    if target.identifier.is_none() && target.dom_identifier.is_none() {
        return None;
    }
    let mut fallback = target.clone();
    fallback.title = None;
    // 浏览器窗口标题即页面标题（常带动态后缀/未保存标记），页面跳转或标题变化后
    // 若仍硬过滤 window_title，identifier 回退会同样失配；与 title/path 标题一并丢弃。
    fallback.window_title = None;
    for part in &mut fallback.path {
        part.title = None;
    }
    Some(fallback)
}

struct Candidate {
    element: AXElement,
    score: f64,
    center: Option<[f64; 2]>,
}

pub fn find_best(
    application: &AXElement,
    target: &Target,
    max_nodes: usize,
) -> Result<Option<Match>> {
    find_best_with_stop(application, target, max_nodes, None)
}

pub fn find_best_with_stop(
    application: &AXElement,
    target: &Target,
    max_nodes: usize,
    stop: Option<&AtomicBool>,
) -> Result<Option<Match>> {
    find_best_until(
        application,
        target,
        max_nodes,
        Instant::now() + SEARCH_TIMEOUT,
        stop,
    )
}

pub fn find_best_until(
    application: &AXElement,
    target: &Target,
    max_nodes: usize,
    deadline: Instant,
    stop: Option<&AtomicBool>,
) -> Result<Option<Match>> {
    find_best_with_policy(application, target, max_nodes, deadline, stop, false)
}

pub fn find_best_for_assert_until(
    application: &AXElement,
    target: &Target,
    max_nodes: usize,
    deadline: Instant,
    stop: Option<&AtomicBool>,
) -> Result<Option<Match>> {
    find_best_with_policy(application, target, max_nodes, deadline, stop, true)
}

fn find_best_with_policy(
    application: &AXElement,
    target: &Target,
    max_nodes: usize,
    deadline: Instant,
    stop: Option<&AtomicBool>,
    reject_pruned: bool,
) -> Result<Option<Match>> {
    let deadline = deadline.min(Instant::now() + SEARCH_TIMEOUT);
    let root_pid = application.pid().context("读取应用根节点 PID 失败")?;
    #[cfg(target_os = "macos")]
    let root =
        AXElement::from_pid(root_pid).ok_or_else(|| anyhow::anyhow!("无法创建应用根节点"))?;
    #[cfg(not(target_os = "macos"))]
    let root = AXElement::from_pid(root_pid)?;
    root.set_timeout(0.5)
        .context("设置应用根节点 AX 超时失败")?;
    let mut queue: VecDeque<(AXElement, usize)> = VecDeque::new();
    let mut queued = 1_usize;
    queue.push_back((root, 0));
    let geo = geo_reference(application, target, Some(deadline));

    let mut visited = 0;
    let mut truncated = false;
    let mut inconclusive = false;
    let mut stale_nodes = false;
    let mut unreadable_nodes = false;
    let mut best: Option<Candidate> = None;
    let mut second: Option<Candidate> = None;
    while let Some((element, depth)) = queue.pop_front() {
        if stop.is_some_and(|stop| stop.load(Ordering::SeqCst)) {
            bail!("用户中断");
        }
        if Instant::now() >= deadline {
            return Err(budget_bail("AX 树搜索超过时间预算".to_string()));
        }
        if visited >= max_nodes {
            return Err(budget_bail(format!("AX 树搜索节点超过上限 {max_nodes}")));
        }
        visited += 1;

        // role 读不到（Unreadable/失效节点）不应剪掉整棵子树：目标可能位于
        // 子节点，仅跳过本节点匹配、保留子树探索，避免瞬时属性故障放大成
        // 整场定位失败。角色读不到时标记 unreadable/stale，子节点照常入队。
        let readable_role = match read_string_attr(&element, ROLE) {
            AttrRead::Value(role) => Some(role.unwrap_or_else(|| "AXUnknown".to_owned())),
            AttrRead::Unreadable => {
                unreadable_nodes = true;
                None
            }
            AttrRead::Fatal(AXError::InvalidUIElement) => {
                stale_nodes = true;
                None
            }
            AttrRead::Fatal(error) => {
                return Err(error).with_context(|| format!("读取 AX 属性 {ROLE} 失败"));
            }
        };
        if let Some(role) = &readable_role {
            if skip_ax_subtree(role) {
                if reject_pruned && target.path.is_empty() {
                    inconclusive = true;
                }
                continue;
            }
        }
        let mut candidate = None;
        if let Some(role) = &readable_role {
            if secure_role_matches(target, role) {
                let info = match element_info_for_target(&element, Some(deadline), target, stop) {
                    Ok(info) => info,
                    Err(error) if stale_error(&error) => {
                        stale_nodes = true;
                        continue;
                    }
                    Err(error) if unreadable_error(&error) => {
                        unreadable_nodes = true;
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                // 只有该节点通过了目标的非路径硬过滤（identifier/title 等
                // 已匹配）时，截断路径才意味着"可能是目标但无法确认"，置
                // inconclusive 让整次搜索保守失败。无关同角色节点路径截断
                // 不置位，避免一票否决整次定位。
                if info.path_truncated && path_attributes_match(target, &info) {
                    inconclusive = true;
                }
                let candidate_score = score(target, &info, &geo);
                if candidate_score >= 1.0 {
                    let center = info
                        .point
                        .zip(info.size)
                        .and_then(|([x, y], [width, height])| {
                            if width > 0.0 && height > 0.0 {
                                Some([x + width / 2.0, y + height / 2.0])
                            } else {
                                None
                            }
                        });
                    candidate = Some((candidate_score, center));
                }
            }
        }

        // 角色读不到时仍探索子树：子节点可能才是目标，避免瞬时属性故障
        // 放大为整棵子树丢失。角色不可用时以 AXUnknown 传给 child_elements
        // （非菜单/状态栏，不触发 skip_ax_subtree 剪枝）。
        let children = if depth < MAX_DEPTH {
            match child_elements(
                &element,
                readable_role.as_deref().unwrap_or("AXUnknown"),
                Some(deadline),
            ) {
                Ok(children) => children,
                Err(error) if stale_error(&error) => {
                    stale_nodes = true;
                    Vec::new()
                }
                Err(error) => return Err(error),
            }
        } else {
            truncated = true;
            Vec::new()
        };
        if let Some((candidate_score, center)) = candidate {
            insert_candidate(
                &mut best,
                &mut second,
                Candidate {
                    element,
                    score: candidate_score,
                    center,
                },
            );
        }
        for child in children {
            if queued >= max_nodes {
                return Err(budget_bail(format!("AX 树搜索队列超过上限 {max_nodes}")));
            }
            queued += 1;
            queue.push_back((child, depth + 1));
        }
    }

    if inconclusive {
        bail!("AX 树存在祖先路径不完整的候选，无法安全判断目标是否存在");
    }
    if truncated {
        bail!("AX 树深度超过 {MAX_DEPTH} 层，无法安全确认唯一目标");
    }
    if stale_nodes && !stale_nodes_are_acceptable(target, best.is_some()) {
        bail!("AX 树存在已失效节点，无法安全判断目标是否唯一");
    }
    if unreadable_nodes {
        if !stale_nodes_are_acceptable(target, best.is_some()) {
            bail!("AX 树存在关键属性不可读的节点，无法安全判断目标是否唯一");
        }
        log::warn!("AX 树存在属性不可读节点，已按 identifier/domIdentifier 锚点确认唯一匹配");
    }
    let Some(best) = best else {
        return Ok(None);
    };
    if let Some(second) = second {
        if best.score - second.score < 0.25 {
            bail!(
                "AX 定位歧义：最高分 {:.2} 与异位次高分 {:.2} 接近，请补充 identifier、windowTitle 或 path",
                best.score,
                second.score
            );
        }
    }
    Ok(Some(Match {
        element: best.element,
        score: best.score,
        center: best.center,
    }))
}

fn same_position(left: Option<[f64; 2]>, right: Option<[f64; 2]>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => (left[0] - right[0]).hypot(left[1] - right[1]) < 1.0,
        _ => false,
    }
}

fn insert_candidate(
    best: &mut Option<Candidate>,
    second: &mut Option<Candidate>,
    candidate: Candidate,
) {
    let Some(current_best) = best.as_ref() else {
        *best = Some(candidate);
        return;
    };
    if same_position(current_best.center, candidate.center) {
        if candidate.score > current_best.score {
            *best = Some(candidate);
        }
        return;
    }
    if let Some(current_second) = second.as_ref() {
        if same_position(current_second.center, candidate.center) {
            if candidate.score > current_second.score {
                *second = Some(candidate);
            }
            return;
        }
    }
    if candidate.score > current_best.score {
        *second = best.take();
        *best = Some(candidate);
    } else if second
        .as_ref()
        .map(|current| candidate.score > current.score)
        .unwrap_or(true)
    {
        *second = Some(candidate);
    }
}

pub fn action_names(element: &AXElement) -> Result<Vec<String>> {
    match element.action_names() {
        Ok(names) => Ok(names),
        Err(error) if ignorable_error(&error) => Ok(Vec::new()),
        Err(error) => Err(error).context("读取 AXActionNames 失败"),
    }
}

pub fn attribute_names(element: &AXElement) -> Result<Vec<String>> {
    match element.attribute_names() {
        Ok(names) => Ok(names),
        Err(error) if ignorable_error(&error) => Ok(Vec::new()),
        Err(error) => Err(error).context("读取 AXAttributeNames 失败"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 无窗口参考系，等价于历史脚本的绝对像素评分行为。
    fn neutral_geo() -> GeoReference {
        GeoReference::default()
    }

    /// 各平台上"既不是无值也不是不支持"的通用读取错误。
    #[cfg(target_os = "macos")]
    fn opaque_attr_error() -> AXError {
        AXError::Failure
    }

    #[cfg(not(target_os = "macos"))]
    fn opaque_attr_error() -> AXError {
        AXError::Failed("attribute unreadable".to_owned())
    }

    #[test]
    fn invalid_ui_elements_are_treated_as_stale() {
        assert!(stale_error(&anyhow::Error::new(AXError::InvalidUIElement)));
        assert!(!stale_error(&anyhow::Error::new(AXError::NoValue)));
    }

    #[test]
    fn unreadable_attribute_is_neither_stale_nor_fatal() {
        let unreadable = unreadable_failure(IDENTIFIER);
        assert!(unreadable_error(&unreadable));
        assert!(!stale_error(&unreadable));
        assert!(format!("{unreadable:#}").contains(IDENTIFIER));
        assert!(format!("{unreadable}").contains(IDENTIFIER));

        let failure = opaque_attr_error();
        assert!(!unreadable_error(&anyhow::Error::new(failure.clone())));
        assert!(!stale_error(&anyhow::Error::new(failure)));
    }

    #[test]
    fn attribute_reads_retry_transient_and_classify_the_rest() {
        let mut attempts = 0usize;
        let outcome: AttrRead<String> = read_attr(|| {
            attempts += 1;
            if attempts == 1 {
                Err(AXError::CannotComplete)
            } else {
                Ok(Some("AXButton".to_owned()))
            }
        });
        assert!(matches!(&outcome, AttrRead::Value(Some(role)) if role == "AXButton"));
        assert_eq!(attempts, ATTR_READ_ATTEMPTS);

        assert!(matches!(
            read_attr::<String>(|| Err(AXError::NoValue)),
            AttrRead::Value(None)
        ));
        assert!(matches!(
            read_attr::<String>(|| Err(AXError::AttributeUnsupported(IDENTIFIER.to_owned()))),
            AttrRead::Value(None)
        ));
        assert!(matches!(
            read_attr::<String>(|| Err(AXError::InvalidUIElement)),
            AttrRead::Fatal(AXError::InvalidUIElement)
        ));
        // Safari 工具栏按钮对 AXIdentifier 持续返回 kAXErrorFailure：
        // 既不能当成"无值"，也不能让整棵树定位失败
        assert!(matches!(
            read_attr::<String>(|| Err(opaque_attr_error())),
            AttrRead::Unreadable
        ));
    }

    #[test]
    fn only_target_filter_attributes_are_required() {
        let target = Target {
            role: "AXButton".to_owned(),
            title: Some("登 录".to_owned()),
            dom_identifier: Some("loginNew_btn_login".to_owned()),
            ..Target::default()
        };
        assert!(attr_required(&target, ROLE));
        assert!(attr_required(&target, TITLE));
        assert!(attr_required(&target, DOM_IDENTIFIER));
        assert!(!attr_required(&target, IDENTIFIER));
        assert!(!attr_required(&target, SUBROLE));
        assert!(!attr_required(&target, PLACEHOLDER));
        assert!(!attr_required(&target, POSITION));
        assert!(!attr_required(&target, SIZE));
    }

    #[test]
    fn menu_and_status_bar_subtrees_are_not_traversed() {
        for role in ["AXMenuBar", "AXMenuItem", "AXMenuExtra", "AXStatusItem"] {
            assert!(skip_ax_subtree(role), "{role}");
        }
        for role in ["AXWindow", "AXButton", "AXGroup", "AXStaticText"] {
            assert!(!skip_ax_subtree(role), "{role}");
        }
    }

    #[test]
    fn identifier_fallback_drops_only_dynamic_titles() {
        let target = Target {
            role: "AXButton".to_owned(),
            title: Some("全部清除".to_owned()),
            identifier: Some("_NS:407".to_owned()),
            window_title: Some("动态窗口标题".to_owned()),
            path: vec![
                PathPart {
                    role: "AXApplication".to_owned(),
                    title: Some("计算器".to_owned()),
                },
                PathPart {
                    role: "AXWindow".to_owned(),
                    title: None,
                },
                PathPart {
                    role: "AXGroup".to_owned(),
                    title: None,
                },
                PathPart {
                    role: "AXButton".to_owned(),
                    title: Some("全部清除".to_owned()),
                },
            ],
            ..Target::default()
        };
        let fallback = identifier_fallback_target(&target).unwrap();
        assert!(fallback.title.is_none());
        assert!(fallback.window_title.is_none());
        assert!(fallback.path[0].title.is_none());
        assert_eq!(fallback.identifier.as_deref(), Some("_NS:407"));
        assert_eq!(fallback.path[3].role, "AXButton");
        let info = ElementInfo {
            role: "AXButton".to_owned(),
            identifier: Some("_NS:407".to_owned()),
            description: Some("清除".to_owned()),
            path: vec![
                PathPart {
                    role: "AXApplication".to_owned(),
                    title: Some("计算器".to_owned()),
                },
                PathPart {
                    role: "AXWindow".to_owned(),
                    title: None,
                },
                PathPart {
                    role: "AXGroup".to_owned(),
                    title: None,
                },
                PathPart {
                    role: "AXButton".to_owned(),
                    title: Some("清除".to_owned()),
                },
            ],
            ..empty_info()
        };
        assert!(score(&fallback, &info, &neutral_geo()) >= 1.0);
        assert!(identifier_fallback_target(&Target::default()).is_none());
        let dom_target = Target {
            dom_identifier: Some("username".to_owned()),
            title: Some("动态标题".to_owned()),
            ..Target::default()
        };
        let dom_fallback = identifier_fallback_target(&dom_target).unwrap();
        assert!(dom_fallback.title.is_none());
        assert_eq!(dom_fallback.dom_identifier.as_deref(), Some("username"));
    }

    #[test]
    fn matching_title_and_identifier_beats_role_only() {
        let target = Target {
            app: None,
            role: "AXButton".to_owned(),
            subrole: None,
            role_description: None,
            title: Some("Go".to_owned()),
            identifier: Some("go-button".to_owned()),
            description: None,
            placeholder: None,
            dom_identifier: None,
            help: None,
            window_title: None,
            path: Vec::new(),
            point: None,
            window_frame: None,
        };
        let info = ElementInfo {
            role: "AXButton".to_owned(),
            subrole: None,
            role_description: None,
            title: Some("Go".to_owned()),
            identifier: Some("go-button".to_owned()),
            description: None,
            placeholder: None,
            dom_identifier: None,
            help: None,
            point: None,
            size: None,
            window_title: None,
            path: Vec::new(),
            path_truncated: false,
        };
        assert_eq!(score(&target, &info, &neutral_geo()), 9.0);
    }

    #[test]
    fn different_role_is_rejected() {
        let target = Target {
            role: "AXButton".to_owned(),
            ..Target::default()
        };
        let info = ElementInfo {
            role: "AXTextField".to_owned(),
            ..empty_info()
        };
        assert_eq!(score(&target, &info, &neutral_geo()), f64::NEG_INFINITY);
    }

    #[test]
    fn identifier_window_and_title_are_hard_filters() {
        let target = Target {
            role: "AXButton".to_owned(),
            identifier: Some("expected".to_owned()),
            title: Some("Go".to_owned()),
            window_title: Some("Main".to_owned()),
            ..Target::default()
        };
        let mut info = ElementInfo {
            role: "AXButton".to_owned(),
            identifier: Some("other".to_owned()),
            title: Some("Go".to_owned()),
            window_title: Some("Main".to_owned()),
            ..empty_info()
        };
        assert_eq!(score(&target, &info, &neutral_geo()), f64::NEG_INFINITY);
        info.identifier = Some("expected".to_owned());
        info.title = Some("Other".to_owned());
        assert_eq!(score(&target, &info, &neutral_geo()), f64::NEG_INFINITY);
        info.title = Some("Go".to_owned());
        info.window_title = Some("Other".to_owned());
        assert_eq!(score(&target, &info, &neutral_geo()), f64::NEG_INFINITY);
    }

    #[test]
    fn redundant_legacy_subrole_is_not_a_hard_filter() {
        let target = Target {
            role: "AXButton".to_owned(),
            subrole: Some("AXButton".to_owned()),
            ..Target::default()
        };
        assert_eq!(effective_subrole(&target), None);
        assert!(!attr_required(&target, SUBROLE));
        let info = ElementInfo {
            role: "AXButton".to_owned(),
            subrole: None,
            ..empty_info()
        };
        assert!(score(&target, &info, &neutral_geo()) > f64::NEG_INFINITY);

        let mac_target = Target {
            role: "AXTextField".to_owned(),
            subrole: Some("AXSecureTextField".to_owned()),
            ..Target::default()
        };
        assert_eq!(effective_subrole(&mac_target), Some("AXSecureTextField"));
        assert!(attr_required(&mac_target, SUBROLE));
    }

    #[test]
    fn stale_nodes_only_allow_a_stable_identified_match() {
        let identified = Target {
            identifier: Some("address".to_owned()),
            ..Target::default()
        };
        let dom_identified = Target {
            dom_identifier: Some("username".to_owned()),
            ..Target::default()
        };
        let role_only = Target {
            role: "AXTextField".to_owned(),
            ..Target::default()
        };
        assert!(stale_nodes_are_acceptable(&identified, true));
        assert!(stale_nodes_are_acceptable(&dom_identified, true));
        assert!(!stale_nodes_are_acceptable(&identified, false));
        assert!(!stale_nodes_are_acceptable(&role_only, true));
    }

    #[test]
    fn point_containment_disambiguates_identical_web_fields() {
        let target = Target {
            role: "AXTextField".to_owned(),
            point: Some([100.0, 100.0]),
            ..Target::default()
        };
        let first = ElementInfo {
            role: "AXTextField".to_owned(),
            point: Some([90.0, 90.0]),
            size: Some([20.0, 20.0]),
            ..empty_info()
        };
        let second = ElementInfo {
            role: "AXTextField".to_owned(),
            point: Some([90.0, 130.0]),
            size: Some([20.0, 20.0]),
            ..empty_info()
        };
        let first_score = score(&target, &first, &neutral_geo());
        let second_score = score(&target, &second, &neutral_geo());
        assert!(first_score > second_score + 0.25);
    }

    #[test]
    fn web_attributes_are_hard_filters() {
        let target = Target {
            role: "AXTextField".to_owned(),
            placeholder: Some("账号".to_owned()),
            dom_identifier: Some("username".to_owned()),
            help: Some("用户名".to_owned()),
            ..Target::default()
        };
        let mut info = ElementInfo {
            role: "AXTextField".to_owned(),
            placeholder: Some("账号".to_owned()),
            dom_identifier: Some("username".to_owned()),
            help: Some("用户名".to_owned()),
            ..empty_info()
        };
        assert_eq!(score(&target, &info, &neutral_geo()), 9.0);
        info.placeholder = Some("密码".to_owned());
        assert_eq!(score(&target, &info, &neutral_geo()), f64::NEG_INFINITY);
        info.placeholder = Some("账号".to_owned());
        info.dom_identifier = Some("password".to_owned());
        assert_eq!(score(&target, &info, &neutral_geo()), f64::NEG_INFINITY);
        info.dom_identifier = Some("username".to_owned());
        info.help = Some("密码".to_owned());
        assert_eq!(score(&target, &info, &neutral_geo()), f64::NEG_INFINITY);
    }

    #[test]
    fn role_only_candidate_has_base_score() {
        let target = Target {
            role: "AXButton".to_owned(),
            ..Target::default()
        };
        let info = ElementInfo {
            role: "AXButton".to_owned(),
            ..empty_info()
        };
        assert_eq!(score(&target, &info, &neutral_geo()), 1.0);
    }

    #[test]
    fn role_description_is_a_security_hint_not_a_locator_filter() {
        let target = Target {
            role: "AXTextField".to_owned(),
            identifier: Some("login".to_owned()),
            role_description: Some("secure text field".to_owned()),
            title: Some("Password".to_owned()),
            ..Target::default()
        };
        let mut info = ElementInfo {
            role: "AXTextField".to_owned(),
            identifier: Some("login".to_owned()),
            role_description: Some("text field".to_owned()),
            title: Some("Password".to_owned()),
            ..empty_info()
        };
        assert!(score(&target, &info, &neutral_geo()) >= 1.0);
        let fallback = identifier_fallback_target(&target).unwrap();
        assert_eq!(fallback.role_description, target.role_description);
        assert!(score(&fallback, &info, &neutral_geo()) >= 1.0);
        info.role_description = Some("secure text field".to_owned());
        assert!(score(&target, &info, &neutral_geo()) >= 1.0);
    }

    #[test]
    fn ordinary_targets_do_not_require_secure_semantics() {
        let target = Target {
            role: "AXTextField".to_string(),
            ..Target::default()
        };
        let info = ElementInfo {
            role: "AXTextField".to_string(),
            ..empty_info()
        };
        assert!(target_matches(&target, &info, &neutral_geo()));
    }

    #[test]
    fn truncated_paths_are_rejected() {
        let target = Target {
            role: "AXButton".to_owned(),
            ..Target::default()
        };
        let info = ElementInfo {
            role: "AXButton".to_owned(),
            path_truncated: true,
            ..empty_info()
        };
        assert_eq!(score(&target, &info, &neutral_geo()), f64::NEG_INFINITY);
    }

    /// 复现"窗口放大后 8.00 与 8.00 平局"：录制坐标按窗口比例映射回现场后，
    /// 包含加分恢复，异位候选被拉开。
    #[test]
    fn window_reference_restores_disambiguation_after_scaling() {
        let recorded = WindowFrame {
            origin: [0.0, 0.0],
            size: [800.0, 600.0],
        };
        let live = WindowFrame {
            origin: [0.0, 0.0],
            size: [1600.0, 1200.0],
        };
        let target = Target {
            role: "AXTextField".to_owned(),
            point: Some([400.0, 300.0]),
            window_frame: Some(recorded),
            ..Target::default()
        };
        let correct = ElementInfo {
            role: "AXTextField".to_owned(),
            point: Some([780.0, 580.0]),
            size: Some([40.0, 40.0]),
            ..empty_info()
        };
        let displaced = ElementInfo {
            role: "AXTextField".to_owned(),
            point: Some([780.0, 900.0]),
            size: Some([40.0, 40.0]),
            ..empty_info()
        };
        assert_eq!(
            score(&target, &correct, &neutral_geo()),
            score(&target, &displaced, &neutral_geo()),
            "缺少参考系映射时两个同构候选应当打成平手，即线上报的歧义"
        );

        let geo = GeoReference {
            recorded: Some(recorded),
            live: Some(live),
        };
        assert_eq!(geo.map_point([400.0, 300.0]), [800.0, 600.0]);
        assert!(score(&target, &correct, &geo) > score(&target, &displaced, &geo) + 0.25);
    }

    /// 复现"重排多出一层 AXGroup 后 AXGroup 未找到"：匿名包裹层按扣分容忍。
    #[test]
    fn inserted_wrapper_group_still_matches() {
        let target = Target {
            role: "AXGroup".to_owned(),
            path: vec![
                PathPart {
                    role: "AXApplication".to_owned(),
                    title: None,
                },
                PathPart {
                    role: "AXWindow".to_owned(),
                    title: Some("cy7".to_owned()),
                },
                PathPart {
                    role: "AXGroup".to_owned(),
                    title: None,
                },
                PathPart {
                    role: "AXGroup".to_owned(),
                    title: None,
                },
            ],
            ..Target::default()
        };
        let reflowed = ElementInfo {
            role: "AXGroup".to_owned(),
            path: vec![
                PathPart {
                    role: "AXApplication".to_owned(),
                    title: None,
                },
                PathPart {
                    role: "AXWindow".to_owned(),
                    title: Some("cy7".to_owned()),
                },
                PathPart {
                    role: "AXScrollArea".to_owned(),
                    title: None,
                },
                PathPart {
                    role: "AXGroup".to_owned(),
                    title: None,
                },
                PathPart {
                    role: "AXGroup".to_owned(),
                    title: None,
                },
            ],
            ..empty_info()
        };
        let exact = ElementInfo {
            path: vec![
                PathPart {
                    role: "AXApplication".to_owned(),
                    title: None,
                },
                PathPart {
                    role: "AXWindow".to_owned(),
                    title: Some("cy7".to_owned()),
                },
                PathPart {
                    role: "AXGroup".to_owned(),
                    title: None,
                },
                PathPart {
                    role: "AXGroup".to_owned(),
                    title: None,
                },
            ],
            ..reflowed.clone()
        };
        assert!(score(&target, &reflowed, &neutral_geo()) >= 1.0);
        assert!(
            score(&target, &exact, &neutral_geo()) > score(&target, &reflowed, &neutral_geo()),
            "层数完全一致的候选必须优先于靠包裹层凑出来的候选"
        );
    }

    /// 参考系缺失任一侧时必须退回历史绝对像素行为，保证旧脚本回放不变。
    #[test]
    fn geo_reference_without_both_frames_is_identity() {
        let recorded = WindowFrame {
            origin: [0.0, 0.0],
            size: [800.0, 600.0],
        };
        let partial = GeoReference {
            recorded: Some(recorded),
            live: None,
        };
        assert_eq!(partial.map_point([400.0, 300.0]), [400.0, 300.0]);
        assert_eq!(partial.proximity_radius(), 120.0);
        assert_eq!(GeoReference::default().proximity_radius(), 300.0);
    }

    /// 窗口尺寸不变、仅移动位置时，映射结果应跟随窗口平移。
    #[test]
    fn geo_reference_follows_window_move() {
        let geo = GeoReference {
            recorded: Some(WindowFrame {
                origin: [0.0, 0.0],
                size: [800.0, 600.0],
            }),
            live: Some(WindowFrame {
                origin: [1_920.0, 300.0],
                size: [800.0, 600.0],
            }),
        };
        assert_eq!(geo.map_point([400.0, 300.0]), [2_320.0, 600.0]);
    }

    #[test]
    fn path_alignment_still_rejects_semantic_conflicts() {
        let target = Target {
            role: "AXGroup".to_owned(),
            path: vec![
                PathPart {
                    role: "AXApplication".to_owned(),
                    title: None,
                },
                PathPart {
                    role: "AXWindow".to_owned(),
                    title: Some("cy7".to_owned()),
                },
                PathPart {
                    role: "AXGroup".to_owned(),
                    title: None,
                },
            ],
            ..Target::default()
        };
        let info = ElementInfo {
            role: "AXGroup".to_owned(),
            path: vec![
                PathPart {
                    role: "AXApplication".to_owned(),
                    title: None,
                },
                PathPart {
                    role: "AXWindow".to_owned(),
                    title: Some("other".to_owned()),
                },
                PathPart {
                    role: "AXGroup".to_owned(),
                    title: None,
                },
            ],
            ..empty_info()
        };
        assert_eq!(score(&target, &info, &neutral_geo()), f64::NEG_INFINITY);

        let info = ElementInfo {
            path: vec![
                PathPart {
                    role: "AXApplication".to_owned(),
                    title: None,
                },
                PathPart {
                    role: "AXWindow".to_owned(),
                    title: Some("cy7".to_owned()),
                },
                PathPart {
                    role: "AXButton".to_owned(),
                    title: None,
                },
                PathPart {
                    role: "AXGroup".to_owned(),
                    title: None,
                },
            ],
            ..info
        };
        assert_eq!(
            score(&target, &info, &neutral_geo()),
            f64::NEG_INFINITY,
            "非匿名祖先角色不同必须淘汰"
        );

        let info = ElementInfo {
            path: vec![
                PathPart {
                    role: "AXApplication".to_owned(),
                    title: None,
                },
                PathPart {
                    role: "AXWindow".to_owned(),
                    title: Some("cy7".to_owned()),
                },
                PathPart {
                    role: "AXGroup".to_owned(),
                    title: None,
                },
                PathPart {
                    role: "AXGroup".to_owned(),
                    title: None,
                },
                PathPart {
                    role: "AXGroup".to_owned(),
                    title: None,
                },
                PathPart {
                    role: "AXGroup".to_owned(),
                    title: None,
                },
            ],
            ..empty_info()
        };
        assert_eq!(
            score(&target, &info, &neutral_geo()),
            f64::NEG_INFINITY,
            "超过容忍层数的包裹差异仍然视为不同目标"
        );
    }

    fn empty_info() -> ElementInfo {
        ElementInfo {
            role: String::new(),
            subrole: None,
            role_description: None,
            title: None,
            identifier: None,
            description: None,
            placeholder: None,
            dom_identifier: None,
            help: None,
            point: None,
            size: None,
            window_title: None,
            path: Vec::new(),
            path_truncated: false,
        }
    }
}
