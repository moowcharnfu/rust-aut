use std::collections::{hash_map::DefaultHasher, HashSet};
#[cfg(target_os = "macos")]
use std::ffi::c_void;
use std::hash::{Hash, Hasher};
#[cfg(target_os = "macos")]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "macos")]
use std::sync::mpsc::{self, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
#[cfg(target_os = "macos")]
use core_foundation::base::TCFType;
#[cfg(target_os = "macos")]
use core_foundation::runloop::{kCFRunLoopCommonModes, kCFRunLoopDefaultMode, CFRunLoop};
#[cfg(target_os = "macos")]
use core_graphics::event::{
    CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventType,
    CallbackResult, EventField,
};
#[cfg(target_os = "macos")]
use foreign_types::ForeignType;
use zeroize::Zeroizing;

use crate::ax::{self, FocusIdentity};
use crate::ax_element::AXError;
use crate::script::{Action, AppRef, Modifier, MouseButton, Script, Step, Target, SCRIPT_VERSION};
use crate::util::{interrupted, now_millis};

const COMMAND: u64 = 0x0010_0000;
const SHIFT: u64 = 0x0002_0000;
const CONTROL: u64 = 0x0004_0000;
const OPTION: u64 = 0x0008_0000;
#[cfg(target_os = "linux")]
const ALTGR_FLAG: u64 = 0x0001_0000;
const EVENT_QUEUE_CAPACITY: usize = 2_048;
/// 录制期间按下 ESC 立即停止，不写入脚本，避免焦点丢失时无法停止。
/// Linux 走 XInput2 原始 keycode，由 X11_ESCAPE_KEYCODE 判定，故此处不参与编译。
#[cfg(not(target_os = "linux"))]
const ESCAPE_STOP_KEY_CODE: u16 = 53;
const FOCUS_SAMPLE_ATTEMPTS: usize = 5;
const FOCUS_SAMPLE_RETRY_DELAY: Duration = Duration::from_millis(15);
/// 焦点采样约每 10 ms 一次，同类警告按秒节流，避免刷屏掩盖真实问题。
const FOCUS_WARNING_THROTTLE: Duration = Duration::from_secs(1);
/// 事件前后允许的最长采样盲区。浏览器在焦点切入网页控件后要先惰性构建无障碍树，单次
/// 采样可达 200 ms 以上（实测 Safari 冷采样 51 ms、重试后 180-260 ms），250 ms 会让
/// 浏览器内打字几乎必然判为"不稳定"并丢弃整段录制。
const FOCUS_STABILITY_WINDOW: Duration = Duration::from_millis(600);
/// 等待合格"事件后样本"的上限。只比盲区多一个采样周期：再等下去样本本身也已超出
/// FOCUS_STABILITY_WINDOW，而 worker 停摆会把后续事件拖过 accept 的 2 秒过期预算。
const FOCUS_STABILITY_DEADLINE: Duration = Duration::from_millis(800);
const MAX_FOCUS_WARNINGS: usize = 64;

static LAST_FOCUS_WARNING: Mutex<Vec<(String, Instant)>> = Mutex::new(Vec::new());

fn warn_focus_failure(message: String) {
    let mut warnings = LAST_FOCUS_WARNING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = Instant::now();
    if warnings
        .iter()
        .any(|(last, at)| *last == message && now.duration_since(*at) < FOCUS_WARNING_THROTTLE)
    {
        return;
    }
    warnings.retain(|(_, at)| now.duration_since(*at) < FOCUS_WARNING_THROTTLE);
    warnings.push((message.clone(), now));
    if warnings.len() > MAX_FOCUS_WARNINGS {
        warnings.remove(0);
    }
    log::warn!("警告：{message}");
}

#[cfg(target_os = "macos")]
#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventTapEnable(port: *mut c_void, enable: u8);
    fn CGEventKeyboardGetUnicodeString(
        event: *mut c_void,
        max_length: usize,
        actual_length: *mut usize,
        buffer: *mut u16,
    );
}

// CGEventTap 的 mach 端口：回调与 RunLoop 同线程，在 add_source 前写入、
// 回调内读取，用于 Tap 被系统禁用后的重启用。不用回调首参 proxy 重启用——
// CGEventTapProxy 与 CGEventTapCreate 返回的 CFMachPortRef 是两个 typedef，
// Apple 文档只承诺 proxy 可传给 CGEventTapPostEvent，用 tap 自身的端口句柄
// 重启用是 CGEventTapEnable 的标准用法，类型契约明确。
#[cfg(target_os = "macos")]
thread_local! {
    static TAP_PORT: std::cell::Cell<*mut c_void> = const { std::cell::Cell::new(std::ptr::null_mut()) };
}

#[derive(Debug)]
enum RawKind {
    Mouse {
        x: f64,
        y: f64,
        button: MouseButton,
        flags: u64,
    },
    Key {
        key_code: u16,
        raw_code: Option<u16>,
        flags: u64,
        chars: Zeroizing<String>,
    },
    /// 滚轮事件：direction 为归一化方向，amount 为归一化格数（1..=100）。
    /// 各平台捕获侧负责换算，录制侧只做同方向合并。
    Scroll {
        direction: &'static str,
        amount: u32,
    },
    #[cfg(any(target_os = "macos", test))]
    Drag,
}

#[derive(Debug)]
struct RawEvent {
    at: Instant,
    kind: RawKind,
}

#[derive(Clone)]
struct FocusSample {
    at: Instant,
    valid_from: Instant,
    status: Option<(FocusIdentity, bool)>,
}

fn transient_ax_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<AXError>()
            .is_some_and(|error| matches!(error, AXError::CannotComplete))
            || cause.downcast_ref::<ax::UnreadableAttribute>().is_some()
    })
}

fn sample_focus_status() -> Option<(FocusIdentity, bool)> {
    let mut last_error = None;
    for attempt in 0..FOCUS_SAMPLE_ATTEMPTS {
        match ax::focused_element_status() {
            Ok(value) => return value,
            Err(error) if attempt + 1 < FOCUS_SAMPLE_ATTEMPTS && transient_ax_error(&error) => {
                last_error = Some(error);
                thread::sleep(FOCUS_SAMPLE_RETRY_DELAY);
            }
            Err(error) => {
                warn_focus_failure(format!("焦点采样失败，样本置空：{error:#}"));
                return None;
            }
        }
    }
    if let Some(error) = last_error {
        warn_focus_failure(format!(
            "焦点采样重试 {FOCUS_SAMPLE_ATTEMPTS} 次后仍失败，样本置空：{error:#}"
        ));
    }
    None
}

struct FocusTracker {
    history: Arc<Mutex<Vec<FocusSample>>>,
    failed: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: Mutex<Option<thread::JoinHandle<()>>>,
}

