use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use enigo::{Button, Direction, Key};
use zeroize::Zeroizing;

use crate::app;
use crate::ax;
use crate::key::parse_key;
use crate::script::{Action, Modifier, MouseButton, Script, Step, Target, MAX_TOTAL_DELAY_MS};

#[cfg(target_os = "macos")]
use crate::input_macos::ReplayInput;
#[cfg(not(target_os = "macos"))]
use enigo::{Enigo, Keyboard, Mouse, Settings};

const MAX_LOCATE_NODES: usize = 50_000;

#[cfg(not(target_os = "macos"))]
struct ReplayInput(std::cell::RefCell<Enigo>);

#[cfg(not(target_os = "macos"))]
impl ReplayInput {
    fn new(_stop: Arc<AtomicBool>, _deadline: Instant) -> Result<Self> {
        Ok(Self(std::cell::RefCell::new(
            Enigo::new(&Settings::default()).context("初始化输入模拟失败；请检查辅助功能权限")?,
        )))
    }

    fn key(&self, key: Key, direction: Direction) -> Result<()> {
        self.0
            .borrow_mut()
            .key(key, direction)
            .map_err(|error| anyhow!("按键模拟失败: {error}"))
    }

    fn raw(&self, key_code: u16, direction: Direction) -> Result<()> {
        self.0
            .borrow_mut()
            .raw(key_code, direction)
            .map_err(|error| anyhow!("原始按键模拟失败: {error}"))
    }

    fn text(&self, text: &str) -> Result<()> {
        self.0
            .borrow_mut()
            .text(text)
            .map_err(|error| anyhow!("文本模拟失败: {error}"))
    }

    fn button(&self, button: Button, direction: Direction) -> Result<()> {
        self.0
            .borrow_mut()
            .button(button, direction)
            .map_err(|error| anyhow!("鼠标按钮模拟失败: {error}"))
    }

    fn warp_cursor(&self, x: i32, y: i32) -> Result<()> {
        crate::input::warp_cursor(x, y)
    }

    fn scroll(&self, amount: i32, axis: enigo::Axis) -> Result<()> {
        self.0
            .borrow_mut()
            .scroll(amount, axis)
            .map_err(|error| anyhow!("滚动模拟失败: {error}"))
    }
}

