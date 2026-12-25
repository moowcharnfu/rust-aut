use std::collections::HashSet;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use x11rb::connection::Connection as RustConnection;
use x11rb::protocol::xproto::ConnectionExt as _;
use x11rb::protocol::xproto::{
    Atom, ClientMessageData, ClientMessageEvent, EventMask, GetPropertyReply, MapState, Window,
    CLIENT_MESSAGE_EVENT,
};
use x11rb::rust_connection::RustConnection as X11RawConnection;

use super::{AppNotFound, RunningApp};

thread_local! {
    static X11_CONNECTION: std::cell::RefCell<Option<(Rc<X11RawConnection>, usize)>> =
        const { std::cell::RefCell::new(None) };
}

/// 获取线程级缓存的 X11 连接，避免每次操作重复与 X server 握手。
/// X11 连接非线程安全，thread_local 保证同线程复用、跨线程隔离；
/// x11rb 的 RustConnection 不实现 Clone，同线程内用 Rc 共享。
fn x11_connection() -> Result<(Rc<X11RawConnection>, usize)> {
    let cached = X11_CONNECTION.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|(connection, screen_index)| (Rc::clone(connection), *screen_index))
    });
    if let Some(cached) = cached {
        return Ok(cached);
    }
    let (connection, screen_index) = x11rb::connect(None).context("连接 X11 失败")?;
    let connection = Rc::new(connection);
    X11_CONNECTION.with(|slot| {
        *slot.borrow_mut() = Some((Rc::clone(&connection), screen_index));
    });
    Ok((connection, screen_index))
}

/// 连接出错（如 X server 重启）后重置当前线程缓存，下次调用重建连接。
fn reset_x11_connection() {
    X11_CONNECTION.with(|slot| {
        *slot.borrow_mut() = None;
    });
}

static LAUNCHED_CHILDREN: Mutex<Vec<Child>> = Mutex::new(Vec::new());

fn track_launched_child(child: Child) {
    LAUNCHED_CHILDREN
        .lock()
        .unwrap_or_else(|_| panic!("启动进程锁损坏"))
        .push(child);
    // 用 Once 保证只启动一个 reaper 线程，持续运行直到进程退出。
    // 不做空列表退出：避免 reaper 退出与新子进程添加之间的竞态窗口
    // （原 REAPER_STARTED 标志在 check 与 store 之间存在窗口，新子进程
    // 可能无人回收）。reaper 线程持续轮询，开销可忽略（100ms 间隔）。
    static REAPER_ONCE: std::sync::Once = std::sync::Once::new();
    REAPER_ONCE.call_once(|| {
        std::thread::spawn(|| loop {
            std::thread::sleep(Duration::from_millis(100));
            let mut children = LAUNCHED_CHILDREN
                .lock()
                .unwrap_or_else(|_| panic!("启动进程锁损坏"));
            let mut index = 0;
            while index < children.len() {
                #[allow(clippy::zombie_processes)]
                if children[index].try_wait().ok().flatten().is_some() {
                    // try_wait 返回 Some 已完成回收，丢弃 Child 不会残留僵尸进程。
                    children.remove(index);
                } else {
                    index += 1;
                }
            }
        });
    });
}
use crate::script::AppRef;

pub(crate) fn property_pid(reply: &GetPropertyReply) -> Option<i32> {
    if reply.type_ != Atom::from(6_u32) || reply.format != 32 || reply.value.len() < 4 {
        return None;
    }
    Some(i32::from_le_bytes(reply.value[..4].try_into().ok()?))
}

fn executable_path(pid: i32) -> Option<String> {
    std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .map(|path| path.to_string_lossy().into_owned())
}

fn executable_name(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(path)
        .to_owned()
}

fn read_process_start(pid: i32) -> Option<u64> {
    let data = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = data.rsplit_once(')')?.1;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    fields.get(19)?.parse().ok()
}

fn property_string(reply: GetPropertyReply) -> Option<String> {
    if reply.value.is_empty() {
        return None;
    }
    if let Ok(value) = String::from_utf8(reply.value.clone()) {
        return Some(value);
    }
    Some(String::from_utf16_lossy(
        &reply
            .value
            .as_chunks::<2>()
            .0
            .iter()
            .map(|bytes| u16::from_le_bytes(*bytes))
            .collect::<Vec<_>>(),
    ))
}

