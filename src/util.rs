use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Result};

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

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