#[derive(Clone, Debug)]
pub struct ReplayOptions {
    pub speed: f64,
    pub dry_run: bool,
    pub strict: bool,
    pub allow_coordinate_fallback: bool,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplayReport {
    pub attempted: usize,
    pub passed: usize,
    pub failed: usize,
    pub elapsed_ms: u128,
    pub failures: Vec<String>,
}

impl ReplayReport {
    pub fn success(&self) -> bool {
        self.failed == 0
    }
}

#[derive(Debug)]
struct AssertionMismatch(String);

impl std::fmt::Display for AssertionMismatch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl std::error::Error for AssertionMismatch {}

struct Located {
    pid: i32,
    point: Option<[f64; 2]>,
    element: Option<ax::Match>,
    target: Target,
}

enum LocateOutcome {
    Found(Located),
    NotFound,
    Fallback(Located),
}

pub fn replay(script: &Script, options: &ReplayOptions) -> Result<ReplayReport> {
    replay_with_stop(script, options, Arc::new(AtomicBool::new(false)))
}

pub fn replay_with_stop(
    script: &Script,
    options: &ReplayOptions,
    stop: Arc<AtomicBool>,
) -> Result<ReplayReport> {
    replay_with_secrets(script, options, stop, &HashMap::new())
}

pub fn replay_with_secrets(
    script: &Script,
    options: &ReplayOptions,
    stop: Arc<AtomicBool>,
    secrets: &HashMap<String, String>,
) -> Result<ReplayReport> {
    if !options.speed.is_finite() || options.speed < 0.01 {
        bail!("--speed 必须是大于等于 0.01 的数字");
    }
    if options.strict && options.allow_coordinate_fallback {
        bail!("--strict 与 --allow-coordinate-fallback 不能同时使用");
    }
    script.validate()?;
    if script
        .platform
        .as_deref()
        .is_some_and(|platform| platform != std::env::consts::OS)
    {
        bail!(
            "脚本平台不匹配：脚本为 {}，当前平台为 {}",
            script.platform.as_deref().unwrap_or("未知"),
            std::env::consts::OS
        );
    }
    if script.platform.is_none()
        && script
            .steps
            .iter()
            .any(|step| matches!(step.action, Action::RawKey { .. }))
    {
        bail!("RawKey 脚本必须提供 platform，拒绝跨平台误用键码");
    }
    for step in &script.steps {
        validate_action(&step.action)?;
    }
    validate_input_anchors(script)?;
    validate_secret_key_names(script)?;
    let resolved_secrets = if options.dry_run {
        HashMap::new()
    } else {
        resolve_runtime_secrets(script, secrets)?
    };
    let scaled_total = script
        .steps
        .iter()
        .map(|step| -> Result<u64> {
            let delay = scaled_delay(step.delay_ms, options.speed)
                .as_millis()
                .min(u64::MAX as u128) as u64;
            let extra = match &step.action {
                Action::Wait { ms } | Action::Launch { wait_ms: ms, .. } => {
                    scaled_delay(*ms, options.speed)
                        .as_millis()
                        .min(u64::MAX as u128) as u64
                }
                Action::Click { click_count, .. } => {
                    let press_duration = scaled_delay(50, options.speed)
                        .as_millis()
                        .min(u64::MAX as u128) as u64;
                    let interval = scaled_delay(60, options.speed)
                        .as_millis()
                        .min(u64::MAX as u128) as u64;
                    let pointer_wait = if *click_count == 1
                        && matches!(step.action, Action::Click { button: MouseButton::Left, ref modifiers, .. } if modifiers.is_empty())
                    {
                        0
                    } else {
                        scaled_delay(50, options.speed)
                            .as_millis()
                            .min(u64::MAX as u128) as u64
                    };
                    u64::from(*click_count)
                        .saturating_mul(press_duration)
                        .saturating_add(
                            u64::from(click_count.saturating_sub(1)).saturating_mul(interval),
                        )
                        .saturating_add(pointer_wait)
                }
                _ => 0,
            };
            delay.checked_add(extra).context("脚本总等待时间溢出")
        })
        .try_fold(0_u64, |total, value| {
            total.checked_add(value?).context("脚本总等待时间溢出")
        })
        .context("脚本总等待时间溢出")?;
    if scaled_total > MAX_TOTAL_DELAY_MS {
        bail!("按当前速度缩放后的总等待时间超过一小时上限");
    }
    crate::input::ensure_supported()?;
    let replay_deadline = Instant::now() + Duration::from_millis(MAX_TOTAL_DELAY_MS);

    let started = Instant::now();
    let enigo = if options.dry_run {
        None
    } else {
        Some(ReplayInput::new(Arc::clone(&stop), replay_deadline)?)
    };
    let mut report = ReplayReport {
        attempted: 0,
        passed: 0,
        failed: 0,
        elapsed_ms: 0,
        failures: Vec::new(),
    };
    let mut active_pid = None;

    for (index, step) in script.steps.iter().enumerate() {
        let number = index + 1;
        if Instant::now() >= replay_deadline {
            bail!("回放总运行时间超过一小时上限");
        }
        if cancelled(&stop) {
            bail!("用户中断");
        }
        if !options.dry_run {
            sleep_with_deadline(
                scaled_delay(step.delay_ms, options.speed),
                &stop,
                replay_deadline,
            )?;
        }
        report.attempted += 1;

        let result = validate_action(&step.action)
            .and_then(|()| {
                if options.dry_run {
                    dry_run_step(step, options, &stop, replay_deadline)
                } else {
                    let input = enigo.as_ref().expect("input exists outside dry run");
                    execute_step(
                        input,
                        step,
                        options,
                        &stop,
                        &resolved_secrets,
                        &mut active_pid,
                        replay_deadline,
                    )
                }
            })
            .and_then(|message| {
                if cancelled(&stop) {
                    Err(anyhow!("用户中断"))
                } else {
                    Ok(message)
                }
            });
        if Instant::now() >= replay_deadline {
            bail!("回放总运行时间超过一小时上限");
        }
        match result {
            Ok(message) => {
                report.passed += 1;
                println!("[{number}/{}] 通过 {message}", script.steps.len());
            }
            Err(error) => {
                report.failed += 1;
                let message = format!("{error:#}");
                report.failures.push(format!("步骤 {number}: {message}"));
                log::warn!("[{number}/{}] 失败 {message}", script.steps.len());
                if stops_after_failure(&step.action, options, &stop, &error) {
                    break;
                }
            }
        }
    }
    report.elapsed_ms = started.elapsed().as_millis();
    Ok(report)
}

fn stops_after_failure(
    action: &Action,
    options: &ReplayOptions,
    stop: &AtomicBool,
    error: &anyhow::Error,
) -> bool {
    options.strict
        || cancelled(stop)
        || !matches!(action, Action::Assert { .. })
        || error.downcast_ref::<AssertionMismatch>().is_none()
}

fn validate_action(action: &Action) -> Result<()> {
    match action {
        Action::Click { click_count, .. } if !(1..=20).contains(click_count) => {
            bail!("clickCount 必须在 1 到 20 之间");
        }
        Action::Click { target, .. } if target.role == "AXUnknown" => {
            bail!("click 目标不能使用 AXUnknown role");
        }
        Action::TypeSecret { target, .. } => {
            if target.is_none() {
                bail!("typeSecret 必须提供目标，拒绝向未知焦点输入密码");
            }
            if target
                .as_ref()
                .is_some_and(|target| target.role == "AXUnknown")
            {
                bail!("typeSecret 目标不能使用 AXUnknown role");
            }
            if let Some(target) = target {
                let has_anchor = target
                    .identifier
                    .as_deref()
                    .is_some_and(|value| !value.is_empty())
                    || target
                        .dom_identifier
                        .as_deref()
                        .is_some_and(|value| !value.is_empty())
                    || target.point.is_some();
                if !has_anchor {
                    bail!("typeSecret 目标必须提供 identifier、domIdentifier 或 point");
                }
            }
        }
        Action::Key { key, .. } => {
            parse_key(key)?;
        }
        Action::Assert {
            target,
            exists,
            attribute,
            equals,
        } => {
            if equals.is_some() && attribute.is_none() {
                bail!("equals 必须同时提供 attribute");
            }
            if let Some(attribute) = attribute {
                validate_assert_attribute(attribute)?;
            }
            if target.app.is_none() {
                bail!("断言目标必须提供 app");
            }
            if !exists && (attribute.is_some() || equals.is_some()) {
                bail!("exists=false 不能同时使用属性断言");
            }
            if target.role == "AXUnknown" {
                bail!("断言目标不能使用 AXUnknown role");
            }
        }
        _ => {}
    }
    Ok(())
}

fn validate_input_anchors(script: &Script) -> Result<()> {
    let mut anchored = false;
    for (index, step) in script.steps.iter().enumerate() {
        match &step.action {
            Action::Launch { .. } | Action::Click { .. } | Action::TypeSecret { .. } => {
                anchored = true;
            }
            Action::TypeText { .. }
            | Action::Key { .. }
            | Action::RawKey { .. }
            | Action::Drag { .. }
            | Action::Scroll { .. }
                if !anchored =>
            {
                bail!(
                    "步骤 {} 的输入动作缺少目标应用锚点，拒绝向未知焦点输入",
                    index + 1
                );
            }
            _ => {}
        }
    }
    Ok(())
}

fn verify_input_target(pid: i32, stop: &Arc<AtomicBool>, deadline: Instant) -> Result<()> {
    check_replay_progress(stop, deadline)?;
    if crate::app::frontmost_pid() != Some(pid) {
        bail!("输入过程中目标应用已不在前台，拒绝继续输入");
    }
    Ok(())
}

fn ensure_input_target(
    active_pid: Option<i32>,
    stop: &Arc<AtomicBool>,
    deadline: Instant,
) -> Result<()> {
    let pid = active_pid.context("输入步骤缺少目标应用锚点，拒绝向未知焦点输入")?;
    check_replay_progress(stop, deadline)?;
    if crate::app::frontmost_pid() != Some(pid) {
        crate::app::activate(pid, stop, deadline)?;
    }
    check_replay_progress(stop, deadline)?;
    if crate::app::frontmost_pid() != Some(pid) {
        bail!("输入前无法确认目标应用在前台，拒绝输入");
    }
    Ok(())
}

fn execute_step(
    enigo: &ReplayInput,
    step: &Step,
    options: &ReplayOptions,
    stop_token: &Arc<AtomicBool>,
    secrets: &HashMap<String, Zeroizing<String>>,
    active_pid: &mut Option<i32>,
    deadline: Instant,
) -> Result<String> {
    let stop = stop_token.as_ref();
    check_replay_progress(stop, deadline)?;
    match &step.action {
        Action::Launch { app, wait_ms } => {
            // 冷启动窗口/AX 就绪超时属于系统等待预算，不随 --speed 压缩；
            // waitMs 为 0（手工脚本）时给 5s 兜底，避免立即超时。
            let launch_budget = if *wait_ms == 0 { 5_000 } else { *wait_ms };
            let wait_ms = Duration::from_millis(launch_budget).min(remaining_budget(deadline)?);
            let pid = app::launch(
                app,
                wait_ms.as_millis().min(u64::MAX as u128) as u64,
                stop_token,
                deadline,
            )?;
            check_replay_progress(stop, deadline)?;
            *active_pid = Some(pid);
            Ok(format!("启动应用 {}（PID={pid}）", app.name))
        }
        Action::Click {
            target,
            click_count,
            button,
            modifiers,
        } => {
            check_replay_progress(stop, deadline)?;
            let located = locate_for_click(target, options, stop, deadline)?;
            let initial_pid = located.pid;
            check_replay_progress(stop, deadline)?;
            *active_pid = Some(located.pid);
            if *button == MouseButton::Left && modifiers.is_empty() && *click_count == 1 {
                if let Some(element) = &located.element {
                    let supports_press = ax::action_names(&element.element)?
                        .iter()
                        .any(|action| action == "AXPress");
                    check_replay_progress(stop, deadline)?;
                    if supports_press {
                        check_replay_progress(stop, deadline)?;
                        let [raw_x, raw_y] = located.point.context("匹配元素没有可用几何坐标")?;
                        let x = round_coordinate(raw_x)?;
                        let y = round_coordinate(raw_y)?;
                        // AXPress 是后台 API，不产生真实光标位移，无需坐标回退
                        // 级的完整硬过滤：按钮中心常被 AXStaticText/AXImage 子节点
                        // 覆盖，对 hit_test 命中的子元素跑完整 target_matches 会
                        // 连 AXPress 一起拒绝。只校验 PID + 命中点归属，元素身份
                        // 由上游 locate 的完整评分保证；坐标点击路径仍走
                        // verify_fallback_point 全量校验。
                        verify_press_point(located.pid, x, y, stop, deadline)?;
                        element
                            .element
                            .perform_action("AXPress")
                            .context("AXPress 点击失败，拒绝不确定重试")?;
                        check_replay_progress(stop, deadline)?;
                        let score = located
                            .element
                            .as_ref()
                            .map(|found| format!("{:.1}", found.score))
                            .unwrap_or_else(|| "AXPress".to_owned());
                        return Ok(format!("AXPress 点击（{score}）"));
                    }
                }
            }
            app::activate(located.pid, stop_token, deadline)?;
            check_replay_progress(stop, deadline)?;
            let located = locate_for_click(target, options, stop, deadline)?;
            if located.pid != initial_pid {
                bail!("激活后目标应用实例发生变化，拒绝点击");
            }
            *active_pid = Some(located.pid);
            let [raw_x, raw_y] = located.point.context("匹配元素没有可用几何坐标")?;
            let x = round_coordinate(raw_x)?;
            let y = round_coordinate(raw_y)?;
            let located_element = located.element.as_ref();
            if let Some(found) = located_element {
                verify_target_element(&located.target, found, stop, deadline)?;
            } else {
                verify_fallback_point(
                    &located.target,
                    located.pid,
                    f64::from(x),
                    f64::from(y),
                    stop,
                    deadline,
                )?;
            }
            let button = input_button(*button);
            let score = located_element
                .map(|found| format!("{:.1}", found.score))
                .unwrap_or_else(|| "坐标回退".to_owned());
            with_modifiers(
                enigo,
                modifiers,
                |input| {
                    check_replay_progress(stop, deadline)?;
                    input.warp_cursor(x, y)?;
                    sleep_with_deadline(scaled_delay(50, options.speed), stop, deadline)?;
                    verify_cursor_and_target(
                        x,
                        y,
                        &located.target,
                        located.pid,
                        located_element,
                        stop,
                        deadline,
                    )?;
                    for count in 0..*click_count {
                        check_replay_progress(stop, deadline)?;
                        input
                            .button(button, Direction::Press)
                            .map_err(|error| anyhow!("鼠标按下失败: {error}"))?;
                        let wait_result =
                            sleep_with_deadline(scaled_delay(50, options.speed), stop, deadline);
                        let release_result = input
                            .button(button, Direction::Release)
                            .map_err(|error| anyhow!("鼠标抬起失败: {error}"));
                        wait_result?;
                        release_result?;
                        if count + 1 < *click_count {
                            sleep_with_deadline(scaled_delay(60, options.speed), stop, deadline)?;
                        }
                    }
                    Ok(())
                },
                stop,
                deadline,
            )?;
            Ok(format!("点击 ({x}, {y})（{score}）"))
        }
        Action::TypeText { text } => {
            ensure_input_target(*active_pid, stop_token, deadline)?;
            input_text(enigo, text, *active_pid, stop_token, deadline)?;
            Ok(format!("输入 {} 个字符", text.chars().count()))
        }
        Action::TypeSecret { key, target } => {
            let secret = secrets
                .get(key)
                .filter(|value| !value.is_empty())
                .with_context(|| format!("缺少运行时密码 {key}"))?;
            let target = target
                .as_ref()
                .context("typeSecret 必须提供目标，拒绝向未知焦点输入密码")?;
            let (pid, focus_point, focus_target) =
                focus_target(enigo, target, options, stop, stop_token, deadline)?;
            *active_pid = Some(pid);
            verify_secret_focus(&focus_target, pid, focus_point, stop, deadline)?;
            check_replay_progress(stop, deadline)?;
            input_secret(
                enigo,
                secret,
                &focus_target,
                pid,
                focus_point,
                stop,
                deadline,
            )?;
            Ok(format!("输入运行时密码（{key}）"))
        }
        Action::Key { key, modifiers } => {
            ensure_input_target(*active_pid, stop_token, deadline)?;
            let key = parse_key(key)?;
            with_modifiers(
                enigo,
                modifiers,
                |input| input.key(key, Direction::Click),
                stop,
                deadline,
            )?;
            Ok(format!("按键 {key:?}"))
        }
        Action::RawKey {
            key_code,
            modifiers,
        } => {
            ensure_input_target(*active_pid, stop_token, deadline)?;
            with_modifiers(
                enigo,
                modifiers,
                |input| input.raw(*key_code, Direction::Click),
                stop,
                deadline,
            )?;
            Ok(format!("原始按键 keycode={key_code}"))
        }
        Action::Wait { ms } => {
            let scaled = scaled_delay(*ms, options.speed);
            sleep_with_deadline(scaled, stop, deadline)?;
            Ok(format!("等待 {} ms", scaled.as_millis()))
        }
        Action::Scroll { direction, amount } => {
            // Scroll 是输入动作：必须确认目标应用在前台，否则滚轮会落到任意前台应用。
            // 与其他输入动作（Key/RawKey/TypeText/Drag）保持一致的防御口径。
            ensure_input_target(*active_pid, stop_token, deadline)?;
            check_replay_progress(stop, deadline)?;
            let direction = direction.as_deref().unwrap_or("down");
            let delta = i32::try_from(*amount).unwrap_or(i32::MAX);
            use enigo::Axis;
            match direction {
                "up" => {
                    enigo
                        .scroll(-delta, Axis::Vertical)
                        .map_err(|error| anyhow!("滚动失败: {error}"))?;
                }
                "down" => {
                    enigo
                        .scroll(delta, Axis::Vertical)
                        .map_err(|error| anyhow!("滚动失败: {error}"))?;
                }
                "left" => {
                    enigo
                        .scroll(-delta, Axis::Horizontal)
                        .map_err(|error| anyhow!("滚动失败: {error}"))?;
                }
                "right" => {
                    enigo
                        .scroll(delta, Axis::Horizontal)
                        .map_err(|error| anyhow!("滚动失败: {error}"))?;
                }
                _ => bail!("不支持的滚动方向: {direction}"),
            }
            Ok(format!("滚动 {direction} {amount} 格"))
        }
        Action::Drag { from, to } => {
            // Drag 是纯坐标动作（无 Target 可做 hit_test/PID 硬过滤），至少要求脚本
            // 先建立应用锚点并确认目标应用处于前台，拒绝把拖拽落到未知应用上。
            ensure_input_target(*active_pid, stop_token, deadline)?;
            check_replay_progress(stop, deadline)?;
            let start_x = round_coordinate(from[0])?;
            let start_y = round_coordinate(from[1])?;
            let end_x = round_coordinate(to[0])?;
            let end_y = round_coordinate(to[1])?;
            enigo
                .warp_cursor(start_x, start_y)
                .map_err(|error| anyhow!("拖拽起点定位失败: {error}"))?;
            sleep_with_deadline(scaled_delay(50, options.speed), stop, deadline)?;
            // 确认起点光标已到位（X11 warp 为无 reply 请求，避免按下时仍停在旧位置）。
            let (actual_x, actual_y) = crate::input::cursor_position()?;
            if actual_x != start_x || actual_y != start_y {
                bail!(
                    "拖拽起点光标未到位（期望 ({start_x}, {start_y})，实际 ({actual_x}, {actual_y})），拒绝按下"
                );
            }
            // 校验起点光标下元素属于目标应用（重叠窗口置顶时按下会落到他窗，
            // X11/Windows 按光标下窗口分发与前台无关，需按 hit_test PID 拦截）。
            if let Some(element) = ax::hit_test(f64::from(actual_x), f64::from(actual_y))? {
                if Some(element.pid()?) != *active_pid {
                    bail!(
                        "拖拽起点光标位于其他应用（PID={}），拒绝在目标应用（PID={}）之外按下",
                        element.pid()?,
                        active_pid.unwrap_or_default()
                    );
                }
            }
            enigo
                .button(Button::Left, Direction::Press)
                .map_err(|error| anyhow!("拖拽按下失败: {error}"))?;
            // 分步移动到目标，模拟真实拖拽轨迹；移动/等待失败也必须抬起左键，避免按键卡住。
            let move_result = (|| -> Result<()> {
                let steps = 10;
                for step in 1..=steps {
                    let ratio = step as f64 / steps as f64;
                    let x = (f64::from(start_x) + (f64::from(end_x) - f64::from(start_x)) * ratio)
                        .round() as i32;
                    let y = (f64::from(start_y) + (f64::from(end_y) - f64::from(start_y)) * ratio)
                        .round() as i32;
                    enigo
                        .warp_cursor(x, y)
                        .map_err(|error| anyhow!("拖拽移动失败: {error}"))?;
                    sleep_with_deadline(scaled_delay(10, options.speed), stop, deadline)?;
                }
                Ok(())
            })();
            let release_result = enigo
                .button(Button::Left, Direction::Release)
                .map_err(|error| anyhow!("拖拽抬起失败: {error}"));
            move_result?;
            release_result?;
            Ok(format!("拖拽 ({start_x}, {start_y}) -> ({end_x}, {end_y})"))
        }
        Action::Assert {
            target,
            exists,
            attribute,
            equals,
        } => execute_assert(
            target,
            *exists,
            attribute.as_deref(),
            equals.as_deref(),
            options.strict,
            stop,
            deadline,
        ),
    }
}

fn input_text(
    enigo: &ReplayInput,
    text: &str,
    active_pid: Option<i32>,
    stop: &Arc<AtomicBool>,
    deadline: Instant,
) -> Result<()> {
    let pid = active_pid.context("输入文本缺少目标应用锚点")?;
    // 128 字符一批意味着中途弹窗/焦点切换时最多把整批送错控件；缩小分块把
    // 错投上限压到 32 字符。AX 焦点身份查询在 Linux 是逐节点 D-Bus 遍历
    // （find_focused），不能每块都查，由 InputFocusGuard 按 500ms 节流。
    const TEXT_CHUNK_CHARS: usize = 32;
    let mut focus_guard = InputFocusGuard::new();
    let mut chunk = String::new();
    for character in text.chars() {
        chunk.push(character);
        if chunk.chars().count() >= TEXT_CHUNK_CHARS {
            focus_guard.verify(pid, stop, deadline)?;
            enigo.text(&chunk).context("输入文本失败")?;
            chunk.clear();
            focus_guard.verify(pid, stop, deadline)?;
        }
    }
    if !chunk.is_empty() {
        focus_guard.verify(pid, stop, deadline)?;
        enigo.text(&chunk).context("输入文本失败")?;
        focus_guard.verify(pid, stop, deadline)?;
    }
    Ok(())
}

/// AX 焦点身份重查间隔：Linux 上 focused_element_status 需逐节点 D-Bus 遍历，
/// 录制端 FocusTracker 以 10ms 间隔连续调用证明可行，但回放侧无必要逐块查询；
/// 节流后最坏情况约 2 次查询/秒，与录制端同量级。
const FOCUS_RECHECK_INTERVAL: Duration = Duration::from_millis(500);

/// 文本输入期间的焦点漂移守卫：前台 PID 硬校验每块必做（三平台均为轻量
/// 调用）；AX 焦点身份软校验按 FOCUS_RECHECK_INTERVAL 节流，首查建立基线，
/// 之后与基线弱比对检测同应用内的控件漂移（弹窗、对话框、自动焦点切换）。
/// 身份查询不可用（含 Linux atk-bridge 2.44 环境的 AXUnknown 拒绝）时降级为
/// 仅 PID 校验，不阻塞输入。
struct InputFocusGuard {
    baseline: Option<ax::FocusIdentity>,
    last_attempt: Option<Instant>,
}

impl InputFocusGuard {
    fn new() -> Self {
        Self {
            baseline: None,
            last_attempt: None,
        }
    }

