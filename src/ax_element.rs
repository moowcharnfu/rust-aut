#[cfg(target_os = "macos")]
pub use axuielement::{AXElement, AXError, AXPoint, AXSize};

#[cfg(target_os = "windows")]
#[path = "ax_element/windows.rs"]
mod windows;
#[cfg(target_os = "windows")]
pub use windows::{AXElement, AXError, AXPoint, AXSize};

#[cfg(target_os = "linux")]
#[path = "ax_element/linux.rs"]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{AXElement, AXError, AXPoint, AXSize};

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
compile_error!("rust-aut 仅支持 macOS、Windows 和 Linux");
