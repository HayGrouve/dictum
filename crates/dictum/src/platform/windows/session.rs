//! Tells when the user comes back: the session was unlocked or connected to again, or the computer
//! woke up. Windows may have dropped the keyboard hook meanwhile, so it is renewed then.

use std::ffi::c_void;

use windows_sys::Win32::Foundation::{HWND, WPARAM};
use windows_sys::Win32::System::Power::{
    DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, HPOWERNOTIFY, RegisterSuspendResumeNotification,
    UnregisterSuspendResumeNotification,
};
use windows_sys::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DEVICE_NOTIFY_CALLBACK, PBT_APMRESUMEAUTOMATIC, WTS_CONSOLE_CONNECT, WTS_REMOTE_CONNECT,
    WTS_SESSION_UNLOCK,
};

use super::hook;

/// The notifications, while alive.
pub struct Returns {
    hwnd: HWND,
    session: bool,
    power: HPOWERNOTIFY,
    /// What `power` was registered with.
    _parameters: Box<DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS>,
}

impl Returns {
    /// Asks Windows to tell `hwnd` about its session (WM_WTSSESSION_CHANGE, for
    /// [`session_changed`]) and [`resumed`] about the computer waking up: a message-only window
    /// gets no broadcasts, so that one is a callback.
    pub fn watch(hwnd: HWND) -> Self {
        let parameters = Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(resumed),
            Context: std::ptr::null_mut(),
        });
        let session = unsafe { WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) } != 0;
        let power = unsafe {
            RegisterSuspendResumeNotification(
                (&raw const *parameters).cast_mut().cast(),
                DEVICE_NOTIFY_CALLBACK,
            )
        };
        if !session || power == 0 {
            log::warn!("no notice of the session (unlocked: {session}, resumed: {})", power != 0);
        }
        Self { hwnd, session, power, _parameters: parameters }
    }
}

impl Drop for Returns {
    fn drop(&mut self) {
        unsafe {
            if self.session {
                WTSUnRegisterSessionNotification(self.hwnd);
            }
            if self.power != 0 {
                UnregisterSuspendResumeNotification(self.power);
            }
        }
    }
}

/// WM_WTSSESSION_CHANGE handler.
pub fn session_changed(event: WPARAM) {
    if matches!(event as u32, WTS_SESSION_UNLOCK | WTS_CONSOLE_CONNECT | WTS_REMOTE_CONNECT) {
        hook::reinstall();
    }
}

/// Runs on a thread of the system's.
unsafe extern "system" fn resumed(_context: *const c_void, event: u32, _setting: *const c_void) -> u32 {
    if event == PBT_APMRESUMEAUTOMATIC {
        hook::reinstall();
    }
    0
}
