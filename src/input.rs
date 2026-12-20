#[cfg(target_os = "linux")]
use anyhow::bail;
use anyhow::Result;

pub fn ensure_supported() -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        let session = std::env::var("XDG_SESSION_TYPE").unwrap_or_default();
        if session.eq_ignore_ascii_case("wayland")
            || std::env::var_os("WAYLAND_DISPLAY").is_some()
            || std::env::var_os("DISPLAY").is_none()
        {
            bail!("Linux 全局录制与坐标回放仅支持 X11，不支持当前 Wayland/无 DISPLAY 会话");
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub(crate) fn warp_cursor(x: i32, y: i32) -> Result<()> {
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGWarpMouseCursorPosition(point: core_graphics::geometry::CGPoint);
    }
    unsafe {
        CGWarpMouseCursorPosition(core_graphics::geometry::CGPoint::new(
            f64::from(x),
            f64::from(y),
        ));
    }
    Ok(())
}

#[cfg(target_os = "windows")]
pub(crate) fn warp_cursor(x: i32, y: i32) -> Result<()> {
    unsafe { windows::Win32::UI::WindowsAndMessaging::SetCursorPos(x, y) }
        .map_err(|error| anyhow::anyhow!("设置光标位置失败: {error}"))
}

#[cfg(target_os = "linux")]
pub(crate) fn warp_cursor(x: i32, y: i32) -> Result<()> {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::ConnectionExt as _;

    let (connection, screen_index) = x11rb::connect(None)?;
    let screen = &connection.setup().roots[screen_index];
    let before = connection.query_pointer(screen.root)?.reply()?;
    connection.warp_pointer(x11rb::NONE, screen.root, 0, 0, 0, 0, x as i16, y as i16)?;
    connection.flush()?;
    let after = connection.query_pointer(screen.root)?.reply()?;
    eprintln!(
        "诊断: warp 前=({}, {}) warp 目标=({}, {}) 同连接读回=({}, {}) display={:?}",
        before.root_x,
        before.root_y,
        x,
        y,
        after.root_x,
        after.root_y,
        std::env::var("DISPLAY"),
    );
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn cursor_position() -> Result<(i32, i32)> {
    use core_graphics::event::CGEvent;
    use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};

    let source = CGEventSource::new(CGEventSourceStateID::CombinedSessionState)
        .map_err(|_| anyhow::anyhow!("创建光标读取源失败"))?;
    let event = CGEvent::new(source).map_err(|_| anyhow::anyhow!("读取光标位置失败"))?;
    let point = event.location();
    Ok((point.x.round() as i32, point.y.round() as i32))
}

#[cfg(target_os = "windows")]
pub fn cursor_position() -> Result<(i32, i32)> {
    let mut point = windows::Win32::Foundation::POINT::default();
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut point) }
        .map_err(|error| anyhow::anyhow!("读取光标位置失败: {error}"))?;
    Ok((point.x, point.y))
}

#[cfg(target_os = "linux")]
pub fn cursor_position() -> Result<(i32, i32)> {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::ConnectionExt as _;

    let (connection, screen_index) = x11rb::connect(None)?;
    let screen = &connection.setup().roots[screen_index];
    let reply = connection.query_pointer(screen.root)?.reply()?;
    Ok((i32::from(reply.root_x), i32::from(reply.root_y)))
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
compile_error!("rust-aut 仅支持 macOS、Windows 和 Linux");
