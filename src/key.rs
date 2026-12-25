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
        "insert" => Key::Insert,
        "capslock" => Key::CapsLock,
        "numlock" => Key::Numlock,
        "scrolllock" => Key::ScrollLock,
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