fn window_info(
    connection: &impl RustConnection,
    window: Window,
    wm_name: Atom,
    net_wm_name: Atom,
    net_wm_pid: Atom,
    utf8_string: Atom,
) -> Option<RunningApp> {
    let pid_reply = connection
        .get_property(false, window, net_wm_pid, Atom::from(6_u32), 0, 1)
        .ok()?
        .reply()
        .ok()?;
    if pid_reply.value.len() < 4 {
        return None;
    }
    let pid = property_pid(&pid_reply)?;
    let attributes = connection
        .get_window_attributes(window)
        .ok()?
        .reply()
        .ok()?;
    if attributes.map_state != MapState::VIEWABLE {
        return None;
    }
    let name = connection
        .get_property(false, window, net_wm_name, utf8_string, 0, 1024)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .and_then(property_string)
        .or_else(|| {
            connection
                .get_property(false, window, wm_name, Atom::from(31_u32), 0, 1024)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .and_then(property_string)
        })
        .or_else(|| executable_path(pid).map(|path| executable_name(&path)))?;
    Some(RunningApp { pid, name })
}

fn active_window(connection: &impl RustConnection, root: Window) -> Option<Window> {
    let active = connection
        .intern_atom(false, b"_NET_ACTIVE_WINDOW")
        .ok()?
        .reply()
        .ok()?
        .atom;
    let reply = connection
        .get_property(false, root, active, Atom::from(33_u32), 0, 1)
        .ok()?
        .reply()
        .ok()?;
    Some(Window::from(u32::from_le_bytes(
        reply.value.get(..4)?.try_into().ok()?,
    )))
}

fn managed_windows(connection: &impl RustConnection, root: Window) -> Result<Vec<Window>> {
    let tree = connection.query_tree(root)?.reply()?;
    let mut windows = tree.children;
    if let Ok(client_list) = connection.intern_atom(false, b"_NET_CLIENT_LIST") {
        if let Ok(atom) = client_list.reply() {
            if let Ok(cookie) =
                connection.get_property(false, root, atom.atom, Atom::from(33_u32), 0, 4096)
            {
                if let Ok(reply) = cookie.reply() {
                    for bytes in reply.value.as_chunks::<4>().0 {
                        windows.push(Window::from(u32::from_le_bytes(*bytes)));
                    }
                }
            }
        }
    }
    Ok(windows)
}

pub fn running_apps() -> Result<Vec<RunningApp>> {
    let result = (|| -> Result<Vec<RunningApp>> {
        let (connection, screen_index) = x11_connection()?;
        let screen = &connection.setup().roots[screen_index];
        let wm_name = connection.intern_atom(false, b"WM_NAME")?.reply()?.atom;
        let net_wm_name = connection
            .intern_atom(false, b"_NET_WM_NAME")?
            .reply()?
            .atom;
        let net_wm_pid = connection.intern_atom(false, b"_NET_WM_PID")?.reply()?.atom;
        let utf8_string = connection.intern_atom(false, b"UTF8_STRING")?.reply()?.atom;
        let windows = managed_windows(&*connection, screen.root)?;
        let mut apps = Vec::new();
        let mut seen = HashSet::new();
        for window in windows {
            if let Some(app) = window_info(
                &*connection,
                window,
                wm_name,
                net_wm_name,
                net_wm_pid,
                utf8_string,
            ) {
                if seen.insert(app.pid) {
                    apps.push(app);
                }
            }
        }
        Ok(apps)
    })();
    if result.is_err() {
        reset_x11_connection();
    }
    result
}

pub fn owner_name(pid: i32) -> Option<String> {
    running_apps()
        .ok()?
        .into_iter()
        .find(|app| app.pid == pid)
        .map(|app| app.name)
}

pub fn localized_name(pid: i32) -> Option<String> {
    owner_name(pid)
}

pub fn frontmost_pid() -> Option<i32> {
    // 区分两类"无结果"：IO 层失败（连接断开/请求出错）需重置连接缓存，
    // 业务性无结果（如窗口缺少 _NET_WM_PID 属性）属正常，不应重置——否则
    // 在无 PID 属性的窗口管理器下，热点路径每次调用都重建 X11 连接。
    let result = (|| -> Result<Option<i32>> {
        let (connection, screen_index) = x11_connection()?;
        let screen = &connection.setup().roots[screen_index];
        let active = connection
            .intern_atom(false, b"_NET_ACTIVE_WINDOW")?
            .reply()?
            .atom;
        let reply = connection
            .get_property(false, screen.root, active, Atom::from(33_u32), 0, 1)?
            .reply()?;
        if reply.value.len() < 4 {
            return Ok(None);
        }
        let window = Window::from(u32::from_le_bytes(
            reply.value[..4]
                .try_into()
                .map_err(|error| anyhow::anyhow!("读取活动窗口属性失败: {error}"))?,
        ));
        let pid_atom = connection.intern_atom(false, b"_NET_WM_PID")?.reply()?.atom;
        let pid = connection
            .get_property(false, window, pid_atom, Atom::from(6_u32), 0, 1)?
            .reply()?;
        Ok(property_pid(&pid))
    })();
    if result.is_err() {
        reset_x11_connection();
    }
    result.unwrap_or(None)
}

