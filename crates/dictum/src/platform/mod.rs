//! OS integration: keyboard hook, text insertion, tray icon, sounds.
//!
//! Every platform module exposes the same free functions and `Ui` handle; `app.rs` only talks to
//! this interface.

mod paste;
#[cfg(any(target_os = "macos", all(test, unix)))]
mod security_tool;

#[cfg(any(windows, target_os = "macos"))]
pub use self::paste::SnapshotTicket;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use self::windows::*;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use self::macos::*;