impl FocusTracker {
    fn start(recording_stop: Arc<AtomicBool>) -> Result<Self> {
        let history = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let worker_history = Arc::clone(&history);
        let worker_stop = Arc::clone(&stop);
        let failed = Arc::new(AtomicBool::new(false));
        let worker_failed = Arc::clone(&failed);
        let thread = thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                while !worker_stop.load(Ordering::SeqCst) {
                    let valid_from = Instant::now();
                    let status = sample_focus_status();
                    let at = Instant::now();
                    if let Ok(mut history) = worker_history.lock() {
                        history.push(FocusSample {
                            at,
                            valid_from,
                            status,
                        });
                        history
                            .retain(|sample| at.duration_since(sample.at) < Duration::from_secs(2));
                    }
                    // 焦点采样间隔 20ms：macOS 单次采样轻量，20ms 仍足够响应焦点变化；
                    // Linux 单次采样触发 AT-SPI 全树 DFS（D-Bus 遍历），降频后开销减半，
                    // 长时空闲录制下 CPU/D-Bus 占用显著降低。
                    std::thread::sleep(Duration::from_millis(20));
                }
            }));
            if result.is_err() {
                worker_failed.store(true, Ordering::SeqCst);
                worker_stop.store(true, Ordering::SeqCst);
                recording_stop.store(true, Ordering::SeqCst);
            }
        });
        Ok(Self {
            history,
            failed,
            stop,
            thread: Mutex::new(Some(thread)),
        })
    }

    fn status_at(&self, at: Instant) -> Result<Option<(FocusIdentity, bool)>> {
        if self.failed.load(Ordering::SeqCst) {
            bail!("焦点追踪线程异常退出");
        }
        let window = FOCUS_STABILITY_WINDOW;
        let deadline = at + FOCUS_STABILITY_DEADLINE;
        loop {
            if interrupted() {
                bail!("用户中断");
            }
            let history = self.history.lock().map_err(|_| anyhow!("焦点历史锁损坏"))?;
            let before = history.iter().rev().find(|sample| sample.at <= at);
            let after = history.iter().find(|sample| sample.valid_from > at);
            if let (Some(before), Some(after)) = (before, after) {
                if at.duration_since(before.at) <= window
                    && after.valid_from.duration_since(at) <= window
                {
                    return match (&before.status, &after.status) {
                        (Some(left), Some(right)) if same_focus_identity(&left.0, &right.0) => {
                            // 浏览器在按键之后才补齐 AXPlaceholderValue / AXDOMIdentifier 等语义
                            // 属性，事件后的样本更完整，所以身份取后样本；secure 取两侧并集，
                            // 宁可多记 typeSecret 占位也不把密码明文写进脚本。
                            Ok(Some((right.0.clone(), left.1 || right.1)))
                        }
                        _ => {
                            log::warn!(
                                "警告：按键事件前后焦点不一致，前={:?}，后={:?}",
                                before.status.as_ref().map(|(identity, secure)| {
                                    (identity.pid, identity.role.clone(), *secure)
                                }),
                                after.status.as_ref().map(|(identity, secure)| {
                                    (identity.pid, identity.role.clone(), *secure)
                                })
                            );
                            Ok(None)
                        }
                    };
                }
            }
            if Instant::now() >= deadline {
                log::warn!(
                    "警告：按键焦点采样不稳定，样本数={}，前样本={:?}，后样本={:?}",
                    history.len(),
                    before.map(|sample| {
                        (
                            at.duration_since(sample.at),
                            sample.status.as_ref().map(|(identity, secure)| {
                                (identity.pid, identity.role.clone(), *secure)
                            }),
                        )
                    }),
                    after.map(|sample| {
                        (
                            sample.valid_from.duration_since(at),
                            sample.status.as_ref().map(|(identity, secure)| {
                                (identity.pid, identity.role.clone(), *secure)
                            }),
                        )
                    })
                );
                return Ok(None);
            }
            drop(history);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Ok(mut thread) = self.thread.lock() {
            if let Some(handle) = thread.take() {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for FocusTracker {
    fn drop(&mut self) {
        self.stop();
    }
}

fn same_click_target(left: &Target, right: &Target) -> bool {
    left.app.as_ref().map(|app| app.pid) == right.app.as_ref().map(|app| app.pid)
        && left.role == right.role
        && left.identifier == right.identifier
        && left.dom_identifier == right.dom_identifier
        && left.title == right.title
}

fn focus_matches_target(identity: &FocusIdentity, target: &Target) -> bool {
    let Some(expected_pid) = target.app.as_ref().and_then(|app| app.pid) else {
        return false;
    };
    let has_identity = target
        .identifier
        .as_ref()
        .is_some_and(|value| !value.is_empty())
        || target
            .dom_identifier
            .as_ref()
            .is_some_and(|value| !value.is_empty())
        || target.title.as_ref().is_some_and(|value| !value.is_empty())
        || target
            .placeholder
            .as_ref()
            .is_some_and(|value| !value.is_empty());
    (has_identity || target.point.is_some())
        && identity.pid == expected_pid
        && (secure_dual_representation(identity, target) || identity.role == target.role)
        && match (target.role.as_str(), target.subrole.as_deref()) {
            ("AXSecureTextField", Some("AXSecureTextField")) => {
                identity.subrole.as_deref() == Some("AXSecureTextField")
            }
            (_, Some(expected)) => identity.subrole.as_ref() == Some(&expected.to_string()),
            (_, None) => true,
        }
        && target
            .identifier
            .as_ref()
            .is_none_or(|expected| identity.identifier.as_ref() == Some(expected))
        && target.dom_identifier.as_ref().is_none_or(|expected| {
            identity
                .dom_identifier
                .as_ref()
                .is_none_or(|actual| actual == expected)
                || (secure_dual_representation(identity, target)
                    && identity.dom_identifier.is_none())
        })
        && target
            .title
            .as_ref()
            .is_none_or(|expected| identity.title.as_ref() == Some(expected))
        && target
            .placeholder
            .as_ref()
            .is_none_or(|expected| identity.placeholder.as_ref() == Some(expected))
        && target
            .help
            .as_ref()
            .is_none_or(|expected| identity.help.as_ref() == Some(expected))
        && target
            .role_description
            .as_ref()
            .is_none_or(|expected| identity.role_description.as_ref() == Some(expected))
}

fn secure_dual_representation(identity: &FocusIdentity, target: &Target) -> bool {
    target.role == "AXSecureTextField"
        && identity.role == "AXTextField"
        && identity.subrole.as_deref() == Some("AXSecureTextField")
}

fn same_focus_identity(left: &FocusIdentity, right: &FocusIdentity) -> bool {
    left.pid == right.pid
        && left.role == right.role
        && left.subrole == right.subrole
        && left.identifier == right.identifier
        && left.dom_identifier == right.dom_identifier
}

fn same_suppression_identity(left: &FocusIdentity, right: &FocusIdentity) -> bool {
    same_focus_identity(left, right)
        && left.title == right.title
        && left.placeholder == right.placeholder
        && left.help == right.help
        && left.description == right.description
        && left.role_description == right.role_description
}

/// 录制产物最终会在当前平台回放；非法 RawKey 键码（如扫描码 0）在保存期
/// 会被 Script::validate 拒绝并中止整场录制，此处产出处直接跳过该键并告警。
fn is_valid_raw_key_code(key_code: u16) -> bool {
    match std::env::consts::OS {
        "macos" => key_code < 128,
        "windows" => (1..=255).contains(&key_code),
        "linux" => (8..=255).contains(&key_code),
        _ => false,
    }
}

#[derive(Default)]
struct ScriptBuilder {
    steps: Vec<Step>,
    previous_at: Option<Instant>,
    text: String,
    text_start: Option<Instant>,
    text_end: Option<Instant>,
    secure_identity: Option<FocusIdentity>,
    secure_input: bool,
    suppress_text: bool,
    suppressed_identity: Option<FocusIdentity>,
    missing_secret_placeholder: bool,
    has_secret_placeholder: bool,
    pending_secret_target: Option<Target>,
    focus_tracker: Option<Arc<FocusTracker>>,
    /// 是否已写入 Click / TypeSecret / Launch 之一，与 Script::validate 的锚点定义保持一致：
    /// 没有锚点时开头的输入动作会让整个脚本无法保存。
    has_anchor: bool,
    own_pid: i32,
    warned_secure: bool,
    warned_unsupported: bool,
    seen_apps: HashSet<String>,
    /// 滚轮缓冲：连续同方向滚轮合并为一个 Scroll 步骤，避免一次滚动产生大量步骤。
    scroll_direction: Option<&'static str>,
    scroll_amount: u32,
    scroll_at: Option<Instant>,
    #[cfg(test)]
    skip_secure_check: bool,
    #[cfg(test)]
    skip_secret_focus_check: bool,
}

impl ScriptBuilder {
    fn accept(&mut self, event: RawEvent) -> Result<()> {
        if event.at.elapsed() > Duration::from_secs(2) {
            // 事件过期只说明队列积压（前一步 AX 解析接近 2s 预算），丢弃单个
            // 事件保留已录步骤；终止整场录制会让用户几分钟成果全部丢失。
            log::warn!(
                "警告：录制事件已过期（积压 {:.1}s），已丢弃该事件",
                event.at.elapsed().as_secs_f64()
            );
            return Ok(());
        }
        // 非滚轮事件到达意味着一次滚动结束，先落盘滚轮缓冲再处理当前事件。
        if !matches!(event.kind, RawKind::Scroll { .. }) {
            self.flush_scroll()?;
        }
        match event.kind {
            RawKind::Mouse {
                x,
                y,
                button,
                flags,
            } => {
                if self.is_own_target(x, y)? {
                    self.flush_text()?;
                    self.secure_identity = None;
                    return Ok(());
                }
                // 不再把间隔 ≤450ms 的两次点击合并成 clickCount=2：合并丢失真实
                // 间隔，回放用固定 60ms 间隔重放，用户的两次慢单击（如 300ms 间隔，
                // 本应是两次单击）会被重放成系统双击，语义失真。每次点击录成独立
                // Click 步骤，真实间隔由 delay_ms 承载，回放按录制间隔自然重放。
                let deadline = Instant::now() + Duration::from_secs(2);
                let mut warned_retry = false;
                let target = loop {
                    if self.is_own_target(x, y)? {
                        self.flush_text()?;
                        self.secure_identity = None;
                        return Ok(());
                    }
                    match target_at_until(x, y, deadline) {
                        Ok(target) => break target,
                        Err(error) => {
                            if !warned_retry {
                                warned_retry = true;
                                log::warn!("警告：点击目标解析重试 ({x:.1}, {y:.1})：{error:#}");
                            }
                            if Instant::now() >= deadline {
                                // 目标解析失败多属可自愈瞬态（Chromium 收到 AX 查询才
                                // 建树，冷启动可能超 2s）。终止整场录制并丢弃此前全部步骤
                                // 代价过大：改为跳过该次点击，保留已录步骤，并提示用户
                                // 该步未入库，可重新录制该步骤。
                                log::warn!(
                                    "警告：点击目标 ({x:.1}, {y:.1}) 解析超时，已跳过该次点击，保留此前录制的步骤。"
                                );
                                self.flush_text()?;
                                self.secure_identity = None;
                                return Ok(());
                            }
                            thread::sleep(Duration::from_millis(50));
                        }
                    }
                };
                if target.app.as_ref().and_then(|app| app.pid) == Some(self.own_pid) {
                    self.flush_text()?;
                    self.secure_identity = None;
                    return Ok(());
                }
                if unsupported_target(&target) {
                    if !self.warned_unsupported {
                        log::warn!("警告：已跳过不兼容的菜单或状态栏点击目标。");
                        self.warned_unsupported = true;
                    }
                    self.flush_text()?;
                    self.secure_identity = None;
                    return Ok(());
                }
                if let Some(app) = &target.app {
                    self.ensure_launch(app, event.at)?;
                }
                // 点击另一个目标意味着安全字段焦点被打断：先把待定的 typeSecret 占位
                // 补写进脚本，顺序与"用户在字段内打完字再点别处"完全一致。
                // 同一字段重复点击不补写，由后续 flush 或结束录制统一落一次占位。
                if self
                    .pending_secret_target
                    .as_ref()
                    .is_some_and(|pending| !same_click_target(pending, &target))
                {
                    self.flush_pending_secret_placeholder(event.at)?;
                }
                let modifiers = modifiers_from_flags(flags);
                let secret_target = if should_record_secret_target(&target, button, &modifiers) {
                    Some(target.clone())
                } else {
                    None
                };
                let duplicate_secret_target = secret_target.as_ref().is_some_and(|target| {
                    self.steps.last().is_some_and(|step| matches!(
                        &step.action,
                        Action::TypeSecret {
                            target: existing,
                            ..
                        } if existing.as_ref().is_some_and(|existing| same_click_target(existing, target))
                    ))
                });
                if secret_target.is_some() {
                    self.suppress_text = true;
                    self.suppressed_identity = self.secure_identity.clone();
                    self.missing_secret_placeholder = false;
                } else if is_secure_target(&target) {
                    self.suppress_text = true;
                    self.suppressed_identity = self.secure_identity.clone();
                    self.missing_secret_placeholder = true;
                    self.pending_secret_target = Some(target.clone());
                } else {
                    self.missing_secret_placeholder = false;
                    self.has_secret_placeholder = false;
                    self.pending_secret_target = None;
                }
                self.push_action(
                    Action::Click {
                        target,
                        click_count: 1,
                        button,
                        modifiers,
                    },
                    event.at,
                )?;
                if let Some(target) = secret_target {
                    // 占位推迟到首个字符键时写入（accept_key 的 pending 分支）：
                    // 点击即写会让"只点一下不打字""点完先退格编辑"两种场景产生
                    // 错序步骤（TypeSecret 先于退格，或多余占位）。
                    if !duplicate_secret_target {
                        self.has_secret_placeholder = false;
                        self.suppress_text = true;
                        self.suppressed_identity = self.secure_identity.clone();
                        self.pending_secret_target = Some(target);
                    }
                }
                self.secure_identity = None;
            }
            RawKind::Key {
                key_code,
                raw_code,
                flags,
                chars,
            } => {
                self.accept_key(key_code, raw_code, flags, chars, event.at)?;
            }
            RawKind::Scroll { direction, amount } => {
                // 滚动打断打字：先落盘已输入文本，保证步骤时间顺序正确。
                self.flush_text()?;
                // 滚动使两次点击不连续，清空双击判定快照，避免误并双击。
                match self.scroll_direction {
                    Some(existing) if existing == direction => {
                        let merged = self.scroll_amount.saturating_add(amount);
                        if merged > 100 && self.scroll_amount < 100 {
                            log::warn!(
                                "警告：滚轮累积量超过 100 格上限，多余量被截断；请分段滚动或缩小单次幅度"
                            );
                        }
                        self.scroll_amount = merged.min(100);
                    }
                    _ => {
                        self.flush_scroll()?;
                        self.scroll_direction = Some(direction);
                        self.scroll_amount = amount;
                        self.scroll_at = Some(event.at);
                    }
                }
            }
            #[cfg(any(target_os = "macos", test))]
            RawKind::Drag => {
                self.secure_identity = None;
            }
        }
        Ok(())
    }

    /// 将累积的滚轮缓冲写入脚本；无缓冲时直接返回。
    fn flush_scroll(&mut self) -> Result<()> {
        if let (Some(direction), Some(at)) = (self.scroll_direction, self.scroll_at) {
            if self.scroll_amount > 0 {
                if !self.has_anchor {
                    // 开场滚动发生在任何点击/启动之前，无法确定归属应用。
                    // 无锚点 Scroll 会让 Script::validate 拒绝整场录制，故先尽力
                    // 从焦点样本补锚点，补不到就跳过该滚动（不丢弃已录步骤）。
                    let _ = self.ensure_sampled_anchor(at);
                }
                if self.has_anchor {
                    self.push_action(
                        Action::Scroll {
                            direction: Some(direction.to_string()),
                            amount: self.scroll_amount,
                        },
                        at,
                    )?;
                } else {
                    log::warn!("警告：滚动发生在任何点击/启动之前，无法确定目标应用，已跳过该滚动");
                }
            }
            self.scroll_direction = None;
            self.scroll_amount = 0;
            self.scroll_at = None;
        }
        Ok(())
    }

    fn is_own_target(&self, x: f64, y: f64) -> Result<bool> {
        // hit_test 瞬时错误按"非自身窗口"处理：下游 target_at_until 的重试
        // 循环会再次解析并兜底，这里出错上抛会绕过重试杀死整场录制。
        let element = match ax::hit_test(x, y) {
            Ok(Some(element)) => element,
            Ok(None) => return Ok(false),
            Err(error) => {
                log::warn!("警告：自身窗口命中检测失败，按非自身窗口处理：{error:#}");
                return Ok(false);
            }
        };
        match element.pid() {
            Ok(pid) => Ok(pid == self.own_pid),
            Err(error) => {
                log::warn!("警告：命中元素 PID 读取失败，按非自身窗口处理：{error:#}");
                Ok(false)
            }
        }
    }

    fn accept_key(
        &mut self,
        key_code: u16,
        raw_code: Option<u16>,
        flags: u64,
        chars: Zeroizing<String>,
        at: Instant,
    ) -> Result<()> {
        #[cfg(target_os = "linux")]
        let is_mod = is_linux_modifier(key_code);
        #[cfg(not(target_os = "linux"))]
        let is_mod = is_modifier(key_code);
        if is_mod {
            return Ok(());
        }
        let modifiers = modifiers_from_flags(flags);
        #[cfg(target_os = "linux")]
        let key = linux_special_key(key_code);
        #[cfg(not(target_os = "linux"))]
        let key = special_key(key_code);
        // 待定安全字段的首个输入是空格：空格属于密码内容，走下方字符路径
        // （确认焦点、落占位、抑制），不作为独立 Key 步骤记录。
        let pending_secret_space = self.pending_secret_target.is_some() && key == Some("space");
        if let Some(key) = key {
            if !pending_secret_space {
                if matches!(key, "tab" | "return" | "escape") {
                    // 导航/提交键离开安全字段：放弃待定占位并结束抑制，键照常记录。
                    self.pending_secret_target = None;
                    self.suppress_text = false;
                    self.suppressed_identity = None;
                } else if self.suppress_text
                    && self.pending_secret_target.is_none()
                    && !self.missing_secret_placeholder
                {
                    // 已在安全字段内（占位已写）：退格/方向键等编辑键属于密码内容
                    // 编辑，记录成 Key 会让回放"先填密码再删改"，整体抑制不记录。
                    return Ok(());
                }
                self.ensure_sampled_anchor(at)?;
                self.push_action(
                    Action::Key {
                        key: key.to_owned(),
                        modifiers,
                    },
                    at,
                )?;
                return Ok(());
            }
        }
        let secure = if let Some(target) = self.pending_secret_target.take() {
            #[cfg(test)]
            let identity = if self.skip_secret_focus_check {
                self.secure_identity
                    .clone()
                    .context("测试缺少安全焦点身份")?
            } else {
                self.wait_for_secret_focus(&target)?
            };
            #[cfg(not(test))]
            let identity = self.wait_for_secret_focus(&target)?;
            self.secure_identity = Some(identity);
            if self.missing_secret_placeholder {
                bail!("检测到安全字段输入，但无法生成密码占位，拒绝保存不完整脚本");
            }
            // 占位推迟到首个输入键时写入一次：步骤顺序为 Click →（编辑键）→
            // TypeSecret，回放语义"清场后填密码"成立；点击不打字不再产生多余占位。
            // 守卫防重复：push_secret_placeholder 已写入时不再追加。
            if !self.has_secret_placeholder {
                self.push_secret_placeholder(target, at)?;
            }
            self.pending_secret_target = None;
            true
        } else {
            self.ensure_not_secure(at)?
        };
        if self.suppress_text {
            if secure {
                self.suppressed_identity = self.secure_identity.clone();
                if self.missing_secret_placeholder {
                    bail!("检测到安全字段输入，但无法生成密码占位，拒绝保存不完整脚本");
                }
                self.flush_text()?;
                return Ok(());
            }
            if self.secure_identity.as_ref().is_some_and(|left| {
                self.suppressed_identity
                    .as_ref()
                    .is_some_and(|right| same_suppression_identity(left, right))
            }) {
                self.flush_text()?;
                return Ok(());
            }
            self.suppress_text = false;
            self.suppressed_identity = None;
        }
        if self
            .secure_identity
            .as_ref()
            .is_some_and(|identity| identity.pid == self.own_pid)
        {
            self.flush_text()?;
            return Ok(());
        }
        if secure {
            self.flush_text()?;
            if !self.has_secret_placeholder && !self.missing_secret_placeholder {
                self.push_focused_secret_placeholder(at)?;
            }
            return Ok(());
        }
        // 字符输入优先于快捷键判定：AltGr 布局（德/法/波兰等）下按住 Ctrl+Alt
        // 合成的字符（如 ä）会同时命中 CONTROL|OPTION 修饰，若先判 shortcut 会把
        // 正常打字碎裂成 Ctrl+Alt+字母的 RawKey，且回放依赖目标机布局一致。
        // 无 COMMAND 时字符非空即为文本输入，进入文本聚合。
        if !chars.is_empty() && flags & COMMAND == 0 {
            if self.text.len().saturating_add(chars.len()) > crate::script::MAX_TEXT_BYTES {
                bail!(
                    "录制文本超过 {MAX_TEXT_BYTES} 字节",
                    MAX_TEXT_BYTES = crate::script::MAX_TEXT_BYTES
                );
            }
            if self.text.is_empty() {
                self.text_start = Some(at);
            }
            self.text.push_str(&chars);
            self.text_end = Some(at);
            return Ok(());
        }
        let shortcut = flags & (COMMAND | CONTROL | OPTION) != 0;
        let key_code = raw_code.unwrap_or(key_code);
        if !is_valid_raw_key_code(key_code) {
            log::warn!("警告：RawKey 键码 {key_code} 超出当前平台合法范围，已跳过该按键");
            return Ok(());
        }
        if shortcut {
            self.push_action(
                Action::RawKey {
                    key_code,
                    modifiers,
                },
                at,
            )?;
            return Ok(());
        }
        self.push_action(
            Action::RawKey {
                key_code,
                modifiers,
            },
            at,
        )?;
        Ok(())
    }

    fn wait_for_secret_focus(&self, target: &Target) -> Result<FocusIdentity> {
        let deadline = Instant::now() + Duration::from_millis(500);
        loop {
            if interrupted() {
                bail!("用户中断");
            }
            if let Some((identity, true)) = ax::focused_element_status()? {
                if focus_matches_target(&identity, target) {
                    return Ok(identity);
                }
            }
            if Instant::now() >= deadline {
                bail!("点击安全字段后焦点未在预算内切换到目标，拒绝保存可能不完整的脚本");
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// 补写尚未落盘的 typeSecret 占位。
    ///
    /// 占位原先只在"字段内收到首个按键"时写入（accept_key 的 pending 分支），但
    /// macOS 下 Safari/WebKit 对网页密码框启用系统安全输入（EnableSecureEventInput），
    /// CGEventTap 收不到这些按键；Windows UIA(`CurrentIsPassword`) 与 Linux
    /// AT-SPI(`PasswordText`) 虽可达，也存在"点击后直接提交"的时序。任一情况下
    /// 脚本都会静默缺少 typeSecret —— 回放既不弹运行时密码框也不填密码，表单以
    /// 空密码提交。这里把落盘时机与"是否收到按键"解耦，保证识别到安全字段就一定
    /// 产出占位。
    ///
    /// 代价：只点击密码框、完全不输入也会留下一个占位，回放多弹一次密码框。相比
    /// 静默丢密码，与 FocusTracker "secure 取两侧并集、宁可多记"的既有口径一致。
    /// 守卫与 accept_key 待定分支的状态口径保持一致：missing=true 表示该安全字段
    /// 是被修饰键/右键点击、刻意不生成占位（其按键已被 accept_key 拒绝保存），
    /// 补写不推翻该决定；has=true 表示占位已写入（push_secret_placeholder 会留下
    /// pending 供后续按键复用焦点身份），不能再写第二遍。
    fn flush_pending_secret_placeholder(&mut self, at: Instant) -> Result<()> {
        if self.missing_secret_placeholder || self.has_secret_placeholder {
            return Ok(());
        }
        let Some(target) = self.pending_secret_target.take() else {
            return Ok(());
        };
        self.push_secret_placeholder(target, at)?;
        // push_secret_placeholder 会重新挂上 pending（供后续按键复用焦点身份），
        // 补写路径必须清掉，否则同一次密码输入会在下一个落盘点重复写占位。
        self.pending_secret_target = None;
        Ok(())
    }

    fn ensure_not_secure(&mut self, at: Instant) -> Result<bool> {
        #[cfg(test)]
        if self.skip_secure_check {
            return Ok(false);
        }
        let tracker = self.focus_tracker.as_ref().context("焦点追踪器未启动")?;
        let Some((identity, secure)) = tracker.status_at(at)? else {
            self.flush_text()?;
            bail!("无法确认按键发生时的稳定焦点，拒绝保存可能不完整的脚本");
        };
        self.ensure_anchor(&identity, at)?;
        let changed = self
            .secure_identity
            .as_ref()
            .is_none_or(|previous| !same_focus_identity(previous, &identity));
        if changed {
            self.flush_text()?;
            self.secure_identity = Some(identity);
        }
        if self.secure_input != secure {
            self.flush_text()?;
        }
        self.secure_input = secure;
        if !secure {
            self.has_secret_placeholder = false;
        }
        if self.secure_input && !self.warned_secure {
            log::warn!(
                "提示：检测到安全输入字段，将录制 typeSecret 占位；回放时需提供运行时密码。"
            );
            self.warned_secure = true;
        }
        Ok(self.secure_input)
    }

    fn push_secret_placeholder(&mut self, target: Target, at: Instant) -> Result<()> {
        self.suppress_text = true;
        self.suppressed_identity = self.secure_identity.clone();
        self.pending_secret_target = Some(target.clone());
        self.has_secret_placeholder = true;
        let key = secret_key(&target).unwrap_or_else(|| "secure-field".to_owned());
        self.push_action(
            Action::TypeSecret {
                key,
                target: Some(target),
            },
            at,
        )?;
        if !self.warned_secure {
            log::warn!("提示：已记录安全输入字段的 typeSecret 占位；回放时需提供运行时密码。");
            self.warned_secure = true;
        }
        Ok(())
    }

    fn push_focused_secret_placeholder(&mut self, at: Instant) -> Result<()> {
        let (pid, info, secure) =
            ax::focused_element_info()?.context("无法读取当前安全输入焦点，拒绝漏记密码")?;
        if !secure {
            bail!("焦点安全状态已变化，拒绝生成不准确的密码占位");
        }
        let app_name = app_name_for_pid(pid).context("无法确定安全输入焦点所属应用")?;
        let point = match (info.point, info.size) {
            (Some([x, y]), Some([width, height])) if width > 0.0 && height > 0.0 => {
                Some([x + width / 2.0, y + height / 2.0])
            }
            (point, _) => point,
        };
        let target = Target {
            app: Some(AppRef {
                name: app_name,
                pid: Some(pid),
                process_start: crate::app::process_start(pid),
                bundle_id: crate::app::bundle_id(pid),
            }),
            role: info.role,
            subrole: info.subrole,
            role_description: info.role_description,
            title: info.title,
            identifier: info.identifier,
            description: info.description,
            placeholder: info.placeholder,
            dom_identifier: info.dom_identifier,
            help: info.help,
            window_title: info.window_title,
            path: info.path,
            point,
            window_frame: None,
        };
        if target.identifier.is_none() && target.dom_identifier.is_none() && target.point.is_none()
        {
            bail!("安全输入焦点没有可用于回放的定位锚点，拒绝生成不完整密码占位");
        }
        self.push_secret_placeholder(target, at)
    }

    fn ensure_launch(&mut self, app: &AppRef, at: Instant) -> Result<()> {
        let key = app
            .bundle_id
            .as_ref()
            .map(|identifier| format!("bundle:{identifier}"))
            .unwrap_or_else(|| format!("name:{}", app.name.to_ascii_lowercase()));
        if !self.seen_apps.insert(key) {
            return Ok(());
        }
        let launch_app = AppRef {
            name: app.name.clone(),
            pid: None,
            process_start: None,
            bundle_id: app.bundle_id.clone(),
        };
        self.push_action(
            Action::Launch {
                app: launch_app,
                wait_ms: 5_000,
            },
            at,
        )
    }

    /// 输入动作必须落在 Click / TypeSecret / Launch 之后，否则 Script::validate 会拒绝整个
    /// 脚本。录制以打字开始时，目标应用只能从焦点样本的 pid 反解。
    fn ensure_anchor(&mut self, identity: &FocusIdentity, at: Instant) -> Result<()> {
        if self.has_anchor || identity.pid == self.own_pid {
            return Ok(());
        }
        let Some(name) = app_name_for_pid(identity.pid) else {
            return Ok(());
        };
        let app = AppRef {
            name,
            pid: None,
            process_start: None,
            bundle_id: crate::app::bundle_id(identity.pid),
        };
        self.ensure_launch(&app, at)
    }

    /// 特殊键分支不经过 ensure_not_secure 的焦点确认，这里尽力补锚点；取不到合格样本时
    /// 保持原行为，不因此丢弃按键。
    fn ensure_sampled_anchor(&mut self, at: Instant) -> Result<()> {
        if self.has_anchor {
            return Ok(());
        }
        let tracker = match self.focus_tracker.as_ref() {
            Some(tracker) => Arc::clone(tracker),
            None => return Ok(()),
        };
        if let Some((identity, _)) = tracker.status_at(at)? {
            self.ensure_anchor(&identity, at)?;
        }
        Ok(())
    }

    fn push_action(&mut self, action: Action, at: Instant) -> Result<()> {
        self.flush_text()?;
        if self.steps.len() >= crate::script::MAX_STEPS {
            bail!("录制步骤超过上限 {}", crate::script::MAX_STEPS);
        }
        if matches!(
            action,
            Action::Click { .. } | Action::TypeSecret { .. } | Action::Launch { .. }
        ) {
            self.has_anchor = true;
        }
        let delay = self
            .previous_at
            .map(|previous| {
                at.saturating_duration_since(previous)
                    .as_millis()
                    .min(crate::script::MAX_DELAY_MS as u128) as u64
            })
            .unwrap_or(0);
        self.steps.push(Step {
            action,
            delay_ms: delay,
        });
        self.previous_at = Some(at);
        Ok(())
    }

    fn flush_text(&mut self) -> Result<()> {
        if self.text.is_empty() {
            return Ok(());
        }
        if self.steps.len() >= crate::script::MAX_STEPS {
            bail!("录制步骤超过上限 {}", crate::script::MAX_STEPS);
        }
        let delay = match (self.text_start, self.previous_at) {
            (Some(start), Some(previous)) => start
                .saturating_duration_since(previous)
                .as_millis()
                .min(crate::script::MAX_DELAY_MS as u128)
                as u64,
            _ => 0,
        };
        self.steps.push(Step {
            action: Action::TypeText {
                text: std::mem::take(&mut self.text),
            },
            delay_ms: delay,
        });
        self.previous_at = self.text_end.take().or(self.text_start.take());
        self.text_start = None;
        Ok(())
    }

    fn finish(mut self, name: Option<String>) -> Result<Script> {
        // 录制结束时补写待定占位：覆盖"点击密码框 → 输入（事件被屏蔽）→ 直接停止录制"
        // 这一没有后续点击打断的路径。
        let at = self.previous_at.unwrap_or_else(Instant::now);
        self.flush_pending_secret_placeholder(at)?;
        self.flush_text()?;
        self.flush_scroll()?;
        // 输入法组合输入期间，录制到的仅是组合期原始按键（拼音/罗马字），合成后的
        // 最终文本不会出现在 keydown 事件中。对纯 ASCII 字母文本给出人工核对提示，
        // 避免中文输入法下录出 "nihao" 这类内容被误当最终文本回放。
        let contains_non_ascii_text = self
            .steps
            .iter()
            .any(|step| matches!(&step.action, Action::TypeText { text } if !text.is_ascii()));
        let contains_ascii_letter_text = self
            .steps
            .iter()
            .any(|step| matches!(&step.action, Action::TypeText { text } if text.chars().all(|c| c.is_ascii() && !c.is_control())));
        if contains_ascii_letter_text && !contains_non_ascii_text {
            log::warn!(
                "提示：录制文本均为纯 ASCII 字母，若使用了中文/日文等输入法，组合期录入的\
                 可能是拼音或罗马字而非最终文本，请人工核对该段文本后再回放。"
            );
        }
        let script = Script {
            version: SCRIPT_VERSION,
            name,
            platform: Some(std::env::consts::OS.to_owned()),
            recorded_at: now_millis(),
            steps: self.steps,
        };
        // 不在这里重复 Script::validate()：保存链路（main/desktop）已调用
        // script.save()，其内部即 validate()。录制端与 validate 的口径漂移
        // （开场无锚点 Scroll、bundleId 字符集、超长字段、AXUnknown）已各自在
        // 产出处修复（flush_scroll / validate_launch_ref_format /
        // truncate_element_info / target_at_until），保存期由 validate 兜底。
        Ok(script)
    }
}

pub fn record(output_name: Option<String>, max_seconds: Option<u64>) -> Result<Script> {
    record_with_stop(output_name, max_seconds, Arc::new(AtomicBool::new(false)))
}

#[cfg(target_os = "macos")]
pub fn record_with_stop(
    output_name: Option<String>,
    max_seconds: Option<u64>,
    stop: Arc<AtomicBool>,
) -> Result<Script> {
    crate::input::ensure_supported()?;
    crate::util::reset_interrupt();
    let worker_stop = Arc::new(AtomicBool::new(false));
    let dropped = Arc::new(AtomicUsize::new(0));
    let tap_disabled = Arc::new(AtomicBool::new(false));
    let focus_tracker = Arc::new(FocusTracker::start(Arc::clone(&stop))?);
    let (sender, receiver) = mpsc::sync_channel::<RawEvent>(EVENT_QUEUE_CAPACITY);
    let worker = thread::spawn({
        let worker_stop = Arc::clone(&worker_stop);
        let worker_cancel = Arc::clone(&stop);
        let focus_tracker = Arc::clone(&focus_tracker);
        move || -> Result<Script> {
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<Script> {
                    let mut builder = ScriptBuilder {
                        focus_tracker: Some(Arc::clone(&focus_tracker)),
                        own_pid: std::process::id() as i32,
                        ..ScriptBuilder::default()
                    };
                    let builder_result = (|| -> Result<Script> {
                        while let Ok(event) = receiver.recv() {
                            if let Err(error) = builder.accept(event) {
                                // 用户中断/停止导致的 accept 失败（等待焦点/密码
                                // 焦点时收到停止信号）：落盘部分脚本返回，避免已录
                                // 步骤随 builder 丢弃而全失。
                                let interrupted = crate::util::interrupted()
                                    || worker_cancel.load(Ordering::SeqCst)
                                    || error.to_string().contains("用户中断");
                                if interrupted {
                                    return builder.finish(output_name).map_err(|finish_error| {
                                        anyhow::anyhow!(
                                            "用户中断，已保存中断前录制的脚本：{finish_error:#}"
                                        )
                                    });
                                }
                                return Err(error);
                            }
                        }
                        builder.finish(output_name)
                    })();
                    focus_tracker.stop();
                    if focus_tracker.failed.load(Ordering::SeqCst) {
                        return builder_result.map_err(|error| {
                            error.context("焦点追踪线程异常退出，拒绝保存可能不完整的脚本")
                        });
                    }
                    builder_result
                }));
            let result = match result {
                Ok(result) => result,
                Err(_) => {
                    worker_cancel.store(true, Ordering::SeqCst);
                    Err(anyhow!("录制工作线程 panic"))
                }
            };
            if result.is_err() {
                worker_stop.store(true, Ordering::SeqCst);
                worker_cancel.store(true, Ordering::SeqCst);
            }
            result
        }
    });

    let callback_sender = sender.clone();
    let callback_dropped = Arc::clone(&dropped);
    let callback_stop = Arc::clone(&stop);
    let callback_disabled = Arc::clone(&tap_disabled);
    let current_pid = std::process::id() as i32;
    let tap = match CGEventTap::new(
        CGEventTapLocation::HID,
        CGEventTapPlacement::HeadInsertEventTap,
        CGEventTapOptions::ListenOnly,
        vec![
            CGEventType::LeftMouseDown,
            CGEventType::RightMouseDown,
            CGEventType::OtherMouseDown,
            CGEventType::LeftMouseDragged,
            CGEventType::RightMouseDragged,
            CGEventType::OtherMouseDragged,
            CGEventType::KeyDown,
            CGEventType::ScrollWheel,
        ],
        move |_proxy, event_type, event| {
            if matches!(
                event_type,
                CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput
            ) {
                // 用 tap 自身的 mach 端口重启用（见 TAP_PORT 说明），不依赖
                // 回调首参 proxy 的类型契约。
                let port = TAP_PORT.with(|slot| slot.get());
                if !port.is_null() {
                    unsafe { CGEventTapEnable(port, 1) };
                }
                callback_disabled.store(true, Ordering::SeqCst);
                callback_stop.store(true, Ordering::SeqCst);
                return CallbackResult::Keep;
            }
            let target_pid = event
                .get_integer_value_field(EventField::EVENT_TARGET_UNIX_PROCESS_ID)
                .clamp(0, i32::MAX as i64) as i32;
            if target_pid == current_pid {
                return CallbackResult::Keep;
            }
            let at = Instant::now();
            let raw = match event_type {
                CGEventType::LeftMouseDown
                | CGEventType::RightMouseDown
                | CGEventType::OtherMouseDown => {
                    let location = event.location();
                    let button = match event_type {
                        CGEventType::RightMouseDown => MouseButton::Right,
                        CGEventType::OtherMouseDown => {
                            let number = event
                                .get_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER);
                            if number != 2 {
                                return CallbackResult::Keep;
                            }
                            MouseButton::Middle
                        }
                        _ => MouseButton::Left,
                    };
                    Some(RawEvent {
                        at,
                        kind: RawKind::Mouse {
                            x: location.x,
                            y: location.y,
                            button,
                            flags: event.get_flags().bits(),
                        },
                    })
                }
                CGEventType::LeftMouseDragged
                | CGEventType::RightMouseDragged
                | CGEventType::OtherMouseDragged => Some(RawEvent {
                    at,
                    kind: RawKind::Drag,
                }),
                CGEventType::KeyDown => {
                    let key_code = event
                        .get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE)
                        .clamp(0, u16::MAX as i64) as u16;
                    if key_code == ESCAPE_STOP_KEY_CODE {
                        callback_stop.store(true, Ordering::SeqCst);
                        return CallbackResult::Keep;
                    }
                    Some(RawEvent {
                        at,
                        kind: RawKind::Key {
                            key_code,
                            raw_code: None,
                            flags: event.get_flags().bits(),
                            chars: keyboard_unicode(event.as_ptr() as *mut c_void),
                        },
                    })
                }
                CGEventType::ScrollWheel => {
                    // 轴 1 为垂直 delta（正值=向上），轴 2 为水平 delta（正值=向左）。
                    // 鼠标滚轮为行单位（一格约 10 单位）；触控板平滑滚动为像素单位
                    // （SCROLL_WHEEL_EVENT_IS_CONTINUOUS 非 0），按 3 格/100px 换算，
                    // 避免触控板轻扫被录成上百行或与行单位混算。
                    let vertical =
                        event.get_double_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1);
                    let horizontal =
                        event.get_double_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_2);
                    let is_continuous =
                        event.get_double_value_field(EventField::SCROLL_WHEEL_EVENT_IS_CONTINUOUS);
                    scroll_from_delta(vertical, horizontal, is_continuous != 0.0).map(
                        |(direction, amount)| RawEvent {
                            at,
                            kind: RawKind::Scroll { direction, amount },
                        },
                    )
                }
                _ => None,
            };
            if let Some(raw) = raw {
                match callback_sender.try_send(raw) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => {
                        callback_dropped.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(TrySendError::Disconnected(_)) => {
                        callback_stop.store(true, Ordering::SeqCst);
                    }
                }
            }
            CallbackResult::Keep
        },
    ) {
        Ok(tap) => tap,
        Err(_) => {
            focus_tracker.stop();
            worker_stop.store(true, Ordering::SeqCst);
            stop.store(true, Ordering::SeqCst);
            drop(sender);
            let _ = worker.join();
            bail!("无法创建全局事件监听。请授予辅助功能与输入监控权限后重启。")
        }
    };

    let source = match tap.mach_port().create_runloop_source(0) {
        Ok(source) => source,
        Err(_) => {
            focus_tracker.stop();
            worker_stop.store(true, Ordering::SeqCst);
            stop.store(true, Ordering::SeqCst);
            drop(tap);
            drop(sender);
            let _ = worker.join();
            bail!("创建事件 Tap RunLoop Source 失败")
        }
    };
    CFRunLoop::get_current().add_source(&source, unsafe { kCFRunLoopCommonModes });
    // 回调与 RunLoop 同线程，在 add_source 前写入端口供回调重启用，
    // 清理时清空，避免端口失效后仍被回调读取。
    let tap_port = tap.mach_port().as_CFTypeRef() as *mut c_void;
    TAP_PORT.with(|slot| slot.set(tap_port));
    tap.enable();

    let started = Instant::now();
    while !stop.load(Ordering::SeqCst) && !interrupted() {
        if max_seconds.is_some_and(|seconds| started.elapsed() >= Duration::from_secs(seconds)) {
            break;
        }
        CFRunLoop::run_in_mode(
            unsafe { kCFRunLoopDefaultMode },
            Duration::from_millis(50),
            false,
        );
    }

    stop.store(true, Ordering::SeqCst);
    CFRunLoop::get_current().remove_source(&source, unsafe { kCFRunLoopCommonModes });
    drop(source);
    drop(tap);
    // 端口已失效，清空避免回调再读到过期句柄。
    TAP_PORT.with(|slot| slot.set(std::ptr::null_mut()));
    drop(sender);
    stop.store(true, Ordering::SeqCst);
    let script_result = worker.join().map_err(|_| anyhow!("录制工作线程异常退出"))?;
    if tap_disabled.load(Ordering::SeqCst) {
        bail!("系统事件 Tap 被禁用，拒绝保存可能不完整的脚本");
    }
    focus_tracker.stop();
    if focus_tracker.failed.load(Ordering::SeqCst) {
        bail!("焦点追踪线程异常退出，拒绝保存可能不完整的脚本");
    }
    let script = script_result?;
    let dropped_count = dropped.load(Ordering::Relaxed);
    if dropped_count > 0 {
        bail!("录制期间丢弃了 {dropped_count} 个事件，未生成可能不完整的脚本，请重试。")
    }
    Ok(script)
}

fn unsupported_target(target: &Target) -> bool {
    crate::script::unsupported_ax_role(&target.role)
        || target
            .path
            .iter()
            .any(|part| crate::script::unsupported_ax_role(&part.role))
}

fn is_secure_target(target: &Target) -> bool {
    ax::is_secure_field(ax::SecureFieldValues::new(
        target.role.as_str(),
        target.subrole.as_deref().unwrap_or_default(),
        target.role_description.as_deref().unwrap_or_default(),
        target.identifier.as_deref().unwrap_or_default(),
        target.title.as_deref().unwrap_or_default(),
        target.placeholder.as_deref().unwrap_or_default(),
        target.dom_identifier.as_deref().unwrap_or_default(),
        target.help.as_deref().unwrap_or_default(),
        target.description.as_deref().unwrap_or_default(),
    ))
}

fn should_record_secret_target(
    target: &Target,
    button: MouseButton,
    modifiers: &[Modifier],
) -> bool {
    button == MouseButton::Left && modifiers.is_empty() && is_secure_target(target)
}

fn secret_key(target: &Target) -> Option<String> {
    let original = target
        .dom_identifier
        .clone()
        .or_else(|| target.identifier.clone())
        .or_else(|| target.placeholder.clone())
        .or_else(|| target.title.clone())
        .unwrap_or_else(|| {
            format!(
                "{}|{}|{}|{}|{:?}",
                target.role,
                target.subrole.as_deref().unwrap_or_default(),
                target.role_description.as_deref().unwrap_or_default(),
                target.description.as_deref().unwrap_or_default(),
                target.path
            )
        });
    let mut hasher = DefaultHasher::new();
    original.hash(&mut hasher);
    let normalized = original
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '_' | '-') {
                character
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .chars()
        .take(111)
        .collect::<String>();
    Some(format!("{normalized}-{:016x}", hasher.finish()))
}

/// 反解进程的可显示名称：优先 LaunchServices 的本地化名，退化到应用元素的 AXTitle。
/// 标题清洗后为空（全是路径分隔符/控制字符）时回退可执行文件名。
fn app_name_for_pid(pid: i32) -> Option<String> {
    let name = crate::app::localized_name(pid).or_else(|| {
        ax::from_pid(pid)
            .ok()
            .and_then(|app| ax::string_attr(&app, ax::TITLE))
    });
    if let Some(name) = name {
        let sanitized = sanitize_app_name(&name);
        if !sanitized.is_empty() {
            return Some(sanitized);
        }
    }
    crate::app::owner_name(pid)
        .map(|name| sanitize_app_name(&name))
        .filter(|name| !name.is_empty())
}

/// app.name 必须通过 Script::validate（非空、≤256B、不含 / \ 与控制字符）。
/// Linux 的 localized_name 返回窗口标题（可能含路径、日期、URL），macOS 的
/// AXTitle 兜底同样可能超长；清洗失败的标题丢弃，交由调用方回退其他来源。
fn sanitize_app_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|character| !character.is_control() && !matches!(character, '/' | '\\' | '\0'))
        .collect();
    let truncated = crate::util::truncate_to_byte_limit(&cleaned, 256);
    if truncated.chars().all(|character| character.is_whitespace()) || truncated.is_empty() {
        String::new()
    } else {
        truncated.trim().to_owned()
    }
}

