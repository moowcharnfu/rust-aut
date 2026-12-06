#[cfg(target_os = "macos")]
#[path = "permissions_macos.rs"]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(not(target_os = "macos"))]
#[path = "permissions_other.rs"]
mod other;
#[cfg(not(target_os = "macos"))]
pub use other::*;