pub fn bundle_id(pid: i32) -> Option<String> {
    executable_path(pid)
}

#[derive(Debug)]
pub enum LaunchTarget {
    Executable(String),
    DesktopEntry(String),
    XdgOpen(String),
}

pub fn launch_target(app: &AppRef) -> Result<LaunchTarget> {
    if let Some(bundle_id) = app.bundle_id.as_deref() {
        if bundle_id.contains('\0') {
            bail!("app.bundleId 无效");
        }
        if std::path::Path::new(bundle_id).is_absolute()
            && std::fs::metadata(bundle_id).is_ok_and(|metadata| metadata.is_file())
            && running_apps().ok().is_some_and(|apps| {
                apps.iter().any(|running| {
                    executable_path(running.pid).is_some_and(|path| path == bundle_id)
                })
            })
        {
            return Ok(LaunchTarget::Executable(bundle_id.to_owned()));
        }
        let entry = bundle_id.rsplit('/').next().unwrap_or(bundle_id);
        if app.name.ends_with(".desktop") && app.name == entry && validate_desktop_entry(entry)? {
            return Ok(LaunchTarget::DesktopEntry(entry.to_owned()));
        }
        bail!("app.bundleId 必须是录制时运行中应用的可执行文件路径");
    }
    let name = app.name.as_str();
    if name.contains('\0') {
        bail!("app.name 无效");
    }
    if name.ends_with(".desktop") && validate_desktop_entry(name)? {
        return Ok(LaunchTarget::DesktopEntry(name.to_owned()));
    }
    if name.contains('/') {
        return Err(AppNotFound {
            name: app.name.clone(),
        }
        .into());
    }
    Ok(LaunchTarget::XdgOpen(name.to_owned()))
}

