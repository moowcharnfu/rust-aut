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
    connection.warp_pointer(x11rb::NONE, screen.root, 0, 0, 0, 0, x as i16, y as i16)?;
    // WarpPointer 是无 reply 的 void 请求：2026-12-20 CI 实测（690a2da 对照），
    // flush 后立即 drop 连接时该请求可能未被 X server 处理，指针停留原地
    // （回放读回的是 warp 前位置）。紧跟一个带 reply 的 query_pointer 强制
    // server 按 X11 请求序处理到 warp 之后并同步返回，消除该竞态；
    // reply 中指针未到位则显式报错，而不是留给上层坐标校验失败。
    let reply = connection.query_pointer(screen.root)?.reply()?;
    if reply.root_x != x as i16 || reply.root_y != y as i16 {
        return Err(anyhow::anyhow!(
            "设置光标位置失败：期望 ({x}, {y})，实际 ({}, {})",
            reply.root_x,
            reply.root_y
        ));
    }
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
