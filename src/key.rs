use anyhow::{bail, Result};
use enigo::Key;

/// 按键名到 Enigo Key 的唯一解析入口。
/// `script.rs` 在加载期用它校验，`replayer.rs` 在执行期复用同一实现，
/// 保证“能保存的脚本必然能执行”，消除两处判据漂移。
pub fn parse_key(name: &str) -> Result<Key> {
    let key = match name.to_ascii_lowercase().as_str() {
        "return" | "enter" => Key::Return,
        "tab" => Key::Tab,
        "space" => Key::Space,
        "escape" | "esc" => Key::Escape,
        "backspace" => Key::Backspace,
        "delete" => Key::Delete,
        "left" | "leftarrow" => Key::LeftArrow,
        "right" | "rightarrow" => Key::RightArrow,
        "up" | "uparrow" => Key::UpArrow,
        "down" | "downarrow" => Key::DownArrow,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" => Key::PageUp,
        "pagedown" => Key::PageDown,
        // enigo 对 Insert/Numlock/ScrollLock 有平台门控，门控范围各不相同
        //（见 enigo keycodes.rs）：Insert/Numlock 在 Windows 或非 macOS Unix
        // 存在；ScrollLock 仅在非 macOS Unix 存在（Windows 走 RawKey 扫描码，
        // macOS 无对应变体）。解析臂须与 enigo 门控一一对齐，否则跨平台编译
        // 会因引用不存在的变体而失败。
        #[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"))))]
        "insert" => Key::Insert,
        #[cfg(target_os = "macos")]
        "insert" => bail!("当前平台不支持 insert 键"),
        "capslock" => Key::CapsLock,
        #[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"))))]
        "numlock" => Key::Numlock,
        #[cfg(target_os = "macos")]
        "numlock" => bail!("当前平台不支持 numlock 键"),
        #[cfg(all(unix, not(target_os = "macos")))]
        "scrolllock" => Key::ScrollLock,
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        "scrolllock" => bail!("当前平台不支持 scrolllock 键"),
        "f1" => Key::F1,
        "f2" => Key::F2,
        "f3" => Key::F3,
        "f4" => Key::F4,
        "f5" => Key::F5,
        "f6" => Key::F6,
        "f7" => Key::F7,
        "f8" => Key::F8,
        "f9" => Key::F9,
        "f10" => Key::F10,
        "f11" => Key::F11,
        "f12" => Key::F12,
        _ => {
            let mut chars = name.chars();
            let character = chars
                .next()
                .ok_or_else(|| anyhow::anyhow!("按键名不能为空"))?;
            if character.is_control() {
                bail!("不支持的按键字符: U+{:04X}", character as u32);
            }
            if chars.next().is_some() {
                bail!("不支持的按键: {name}");
            }
            Key::Unicode(character)
        }
    };
    Ok(key)
}