    fn verify(&mut self, pid: i32, stop: &Arc<AtomicBool>, deadline: Instant) -> Result<()> {
        verify_input_target(pid, stop, deadline)?;
        let now = Instant::now();
        if self
            .last_attempt
            .is_some_and(|at| now.duration_since(at) < FOCUS_RECHECK_INTERVAL)
        {
            return Ok(());
        }
        self.last_attempt = Some(now);
        let identity = match ax::focused_element_status() {
            Ok(Some((identity, _secure))) => identity,
            Ok(None) | Err(_) => return Ok(()),
        };
        if identity.pid != pid {
            bail!(
                "输入过程中焦点已切换到其他应用（PID={}），拒绝继续输入",
                identity.pid
            );
        }
        if let Some(expected) = &self.baseline {
            // 弱比对（role+identifier+domIdentifier）：浏览器会在按键后才补齐
            // 语义属性，与录制端 FocusTracker 同款口径，避免属性延迟造成误报。
            if expected.role != identity.role
                || expected.identifier != identity.identifier
                || expected.dom_identifier != identity.dom_identifier
            {
                bail!(
                    "输入过程中焦点控件已变化（{} -> {}），拒绝继续输入",
                    expected.role,
                    identity.role
                );
            }
        }
        self.baseline = Some(identity);
        Ok(())
    }
}

fn focus_target(
    enigo: &ReplayInput,
    target: &Target,
    options: &ReplayOptions,
    stop: &AtomicBool,
    stop_token: &Arc<AtomicBool>,
    deadline: Instant,
) -> Result<(i32, [f64; 2], Target)> {
    let located = locate_for_click(target, options, stop, deadline)?;
    let initial_pid = located.pid;
    app::activate(located.pid, stop_token, deadline)?;
    check_replay_progress(stop, deadline)?;
    let located = locate_for_click(target, options, stop, deadline)?;
    if located.pid != initial_pid {
        bail!("激活后密码字段应用实例发生变化，拒绝输入");
    }
    let [raw_x, raw_y] = located.point.context("运行时密码字段没有可用几何坐标")?;
    let x = round_coordinate(raw_x)?;
    let y = round_coordinate(raw_y)?;
    let located_element = located.element.as_ref();
    match located_element {
        Some(found) => verify_target_element(&located.target, found, stop, deadline)?,
        None => verify_fallback_point(
            &located.target,
            located.pid,
            f64::from(x),
            f64::from(y),
            stop,
            deadline,
        )?,
    }
    check_replay_progress(stop, deadline)?;
    enigo.warp_cursor(x, y)?;
    sleep_with_deadline(scaled_delay(50, options.speed), stop, deadline)?;
    verify_cursor_and_target(
        x,
        y,
        &located.target,
        located.pid,
        located_element,
        stop,
        deadline,
    )?;
    enigo
        .button(Button::Left, Direction::Press)
        .map_err(|error| anyhow!("密码字段点击失败: {error}"))?;
    let wait_result = sleep_with_deadline(scaled_delay(50, options.speed), stop, deadline);
    let release_result = enigo
        .button(Button::Left, Direction::Release)
        .map_err(|error| anyhow!("密码字段点击抬起失败: {error}"));
    wait_result?;
    release_result?;
    Ok((located.pid, [f64::from(x), f64::from(y)], located.target))
}

fn verify_secret_focus(
    target: &Target,
    pid: i32,
    focus_point: [f64; 2],
    stop: &AtomicBool,
    deadline: Instant,
) -> Result<()> {
    check_replay_progress(stop, deadline)?;
    let (actual_pid, info, secure) =
        ax::focused_element_info()?.context("无法确认运行时密码字段焦点，拒绝输入")?;
    let geo = target_geo(target, pid, deadline);
    if actual_pid != pid
        || crate::app::frontmost_pid() != Some(pid)
        || !secure
        || !secret_target_matches(target, &info, focus_point, &geo)
    {
        bail!("运行时密码输入前焦点已切换或不再是目标安全字段，拒绝输入");
    }
    Ok(())
}

fn secret_target_matches(
    target: &Target,
    info: &ax::ElementInfo,
    focus_point: [f64; 2],
    geo: &ax::GeoReference,
) -> bool {
    if !ax::target_matches(target, info, geo) {
        return false;
    }
    match (info.point, info.size) {
        (Some([left, top]), Some([width, height])) => {
            width > 0.0
                && height > 0.0
                && focus_point[0] >= left
                && focus_point[0] <= left + width
                && focus_point[1] >= top
                && focus_point[1] <= top + height
        }
        _ => false,
    }
}

fn input_secret(
    enigo: &ReplayInput,
    text: &str,
    target: &Target,
    pid: i32,
    focus_point: [f64; 2],
    stop: &AtomicBool,
    deadline: Instant,
) -> Result<()> {
    // 密码输入的 AX 焦点身份查询在 Linux 是逐节点 D-Bus 遍历，逐字符全量
    // 验证会导致 N 字符密码产生 2N 次完整查询，长密码可能触发总 deadline。
    // 用 SecretFocusGuard 节流：首字符前后必验，此后按时间窗 + 字符数双阈值
    // 强制全量验证（任一达到即验），保证未验证字符数有上限；每字符仍保留
    // check_replay_progress 保证取消响应。
    let mut focus_guard = SecretFocusGuard::new();
    let mut chunk = Zeroizing::new(String::new());
    let mut unverified_chars = 0_u32;
    for character in text.chars() {
        // Tab/换行会被 enigo 转成按键（切焦点/提交表单），密码内容不允许出现；
        // 在源头拒绝，避免后续字符被输入到未验证的非安全控件。
        if matches!(character, '\t' | '\n' | '\r') {
            bail!("运行时密码包含 Tab/换行控制字符，会切换焦点或提交表单，拒绝输入");
        }
        check_replay_progress(stop, deadline)?;
        focus_guard.verify(target, pid, focus_point, stop, deadline)?;
        chunk.push(character);
        enigo.text(&chunk).context("输入运行时密码失败")?;
        chunk.clear();
        unverified_chars += 1;
        check_replay_progress(stop, deadline)?;
        focus_guard.verify(target, pid, focus_point, stop, deadline)?;
        if unverified_chars >= SECRET_MAX_UNVERIFIED_CHARS {
            // 达到字符数上限强制全量验证，重置未验证计数。
            verify_secret_focus(target, pid, focus_point, stop, deadline)?;
            focus_guard.mark_verified();
            unverified_chars = 0;
        }
    }
    // 节流可能跳过最后一个字符后的复核，循环结束补一次全量焦点确认（首尾必验）。
    verify_secret_focus(target, pid, focus_point, stop, deadline)?;
    Ok(())
}

/// 未验证窗口的字符数上限：超过即强制全量焦点验证。
const SECRET_MAX_UNVERIFIED_CHARS: u32 = 8;

/// 密码输入期间的焦点守卫：首字符前后全量验证，中间按 FOCUS_RECHECK_INTERVAL
/// 节流并由调用方按 SECRET_MAX_UNVERIFIED_CHARS 强制补验。
/// 与 InputFocusGuard 区别：密码字段的安全要求更高，首尾必做完整验证，
/// 中间节流仅在距上次验证超过 FOCUS_RECHECK_INTERVAL 时才全量查询，
/// 避免逐字符 AX 遍历的性能瓶颈。
struct SecretFocusGuard {
    last_verify: Option<Instant>,
}

impl SecretFocusGuard {
    fn new() -> Self {
        Self { last_verify: None }
    }