fn target_at_until(x: f64, y: f64, deadline: Instant) -> Result<Target> {
    match ax::hit_test(x, y)? {
        Some(element) => {
            if Instant::now() >= deadline {
                bail!("点击目标 AX 命中超过 2 秒预算");
            }
            let pid = element.pid().context("读取点击目标 PID 失败")?;
            let app_name = app_name_for_pid(pid);
            if Instant::now() >= deadline {
                bail!("点击目标应用解析超过 2 秒预算");
            }
            let app_name = app_name.context("无法确定点击目标应用名称")?;
            let info = ax::element_info_until(&element, Some(deadline))?;
            if info.path_truncated {
                bail!("点击目标祖先路径不完整，拒绝生成回放必失败的脚本");
            }
            // role 读取失败被兜底成 AXUnknown，而 Script::validate 拒绝该 role；
            // 上抛错误走调用方的"跳过该次点击"重试路径，避免录完保存必败。
            if info.role == "AXUnknown" {
                bail!("点击目标 role 读取失败（AXUnknown），拒绝生成无法保存的脚本");
            }
            // Windows HWND 型控件的 AutomationId 是控件窗口句柄的十进制字符串，
            // 每个进程实例都不同；写入 target 会让跨进程回放的 AX 主路径与坐标
            // 回退的硬过滤必然失配（2026-12-19 CI 实测 identifier="262530"），
            // 因此录制端直接跳过该 identifier，定位仍由 role/title/path 承担
            #[cfg(target_os = "windows")]
            let identifier = info
                .identifier
                .filter(|value| !(value.len() <= 10 && value.chars().all(|c| c.is_ascii_digit())));
            #[cfg(not(target_os = "windows"))]
            let identifier = info.identifier;
            Ok(Target {
                app: Some(AppRef {
                    name: app_name,
                    pid: Some(pid),
                    process_start: crate::app::process_start(pid),
                    bundle_id: crate::app::bundle_id(pid),
                }),
                role: info.role,
                subrole: info.subrole,
                role_description: info.role_description,
                title: info.title,
                identifier,
                description: info.description,
                placeholder: info.placeholder,
                dom_identifier: info.dom_identifier,
                help: info.help,
                window_title: info.window_title,
                path: info.path,
                point: Some([x, y]),
                window_frame: ax::window_frame_until(&element, Some(deadline)).ok(),
            })
        }
        None => {
            bail!("AX 坐标命中失败，拒绝猜测前台应用并生成可能错误的脚本")
        }
    }
}