fn validate_desktop_entry(name: &str) -> Result<bool> {
    let mut roots = Vec::new();
    if let Some(data_home) = std::env::var_os("XDG_DATA_HOME") {
        roots.push(std::path::PathBuf::from(data_home));
    }
    if let Some(home) = std::env::var_os("HOME") {
        roots.push(std::path::PathBuf::from(home).join(".local/share"));
    }
    roots.extend(
        ["/usr/local/share", "/usr/share", "/var/lib/snapd/desktop"]
            .iter()
            .map(std::path::PathBuf::from),
    );
    for root in roots {
        let path = root.join("applications").join(name);
        if std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn process_start(pid: i32) -> Option<u64> {
    read_process_start(pid)
}

pub fn activate(pid: i32, stop: &Arc<AtomicBool>, replay_deadline: Instant) -> Result<()> {
    super::check_progress(stop, replay_deadline)?;
    let result = activate_connected(pid, stop, replay_deadline);
    if result.is_err() {
        reset_x11_connection();
    }
    result
}

fn activate_connected(pid: i32, stop: &Arc<AtomicBool>, replay_deadline: Instant) -> Result<()> {
    let (connection, screen_index) = x11_connection()?;
    let screen = &connection.setup().roots[screen_index];
    let active = connection
        .intern_atom(false, b"_NET_ACTIVE_WINDOW")?
        .reply()?
        .atom;
    let apps = running_apps()?;
    let app = apps
        .into_iter()
        .find(|app| app.pid == pid)
        .with_context(|| format!("应用没有可见窗口，PID={pid}"))?;
    let _ = app;
    let windows = managed_windows(&*connection, screen.root)?;
    let pid_atom = connection.intern_atom(false, b"_NET_WM_PID")?.reply()?.atom;
    let window = windows
        .into_iter()
        .find(|window| {
            if connection
                .get_window_attributes(*window)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .is_none_or(|attributes| attributes.map_state != MapState::VIEWABLE)
            {
                return false;
            }
            connection
                .get_property(false, *window, pid_atom, Atom::from(6_u32), 0, 1)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .and_then(|reply| property_pid(&reply))
                == Some(pid)
        })
        .with_context(|| format!("找不到应用窗口，PID={pid}"))?;
    let event = ClientMessageEvent {
        response_type: CLIENT_MESSAGE_EVENT,
        format: 32,
        sequence: 0,
        window,
        type_: active,
        data: ClientMessageData::from([2, 0, 0, 0, 0]),
    };
    connection
        .send_event(
            false,
            screen.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            event,
        )?
        .check()?;
    connection.flush()?;
    let deadline =
        Instant::now() + Duration::from_secs(5).min(super::remaining_budget(replay_deadline)?);
    loop {
        super::check_progress(stop, replay_deadline)?;
        if active_window(&*connection, screen.root) == Some(window) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("激活应用超时，PID={pid}");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

struct LaunchGuard {
    child: Option<Child>,
    armed: bool,
}

impl LaunchGuard {
    fn spawn(command: &mut Command) -> Result<Self> {
        command.process_group(0);
        Ok(Self {
            child: Some(command.spawn().context("启动应用失败")?),
            armed: true,
        })
    }

    fn disarm(&mut self) {
        self.armed = false;
        if let Some(child) = self.child.take() {
            track_launched_child(child);
        }
    }
}

impl Drop for LaunchGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Some(child) = self.child.as_mut() else {
            return;
        };
        let pid = child.id() as i32;
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if child.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

pub fn launch(
    app: &AppRef,
    wait_ms: u64,
    stop: &Arc<AtomicBool>,
    replay_deadline: Instant,
) -> Result<i32> {
    super::check_progress(stop, replay_deadline)?;
    let deadline = (Instant::now() + Duration::from_millis(wait_ms)).min(replay_deadline);
    match resolve_pid(app) {
        Ok(pid) => return super::wait_for_ax_ready(pid, stop, deadline),
        Err(error) if error.downcast_ref::<AppNotFound>().is_some() => {}
        Err(error) => return Err(error),
    }
    let mut command = match launch_target(app)? {
        LaunchTarget::Executable(executable) => Command::new(executable),
        LaunchTarget::DesktopEntry(entry) => {
            let mut command = Command::new("gtk-launch");
            command.arg(entry.trim_end_matches(".desktop"));
            command
        }
        LaunchTarget::XdgOpen(target) => {
            let mut command = Command::new("xdg-open");
            command.arg(target);
            command
        }
    };
    crate::session::sanitize_browser_command(&mut command);
    let mut launcher = LaunchGuard::spawn(&mut command)?;
    loop {
        super::check_progress(stop, replay_deadline)?;
        match resolve_pid(app) {
            Ok(pid) => {
                launcher.disarm();
                return super::wait_for_ax_ready(pid, stop, deadline);
            }
            Err(error) => {
                if Instant::now() >= deadline {
                    return Err(error).context("等待应用启动超时");
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

pub fn resolve_pid(app: &AppRef) -> Result<i32> {
    if let Some(pid) = app.pid {
        if let Some(path) = executable_path(pid) {
            let same_bundle = app
                .bundle_id
                .as_ref()
                .is_none_or(|expected| path.as_str() == expected.as_str());
            let same_name = executable_name(&path).eq_ignore_ascii_case(&app.name);
            if !same_bundle || (!same_name && app.bundle_id.is_none()) {
                bail!("录制 PID {pid} 仍存在，但应用身份不匹配，拒绝复用");
            }
            if let (Some(expected), Some(actual)) = (app.process_start, process_start(pid)) {
                if expected != actual {
                    bail!("录制 PID {pid} 的进程启动时间不匹配，拒绝复用");
                }
            }
            return Ok(pid);
        }
    }
    let apps = running_apps()?;
    let mut matches = apps.iter().filter(|item| {
        if let Some(expected) = &app.bundle_id {
            executable_path(item.pid).is_some_and(|path| path.as_str() == expected.as_str())
        } else {
            item.name.eq_ignore_ascii_case(&app.name)
        }
    });
    let Some(found) = matches.next() else {
        return Err(AppNotFound {
            name: app.name.clone(),
        }
        .into());
    };
    if matches.next().is_some() {
        bail!("存在多个匹配应用实例，拒绝猜测");
    }
    Ok(found.pid)
}

pub fn open_privacy_pane(_kind: &str) -> Result<()> {
    Ok(())
}