    /// 强制验证后同步守卫时间戳，避免下一次 verify 立即再次全量查询。
    fn mark_verified(&mut self) {
        self.last_verify = Some(Instant::now());
    }

    fn verify(
        &mut self,
        target: &Target,
        pid: i32,
        focus_point: [f64; 2],
        stop: &AtomicBool,
        deadline: Instant,
    ) -> Result<()> {
        let now = Instant::now();
        if self
            .last_verify
            .is_some_and(|at| now.duration_since(at) < FOCUS_RECHECK_INTERVAL)
        {
            return Ok(());
        }
        self.last_verify = Some(now);
        verify_secret_focus(target, pid, focus_point, stop, deadline)
    }
}

fn validate_secret_key_names(script: &Script) -> Result<()> {
    let mut env_keys = HashMap::new();
    for step in &script.steps {
        let Action::TypeSecret { key, .. } = &step.action else {
            continue;
        };
        let env_name = secret_env_name(key);
        if let Some(previous) = env_keys.insert(env_name.clone(), key.clone()) {
            if previous != *key {
                bail!("运行时密码 key {previous:?} 与 {key:?} 映射到同一环境变量 {env_name}");
            }
        }
    }
    Ok(())
}

fn resolve_runtime_secrets(
    script: &Script,
    provided: &HashMap<String, String>,
) -> Result<HashMap<String, Zeroizing<String>>> {
    validate_secret_key_names(script)?;
    let mut resolved = HashMap::new();
    for step in &script.steps {
        let Action::TypeSecret { key, .. } = &step.action else {
            continue;
        };
        if resolved.contains_key(key) {
            continue;
        }
        let value = provided
            .get(key)
            .cloned()
            .or_else(|| std::env::var(secret_env_name(key)).ok())
            .filter(|value| !value.is_empty())
            .map(Zeroizing::new)
            .with_context(|| format!("缺少运行时密码 {key}；请在回放前提供该密码"))?;
        resolved.insert(key.clone(), value);
    }
    Ok(resolved)
}

fn secret_env_name(key: &str) -> String {
    let mut name = String::from("RUST_AUT_SECRET_");
    for character in key.chars() {
        if character.is_ascii_alphanumeric() {
            name.push(character.to_ascii_uppercase());
        } else {
            name.push('_');
        }
    }
    name
}

fn dry_run_step(
    step: &Step,
    options: &ReplayOptions,
    stop: &AtomicBool,
    deadline: Instant,
) -> Result<String> {
    check_replay_progress(stop, deadline)?;
    match &step.action {
        Action::Launch { app, .. } => Ok(format!("dry-run 启动应用 {}", app.name)),
        Action::Click { target, .. } => {
            let located = locate_for_click(target, options, stop, deadline)?;
            let [raw_x, raw_y] = located.point.context("匹配元素没有可用几何坐标")?;
            let x = round_coordinate(raw_x)?;
            let y = round_coordinate(raw_y)?;
            match located.element.as_ref() {
                Some(found) => verify_target_element(&located.target, found, stop, deadline)?,
                None => verify_fallback_point(
                    &located.target,
                    located.pid,
                    f64::from(x),
                    f64::from(y),
                    stop,
                    deadline,
                )?,
            }
            Ok(format!("dry-run 定位 ({x}, {y})"))
        }
        Action::TypeText { text } => Ok(format!("dry-run 输入 {} 个字符", text.chars().count())),
        Action::TypeSecret { key, target } => {
            let target = target
                .as_ref()
                .context("typeSecret 必须提供目标，拒绝向未知焦点输入密码")?;
            let located = locate_for_click(target, options, stop, deadline)?;
            let [raw_x, raw_y] = located.point.context("运行时密码字段没有可用几何坐标")?;
            let x = round_coordinate(raw_x)?;
            let y = round_coordinate(raw_y)?;
            let located_element = located.element.as_ref();
            if let Some(found) = located_element {
                verify_target_element(&located.target, found, stop, deadline)?;
            } else {
                verify_fallback_point(
                    &located.target,
                    located.pid,
                    f64::from(x),
                    f64::from(y),
                    stop,
                    deadline,
                )?;
            }
            let hit_element = match located_element {
                Some(found) => &found.element,
                None => ax::hit_test(f64::from(x), f64::from(y))?
                    .context("运行时密码字段坐标没有 AX 元素")?,
            };
            if !is_secure_element(hit_element)? {
                bail!("dry-run 运行时密码目标不是安全字段，拒绝通过");
            }
            Ok(format!("dry-run 定位运行时密码字段 {key} ({x}, {y})"))
        }
        Action::Key { key, modifiers } => Ok(format!("dry-run 按键 {key} {modifiers:?}")),
        Action::RawKey {
            key_code,
            modifiers,
        } => Ok(format!("dry-run 原始按键 {key_code} {modifiers:?}")),
        Action::Wait { ms } => Ok(format!("dry-run 等待 {ms} ms")),
        Action::Scroll { direction, amount } => {
            Ok(format!("dry-run 滚动 {direction:?} {amount} 格"))
        }
        Action::Drag { from, to } => Ok(format!(
            "dry-run 拖拽 ({:.1}, {:.1}) -> ({:.1}, {:.1})",
            from[0], from[1], to[0], to[1]
        )),
        Action::Assert {
            target,
            exists,
            attribute,
            equals,
        } => execute_assert(
            target,
            *exists,
            attribute.as_deref(),
            equals.as_deref(),
            options.strict,
            stop,
            deadline,
        ),
    }
}

fn execute_assert(
    target: &Target,
    exists: bool,
    attribute: Option<&str>,
    equals: Option<&str>,
    strict: bool,
    stop: &AtomicBool,
    deadline: Instant,
) -> Result<String> {
    // 非 strict 允许动态标题回退（identifier/domIdentifier 锚定，忽略
    // title/window_title 变化），浏览器导航后标题变化时仍能定位；strict 下
    // 保留完整 title/window_title 比对（find_best_for_assert_until）。
    // 断言定位结果的三态：直接通过（带通过文案，无需定位结果）或定位成功
    //（需继续属性校验）。两态共用同一返回类型，避免 exists=false 的通过路径
    // 被误当作“定位失败”而报错。
    enum AssertLocate {
        Pass(&'static str),
        Located(Box<Located>),
    }
    let located = (|| -> Result<AssertLocate> {
        for attempt in 0..3 {
            match locate(target, false, !strict, stop, deadline) {
                Ok(LocateOutcome::Found(located)) => {
                    if exists {
                        return Ok(AssertLocate::Located(Box::new(located)));
                    }
                    // 负向断言：目标仍存在，等待其消失而不是立即失败。
                    if attempt < 2 {
                        sleep_with_deadline(scaled_delay(150, 1.0), stop, deadline)?;
                        continue;
                    }
                    return Err(AssertionMismatch(format!(
                        "断言失败：期望不存在，实际存在，role={}",
                        target.role
                    ))
                    .into());
                }
                Ok(LocateOutcome::NotFound) => {
                    if exists {
                        // 正向断言：元素可能尚未渲染/AX 树惰性构建，做有限次重试。
                        if attempt < 2 {
                            sleep_with_deadline(scaled_delay(150, 1.0), stop, deadline)?;
                            continue;
                        }
                        return Err(AssertionMismatch(format!(
                            "断言失败：期望存在，实际不存在，role={}",
                            target.role
                        ))
                        .into());
                    }
                    return Ok(AssertLocate::Pass("断言通过：目标不存在"));
                }
                Ok(LocateOutcome::Fallback(_)) => {
                    bail!("断言定位不应返回坐标回退结果，请检查 locate 调用参数");
                }
                Err(error) if !exists && error.downcast_ref::<app::AppNotFound>().is_some() => {
                    return Ok(AssertLocate::Pass("断言通过：应用与目标不存在"));
                }
                Err(error) => return Err(error),
            }
        }
        unreachable!("assert localization retries return or bail")
    })()?;

    // 通过路径直接返回文案；定位成功才继续，此时 exists 必为 true（否则
    // Found 分支已在重试耗尽后返回失败）。
    let located = match located {
        AssertLocate::Pass(message) => return Ok(message.to_string()),
        AssertLocate::Located(located) => located,
    };
    if let Some(attribute) = attribute {
        let found = located.element.as_ref().context("断言目标缺少元素")?;
        if attribute == "AXValue" && is_secure_element(&found.element)? {
            bail!("拒绝读取安全输入字段的 AXValue");
        }
        check_replay_progress(stop, deadline)?;
        // equals 比对做有限次重读：UI 异步刷新时首次读到的可能是旧值，
        // 立即失败会把"等一下就一致"的断言误报。
        let mut actual = ax::try_string_attr(&found.element, attribute)?;
        for attempt in 0..3 {
            check_replay_progress(stop, deadline)?;
            if equals.is_none() || actual.as_deref() == equals {
                break;
            }
            if attempt < 2 {
                sleep_with_deadline(scaled_delay(150, 1.0), stop, deadline)?;
                actual = ax::try_string_attr(&found.element, attribute)?;
            }
        }
        check_replay_progress(stop, deadline)?;
        if let Some(expected) = equals {
            if actual.as_deref() != Some(expected) {
                let shown = redact_assert_value(attribute, actual.as_deref());
                return Err(AssertionMismatch(format!(
                    "断言失败：{attribute} 与期望不一致，实际 {shown}"
                ))
                .into());
            }
            return Ok(format!("断言通过：{attribute} 与期望一致"));
        }
        if actual.is_none() {
            return Err(AssertionMismatch(format!("断言失败：{attribute} 无值")).into());
        }
        let shown = redact_assert_value(attribute, actual.as_deref());
        return Ok(format!("断言通过：{attribute} = {shown}"));
    }
    Ok("断言通过：目标存在".to_owned())
}

fn validate_assert_attribute(attribute: &str) -> Result<()> {
    const ALLOWED: &[&str] = &[
        "AXTitle",
        "AXIdentifier",
        "AXDescription",
        "AXRole",
        "AXSubrole",
        "AXValue",
    ];
    if !ALLOWED.contains(&attribute) {
        bail!("不支持的断言属性: {attribute}");
    }
    Ok(())
}

fn is_secure_element(element: &ax::Element) -> Result<bool> {
    let role = ax::try_string_attr(element, ax::ROLE)?.unwrap_or_default();
    Ok(role == "AXSecureTextField"
        || ax::is_secure_field(ax::SecureFieldValues::new(
            role.as_str(),
            ax::optional_string_attr(element, ax::SUBROLE)
                .unwrap_or_default()
                .as_str(),
            ax::optional_string_attr(element, "AXRoleDescription")
                .unwrap_or_default()
                .as_str(),
            ax::optional_string_attr(element, ax::IDENTIFIER)
                .unwrap_or_default()
                .as_str(),
            ax::optional_string_attr(element, ax::TITLE)
                .unwrap_or_default()
                .as_str(),
            ax::optional_string_attr(element, ax::PLACEHOLDER)
                .unwrap_or_default()
                .as_str(),
            ax::optional_string_attr(element, ax::DOM_IDENTIFIER)
                .unwrap_or_default()
                .as_str(),
            ax::optional_string_attr(element, ax::HELP)
                .unwrap_or_default()
                .as_str(),
            ax::optional_string_attr(element, ax::DESCRIPTION)
                .unwrap_or_default()
                .as_str(),
        )))
}

fn redact_assert_value(_attribute: &str, value: Option<&str>) -> String {
    // AXValue 可能承载输入内容，即使非安全字段也脱敏；其余属性（Title/Role/
    // Identifier/Description/Subrole）显示实际值，便于断言失败时定位问题。
    if _attribute == "AXValue" {
        return match value {
            Some(_) => "<redacted>".to_owned(),
            None => "None".to_owned(),
        };
    }
    match value {
        Some(value) => value.to_string(),
        None => "None".to_owned(),
    }
}

fn target_geo(target: &Target, pid: i32, deadline: Instant) -> ax::GeoReference {
    match ax::from_pid(pid) {
        Ok(application) => ax::geo_reference(&application, target, Some(deadline)),
        Err(_) => ax::GeoReference::default(),
    }
}

/// AXPress 前的轻量校验：命中点必须落在目标应用内（PID 一致）且存在 AX 元素。
/// 完整 Target 硬过滤由 locate 评分承担；这里只拦截"坐标已漂移到别的应用"。
fn verify_press_point(
    pid: i32,
    x: i32,
    y: i32,
    stop: &AtomicBool,
    deadline: Instant,
) -> Result<()> {
    check_replay_progress(stop, deadline)?;
    let element = ax::hit_test(f64::from(x), f64::from(y))?
        .context("AXPress 命中点没有 AX 元素，拒绝点击")?;
    if element.pid().context("读取 AXPress 命中点 PID 失败")? != pid {
        bail!("AXPress 命中点属于其他应用，拒绝点击");
    }
    Ok(())
}

fn verify_fallback_point(
    target: &Target,
    pid: i32,
    x: f64,
    y: f64,
    stop: &AtomicBool,
    deadline: Instant,
) -> Result<()> {
    check_replay_progress(stop, deadline)?;
    let element = ax::hit_test(x, y)?.context("坐标回退点没有 AX 元素，拒绝点击")?;
    if element.pid().context("读取回退点元素 PID 失败")? != pid {
        bail!("坐标回退点属于其他应用，拒绝点击");
    }
    let info = ax::element_info_until(&element, Some(deadline))?;
    check_replay_progress(stop, deadline)?;
    if !ax::target_matches(target, &info, &target_geo(target, pid, deadline)) {
        bail!("坐标回退点未通过完整 Target 硬过滤，拒绝点击");
    }
    Ok(())
}

fn verify_cursor_and_target(
    x: i32,
    y: i32,
    target: &Target,
    pid: i32,
    located_element: Option<&ax::Match>,
    stop: &AtomicBool,
    deadline: Instant,
) -> Result<()> {
    check_replay_progress(stop, deadline)?;
    let (actual_x, actual_y) = crate::input::cursor_position()?;
    if actual_x != x || actual_y != y {
        bail!("光标未移动到预期坐标，拒绝点击");
    }
    if let Some(found) = located_element {
        verify_target_element(target, found, stop, deadline)
    } else {
        verify_fallback_point(
            target,
            pid,
            f64::from(actual_x),
            f64::from(actual_y),
            stop,
            deadline,
        )
    }
}

fn verify_target_element(
    target: &Target,
    found: &ax::Match,
    stop: &AtomicBool,
    deadline: Instant,
) -> Result<()> {
    check_replay_progress(stop, deadline)?;
    let info = ax::element_info_until(&found.element, Some(deadline))?;
    check_replay_progress(stop, deadline)?;
    let pid = found.element.pid().context("读取定位元素 PID 失败")?;
    let geo = match ax::from_pid(pid) {
        Ok(application) => ax::geo_reference(&application, target, Some(deadline)),
        Err(_) => ax::GeoReference::default(),
    };
    if !ax::target_matches(target, &info, &geo) {
        bail!("定位到的元素未通过完整 Target 硬过滤，拒绝点击");
    }
    Ok(())
}

fn locate_for_click(
    target: &Target,
    options: &ReplayOptions,
    stop: &AtomicBool,
    deadline: Instant,
) -> Result<Located> {
    let allow_fallback = options.allow_coordinate_fallback && !options.strict;
    for attempt in 0..5 {
        match locate(target, allow_fallback, true, stop, deadline) {
            Ok(LocateOutcome::Found(located) | LocateOutcome::Fallback(located)) => {
                return Ok(located)
            }
            Ok(LocateOutcome::NotFound) => {
                if attempt < 4 {
                    sleep_with_deadline(scaled_delay(200, options.speed), stop, deadline)?;
                    continue;
                }
                bail!(
                    "未找到匹配元素 role={} title={:?}；如确认使用录制坐标，请显式添加 --allow-coordinate-fallback",
                    target.role,
                    target.title
                )
            }
            Err(error) => {
                // 搜索预算耗尽（超时/超节点上限）是可自愈的瞬态：大页面 AX 树
                // 惰性构建可能击穿单次 30s 预算，重试仍有机会命中；与"未找到"
                // 同样进入重试循环，其余错误（权限/系统故障）直接上抛。
                if ax::is_search_budget_error(&error) && attempt < 4 {
                    log::warn!(
                        "AX 树搜索预算耗尽（第 {} 次尝试），退避后重试：{error:#}",
                        attempt + 1
                    );
                    sleep_with_deadline(scaled_delay(200, options.speed), stop, deadline)?;
                    continue;
                }
                return Err(error);
            }
        }
    }
    unreachable!("click localization retries return or bail")
}

fn locate(
    target: &Target,
    allow_fallback: bool,
    allow_dynamic_title: bool,
    stop: &AtomicBool,
    deadline: Instant,
) -> Result<LocateOutcome> {
    check_replay_progress(stop, deadline)?;
    let pid = match &target.app {
        Some(app) => app::resolve_pid(app)?,
        None => app::frontmost_pid().context("无法确定前台应用")?,
    };
    let application = ax::from_pid(pid)?;
    check_replay_progress(stop, deadline)?;

    if target.role != "AXUnknown" {
        let mut matched_target = target.clone();
        let mut found = if allow_dynamic_title {
            ax::find_best_until(&application, target, MAX_LOCATE_NODES, deadline, Some(stop))?
        } else {
            ax::find_best_for_assert_until(
                &application,
                target,
                MAX_LOCATE_NODES,
                deadline,
                Some(stop),
            )?
        };
        if found.is_none() && allow_dynamic_title {
            if let Some(fallback) = ax::identifier_fallback_target(target) {
                matched_target = fallback.clone();
                found = ax::find_best_until(
                    &application,
                    &fallback,
                    MAX_LOCATE_NODES,
                    deadline,
                    Some(stop),
                )?;
            }
        }
        check_replay_progress(stop, deadline)?;
        if let Some(found) = found {
            return Ok(LocateOutcome::Found(Located {
                pid,
                point: found.center,
                element: Some(found),
                target: matched_target,
            }));
        }
    }

    if allow_fallback {
        if let Some([x, y]) = target.point {
            let geo = ax::geo_reference(&application, target, Some(deadline));
            let [x, y] = geo.map_point([x, y]);
            log::warn!(
                "警告：未找到匹配元素 role={} title={:?}，回退到坐标 ({x:.1}, {y:.1})",
                target.role,
                target.title
            );
            return Ok(LocateOutcome::Fallback(Located {
                pid,
                point: Some([x, y]),
                element: None,
                target: target.clone(),
            }));
        }
    }
    Ok(LocateOutcome::NotFound)
}

fn input_button(button: MouseButton) -> Button {
    match button {
        MouseButton::Left => Button::Left,
        MouseButton::Right => Button::Right,
        MouseButton::Middle => Button::Middle,
    }
}

fn modifier_key(modifier: Modifier) -> Key {
    match modifier {
        Modifier::Shift => Key::Shift,
        Modifier::Control => Key::Control,
        Modifier::Option => Key::Alt,
        Modifier::Command => Key::Meta,
        // 仅作非 Linux 平台兜底映射；validate_modifiers 已禁止非 Linux 脚本使用 AltGr。
        Modifier::AltGr => Key::Alt,
    }
}

fn set_modifier_state(enigo: &ReplayInput, modifier: Modifier, direction: Direction) -> Result<()> {
    match modifier {
        #[cfg(target_os = "linux")]
        Modifier::AltGr => enigo.raw(108, direction),
        _ => enigo.key(modifier_key(modifier), direction),
    }
}

struct HeldModifiers<'a> {
    enigo: &'a ReplayInput,
    pressed: Vec<Modifier>,
}

impl HeldModifiers<'_> {
    fn release(&mut self) -> Result<()> {
        let mut first_error = None;
        let mut failed = Vec::new();
        for modifier in self.pressed.drain(..).rev() {
            if let Err(error) = set_modifier_state(self.enigo, modifier, Direction::Release) {
                first_error.get_or_insert_with(|| anyhow!("释放修饰键失败: {error}"));
                failed.push(modifier);
            }
        }
        self.pressed = failed;
        first_error.map_or(Ok(()), Err)
    }
}

