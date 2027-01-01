use std::collections::HashSet;
use std::os::windows::ffi::OsStrExt;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use windows::core::BOOL;
use windows::core::PWSTR;
use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentThreadId, GetProcessTimes, OpenProcess,
    QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
    SetForegroundWindow,
};

use super::{AppNotFound, RunningApp};
use crate::script::AppRef;

unsafe extern "system" fn enum_window(hwnd: HWND, parameter: LPARAM) -> BOOL {
    let windows = &mut *(parameter.0 as *mut Vec<HWND>);
    if IsWindowVisible(hwnd).as_bool() {
        windows.push(hwnd);
    }
    BOOL(1)
}

fn visible_windows() -> Vec<HWND> {
    let mut windows = Vec::new();
    unsafe {
        let _ = EnumWindows(
            Some(enum_window),
            LPARAM(&mut windows as *mut Vec<HWND> as isize),
        );
    }
    windows
}

fn pid_for_hwnd(hwnd: HWND) -> i32 {
    let mut pid = 0_u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    pid as i32
}

fn window_title(hwnd: HWND) -> String {
    let mut buffer = [0_u16; 512];
    let length = unsafe { GetWindowTextW(hwnd, &mut buffer) } as usize;
    String::from_utf16_lossy(&buffer[..length])
}

fn executable_path(pid: i32) -> Option<String> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid as u32).ok()?;
        let mut buffer = vec![0_u16; 32_768];
        let mut size = buffer.len() as u32;
        let result = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut size,
        );
        let _ = windows::Win32::Foundation::CloseHandle(handle);
        result.ok()?;
        if size as usize > buffer.len() {
            return None;
        }
        Some(String::from_utf16_lossy(&buffer[..size as usize]))
    }
}

fn executable_name(path: &str) -> String {
    std::path::Path::new(path)
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or(path)
        .to_owned()
}

pub fn running_apps() -> Result<Vec<RunningApp>> {
    let mut apps = Vec::new();
    let mut seen = HashSet::new();
    for hwnd in visible_windows() {
        let pid = pid_for_hwnd(hwnd);
        if pid == 0 || !seen.insert(pid) {
            continue;
        }
        let path = executable_path(pid).unwrap_or_default();
        let name = if path.is_empty() {
            window_title(hwnd)
        } else {
            executable_name(&path)
        };
        if !name.is_empty() {
            apps.push(RunningApp { pid, name });
        }
    }
    Ok(apps)
}

pub fn owner_name(pid: i32) -> Option<String> {
    executable_path(pid).map(|path| executable_name(&path))
}

pub fn localized_name(pid: i32) -> Option<String> {
    owner_name(pid)
}

pub fn frontmost_pid() -> Option<i32> {
    Some(pid_for_hwnd(unsafe { GetForegroundWindow() }))
}

pub fn bundle_id(pid: i32) -> Option<String> {
    executable_path(pid)
}

#[derive(Debug)]
pub enum LaunchTarget {
    Executable(String),
    Explorer(String),
}

fn encode_argument(value: &str) -> Result<Vec<u16>> {
    // 先检查原始入参是否内嵌 NUL（防 Windows API 参数注入），再追加终止符；
    // 若先追加再检查，终止符本身会命中检查，任何输入都必然失败
    let wide: Vec<u16> = std::ffi::OsStr::new(value).encode_wide().collect();
    if wide.iter().any(|character| *character == 0) {
        bail!("启动应用参数包含空字符");
    }
    Ok(wide.into_iter().chain(std::iter::once(0)).collect())
}

pub fn launch_target(app: &AppRef) -> Result<LaunchTarget> {
    if let Some(bundle_id) = app.bundle_id.as_deref() {
        encode_argument(bundle_id)?;
        let target = std::path::PathBuf::from(bundle_id);
        // 只限制为真实存在的绝对可执行文件路径，不要求目标进程已在运行，
        // 否则冷启动场景与 launch 的「未运行才启动」分支严格互斥、恒失败。
        if !target.is_absolute()
            || !std::fs::metadata(target).is_ok_and(|metadata| metadata.is_file())
        {
            bail!("app.bundleId 必须是存在的可执行文件绝对路径");
        }
        return Ok(LaunchTarget::Executable(bundle_id.to_owned()));
    }
    encode_argument(&app.name)?;
    if app.name.contains('/') || app.name.contains('\\') {
        return Err(super::AppNotFound {
            name: app.name.clone(),
        }
        .into());
    }
    Ok(LaunchTarget::Explorer(app.name.to_owned()))
}

pub fn process_start(pid: i32) -> Option<u64> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid as u32).ok()?;
        let mut creation = std::mem::zeroed();
        let mut exit = std::mem::zeroed();
        let mut kernel = std::mem::zeroed();
        let mut user = std::mem::zeroed();
        let result = GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user);
        let _ = windows::Win32::Foundation::CloseHandle(handle);
        result.ok()?;
        let ticks = ((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64;
        Some(ticks / 10_000_000 - 11_644_473_600)
    }
}

