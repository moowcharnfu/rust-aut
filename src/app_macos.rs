use std::collections::HashSet;
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use axuielement::AXError;
use core_foundation::base::{CFType, TCFType};
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
use core_graphics::window::{
    copy_window_info, kCGWindowListExcludeDesktopElements, kCGWindowListOptionAll,
};
use dispatch2::DispatchQueue;
use objc2::runtime::{NSObjectProtocol, Sel};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationOptions, NSRunningApplication, NSWorkspace,
};
use objc2_foundation::{NSString, NSThread};

use super::{AppNotFound, RunningApp};
use crate::script::AppRef;

pub fn running_apps() -> Result<Vec<RunningApp>> {
    let info = copy_window_info(
        kCGWindowListOptionAll | kCGWindowListExcludeDesktopElements,
        0,
    )
    .context("CGWindowListCopyWindowInfo 失败")?;

    let mut apps = Vec::new();
    let mut seen = HashSet::new();
    for raw in info.get_all_values() {
        let dictionary = unsafe {
            CFDictionary::<CFString, CFType>::wrap_under_get_rule(raw as CFDictionaryRef)
        };
        let Some(pid) = dictionary_i32(&dictionary, "kCGWindowOwnerPID") else {
            continue;
        };
        let Some(name) =
            dictionary_string(&dictionary, "kCGWindowOwnerName").filter(|name| !name.is_empty())
        else {
            continue;
        };
        if seen.insert(pid) {
            apps.push(RunningApp { pid, name });
        }
    }
    Ok(apps)
}

fn dictionary_i32(dictionary: &CFDictionary<CFString, CFType>, key: &str) -> Option<i32> {
    dictionary
        .find(CFString::new(key))?
        .downcast::<CFNumber>()
        .and_then(|number| number.to_i32())
}

fn dictionary_string(dictionary: &CFDictionary<CFString, CFType>, key: &str) -> Option<String> {
    dictionary
        .find(CFString::new(key))?
        .downcast::<CFString>()
        .map(|value| value.to_string())
}

pub fn owner_name(pid: i32) -> Option<String> {
    running_apps()
        .ok()?
        .into_iter()
        .find(|app| app.pid == pid)
        .map(|app| app.name)
}

pub fn localized_name(pid: i32) -> Option<String> {
    NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?
        .localizedName()
        .map(|name| name.to_string())
}

pub fn frontmost_pid() -> Option<i32> {
    if let Ok(system) = crate::ax::system_wide() {
        if let Ok(Some(application)) = system.element_attribute("AXFocusedApplication") {
            if let Ok(pid) = application.pid() {
                return Some(pid);
            }
        }
    }
    NSWorkspace::sharedWorkspace()
        .frontmostApplication()
        .map(|application| application.processIdentifier())
}

pub fn bundle_id(pid: i32) -> Option<String> {
    let application = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?;
    application
        .bundleIdentifier()
        .map(|identifier| identifier.to_string())
}

#[derive(Debug)]
pub enum LaunchTarget {
    BundleIdentifier(String),
    ApplicationName(String),
}

pub fn launch_target(app: &AppRef) -> Result<LaunchTarget> {
    if let Some(bundle_id) = app.bundle_id.as_deref() {
        if bundle_id.is_empty()
            || bundle_id.len() > 256
            || bundle_id.contains('\0')
            || !bundle_id.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_')
            })
        {
            bail!("app.bundleId 无效");
        }
        return Ok(LaunchTarget::BundleIdentifier(bundle_id.to_owned()));
    }
    let name = app.name.as_str();
    if name.is_empty()
        || name.len() > 256
        || name.contains('\0')
        || name.contains('/')
        || name.contains('\\')
    {
        bail!("app.name 无效");
    }
    Ok(LaunchTarget::ApplicationName(name.to_owned()))
}

pub fn process_start(pid: i32) -> Option<u64> {
    let application = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?;
    application
        .launchDate()
        .map(|date| date.timeIntervalSince1970().max(0.0) as u64)
}

pub fn activate(pid: i32, stop: &Arc<AtomicBool>, deadline: Instant) -> Result<()> {
    let timeout = Duration::from_secs(5).min(super::remaining_budget(deadline)?);
    activate_with_timeout(pid, timeout, Arc::clone(stop), deadline)
}