#[cfg(target_os = "macos")]
fn keyboard_unicode(event: *mut c_void) -> Zeroizing<String> {
    if event.is_null() {
        return Zeroizing::new(String::new());
    }
    let mut buffer = [0_u16; 256];
    let mut actual = 0;
    unsafe {
        CGEventKeyboardGetUnicodeString(event, buffer.len(), &mut actual, buffer.as_mut_ptr());
    }
    if actual > buffer.len() {
        return Zeroizing::new(String::new());
    }
    Zeroizing::new(
        String::from_utf16_lossy(&buffer[..actual])
            .chars()
            .filter(|character| !character.is_control())
            .collect(),
    )
}

/// 将 macOS 滚轮 delta 归一化为 (方向, 格数)。垂直优先于水平。
/// 方向按 CGEvent 语义：axis1 正值 = 向上滚动，axis2 正值 = 向左滚动
/// （enigo 契约：正 length = 向下/向右，其 macOS 实现取负写入 CGEvent）。
/// is_continuous 非 0 时为触控板像素滚动，按 100px≈3 格换算，避免与鼠标
/// 行单位（一格约 10 单位）混算导致幅度失真。
#[cfg(target_os = "macos")]
fn scroll_from_delta(
    vertical: f64,
    horizontal: f64,
    is_continuous: bool,
) -> Option<(&'static str, u32)> {
    const UNIT_PER_NOTCH: f64 = 10.0;
    // 触控板像素单位：1 格 ≈ 33.3px（100px ≈ 3 格）。
    const PIXELS_PER_NOTCH: f64 = 100.0 / 3.0;
    let to_amount = |delta: f64| -> u32 {
        let unit = if is_continuous {
            PIXELS_PER_NOTCH
        } else {
            UNIT_PER_NOTCH
        };
        ((delta.abs() / unit).round() as u32).clamp(1, 100)
    };
    if vertical != 0.0 {
        return Some(if vertical > 0.0 {
            ("up", to_amount(vertical))
        } else {
            ("down", to_amount(vertical))
        });
    }
    if horizontal != 0.0 {
        return Some(if horizontal > 0.0 {
            ("left", to_amount(horizontal))
        } else {
            ("right", to_amount(horizontal))
        });
    }
    None
}