impl Drop for HeldModifiers<'_> {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

fn with_modifiers(
    enigo: &ReplayInput,
    modifiers: &[Modifier],
    action: impl FnOnce(&ReplayInput) -> Result<()>,
    stop: &AtomicBool,
    deadline: Instant,
) -> Result<()> {
    let mut held = HeldModifiers {
        enigo,
        pressed: Vec::new(),
    };
    for modifier in modifiers {
        check_replay_progress(stop, deadline)?;
        if let Err(error) = set_modifier_state(held.enigo, *modifier, Direction::Press) {
            let press_error = anyhow!("按下修饰键失败: {error}");
            let release_result = held.release();
            return match release_result {
                Ok(()) => Err(press_error),
                Err(release_error) => {
                    Err(press_error).context(format!("释放失败: {release_error}"))
                }
            };
        }
        held.pressed.push(*modifier);
        if let Err(error) = check_replay_progress(stop, deadline) {
            let release_result = held.release();
            return match release_result {
                Ok(()) => Err(error),
                Err(release_error) => Err(error).context(format!("释放失败: {release_error}")),
            };
        }
    }
    let action_result = action(held.enigo);
    let release_result = held.release();
    match (action_result, release_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Ok(()), Err(error)) => Err(error),
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(release_error)) => {
            Err(error).context(format!("释放修饰键失败: {release_error}"))
        }
    }
}