fn activate_with_timeout(
    pid: i32,
    timeout: Duration,
    stop: Arc<AtomicBool>,
    deadline: Instant,
) -> Result<()> {
    super::check_progress(&stop, deadline)?;
    if NSThread::isMainThread_class() {
        return activate_now(pid, timeout, &stop, deadline);
    }
    let (sender, receiver) = mpsc::sync_channel(1);
    let activation_deadline = Instant::now() + timeout;
    // 激活 worker 用独立取消标志，避免把"激活超时"与"回放停止"混用同一标志：
    // 置位独立标志只会让 activate_now 提前退出，不影响回放级 stop，后续
    // check_progress 报错时仍报告真实的超时原因而非"用户中断"。
    let activation_cancel = Arc::new(AtomicBool::new(false));
    // 闭包 move 捕获需克隆 Arc：外层超时分支（177 行）还要置位同一标志，
    // 不能把原 Arc 移入闭包（Arc 非 Copy）。克隆共享同一原子位，语义不变。
    let worker_cancel = Arc::clone(&activation_cancel);
    DispatchQueue::main().exec_async(move || {
        let remaining = activation_deadline.saturating_duration_since(Instant::now());
        let result = if remaining.is_zero() {
            Err(anyhow::anyhow!("主线程激活任务已过期"))
        } else {
            activate_now(pid, remaining, &worker_cancel, deadline)
        };
        let _ = sender.send(result);
    });
    let wait = (timeout + Duration::from_secs(1)).min(super::remaining_budget(deadline)?);
    let result = match receiver.recv_timeout(wait) {
        Ok(result) => result,
        Err(_) => {
            // 超时后主线程继续回放，但主队列 worker 可能仍在执行。
            // 置位独立取消标志让 activate_now 检测到后尽早退出，
            // 消除两个执行流同时操作激活状态的竞态窗口。
            activation_cancel.store(true, Ordering::SeqCst);
            return Err(anyhow::anyhow!("主线程激活应用超时"));
        }
    };
    super::check_progress(&stop, deadline)?;
    result
}