fn modifiers_from_flags(flags: u64) -> Vec<Modifier> {
    let mut modifiers = Vec::new();
    if flags & SHIFT != 0 {
        modifiers.push(Modifier::Shift);
    }
    if flags & CONTROL != 0 {
        modifiers.push(Modifier::Control);
    }
    if flags & OPTION != 0 {
        modifiers.push(Modifier::Option);
    }
    if flags & COMMAND != 0 {
        modifiers.push(Modifier::Command);
    }
    #[cfg(target_os = "linux")]
    if flags & ALTGR_FLAG != 0 {
        modifiers.push(Modifier::AltGr);
    }
    modifiers
}

#[cfg(any(not(target_os = "linux"), test))]
fn is_modifier(key_code: u16) -> bool {
    matches!(key_code, 54..=63)
}

/// Linux X11 keycode 修饰键检测（evdev 标准键码，见 xkeyboard-config keycodes/evdev）。
/// X11 修饰键 keycode 与 macOS 不同，Linux 录制时需要此检测避免将
/// 修饰键误判为普通按键。
#[cfg(target_os = "linux")]
fn is_linux_modifier(key_code: u16) -> bool {
    matches!(
        key_code,
        37  // Left Ctrl
            | 50  // Left Shift
            | 62  // Right Shift
            | 64  // Left Alt
            | 105 // Right Ctrl
            | 108 // Right Alt (AltGr)
            | 133 // Left Super
            | 134 // Right Super
    )
}

