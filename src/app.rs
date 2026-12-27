use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[cfg(any(target_os = "windows", target_os = "linux"))]
use anyhow::Context;
use anyhow::{bail, Result};

#[derive(Clone, Debug)]
pub struct RunningApp {
    pub pid: i32,
    pub name: String,
}

#[derive(Debug)]
pub struct AppNotFound {
    pub name: String,
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
pub(crate) fn wait_for_ax_ready(pid: i32, stop: &AtomicBool, deadline: Instant) -> Result<i32> {
    let mut last_error = None;
    loop {
        check_stop(stop)?;
        let ready = (|| -> Result<bool> {
            let element = crate::ax::from_pid(pid)?;
            let role = crate::ax::try_string_attr(&element, crate::ax::ROLE)?;
            let count = match element.attribute_value_count(crate::ax::WINDOWS) {
                Ok(count) => count,
                Err(_) => element.attribute_value_count(crate::ax::CHILDREN)?,
            };
            Ok(matches!(role.as_deref(), Some("AXApplication" | "AXWindow")) && count > 0)
        })();
        match ready {
            Ok(true) => return Ok(pid),
            Ok(false) => {}
            Err(error) => last_error = Some(error),
        }
        if Instant::now() >= deadline {
            return Err(last_error.unwrap_or_else(|| anyhow::anyhow!("应用没有可用 AX 窗口")))
                .context("等待应用 AX 窗口就绪超时");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// 只检查停止/中断标志；超时由调用方按自身预算报错，避免局部启动预算耗尽
/// 被误报成「回放总运行时间超过一小时上限」。
pub(crate) fn check_stop(stop: &AtomicBool) -> Result<()> {
    if stop.load(Ordering::SeqCst) || crate::util::interrupted() {
        bail!("用户中断");
    }
    Ok(())
}

pub(crate) fn check_progress(stop: &AtomicBool, deadline: Instant) -> Result<()> {
    check_stop(stop)?;
    if Instant::now() >= deadline {
        bail!("回放总运行时间超过一小时上限");
    }
    Ok(())
}

pub(crate) fn remaining_budget(deadline: Instant) -> Result<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        bail!("回放总运行时间超过一小时上限");
    }
    Ok(remaining)
}

impl fmt::Display for AppNotFound {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "未找到应用 {:?}", self.name)
    }
}

impl std::error::Error for AppNotFound {}

#[cfg(target_os = "macos")]
#[path = "app_macos.rs"]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(target_os = "windows")]
#[path = "app_windows.rs"]
mod windows;
#[cfg(target_os = "windows")]
pub use windows::*;

#[cfg(target_os = "linux")]
#[path = "app_linux.rs"]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
compile_error!("rust-aut 仅支持 macOS、Windows 和 Linux");
