//! Which window the user is typing into: the frontmost app and, if it tells (through the
//! accessibility interface Dictum is allowed to use anyway), which of its windows has the focus.

use std::ffi::c_void;
use std::ptr::NonNull;

use objc2_app_kit::NSWorkspace;
use objc2_core_foundation::{CFRetained, CFString, CFType};

use super::on_main;

/// How long an app may take to name its window. It answers on its main thread, so a busy one
/// must not hold the dictation up.
const TIMEOUT_SECS: f32 = 0.2;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXUIElementCreateApplication(pid: i32) -> *mut CFType;
    fn AXUIElementSetMessagingTimeout(element: &CFType, seconds: f32) -> i32;
    fn AXUIElementCopyAttributeValue(element: &CFType, name: &CFString, value: *mut *mut c_void) -> i32;
}

/// The window that was in front at some moment.
#[derive(Debug)]
pub struct Target {
    pid: Option<i32>,
    window: Option<CFRetained<CFType>>,
}

// SAFETY: accessibility elements are immutable references to another process's objects; Core
// Foundation counts references atomically.
unsafe impl Send for Target {}

pub fn front_window() -> Target {
    let pid = on_main(|| {
        let app = NSWorkspace::sharedWorkspace().frontmostApplication()?;
        Some(app.processIdentifier())
    });
    Target { pid, window: pid.and_then(focused_window) }
}

impl Target {
    /// Whether this window is (still, or again) the one the user types into. When macOS can't
    /// tell, it is given the benefit of the doubt.
    pub fn is_in_front(&self) -> bool {
        let now = front_window();
        if let (Some(then), Some(now)) = (self.pid, now.pid)
            && then != now
        {
            return false;
        }
        match (&self.window, &now.window) {
            (Some(then), Some(now)) => then == now,
            _ => true,
        }
    }
}

fn focused_window(pid: i32) -> Option<CFRetained<CFType>> {
    // SAFETY: "Create" and "Copy" functions hand over a reference, which `CFRetained` takes.
    unsafe {
        let app = CFRetained::from_raw(NonNull::new(AXUIElementCreateApplication(pid))?);
        AXUIElementSetMessagingTimeout(&app, TIMEOUT_SECS);
        let mut window = std::ptr::null_mut();
        let name = CFString::from_static_str("AXFocusedWindow");
        if AXUIElementCopyAttributeValue(&app, &name, &mut window) != 0 {
            return None;
        }
        Some(CFRetained::from_raw(NonNull::new(window.cast::<CFType>())?))
    }
}
