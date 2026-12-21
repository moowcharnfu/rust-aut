use anyhow::{bail, Result};

pub fn ax_trusted() -> bool {
    crate::ax::system_wide().is_ok()
}

pub fn ax_trusted_error() -> Option<anyhow::Error> {
    crate::ax::system_wide().err()
}

pub fn ensure_ax_trusted() -> Result<()> {
    if let Some(error) = ax_trusted_error() {
        bail!(
            "当前桌面会话无法访问 UI Automation/AT-SPI，请检查交互桌面、权限和系统服务（底层错误：{error:#}）"
        );
    }
    Ok(())
}

pub fn keyboard_tap_available() -> bool {
    crate::input::ensure_supported().is_ok() && ax_trusted()
}

pub fn mouse_tap_available() -> bool {
    keyboard_tap_available()
}

pub fn ensure_recording_permissions() -> Result<()> {
    crate::input::ensure_supported()?;
    ensure_ax_trusted()
}

pub fn request_input_permission() {}

pub fn doctor() -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        // 与桌面端 doctor_status 同口径：CLI 进程虽经 build.rs 嵌入
        // PerMonitorV2 清单，仍显式提示非 96 DPI 环境坐标回放不可靠。
        let scale = unsafe { windows::Win32::UI::HiDpi::GetDpiForSystem() };
        if scale != 96 {
            println!("警告: Windows 高 DPI 环境坐标回放不可靠，请在 PerMonitorV2-aware 进程中运行: DPI={scale}");
        }
    }
    let ax_error = ax_trusted_error();
    let trusted = ax_error.is_none();
    let keyboard = keyboard_tap_available();
    let mouse = mouse_tap_available();
    println!(
        "辅助功能 (Accessibility): {}",
        if trusted { "可用" } else { "不可用" }
    );
    if let Some(error) = &ax_error {
        println!("辅助功能不可用原因: {error:#}");
    }
    println!("键盘输入监听: {}", if keyboard { "可用" } else { "不可用" });
    println!("鼠标输入监听: {}", if mouse { "可用" } else { "不可用" });
    match crate::app::running_apps() {
        Ok(apps) => println!("可见窗口应用: {} 个", apps.len()),
        Err(error) => {
            println!("窗口应用枚举: 失败 ({error:#})");
            bail!("无法枚举窗口应用");
        }
    }
    if !trusted || !keyboard || !mouse {
        bail!("权限或桌面会话不可用");
    }
    Ok(())
}