#[cfg(not(target_os = "linux"))]
fn special_key(key_code: u16) -> Option<&'static str> {
    Some(match key_code {
        36 => "return",
        48 => "tab",
        49 => "space",
        51 => "backspace",
        53 => "escape",
        117 => "delete",
        123 => "left",
        124 => "right",
        125 => "down",
        126 => "up",
        115 => "home",
        119 => "end",
        116 => "pageup",
        121 => "pagedown",
        // 以下 3 个是 map_windows_key 复用的合成键码：仅 Windows 录制会产出。
        // macOS 上 113 对应 F15 物理键；Insert/Numlock 在 enigo Windows 有对应 Key 变体，
        // ScrollLock 在 Windows 走 RawKey 扫描码（VK_SCROLL 不映射）。
        #[cfg(target_os = "windows")]
        114 => "insert",
        #[cfg(target_os = "windows")]
        113 => "capslock",
        #[cfg(target_os = "windows")]
        112 => "numlock",
        122 => "f1",
        120 => "f2",
        99 => "f3",
        118 => "f4",
        96 => "f5",
        97 => "f6",
        98 => "f7",
        100 => "f8",
        101 => "f9",
        109 => "f10",
        103 => "f11",
        111 => "f12",
        _ => return None,
    })
}

/// Linux X11 keycode 到语义按键名的映射（evdev 标准键码，见 xkeyboard-config
/// keycodes/evdev：ESC=9、BKSP=22、TAB=23、RTRN=36、SPCE=65、CAPS=66、
/// FK01..FK10=67..76、NMLK=77、SCLK=78、FK11=95、FK12=96、HOME=110、UP=111、
/// PGUP=112、LEFT=113、RGHT=114、END=115、DOWN=116、PGDN=117、INS=118、DELE=119）。
/// X11 keycode 与 macOS keycode 不同，Linux 录制时需要此映射生成语义 Key
/// 动作，与 macOS/Windows 行为一致，避免全部退化为 RawKey。
#[cfg(target_os = "linux")]
fn linux_special_key(key_code: u16) -> Option<&'static str> {
    Some(match key_code {
        9 => "escape",
        22 => "backspace",
        23 => "tab",
        36 => "return",
        65 => "space",
        66 => "capslock",
        67 => "f1",
        68 => "f2",
        69 => "f3",
        70 => "f4",
        71 => "f5",
        72 => "f6",
        73 => "f7",
        74 => "f8",
        75 => "f9",
        76 => "f10",
        77 => "numlock",
        78 => "scrolllock",
        95 => "f11",
        96 => "f12",
        110 => "home",
        111 => "up",
        112 => "pageup",
        113 => "left",
        114 => "right",
        115 => "end",
        116 => "down",
        117 => "pagedown",
        118 => "insert",
        119 => "delete",
        _ => return None,
    })
}