fn cancelled(stop: &AtomicBool) -> bool {
    stop.load(Ordering::SeqCst) || crate::util::interrupted()
}

fn check_replay_progress(stop: &AtomicBool, deadline: Instant) -> Result<()> {
    if cancelled(stop) {
        bail!("用户中断");
    }
    if Instant::now() >= deadline {
        bail!("回放总运行时间超过一小时上限");
    }
    Ok(())
}

fn remaining_budget(deadline: Instant) -> Result<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        bail!("回放总运行时间超过一小时上限");
    }
    Ok(remaining)
}

fn sleep_with_deadline(duration: Duration, stop: &AtomicBool, deadline: Instant) -> Result<()> {
    check_replay_progress(stop, deadline)?;
    let duration = duration.min(remaining_budget(deadline)?);
    crate::util::sleep_interruptible_with_stop(duration, stop)?;
    check_replay_progress(stop, deadline)
}

fn scaled_delay(milliseconds: u64, speed: f64) -> Duration {
    let scaled = (milliseconds as f64 / speed)
        .round()
        .clamp(0.0, u64::MAX as f64) as u64;
    Duration::from_millis(scaled)
}

fn round_coordinate(value: f64) -> Result<i32> {
    if !value.is_finite() {
        bail!("坐标不是有限数值");
    }
    let rounded = value.round();
    if rounded < i32::MIN as f64 || rounded > i32::MAX as f64 {
        // 现场窗口几何异常（多显示器负坐标、超大虚拟桌面）可能超出 i32 域，
        // 截断前记录原始值，避免静默移动到屏幕边缘后无从排障。
        log::warn!("坐标 {value} 超出 i32 域，已截断到 i32 边界");
    }
    Ok(rounded.clamp(i32::MIN as f64, i32::MAX as f64) as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret_target() -> Target {
        Target {
            app: Some(crate::script::AppRef {
                name: "Safari".to_owned(),
                pid: None,
                process_start: None,
                bundle_id: None,
            }),
            role: "AXSecureTextField".to_owned(),
            identifier: Some("login-password".to_owned()),
            ..Target::default()
        }
    }

    #[test]
    fn speed_shortens_delay() {
        assert_eq!(scaled_delay(1_000, 2.0), Duration::from_millis(500));
        assert_eq!(scaled_delay(1_000, 1.0), Duration::from_millis(1_000));
    }

    #[test]
    fn input_failure_stops_replay_but_non_strict_assert_can_continue() {
        let options = ReplayOptions {
            speed: 1.0,
            dry_run: false,
            strict: false,
            allow_coordinate_fallback: false,
        };
        let stop = AtomicBool::new(false);
        let mismatch = anyhow::Error::new(AssertionMismatch("mismatch".to_owned()));
        let system_error = anyhow::anyhow!("AX timeout");
        let assertion = Action::Assert {
            target: Target::default(),
            exists: true,
            attribute: None,
            equals: None,
        };
        assert!(stops_after_failure(
            &Action::TypeText {
                text: "x".to_owned()
            },
            &options,
            &stop,
            &system_error,
        ));
        assert!(!stops_after_failure(&assertion, &options, &stop, &mismatch));
        assert!(stops_after_failure(
            &assertion,
            &options,
            &stop,
            &system_error
        ));
        let strict = ReplayOptions {
            strict: true,
            ..options
        };
        assert!(stops_after_failure(&assertion, &strict, &stop, &mismatch));
    }

    #[test]
    fn known_keys_are_mapped() {
        assert!(matches!(parse_key("return").unwrap(), Key::Return));
        assert!(matches!(parse_key("f12").unwrap(), Key::F12));
        assert!(matches!(parse_key("a").unwrap(), Key::Unicode('a')));
    }

    #[test]
    fn nul_key_is_rejected() {
        assert!(parse_key("\0").is_err());
    }

    #[test]
    fn dry_run_validation_rejects_bad_click_count() {
        let action = Action::Click {
            target: Target::default(),
            click_count: 0,
            button: MouseButton::Left,
            modifiers: Vec::new(),
        };
        assert!(validate_action(&action).is_err());
    }

    #[test]
    fn runtime_secret_is_required_before_replay() {
        let script = Script {
            version: 1,
            name: None,
            platform: None,
            recorded_at: 0,
            steps: vec![Step {
                action: Action::TypeSecret {
                    key: "loginNew_password".to_owned(),
                    target: Some(secret_target()),
                },
                delay_ms: 0,
            }],
        };
        let options = ReplayOptions {
            speed: 1.0,
            dry_run: false,
            strict: false,
            allow_coordinate_fallback: false,
        };
        let error = replay_with_secrets(
            &script,
            &options,
            Arc::new(AtomicBool::new(false)),
            &HashMap::new(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("缺少运行时密码"));
    }

    #[test]
    fn secret_validation_does_not_require_value() {
        let script = Script {
            version: 1,
            name: None,
            platform: None,
            recorded_at: 0,
            steps: vec![Step {
                action: Action::TypeSecret {
                    key: "loginNew_password".to_owned(),
                    target: Some(secret_target()),
                },
                delay_ms: 0,
            }],
        };
        script.validate().unwrap();
        validate_action(&script.steps[0].action).unwrap();
        assert_eq!(
            secret_env_name("loginNew_password"),
            "RUST_AUT_SECRET_LOGINNEW_PASSWORD"
        );
    }

    #[test]
    fn raw_key_requires_platform_metadata() {
        let script = Script {
            version: crate::script::SCRIPT_VERSION,
            name: None,
            platform: None,
            recorded_at: 0,
            steps: vec![Step {
                action: Action::RawKey {
                    key_code: 53,
                    modifiers: Vec::new(),
                },
                delay_ms: 0,
            }],
        };
        let options = ReplayOptions {
            speed: 1.0,
            dry_run: true,
            strict: false,
            allow_coordinate_fallback: false,
        };
        assert!(replay(&script, &options).is_err());
    }

    #[test]
    fn strict_rejects_coordinate_fallback_combination() {
        let script = Script {
            version: crate::script::SCRIPT_VERSION,
            name: None,
            platform: None,
            recorded_at: 0,
            steps: Vec::new(),
        };
        let options = ReplayOptions {
            speed: 1.0,
            dry_run: true,
            strict: true,
            allow_coordinate_fallback: true,
        };
        assert!(replay(&script, &options).is_err());
    }

    #[test]
    fn assertion_rejects_unknown_role() {
        let action = Action::Assert {
            target: Target {
                role: "AXUnknown".to_owned(),
                ..Target::default()
            },
            exists: false,
            attribute: None,
            equals: None,
        };
        assert!(validate_action(&action).is_err());
    }

    #[test]
    fn secret_target_is_required_and_checked_by_identity() {
        let action = Action::TypeSecret {
            key: "password".to_owned(),
            target: None,
        };
        assert!(validate_action(&action).is_err());

        let target = secret_target();
        let geo = ax::GeoReference::default();
        let info = ax::ElementInfo {
            role: "AXSecureTextField".to_owned(),
            identifier: Some("login-password".to_owned()),
            point: Some([0.0, 0.0]),
            size: Some([10.0, 10.0]),
            ..empty_element_info()
        };
        assert!(secret_target_matches(&target, &info, [5.0, 5.0], &geo));
        let mut other = info.clone();
        other.identifier = Some("other-password".to_owned());
        assert!(!secret_target_matches(&target, &other, [5.0, 5.0], &geo));

        let mut dual_representation = info.clone();
        dual_representation.role = "AXTextField".to_owned();
        dual_representation.subrole = Some("AXSecureTextField".to_owned());
        assert!(secret_target_matches(
            &target,
            &dual_representation,
            [5.0, 5.0],
            &geo
        ));

        let mut geometric = target.clone();
        geometric.identifier = None;
        geometric.point = Some([5.0, 5.0]);
        let mut info = info;
        info.identifier = None;
        info.point = Some([0.0, 0.0]);
        info.size = Some([10.0, 10.0]);
        assert!(secret_target_matches(&geometric, &info, [5.0, 5.0], &geo));
        geometric.point = Some([20.0, 20.0]);
        assert!(secret_target_matches(&geometric, &info, [5.0, 5.0], &geo));
        assert!(!secret_target_matches(
            &geometric,
            &info,
            [20.0, 20.0],
            &geo
        ));
    }

    #[test]
    fn colliding_secret_environment_names_are_rejected() {
        let script = Script {
            version: crate::script::SCRIPT_VERSION,
            name: None,
            platform: None,
            recorded_at: 0,
            steps: vec![
                Step {
                    action: Action::TypeSecret {
                        key: "login-password".to_owned(),
                        target: Some(secret_target()),
                    },
                    delay_ms: 0,
                },
                Step {
                    action: Action::TypeSecret {
                        key: "login_password".to_owned(),
                        target: Some(secret_target()),
                    },
                    delay_ms: 0,
                },
            ],
        };
        let provided = HashMap::from([
            ("login-password".to_owned(), "first".to_owned()),
            ("login_password".to_owned(), "second".to_owned()),
        ]);
        let error = resolve_runtime_secrets(&script, &provided).unwrap_err();
        assert!(error.to_string().contains("同一环境变量"));
    }

    #[test]
    fn sleep_is_capped_by_replay_deadline() {
        let stop = AtomicBool::new(false);
        let started = Instant::now();
        let error = sleep_with_deadline(
            Duration::from_secs(1),
            &stop,
            Instant::now() + Duration::from_millis(20),
        )
        .unwrap_err();
        assert!(error.to_string().contains("一小时上限"));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn scaled_wait_budget_is_enforced_before_execution() {
        let mut script = Script {
            version: crate::script::SCRIPT_VERSION,
            name: None,
            platform: None,
            recorded_at: 0,
            steps: Vec::new(),
        };
        for _ in 0..15 {
            script.steps.push(Step {
                action: Action::Wait { ms: 120_000 },
                delay_ms: 120_000,
            });
        }
        script.validate().unwrap();
        let options = ReplayOptions {
            speed: 0.5,
            dry_run: true,
            strict: false,
            allow_coordinate_fallback: false,
        };
        let error = replay(&script, &options).unwrap_err();
        assert!(error.to_string().contains("缩放后的总等待时间"));
    }

    #[test]
    fn dry_run_rejects_colliding_secret_environment_names() {
        let script = Script {
            version: crate::script::SCRIPT_VERSION,
            name: None,
            platform: None,
            recorded_at: 0,
            steps: vec![
                Step {
                    action: Action::TypeSecret {
                        key: "a-b".to_owned(),
                        target: Some(secret_target()),
                    },
                    delay_ms: 0,
                },
                Step {
                    action: Action::TypeSecret {
                        key: "a_b".to_owned(),
                        target: Some(secret_target()),
                    },
                    delay_ms: 0,
                },
            ],
        };
        let options = ReplayOptions {
            speed: 1.0,
            dry_run: true,
            strict: false,
            allow_coordinate_fallback: false,
        };
        let error = replay(&script, &options).unwrap_err();
        assert!(error.to_string().contains("同一环境变量"));
    }

    #[test]
    fn input_steps_require_preceding_target_anchor() {
        let mut script = Script {
            version: crate::script::SCRIPT_VERSION,
            name: None,
            platform: None,
            recorded_at: 0,
            steps: vec![Step {
                action: Action::TypeText {
                    text: "x".to_owned(),
                },
                delay_ms: 0,
            }],
        };
        assert!(validate_input_anchors(&script).is_err());
        script.steps.insert(
            0,
            Step {
                action: Action::Launch {
                    app: crate::script::AppRef {
                        name: "Calculator".to_owned(),
                        pid: None,
                        process_start: None,
                        bundle_id: None,
                    },
                    wait_ms: 0,
                },
                delay_ms: 0,
            },
        );
        assert!(validate_input_anchors(&script).is_ok());
    }

    #[test]
    fn coordinate_click_budget_includes_pointer_wait() {
        let target = Target {
            app: Some(crate::script::AppRef {
                name: "Calculator".to_owned(),
                pid: None,
                process_start: None,
                bundle_id: None,
            }),
            role: "AXButton".to_owned(),
            ..Target::default()
        };
        let script = Script {
            version: crate::script::SCRIPT_VERSION,
            name: None,
            platform: None,
            recorded_at: 0,
            steps: (0..1644)
                .map(|_| Step {
                    action: Action::Click {
                        target: target.clone(),
                        click_count: 20,
                        button: MouseButton::Right,
                        modifiers: Vec::new(),
                    },
                    delay_ms: 0,
                })
                .collect(),
        };
        let options = ReplayOptions {
            speed: 1.0,
            dry_run: true,
            strict: false,
            allow_coordinate_fallback: false,
        };
        let error = replay(&script, &options).unwrap_err();
        // 0f22bca 起 Script::validate 先行做未缩放总等待校验（含点击按压/
        // 间隔/指针等待），本用例的预算击穿由它报告，先于回放期的缩放校验。
        assert!(error.to_string().contains("总等待时间超过一小时上限"));
    }

    #[test]
    fn secret_target_requires_identity_or_geometry() {
        let action = Action::TypeSecret {
            key: "password".to_owned(),
            target: Some(Target {
                app: Some(crate::script::AppRef {
                    name: "Safari".to_owned(),
                    pid: None,
                    process_start: None,
                    bundle_id: None,
                }),
                role: "AXSecureTextField".to_owned(),
                ..Target::default()
            }),
        };
        assert!(validate_action(&action).is_err());
    }

    fn empty_element_info() -> ax::ElementInfo {
        ax::ElementInfo {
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

    #[test]
    fn assertion_axvalue_is_always_redacted() {
        // 0f22bca 起脱敏语义收敛：AXValue 可能承载输入内容恒脱敏；其余属性
        // （Title/Role/Identifier 等）显示实际值，便于断言失败时定位问题。
        assert_eq!(
            redact_assert_value("AXValue", Some("secret-value")),
            "<redacted>"
        );
        assert_eq!(redact_assert_value("AXValue", None), "None");
        assert_eq!(
            redact_assert_value("AXTitle", Some("secret-title")),
            "secret-title"
        );
        assert_eq!(redact_assert_value("AXTitle", None), "None");
    }

    #[test]
    fn scroll_without_anchor_is_rejected_by_input_anchor_validator() {
        let script = Script {
            version: crate::script::SCRIPT_VERSION,
            name: None,
            platform: Some("linux".to_string()),
            recorded_at: 0,
            steps: vec![Step {
                action: Action::Scroll {
                    direction: Some("down".to_string()),
                    amount: 1,
                },
                delay_ms: 0,
            }],
        };
        assert!(validate_input_anchors(&script).is_err());
        assert!(script.validate().is_err());
    }
}