pub fn activate(pid: i32, stop: &Arc<AtomicBool>, replay_deadline: Instant) -> Result<()> {
    let hwnd = visible_windows()
        .into_iter()
        .find(|hwnd| pid_for_hwnd(*hwnd) == pid)
        .with_context(|| format!("应用没有可见窗口，PID={pid}"))?;
    let deadline =
        Instant::now() + Duration::from_secs(5).min(super::remaining_budget(replay_deadline)?);
    loop {
        super::check_progress(stop, replay_deadline)?;
        bring_to_foreground(hwnd);
        if pid_for_hwnd(unsafe { GetForegroundWindow() }) == pid {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("激活应用超时，PID={pid}");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Windows 前台锁限制：非前台进程直接 SetForegroundWindow 只会闪烁任务栏。
/// 把当前线程输入队列附加到目标窗口线程后再激活，可绕过前台锁；
/// 无论结果如何都成对分离，避免输入队列永久串联。
fn bring_to_foreground(hwnd: HWND) {
    unsafe {
        let target_thread = GetWindowThreadProcessId(hwnd, None);
        let current_thread = GetCurrentThreadId();
        let attached = target_thread != 0
            && target_thread != current_thread
            && AttachThreadInput(current_thread, target_thread, true).as_bool();
        let _ = SetForegroundWindow(hwnd);
        if attached {
            let _ = AttachThreadInput(current_thread, target_thread, false);
        }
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
        Err(error) if error.downcast_ref::<super::AppNotFound>().is_some() => {}
        Err(error) => return Err(error),
    }
    let mut launched_child = match crate::app::launch_target(app)? {
        LaunchTarget::Executable(executable) => {
            let mut command = Command::new(executable);
            crate::session::sanitize_browser_command(&mut command);
            Some(command.spawn().context("启动应用失败")?)
        }
        LaunchTarget::Explorer(target) => {
            let mut command = Command::new("explorer");
            command.arg(target);
            crate::session::sanitize_browser_command(&mut command);
            let mut child = command.spawn().context("启动应用失败")?;
            wait_for_launch_command(&mut child, stop, deadline)?;
            None
        }
    };
    if let Some(child) = launched_child.as_mut() {
        let pid = child.id() as i32;
        if executable_path(pid).is_some() {
            loop {
                // 超时/中断只停止等待并返回错误，不杀已启动的用户应用进程树。
                super::check_progress(stop, replay_deadline)?;
                if visible_windows()
                    .iter()
                    .any(|window| pid_for_hwnd(*window) == pid)
                {
                    return super::wait_for_ax_ready(pid, stop, deadline);
                }
                if child.try_wait().context("检查启动进程失败")?.is_some() {
                    // 启动进程已自行退出（启动器或崩溃），PID 可能被复用。
                    break;
                }
                if Instant::now() >= deadline {
                    bail!("等待应用窗口启动超时，PID={pid}");
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
    loop {
        super::check_progress(stop, replay_deadline)?;
        match resolve_pid(app) {
            Ok(pid) => return super::wait_for_ax_ready(pid, stop, replay_deadline),
            Err(error) => {
                if Instant::now() >= deadline {
                    return Err(error).context("等待应用启动超时");
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn wait_for_launch_command(
    child: &mut std::process::Child,
    stop: &AtomicBool,
    replay_deadline: Instant,
) -> Result<std::process::ExitStatus> {
    let deadline =
        Instant::now() + Duration::from_secs(5).min(super::remaining_budget(replay_deadline)?);
    loop {
        if let Err(error) = super::check_progress(stop, replay_deadline) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        if let Some(status) = child.try_wait().context("等待启动命令失败")? {
            if !status.success() {
                bail!("启动应用失败: explorer（退出码 {status}）");
            }
            return Ok(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("启动应用命令超时");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn ensure_process_start(pid: i32, expected: Option<u64>) -> Result<()> {
    if let Some(expected) = expected {
        let actual = process_start(pid).context("无法确认应用进程启动时间，拒绝复用")?;
        if expected != actual {
            bail!("应用进程启动时间不匹配，拒绝复用");
        }
    }
    Ok(())
}

pub fn resolve_pid(app: &AppRef) -> Result<i32> {
    if let Some(pid) = app.pid {
        if let Some(path) = executable_path(pid) {
            let name = executable_name(&path);
            let same_name = name.eq_ignore_ascii_case(&app.name);
            let same_bundle = app
                .bundle_id
                .as_ref()
                .is_none_or(|expected| path.eq_ignore_ascii_case(expected));
            if same_bundle && (same_name || app.bundle_id.is_some()) {
                // 旧 PID 身份匹配才复用。身份不符说明 PID 已被系统复用给
                // 其他进程，此时若直接 bail 会让回放无法改投当前运行的目标
                // 应用实例，改为 fall through 到下方按 bundleId/名称查找。
                ensure_process_start(pid, app.process_start)?;
                return Ok(pid);
            }
        }
    }
    let apps = running_apps()?;
    let mut matches = apps.iter().filter(|item| {
        if let Some(expected) = &app.bundle_id {
            executable_path(item.pid).is_some_and(|path| path.eq_ignore_ascii_case(expected))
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

pub fn open_privacy_pane(kind: &str) -> Result<()> {
    let url = match kind {
        "Privacy_Accessibility" => "ms-settings:easeofaccess-keyboard",
        "Privacy_ListenEvent" => "ms-settings:privacy-microphone",
        _ => "ms-settings:privacy",
    };
    let mut command = Command::new("explorer");
    crate::session::sanitize_browser_command(&mut command);
    let mut child = command.arg(url).spawn().context("打开系统设置失败")?;
    wait_for_launch_command(
        &mut child,
        &AtomicBool::new(false),
        Instant::now() + Duration::from_secs(5),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_argument_appends_single_terminator_without_rejecting_normal_input() {
        let encoded = encode_argument("notepad.exe").expect("普通参数不应被拒绝");
        assert_eq!(*encoded.last().expect("必须以 NUL 终止"), 0);
        assert_eq!(encoded.iter().filter(|c| **c == 0).count(), 1);
    }

    #[test]
    fn encode_argument_rejects_embedded_nul() {
        assert!(encode_argument("a\u{0}b").is_err());
    }
}
