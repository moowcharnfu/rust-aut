use anyhow::{bail, Result};
use core_graphics::event::{
    CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventType,
    CallbackResult,
};

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
}

pub fn ax_trusted() -> bool {
    unsafe { AXIsProcessTrusted() }
}

pub fn ensure_ax_trusted() -> Result<()> {
    if ax_trusted() {
        return Ok(());
    }
    let _ = crate::app::open_privacy_pane("Privacy_Accessibility");
    bail!("需要辅助功能权限。请在系统设置中允许运行 rust-aut 的终端或应用，然后重新启动并重试。")
}

fn tap_available(events: Vec<CGEventType>) -> bool {
    let Ok(tap) = CGEventTap::new(
        CGEventTapLocation::HID,
        CGEventTapPlacement::HeadInsertEventTap,
        CGEventTapOptions::ListenOnly,
        events,
        |_proxy, _event_type, _event| CallbackResult::Keep,
    ) else {
        return false;
    };
    tap.mach_port().create_runloop_source(0).is_ok()
}

pub fn keyboard_tap_available() -> bool {
    tap_available(vec![CGEventType::KeyDown])
}

pub fn mouse_tap_available() -> bool {
    tap_available(vec![
        CGEventType::LeftMouseDown,
        CGEventType::OtherMouseDown,
    ])
}

pub fn ensure_recording_permissions() -> Result<()> {
    let keyboard = keyboard_tap_available();
    let mouse = mouse_tap_available();
    if keyboard && mouse {
        return Ok(());
    }
    request_input_permission();
    bail!(
        "无法监听全局输入（键盘={keyboard}，鼠标={mouse}）。请授予“输入监控”与“辅助功能”权限后，重启终端或 rust-aut。"
    )
}

pub fn request_input_permission() {
    let _ = crate::app::open_privacy_pane("Privacy_ListenEvent");
}

pub fn doctor() -> Result<()> {
    let trusted = ax_trusted();
    let keyboard = keyboard_tap_available();
    let mouse = mouse_tap_available();
    println!(
        "辅助功能 (Accessibility): {}",
        if trusted { "已授权" } else { "未授权" }
    );
    println!("键盘输入监听: {}", if keyboard { "可用" } else { "不可用" });
    println!("鼠标输入监听: {}", if mouse { "可用" } else { "不可用" });
    match crate::app::running_apps() {
        Ok(apps) => println!("可见窗口应用: {} 个", apps.len()),
        Err(error) => println!("窗口应用枚举: 失败 ({error:#})"),
    };
    if !trusted {
        println!("提示: 需要辅助功能权限以读取 UI 元素并模拟输入。");
    }
    if !keyboard || !mouse {
        println!("提示: 全局键盘监听需要输入监控权限；鼠标与输入模拟通常还需要辅助功能。");
    }
    if !trusted || !keyboard || !mouse {
        bail!("权限未完全授予");
    }
    Ok(())
}