#[cfg(not(target_os = "macos"))]
#[path = "recorder_nonmacos.rs"]
mod nonmacos;
#[cfg(not(target_os = "macos"))]
pub use nonmacos::record_with_stop;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_menu_targets_are_skipped() {
        let target = Target {
            role: "AXMenuBarItem".to_owned(),
            ..Target::default()
        };
        assert!(unsupported_target(&target));

        let target = Target {
            role: "AXButton".to_owned(),
            path: vec![crate::script::PathPart {
                role: "AXMenuItem".to_owned(),
                title: None,
            }],
            ..Target::default()
        };
        assert!(unsupported_target(&target));

        let target = Target {
            role: "AXButton".to_owned(),
            ..Target::default()
        };
        assert!(!unsupported_target(&target));
    }

    #[test]
    fn first_app_click_adds_launch_without_recorded_pid() {
        let mut builder = ScriptBuilder::default();
        let app = AppRef {
            name: "Calculator".to_owned(),
            pid: Some(123),
            process_start: Some(456),
            bundle_id: Some("com.apple.calculator".to_owned()),
        };
        builder.ensure_launch(&app, Instant::now()).unwrap();
        builder.ensure_launch(&app, Instant::now()).unwrap();
        assert_eq!(builder.steps.len(), 1);
        match &builder.steps[0].action {
            Action::Launch { app, wait_ms } => {
                assert_eq!(app.pid, None);
                assert_eq!(app.process_start, None);
                assert_eq!(app.bundle_id.as_deref(), Some("com.apple.calculator"));
                assert_eq!(*wait_ms, 5_000);
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn modifier_flags_map_in_order() {
        let modifiers = modifiers_from_flags(COMMAND | SHIFT | OPTION);
        assert_eq!(
            modifiers,
            vec![Modifier::Shift, Modifier::Option, Modifier::Command]
        );
    }

    #[test]
    fn modifier_keys_are_not_recorded_as_actions() {
        for key in 54..=63 {
            assert!(is_modifier(key));
        }
    }

    #[test]
    fn stale_events_are_dropped_without_aborting() {
        // P1-1：队列积压导致的过期事件只丢弃单个事件，保留已录步骤，
        // 不再上抛错误杀死整场录制。对照组：不丢弃会让 accept 返回 Err。
        let mut builder = ScriptBuilder::default();
        let result = builder.accept(RawEvent {
            at: Instant::now() - Duration::from_secs(3),
            kind: RawKind::Drag,
        });
        assert!(result.is_ok(), "过期事件应被丢弃而非报错");
        assert!(builder.steps.is_empty());
    }

    #[test]
    fn invalid_raw_key_code_is_skipped_without_aborting() {
        let mut builder = ScriptBuilder {
            skip_secure_check: true,
            ..ScriptBuilder::default()
        };
        let invalid = match std::env::consts::OS {
            "windows" => 0,
            "linux" => 1,
            _ => 200,
        };
        for modifiers_flag in [0, CONTROL] {
            let result = builder.accept(RawEvent {
                at: Instant::now(),
                kind: RawKind::Key {
                    key_code: 0,
                    raw_code: Some(invalid),
                    flags: modifiers_flag,
                    chars: Zeroizing::new(String::new()),
                },
            });
            assert!(result.is_ok(), "非法 RawKey 键码应跳过而非报错：{result:?}");
        }
        assert!(builder.steps.is_empty(), "非法 RawKey 键码不应写入脚本");
    }

    #[test]
    fn unstable_focus_rejects_incomplete_recording() {
        let at = Instant::now();
        let tracker = FocusTracker {
            history: Arc::new(Mutex::new(vec![
                FocusSample {
                    at: at - Duration::from_millis(20),
                    valid_from: at - Duration::from_millis(25),
                    status: None,
                },
                FocusSample {
                    at: at + Duration::from_millis(20),
                    valid_from: at + Duration::from_millis(15),
                    status: None,
                },
            ])),
            stop: Arc::new(AtomicBool::new(false)),
            failed: Arc::new(AtomicBool::new(false)),
            thread: Mutex::new(None),
        };
        let mut builder = ScriptBuilder {
            focus_tracker: Some(Arc::new(tracker)),
            own_pid: 1,
            ..ScriptBuilder::default()
        };
        let result = builder.accept(RawEvent {
            at,
            kind: RawKind::Key {
                key_code: 38,
                raw_code: None,
                flags: 0,
                chars: Zeroizing::new("x".to_owned()),
            },
        });
        assert!(
            result.is_err(),
            "焦点采样不稳定不能静默跳过按键，否则密码输入会丢失：{result:?}"
        );
    }

    #[test]
    fn secret_placeholder_requires_plain_left_click() {
        let target = Target {
            role: "AXTextField".to_owned(),
            subrole: Some("AXSecureTextField".to_owned()),
            ..Target::default()
        };
        assert!(should_record_secret_target(&target, MouseButton::Left, &[],));
        assert!(!should_record_secret_target(
            &target,
            MouseButton::Right,
            &[],
        ));
        assert!(!should_record_secret_target(
            &target,
            MouseButton::Left,
            &[Modifier::Command],
        ));
    }

    #[test]
    fn focus_match_accepts_coordinate_only_secure_target() {
        let target = Target {
            app: Some(AppRef {
                name: "Browser".to_owned(),
                pid: Some(42),
                process_start: None,
                bundle_id: None,
            }),
            role: "AXSecureTextField".to_owned(),
            point: Some([100.0, 200.0]),
            ..Target::default()
        };
        let identity = FocusIdentity {
            pid: 42,
            role: "AXSecureTextField".to_owned(),
            subrole: None,
            role_description: None,
            identifier: None,
            title: None,
            placeholder: None,
            dom_identifier: None,
            help: None,
            description: None,
        };
        assert!(focus_matches_target(&identity, &target));
    }

    #[test]
    fn focus_match_accepts_secure_subrole_identity() {
        let target = Target {
            app: Some(AppRef {
                name: "Safari".to_string(),
                pid: Some(42),
                process_start: None,
                bundle_id: None,
            }),
            role: "AXSecureTextField".to_string(),
            subrole: Some("AXSecureTextField".to_string()),
            dom_identifier: Some("login-password".to_string()),
            ..Target::default()
        };
        let identity = FocusIdentity {
            pid: 42,
            role: "AXTextField".to_string(),
            subrole: Some("AXSecureTextField".to_string()),
            role_description: None,
            identifier: None,
            title: None,
            placeholder: None,
            dom_identifier: None,
            help: None,
            description: None,
        };
        assert!(focus_matches_target(&identity, &target));
    }

    #[test]
    fn secure_input_records_runtime_secret_placeholder() {
        let at = Instant::now();
        let target = Target {
            app: Some(AppRef {
                name: "Safari".to_owned(),
                pid: Some(1),
                process_start: None,
                bundle_id: Some("com.apple.Safari".to_owned()),
            }),
            role: "AXTextField".to_owned(),
            subrole: Some("AXSecureTextField".to_owned()),
            dom_identifier: Some("loginNew_password".to_owned()),
            ..Target::default()
        };
        let mut builder = ScriptBuilder::default();
        builder.push_secret_placeholder(target, at).unwrap();
        let script = builder.finish(None).unwrap();
        assert_eq!(script.steps.len(), 1);
        match &script.steps[0].action {
            Action::TypeSecret { key, target } => {
                assert!(key.starts_with("loginNew_password-"));
                assert!(target.is_some());
            }
            other => panic!("unexpected action: {other:?}"),
        }
        let serialized = serde_json::to_string(&script).unwrap();
        assert!(!serialized.contains("secret"));
    }

    fn secure_web_target(name: &str) -> Target {
        Target {
            app: Some(AppRef {
                name: "Safari".to_string(),
                pid: Some(1),
                process_start: None,
                bundle_id: Some("com.apple.Safari".to_string()),
            }),
            role: "AXTextField".to_string(),
            subrole: Some("AXSecureTextField".to_string()),
            dom_identifier: Some(name.to_string()),
            point: Some([10.0, 20.0]),
            ..Target::default()
        }
    }

    fn plain_web_target(name: &str) -> Target {
        Target {
            app: secure_web_target(name).app,
            role: "AXTextField".to_string(),
            dom_identifier: Some(name.to_string()),
            point: Some([30.0, 40.0]),
            ..Target::default()
        }
    }

    /// 回归（macOS Safari 主场景）：密码框按键被系统安全输入屏蔽，录制端收不到
    /// 任何 Key 事件。点击安全字段后直接停止录制，脚本仍必须含 typeSecret 占位，
    /// 否则回放既不弹运行时密码框也不填密码。
    /// 对照组：去掉 finish 开头的补写后该用例必然失败（脚本里不会有任何步骤）。
    #[test]
    fn secure_click_without_keystroke_still_records_type_secret() {
        let mut builder = ScriptBuilder {
            skip_secure_check: true,
            ..ScriptBuilder::default()
        };
        // 正常左键点击密码框后的状态：pending 挂起、占位尚未写入。
        builder.pending_secret_target = Some(secure_web_target("login_password"));
        builder.suppress_text = true;

        let script = builder.finish(None).unwrap();
        let secret_steps = script
            .steps
            .iter()
            .filter(|step| matches!(&step.action, Action::TypeSecret { .. }))
            .count();
        assert_eq!(
            secret_steps, 1,
            "没有任何按键事件时也必须落一次 typeSecret 占位：{script:?}",
        );
        script.validate().expect("补写的占位脚本必须通过校验");
    }

    /// 点击别的控件打断安全字段焦点时，占位要先落盘再记录新的点击，
    /// 保证步骤顺序为 Click(密码框) → TypeSecret → Click(提交)。
    #[test]
    fn pending_secret_flushes_before_next_click_target() {
        let at = Instant::now();
        let mut builder = ScriptBuilder {
            skip_secure_check: true,
            ..ScriptBuilder::default()
        };
        // 模拟"已点击密码框并挂起占位"，随后点击提交按钮（AX 命中在测试内不可用，
        // 这里直接驱动占位补写与后续步骤的相对顺序）。
        builder.pending_secret_target = Some(secure_web_target("login_password"));
        builder.suppress_text = true;
        builder.flush_pending_secret_placeholder(at).unwrap();
        builder
            .push_action(
                Action::Click {
                    target: plain_web_target("submit"),
                    click_count: 1,
                    button: MouseButton::Left,
                    modifiers: Vec::new(),
                },
                at,
            )
            .unwrap();

        let kinds: Vec<&str> = builder
            .steps
            .iter()
            .map(|step| match &step.action {
                Action::TypeSecret { .. } => "typeSecret",
                Action::Click { .. } => "click",
                _ => "other",
            })
            .collect();
        assert_eq!(
            kinds,
            vec!["typeSecret", "click"],
            "占位必须落在后续点击之前"
        );
        assert!(
            builder.pending_secret_target.is_none(),
            "补写后必须清空待定目标，避免重复落占位"
        );
    }

    /// 占位已落盘后，安全字段内的编辑键（退格/方向键）继续被抑制，
    /// 避免出现"先填密码再删改"的回放语义。
    #[test]
    fn edit_keys_stay_suppressed_after_flushed_placeholder() {
        let at = Instant::now();
        let mut builder = ScriptBuilder {
            skip_secure_check: true,
            skip_secret_focus_check: true,
            ..ScriptBuilder::default()
        };
        builder.secure_identity = Some(FocusIdentity {
            pid: 1,
            role: "AXTextField".to_string(),
            subrole: Some("AXSecureTextField".to_string()),
            role_description: None,
            identifier: None,
            title: None,
            placeholder: None,
            dom_identifier: Some("login_password".to_string()),
            help: None,
            description: None,
        });
        builder.pending_secret_target = Some(secure_web_target("login_password"));
        builder.suppress_text = true;
        builder.flush_pending_secret_placeholder(at).unwrap();
        let steps_after_flush = builder.steps.len();

        builder
            .accept_key(51, None, 0, Zeroizing::new(String::new()), at)
            .unwrap();
        assert_eq!(
            builder.steps.len(),
            steps_after_flush,
            "退格等编辑键不应记录成独立 Key 步骤"
        );
    }

    #[test]
    fn password_semantics_trigger_secret_placeholder() {
        for (field, value) in [
            ("placeholder", "Password"),
            ("domIdentifier", "login_password"),
            ("title", "验证码"),
            ("roleDescription", "secure text field"),
        ] {
            let mut target = Target {
                role: "AXTextField".to_owned(),
                ..Target::default()
            };
            match field {
                "placeholder" => target.placeholder = Some(value.to_owned()),
                "domIdentifier" => target.dom_identifier = Some(value.to_owned()),
                "title" => target.title = Some(value.to_owned()),
                "roleDescription" => target.role_description = Some(value.to_owned()),
                _ => unreachable!(),
            }
            assert!(is_secure_target(&target), "{field}");
        }
    }

    #[test]
    fn secret_placeholder_suppresses_following_plaintext() {
        let target = Target {
            app: Some(AppRef {
                name: "Safari".to_owned(),
                pid: Some(1),
                process_start: None,
                bundle_id: Some("com.apple.Safari".to_owned()),
            }),
            role: "AXTextField".to_owned(),
            placeholder: Some("Password".to_owned()),
            ..Target::default()
        };
        let mut builder = ScriptBuilder {
            skip_secure_check: true,
            skip_secret_focus_check: true,
            ..ScriptBuilder::default()
        };
        builder
            .push_secret_placeholder(target, Instant::now())
            .unwrap();
        builder.secure_identity = Some(FocusIdentity {
            pid: 1,
            role: "AXTextField".to_owned(),
            subrole: None,
            role_description: None,
            identifier: None,
            title: None,
            placeholder: Some("Password".to_owned()),
            dom_identifier: None,
            help: None,
            description: None,
        });
        builder.suppressed_identity = builder.secure_identity.clone();
        builder
            .accept(RawEvent {
                at: Instant::now(),
                kind: RawKind::Key {
                    key_code: 0,
                    raw_code: None,
                    flags: 0,
                    chars: Zeroizing::new("canary".to_owned()),
                },
            })
            .unwrap();
        let serialized = serde_json::to_string(&builder.finish(None).unwrap()).unwrap();
        assert!(!serialized.contains("canary"));
        assert!(serialized.contains("typeSecret"));
    }

    #[test]
    fn secret_keys_preserve_source_identity() {
        let mut first = Target {
            dom_identifier: Some("a.b".to_owned()),
            ..Target::default()
        };
        let mut second = Target {
            dom_identifier: Some("a-b".to_owned()),
            ..Target::default()
        };
        assert_ne!(secret_key(&first), secret_key(&second));
        first.dom_identifier = Some("Password".to_owned());
        second.dom_identifier = Some("password".to_owned());
        assert_ne!(secret_key(&first), secret_key(&second));
    }

    #[test]
    fn focus_tracker_requires_stable_samples_around_event() {
        let at = Instant::now();
        let identity = FocusIdentity {
            pid: 1,
            role: "AXTextField".to_owned(),
            subrole: None,
            role_description: None,
            identifier: None,
            title: None,
            placeholder: None,
            dom_identifier: None,
            help: None,
            description: None,
        };
        let tracker = FocusTracker {
            history: Arc::new(Mutex::new(vec![
                FocusSample {
                    at: at - Duration::from_millis(20),
                    valid_from: at - Duration::from_millis(25),
                    status: Some((identity.clone(), false)),
                },
                FocusSample {
                    at: at + Duration::from_millis(20),
                    valid_from: at + Duration::from_millis(15),
                    status: Some((identity, false)),
                },
            ])),
            stop: Arc::new(AtomicBool::new(false)),
            failed: Arc::new(AtomicBool::new(false)),
            thread: Mutex::new(None),
        };
        assert!(tracker.status_at(at).unwrap().is_some());
    }

    #[test]
    fn focus_tracker_treats_secure_disagreement_as_secure() {
        let at = Instant::now();
        let identity = FocusIdentity {
            pid: 1,
            role: "AXTextField".to_owned(),
            subrole: None,
            role_description: None,
            identifier: None,
            title: None,
            placeholder: None,
            dom_identifier: None,
            help: None,
            description: None,
        };
        let late = FocusIdentity {
            placeholder: Some("密码".to_owned()),
            ..identity.clone()
        };
        let tracker = FocusTracker {
            history: Arc::new(Mutex::new(vec![
                FocusSample {
                    at: at - Duration::from_millis(20),
                    valid_from: at - Duration::from_millis(25),
                    status: Some((identity, false)),
                },
                FocusSample {
                    at: at + Duration::from_millis(20),
                    valid_from: at + Duration::from_millis(15),
                    status: Some((late, true)),
                },
            ])),
            stop: Arc::new(AtomicBool::new(false)),
            failed: Arc::new(AtomicBool::new(false)),
            thread: Mutex::new(None),
        };
        let (returned, secure) = tracker
            .status_at(at)
            .unwrap()
            .expect("secure 不一致不应判为不稳定");
        assert!(secure, "任一样本为 secure 时保守按安全字段处理");
        assert_eq!(
            returned.placeholder.as_deref(),
            Some("密码"),
            "身份应取事件后的完整样本"
        );
    }

    #[test]
    fn focus_tracker_rejects_identity_change_around_event() {
        let at = Instant::now();
        let before = FocusIdentity {
            pid: 1,
            role: "AXTextField".to_owned(),
            subrole: None,
            role_description: None,
            identifier: None,
            title: None,
            placeholder: None,
            dom_identifier: None,
            help: None,
            description: None,
        };
        let after = FocusIdentity {
            role: "AXTextArea".to_owned(),
            ..before.clone()
        };
        let tracker = FocusTracker {
            history: Arc::new(Mutex::new(vec![
                FocusSample {
                    at: at - Duration::from_millis(20),
                    valid_from: at - Duration::from_millis(25),
                    status: Some((before, false)),
                },
                FocusSample {
                    at: at + Duration::from_millis(20),
                    valid_from: at + Duration::from_millis(15),
                    status: Some((after, true)),
                },
            ])),
            stop: Arc::new(AtomicBool::new(false)),
            failed: Arc::new(AtomicBool::new(false)),
            thread: Mutex::new(None),
        };
        assert!(tracker.status_at(at).unwrap().is_none());
    }

    #[test]
    fn unstable_focus_sample_rejects_key_to_avoid_missing_secret() {
        let at = Instant::now();
        let before = FocusIdentity {
            pid: 1,
            role: "AXTextField".to_owned(),
            subrole: None,
            role_description: None,
            identifier: None,
            title: None,
            placeholder: None,
            dom_identifier: None,
            help: None,
            description: None,
        };
        let after = FocusIdentity {
            role: "AXTextArea".to_owned(),
            ..before.clone()
        };
        // 前后样本身份不一致，status_at 判定焦点不稳定返回 None。
        let tracker = FocusTracker {
            history: Arc::new(Mutex::new(vec![
                FocusSample {
                    at: at - Duration::from_millis(20),
                    valid_from: at - Duration::from_millis(25),
                    status: Some((before, false)),
                },
                FocusSample {
                    at: at + Duration::from_millis(20),
                    valid_from: at + Duration::from_millis(15),
                    status: Some((after, false)),
                },
            ])),
            stop: Arc::new(AtomicBool::new(false)),
            failed: Arc::new(AtomicBool::new(false)),
            thread: Mutex::new(None),
        };
        let mut builder = ScriptBuilder {
            focus_tracker: Some(Arc::new(tracker)),
            own_pid: 9999,
            ..ScriptBuilder::default()
        };
        let result = builder.accept(RawEvent {
            at,
            kind: RawKind::Key {
                // 避开 Linux X11 keycode 65（空格键会走 special_key 分支，
                // 不经过 ensure_not_secure），各平台均走普通字符键路径。
                key_code: 38,
                raw_code: None,
                flags: 0,
                chars: Zeroizing::new("a".to_string()),
            },
        });
        assert!(
            result.is_err(),
            "焦点采样不稳定不能静默跳过按键，否则密码输入会丢失：{result:?}"
        );
    }

    #[test]
    fn focus_tracker_accepts_browser_sized_sampling_gap() {
        let at = Instant::now();
        let identity = FocusIdentity {
            pid: 1,
            role: "AXTextField".to_owned(),
            subrole: None,
            role_description: None,
            identifier: None,
            title: None,
            placeholder: None,
            dom_identifier: None,
            help: None,
            description: None,
        };
        let tracker = FocusTracker {
            history: Arc::new(Mutex::new(vec![
                FocusSample {
                    at: at - Duration::from_millis(400),
                    valid_from: at - Duration::from_millis(460),
                    status: Some((identity.clone(), false)),
                },
                FocusSample {
                    at: at + Duration::from_millis(430),
                    valid_from: at + Duration::from_millis(400),
                    status: Some((identity, false)),
                },
            ])),
            stop: Arc::new(AtomicBool::new(false)),
            failed: Arc::new(AtomicBool::new(false)),
            thread: Mutex::new(None),
        };
        assert!(tracker.status_at(at).unwrap().is_some());
    }

    #[test]
    fn transient_ax_errors_are_retryable() {
        let transient = anyhow::Error::new(AXError::CannotComplete).context("读取 AX 属性失败");
        assert!(transient_ax_error(&transient));
        let unreadable = anyhow::Error::new(ax::UnreadableAttribute("AXIdentifier".to_owned()))
            .context("读取 AX 属性 AXIdentifier 失败");
        assert!(transient_ax_error(&unreadable));
        let fatal = anyhow::Error::new(AXError::InvalidUIElement).context("读取 AX 属性失败");
        assert!(!transient_ax_error(&fatal));
        let plain = anyhow::anyhow!("无法确定前台应用");
        assert!(!transient_ax_error(&plain));
    }

    #[test]
    fn special_keys_are_recorded_without_focus_tracker() {
        let mut builder = ScriptBuilder::default();
        builder
            .accept(RawEvent {
                at: Instant::now(),
                kind: RawKind::Key {
                    key_code: 36,
                    raw_code: None,
                    flags: 0,
                    chars: Zeroizing::new(String::new()),
                },
            })
            .unwrap();
        assert_eq!(builder.steps.len(), 1);
        match &builder.steps[0].action {
            Action::Key { key, modifiers } => {
                assert_eq!(key, "return");
                assert!(modifiers.is_empty());
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn printable_keys_are_coalesced_before_special_keys() {
        let start = Instant::now();
        let mut builder = ScriptBuilder {
            skip_secure_check: true,
            ..ScriptBuilder::default()
        };
        builder
            .accept(RawEvent {
                at: start,
                kind: RawKind::Key {
                    key_code: 0,
                    raw_code: None,
                    flags: 0,
                    chars: Zeroizing::new("h".to_owned()),
                },
            })
            .unwrap();
        builder
            .accept(RawEvent {
                at: start + Duration::from_millis(40),
                kind: RawKind::Key {
                    key_code: 1,
                    raw_code: None,
                    flags: 0,
                    chars: Zeroizing::new("i".to_owned()),
                },
            })
            .unwrap();
        builder
            .accept(RawEvent {
                at: start + Duration::from_millis(100),
                kind: RawKind::Key {
                    key_code: 36,
                    raw_code: None,
                    flags: 0,
                    chars: Zeroizing::new(String::new()),
                },
            })
            .unwrap();
        let script = builder.finish(None).unwrap();
        assert_eq!(script.steps.len(), 2);
        match &script.steps[0].action {
            Action::TypeText { text } => assert_eq!(text, "hi"),
            other => panic!("unexpected action: {other:?}"),
        }
        assert_eq!(script.steps[1].delay_ms, 60);
        assert!(matches!(script.steps[1].action, Action::Key { .. }));
    }

    #[test]
    fn anchor_flag_matches_validate_definition() {
        let mut builder = ScriptBuilder::default();
        let at = Instant::now();
        builder
            .push_action(
                Action::TypeText {
                    text: "x".to_owned(),
                },
                at,
            )
            .unwrap();
        builder
            .push_action(
                Action::Key {
                    key: "return".to_owned(),
                    modifiers: Vec::new(),
                },
                at,
            )
            .unwrap();
        assert!(!builder.has_anchor, "输入动作不构成锚点");
        builder
            .push_action(
                Action::Click {
                    target: Target::default(),
                    click_count: 1,
                    button: MouseButton::Left,
                    modifiers: Vec::new(),
                },
                at,
            )
            .unwrap();
        assert!(builder.has_anchor, "点击应建立锚点");
    }

    #[test]
    fn leading_input_anchor_skips_own_and_unresolvable_apps() {
        let own_pid = 4_242;
        let mut builder = ScriptBuilder {
            own_pid,
            ..ScriptBuilder::default()
        };
        let identity = FocusIdentity {
            pid: own_pid,
            role: "AXTextField".to_owned(),
            subrole: None,
            role_description: None,
            identifier: None,
            title: None,
            placeholder: None,
            dom_identifier: None,
            help: None,
            description: None,
        };
        builder.ensure_anchor(&identity, Instant::now()).unwrap();
        assert!(builder.steps.is_empty(), "自身应用的按键本来就被丢弃");
        let foreign = FocusIdentity {
            pid: i32::MAX,
            ..identity
        };
        builder.ensure_anchor(&foreign, Instant::now()).unwrap();
        assert!(
            builder.steps.is_empty(),
            "解析不到应用名称时不猜测锚点，交给校验拒绝"
        );
    }
}
