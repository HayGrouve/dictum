//! Global low-level keyboard hook (WH_KEYBOARD_LL) feeding the hotkey state machine.
//!
//! Windows calls the hook on the thread that installed it, from inside that thread's message
//! loop, and holds every key press on the system back until it answers. So the hook has a thread
//! of its own that does nothing else: a busy main thread (a menu, a dialog, drawing) can't delay
//! typing, or make Windows drop the hook for being slow. The procedure itself only updates the
//! state machine and forwards actions over a channel.
//!
//! Windows also drops hooks without telling anyone, around sleep and the lock screen above all:
//! [`reinstall`] puts a new one in place afterwards (see `session.rs`).

use std::cell::RefCell;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use crossbeam_channel::Sender;
use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, HC_ACTION, HHOOK, KBDLLHOOKSTRUCT, MSG, PM_NOREMOVE, PeekMessageW,
    PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_APP, WM_KEYDOWN, WM_QUIT,
    WM_SYSKEYDOWN,
};

use super::{input, keys};
use crate::app::Command;
use crate::hotkey::Machine;

const WM_RESET: u32 = WM_APP + 1;
const WM_REINSTALL: u32 = WM_APP + 2;

struct HookState {
    machine: Machine,
    commands: Sender<Command>,
}

thread_local! {
    static STATE: RefCell<Option<HookState>> = const { RefCell::new(None) };
}

/// The hook's thread, for the messages it takes; 0 while there is none.
static THREAD: AtomicU32 = AtomicU32::new(0);

/// How many hooks were installed, for the tests.
#[cfg(test)]
pub(super) static INSTALLED: AtomicU32 = AtomicU32::new(0);

/// The running hook; dropping it removes the hook and ends its thread.
pub struct Hook {
    thread: Option<JoinHandle<()>>,
}

impl Drop for Hook {
    fn drop(&mut self) {
        let id = THREAD.swap(0, Ordering::SeqCst);
        // Only wait for a thread that got the message.
        if unsafe { PostThreadMessageW(id, WM_QUIT, 0, 0) } != 0
            && let Some(thread) = self.thread.take()
        {
            let _ = thread.join();
        }
    }
}

/// Installs the hook on a thread of its own; returns once it is in place.
pub fn start(machine: Machine, commands: Sender<Command>) -> Result<Hook> {
    let (ready, started) = crossbeam_channel::bounded(1);
    let thread = std::thread::Builder::new()
        .name("keyboard".into())
        .spawn(move || run(HookState { machine, commands }, &ready))
        .context("failed to start the keyboard thread")?;
    started.recv().unwrap_or_else(|_| Err(anyhow!("the keyboard thread ended")))?;
    Ok(Hook { thread: Some(thread) })
}

/// Puts the state machine back to idle after the app ended a dictation on its own.
pub fn reset() {
    post(WM_RESET);
}

/// Replaces the hook, in case Windows has dropped it.
pub fn reinstall() {
    post(WM_REINSTALL);
}

fn post(message: u32) {
    let id = THREAD.load(Ordering::SeqCst);
    if id != 0 && unsafe { PostThreadMessageW(id, message, 0, 0) } == 0 {
        log::warn!("the keyboard thread did not take a message");
    }
}

fn run(state: HookState, ready: &Sender<Result<()>>) {
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    unsafe {
        // Makes sure the thread has a message queue before anybody posts to it.
        PeekMessageW(&mut msg, std::ptr::null_mut(), WM_APP, WM_APP, PM_NOREMOVE);
        // Every key press on the system waits for this thread. It hardly ever has anything to do.
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
    STATE.with(|s| *s.borrow_mut() = Some(state));
    let mut hook = match install() {
        Ok(hook) => hook,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    THREAD.store(unsafe { GetCurrentThreadId() }, Ordering::SeqCst);
    let _ = ready.send(Ok(()));
    // Windows calls `hook_proc` from inside GetMessageW, so never while a message is handled here.
    while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
        match msg.message {
            WM_RESET => with_machine(|machine| {
                machine.resync(keys::is_down);
                machine.reset();
            }),
            WM_REINSTALL => {
                match install() {
                    // The new one first: there is no moment without a hook, and if it fails the
                    // old one may still work.
                    Ok(new) => {
                        unsafe { UnhookWindowsHookEx(hook) };
                        hook = new;
                        log::debug!("keyboard hook renewed");
                    }
                    Err(e) => log::warn!("{e:#}; keeping the old one"),
                }
                // Keys released while nobody told us (on the lock screen, say).
                with_machine(|machine| machine.resync(keys::is_down));
            }
            _ => {}
        }
    }
    unsafe { UnhookWindowsHookEx(hook) };
    STATE.with(|s| s.borrow_mut().take());
}

fn with_machine(f: impl FnOnce(&mut Machine)) {
    STATE.with(|s| {
        if let Some(state) = s.borrow_mut().as_mut() {
            f(&mut state.machine);
        }
    });
}

fn install() -> Result<HHOOK> {
    let hook =
        unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), GetModuleHandleW(std::ptr::null()), 0) };
    if hook.is_null() {
        bail!("failed to install the keyboard hook");
    }
    #[cfg(test)]
    INSTALLED.fetch_add(1, Ordering::SeqCst);
    Ok(hook)
}

unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && lparam != 0 {
        let event = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
        if event.dwExtraInfo != input::MARKER && event.scanCode != keys::ALTGR_FAKE_CTRL_SCAN {
            let pressed = matches!(wparam as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
            if handle(keys::from_vk(event.vkCode), pressed) {
                return 1;
            }
        }
    }
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
}

/// Returns whether to swallow the event.
fn handle(key: crate::hotkey::Key, pressed: bool) -> bool {
    let result = STATE.with(|s| {
        let mut guard = s.try_borrow_mut().ok()?;
        let state = guard.as_mut()?;
        if pressed {
            // Recover from key-ups we never saw (secure desktop, lock screen, ...).
            state.machine.resync(|k| k == key || keys::is_down(k));
        }
        let outcome = state.machine.on_key(key, pressed, Instant::now());
        if let Some(action) = outcome.action {
            let _ = state.commands.send(Command::Hotkey(action));
        }
        let mask = outcome.action.is_some_and(|action| state.machine.needs_menu_mask(action));
        Some((outcome.swallow, mask))
    });
    let Some((swallow, mask)) = result else { return false };
    if mask {
        input::mask_menu_key();
    }
    swallow
}