fn activate_now(
    pid: i32,
    timeout: Duration,
    stop: &AtomicBool,
    replay_deadline: Instant,
) -> Result<()> {
    let application = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
        .with_context(|| format!("应用不存在或已退出，PID={pid}"))?;
    let workspace = NSWorkspace::sharedWorkspace();
    #[allow(deprecated)]
    let options = NSApplicationActivationOptions::ActivateIgnoringOtherApps;
    if workspace
        .frontmostApplication()
        .is_some_and(|current| current.processIdentifier() == std::process::id() as i32)
    {
        let marker = objc2::MainThreadMarker::new().expect("activation runs on the main thread");
        let current_application = NSApplication::sharedApplication(marker);
        if current_application.respondsToSelector(Sel::register(c"yieldActivationToApplication:")) {
            current_application.yieldActivationToApplication(&application);
        }
    }
    let started = Instant::now();
    let deadline = (started + timeout).min(replay_deadline);
    let mut fallback_attempted = false;
    loop {
        super::check_progress(stop, deadline)?;
        if application.isActive() {
            return Ok(());
        }
        if !fallback_attempted {
            let activated = application.activateWithOptions(options);
            if !activated || started.elapsed() >= Duration::from_millis(300) {
                if let Err(error) = activate_with_applescript(&application, stop, deadline) {
                    log::warn!("警告：AppleScript 激活回退失败，继续等待原生激活: {error:#}");
                }
                fallback_attempted = true;
            }
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!("激活应用超时，PID={pid}")
}

fn activate_with_applescript(
    application: &NSRunningApplication,
    stop: &AtomicBool,
    deadline: Instant,
) -> Result<()> {
    super::check_progress(stop, deadline)?;
    let target = application
        .bundleIdentifier()
        .map(|identifier| format!("id {}", applescript_string(&identifier.to_string())))
        .or_else(|| {
            application
                .localizedName()
                .map(|name| applescript_string(&name.to_string()))
        })
        .context("无法确定激活目标")?;
    let mut child = Command::new("osascript");
    crate::session::sanitize_browser_command(&mut child);
    let mut child = child
        .arg("-e")
        .arg(format!("tell application {target} to activate"))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("调用 osascript 激活应用失败")?;
    let deadline = Instant::now() + Duration::from_secs(1).min(super::remaining_budget(deadline)?);
    loop {
        if let Err(error) = super::check_progress(stop, deadline) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        if let Some(status) = child.try_wait().context("等待 osascript 激活失败")? {
            if !status.success() {
                bail!("osascript 激活应用失败");
            }
            return Ok(());
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("osascript 激活应用超时");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn applescript_string(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn wait_for_command(child: &mut Child, stop: &AtomicBool, deadline: Instant) -> Result<ExitStatus> {
    loop {
        if let Err(error) = super::check_progress(stop, deadline) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        if let Some(status) = child.try_wait().context("等待启动命令失败")? {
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

pub fn launch(
    app: &AppRef,
    wait_ms: u64,
    stop: &Arc<AtomicBool>,
    deadline: Instant,
) -> Result<i32> {
    super::check_progress(stop, deadline)?;
    let ready_deadline = (Instant::now() + Duration::from_millis(wait_ms)).min(deadline);
    let mut command = Command::new("open");
    crate::session::sanitize_browser_command(&mut command);
    match launch_target(app)? {
        LaunchTarget::BundleIdentifier(identifier) => {
            command.arg("-b").arg(identifier);
        }
        LaunchTarget::ApplicationName(name) => {
            command.arg("-a").arg(name);
        }
    }
    let mut child = command.spawn().context("启动应用失败")?;
    let status = wait_for_command(
        &mut child,
        stop,
        Instant::now() + Duration::from_secs(5).min(super::remaining_budget(deadline)?),
    )?;
    super::check_progress(stop, deadline)?;
    if !status.success() {
        bail!("启动应用失败: {}（退出码 {status}）", app.name);
    }
    let pid = loop {
        if stop.load(Ordering::SeqCst) || crate::util::interrupted() {
            bail!("用户中断");
        }
        match resolve_pid(app) {
            Ok(pid) => break pid,
            Err(error) if error.downcast_ref::<AppNotFound>().is_none() => return Err(error),
            Err(error) => {
                if Instant::now() >= ready_deadline {
                    return Err(error).context("等待应用启动超时");
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    if stop.load(Ordering::SeqCst) || crate::util::interrupted() {
        bail!("用户中断");
    }
    let remaining = ready_deadline.saturating_duration_since(Instant::now());
    if remaining > Duration::ZERO {
        let _ = activate_with_timeout(
            pid,
            remaining.min(Duration::from_millis(750)),
            Arc::clone(stop),
            deadline,
        );
    }
    let mut last_error = None;
    loop {
        if stop.load(Ordering::SeqCst) || crate::util::interrupted() {
            bail!("用户中断");
        }
        let ready = (|| -> Result<bool> {
            let element = crate::ax::from_pid(pid)?;
            let role = crate::ax::try_string_attr(&element, crate::ax::ROLE)?;
            let has_window = match element.attribute_value_count(crate::ax::WINDOWS) {
                Ok(count) => count > 0,
                Err(
                    AXError::AttributeUnsupported(_)
                    | AXError::ParameterizedAttributeUnsupported(_)
                    | AXError::NotImplemented
                    | AXError::NoValue,
                ) => running_apps()?
                    .iter()
                    .any(|application| application.pid == pid),
                Err(error) => return Err(error).context("读取 AXWindows 数量失败"),
            };
            Ok(role.as_deref() == Some("AXApplication") && has_window)
        })();
        match ready {
            Ok(true) => return Ok(pid),
            Ok(false) => {}
            Err(error) => last_error = Some(error),
        }
        if Instant::now() >= ready_deadline {
            return Err(last_error.unwrap_or_else(|| anyhow::anyhow!("应用没有可用 AX 窗口")))
                .context("等待应用 AX 窗口就绪超时");
        }
        std::thread::sleep(Duration::from_millis(100));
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
        if let Some(running) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid) {
            let current_name = running.localizedName().map(|name| name.to_string());
            let current_bundle = running
                .bundleIdentifier()
                .map(|identifier| identifier.to_string());
            let same_name = current_name
                .as_deref()
                .map(|name| name.eq_ignore_ascii_case(&app.name))
                .unwrap_or(false);
            let same_bundle = match (&app.bundle_id, &current_bundle) {
                (Some(expected), Some(actual)) => expected == actual,
                (Some(_), None) => false,
                _ => true,
            };
            if same_bundle && (same_name || app.bundle_id.is_some()) {
                // 身份匹配才复用旧 PID；身份不符说明 PID 已被系统复用给其他
                // 进程，fall through 到下方按 bundleId/名称查找当前运行实例，
                // 而非直接 bail 导致回放无法找到目标应用。
                ensure_process_start(pid, app.process_start)?;
                return Ok(pid);
            }
            // 身份不符：不在此 bail，继续用 bundle_id/名称查找当前运行实例。
        }
    }
    if let Some(identifier) = &app.bundle_id {
        let processes = NSRunningApplication::runningApplicationsWithBundleIdentifier(
            &NSString::from_str(identifier),
        );
        if processes.count() > 1 {
            bail!("Bundle ID {identifier} 对应多个运行中实例，拒绝猜测");
        }
        if processes.count() == 1 {
            return Ok(processes.objectAtIndex(0).processIdentifier());
        }
        return Err(AppNotFound {
            name: app.name.clone(),
        }
        .into());
    }
    let processes = NSWorkspace::sharedWorkspace().runningApplications();
    let mut matches = Vec::new();
    for index in 0..processes.count() {
        let running = processes.objectAtIndex(index);
        if running
            .localizedName()
            .map(|name| name.to_string())
            .is_some_and(|name| name.eq_ignore_ascii_case(&app.name))
        {
            matches.push(running.processIdentifier());
        }
    }
    if matches.len() > 1 {
        bail!("存在多个同名运行中应用 {:?}，拒绝猜测", app.name);
    }
    if let Some(pid) = matches.first() {
        return Ok(*pid);
    }
    let apps = running_apps().context("无法枚举运行中的应用")?;
    let mut exact = apps.iter().filter(|item| item.name == app.name);
    if let Some(found) = exact.next() {
        if exact.next().is_some() {
            bail!(
                "存在多个同名应用 {:?}，且录制 PID 已失效，拒绝猜测",
                app.name
            );
        }
        return Ok(found.pid);
    }
    let mut folded = apps
        .iter()
        .filter(|item| item.name.eq_ignore_ascii_case(&app.name));
    if let Some(found) = folded.next() {
        if folded.next().is_some() {
            bail!(
                "存在多个同名应用 {:?}，且录制 PID 已失效，拒绝猜测",
                app.name
            );
        }
        return Ok(found.pid);
    }
    let names = apps
        .iter()
        .take(12)
        .map(|item| format!("{} ({})", item.name, item.pid))
        .collect::<Vec<_>>()
        .join("、");
    Err(AppNotFound {
        name: app.name.clone(),
    })
    .with_context(|| format!("原 PID={:?}；当前可见应用: {names}", app.pid))
}

pub fn open_privacy_pane(kind: &str) -> Result<()> {
    let mut version_command = Command::new("sw_vers");
    crate::session::sanitize_browser_command(&mut version_command);
    let mut child = version_command
        .arg("-productVersion")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("读取 macOS 版本失败")?;
    let status = wait_for_command(
        &mut child,
        &AtomicBool::new(false),
        Instant::now() + Duration::from_secs(5),
    )?;
    if !status.success() {
        bail!("读取 macOS 版本失败，退出码 {}", status);
    }
    let output = child
        .wait_with_output()
        .context("读取 macOS 版本输出失败")?;
    let version = String::from_utf8_lossy(&output.stdout);
    let major = version
        .split('.')
        .next()
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(10);
    let url = if major >= 13 {
        format!("x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension?{kind}")
    } else {
        format!("x-apple.systempreferences:com.apple.preference.security?{kind}")
    };
    let mut open_command = Command::new("open");
    crate::session::sanitize_browser_command(&mut open_command);
    let mut child = open_command
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("打开系统设置失败")?;
    let status = wait_for_command(
        &mut child,
        &AtomicBool::new(false),
        Instant::now() + Duration::from_secs(5),
    )?;
    if !status.success() {
        bail!("打开系统设置失败，退出码 {status}");
    }
    Ok(())
}
