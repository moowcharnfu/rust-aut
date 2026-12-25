use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Result};

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

struct StderrLogger;

impl log::Log for StderrLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Warn
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            eprintln!("[{}] {}", record.level(), record.args());
        }
    }

    fn flush(&self) {}
}

static LOGGER: StderrLogger = StderrLogger;

/// 初始化全局日志器：把 log 宏的 warn/error 输出到 stderr。
/// 未初始化时 log::warn! 是静默空操作，会导致诊断信息丢失；重复调用安全。
pub fn init_logger() {
    let _ = log::set_logger(&LOGGER);
    log::set_max_level(log::LevelFilter::Warn);
}

pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

pub fn install_interrupt_handler() -> Result<()> {
    ctrlc::set_handler(move || INTERRUPTED.store(true, Ordering::SeqCst))
        .map_err(|error| anyhow::anyhow!("注册 Ctrl+C 处理器失败: {error}"))
}

pub fn interrupted() -> bool {
    INTERRUPTED.load(Ordering::SeqCst)
}

pub fn reset_interrupt() {
    INTERRUPTED.store(false, Ordering::SeqCst);
}

pub fn sleep_interruptible(duration: Duration) -> Result<()> {
    sleep_interruptible_with_stop(duration, &AtomicBool::new(false))
}

pub fn sleep_interruptible_with_stop(duration: Duration, stop: &AtomicBool) -> Result<()> {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        if interrupted() || stop.load(Ordering::SeqCst) {
            bail!("用户中断");
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(remaining.min(Duration::from_millis(50)));
    }
    if interrupted() || stop.load(Ordering::SeqCst) {
        bail!("用户中断");
    }
    Ok(())
}
