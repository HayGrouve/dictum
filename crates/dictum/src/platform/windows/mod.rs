//! Windows integration: hidden message window + tray icon on the main thread, a low-level
//! keyboard hook on its own for the hotkey, clipboard/SendInput text insertion and PlaySound cues.

mod autostart;
mod clipboard;
mod credentials;
mod hook;
mod indicator;
mod input;
mod keys;
mod session;
mod settings;
#[cfg(test)]
mod tests;
mod updates;

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use crossbeam_channel::Sender;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM, LRESULT, WPARAM,
};
use windows_sys::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetForegroundWindow, GetMessageW, HWND_MESSAGE, MSG,
    PostMessageW, PostQuitMessage, RegisterClassW, SW_SHOWNORMAL, TranslateMessage, WM_APP,
    WM_DESTROYCLIPBOARD, WM_RENDERALLFORMATS, WM_RENDERFORMAT, WM_WTSSESSION_CHANGE, WNDCLASSW,
};

pub use input::wait_for_modifiers_released;
pub use keys::hotkey_held;

use super::paste::{Gate, NotInserted, RESTORE_MARGIN, SNAPSHOT_DELAY, SnapshotTicket, Tickets};
use crate::app::{Command, spawn};
use crate::config::InsertMethod;
use crate::hotkey::Machine;
use crate::indicator::{Caption, Meter, Phase};
use crate::notice::Tone;
use crate::paths::Paths;
use crate::ui::{Cue, Status};

const WM_STATUS: u32 = WM_APP + 1;
const WM_RESTART: u32 = WM_APP + 2;

/// Handle to the UI owned by the main thread; cheap to clone and usable from any thread.
#[derive(Clone)]
pub struct Ui {
    hwnd: usize,
    /// The on-screen indicator window; 0 if it could not be created.
    indicator: usize,
    shared: Arc<Shared>,
}

struct Shared {
    sounds: bool,
    status: Mutex<(Status, String)>,
    /// There is a last dictation to copy.
    can_copy: AtomicBool,
    meter: Arc<Mutex<Meter>>,
    caption: Arc<Mutex<Caption>>,
}

impl Ui {
    fn hwnd(&self) -> HWND {
        self.hwnd as HWND
    }

    /// The tray icon and tooltip, and the indicator's phase (see `indicator::Timeline::set` for
    /// `fresh_wait`).
    pub fn set_status(&self, status: Status, tooltip: String, phase: Phase, fresh_wait: bool) {
        *self.shared.status.lock().unwrap() = (status, tooltip);
        unsafe { PostMessageW(self.hwnd(), WM_STATUS, 0, 0) };
        if self.indicator != 0 {
            let (wparam, lparam) = (phase.code(), LPARAM::from(fresh_wait));
            unsafe { PostMessageW(self.indicator as HWND, indicator::WM_PHASE, wparam, lparam) };
        }
    }

    /// The text so far, shown above the indicator while there is any; or a message (with a tone).
    pub fn set_caption(&self, text: &str, tone: Option<Tone>) {
        if self.indicator != 0 {
            self.shared.caption.lock().unwrap().set(text, tone, std::time::Instant::now());
        }
    }

    /// Microphone samples for the indicator's level bars.
    pub fn level(&self, samples: &[f32]) {
        if self.indicator != 0 {
            self.shared.meter.lock().unwrap().feed(samples);
        }
    }

    pub fn cue(&self, cue: Cue) {
        if self.shared.sounds {
            play(cue);
        }
    }

    /// Tells the hotkey state machine that the app ended the dictation by itself.
    pub fn reset_hotkey(&self) {
        hook::reset();
    }

    /// Turns the tray menu's "Copy last dictation" on.
    pub fn enable_copy_last(&self) {
        self.shared.can_copy.store(true, Ordering::SeqCst);
        unsafe { PostMessageW(self.hwnd(), WM_STATUS, 0, 0) };
    }

    /// Whether the system keeps the hotkey from working for now (only macOS does).
    pub fn blocked(&self) -> bool {
        false
    }

    /// Quits and starts Dictum again, like tray → Restart.
    pub fn request_restart(&self) {
        unsafe { PostMessageW(self.hwnd(), WM_RESTART, 0, 0) };
    }
}

/// Where the API key is kept.
pub fn key_store() -> credentials::KeyStore {
    credentials::KeyStore
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn play(cue: Cue) {
    static WAVS: OnceLock<Vec<(Cue, Vec<u8>)>> = OnceLock::new();
    let wavs = WAVS.get_or_init(|| {
        [Cue::Start, Cue::Stop, Cue::Lock, Cue::Cancel, Cue::Error]
            .into_iter()
            .map(|c| (c, crate::sounds::wav(c)))
            .collect()
    });
    if let Some((_, wav)) = wavs.iter().find(|(c, _)| *c == cue) {
        // The buffers live for the whole process, as SND_MEMORY|SND_ASYNC requires.
        unsafe {
            PlaySoundW(wav.as_ptr().cast(), std::ptr::null_mut(), SND_MEMORY | SND_ASYNC | SND_NODEFAULT)
        };
    }
}

/// Keeps other instances out while alive.
pub struct InstanceGuard(HANDLE);

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

pub fn single_instance() -> Option<InstanceGuard> {
    let name = wide("Local\\Dictum.SingleInstance");
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    if handle.is_null() {
        return None;
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe { CloseHandle(handle) };
        return None;
    }
    Some(InstanceGuard(handle))
}

/// Creates the hidden window that receives status updates and owns the clipboard, and the
/// on-screen indicator. Must be called on the thread that later calls [`run`].
pub fn create_ui(sounds: bool) -> Result<Ui> {
    let hwnd = create_message_window()?;
    let meter = Arc::new(Mutex::new(Meter::default()));
    let caption = Arc::new(Mutex::new(Caption::default()));
    let indicator = match indicator::create(meter.clone(), caption.clone()) {
        Ok(hwnd) => hwnd as usize,
        Err(e) => {
            log::warn!("{e:#}");
            0
        }
    };
    Ok(Ui {
        hwnd: hwnd as usize,
        indicator,
        shared: Arc::new(Shared {
            sounds,
            status: Mutex::new((Status::Loading, "Dictum".into())),
            can_copy: AtomicBool::new(false),
            meter,
            caption,
        }),
    })
}

fn create_message_window() -> Result<HWND> {
    let class = wide("DictumMessageWindow");
    unsafe {
        let instance = GetModuleHandleW(std::ptr::null());
        let wc = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc); // fails harmlessly if already registered
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            wide("Dictum").as_ptr(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            bail!("failed to create the message window");
        }
        Ok(hwnd)
    }
}

/// Main-thread-only state.
struct MainState {
    ui: Ui,
    tray: Option<TrayIcon>,
    status_item: MenuItem,
    copy_item: MenuItem,
    icons: Vec<(Status, Icon)>,
}

thread_local! {
    static MAIN: std::cell::RefCell<Option<MainState>> = const { std::cell::RefCell::new(None) };
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_STATUS => {
            MAIN.with(|m| {
                if let Some(main) = m.borrow().as_ref() {
                    let (status, text) = main.ui.shared.status.lock().unwrap().clone();
                    if let Some(tray) = &main.tray {
                        if let Some((_, icon)) = main.icons.iter().find(|(s, _)| *s == status) {
                            let _ = tray.set_icon(Some(icon.clone()));
                        }
                        let _ = tray.set_tooltip(Some(&text));
                    }
                    main.status_item.set_text(text.trim_start_matches("Dictum: "));
                    main.copy_item.set_enabled(main.ui.shared.can_copy.load(Ordering::SeqCst));
                }
            });
            0
        }
        WM_WTSSESSION_CHANGE => {
            session::session_changed(wparam);
            0
        }
        WM_RENDERFORMAT => {
            clipboard::render_requested(hwnd, wparam as u32);
            0
        }
        WM_RENDERALLFORMATS => {
            clipboard::render_all(hwnd);
            0
        }
        WM_DESTROYCLIPBOARD => {
            clipboard::ownership_lost(hwnd);
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Opens a file with its default app, off the main thread: ShellExecute can block for a while, and
/// with it the tray, the indicator and the clipboard.
fn open(path: &Path) {
    let path = path.to_path_buf();
    std::thread::spawn(move || open_blocking(&path));
}

fn open_blocking(path: &Path) {
    let file = wide(&path.display().to_string());
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            wide("open").as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    } as isize;
    if result <= 32 {
        // No app is associated with the file type: fall back to Notepad.
        let _ = std::process::Command::new("notepad.exe").arg(path).spawn();
    }
}

/// Starts a fresh copy of Dictum (call after releasing the single-instance guard).
pub fn relaunch() {
    match std::env::current_exe().and_then(|exe| std::process::Command::new(exe).spawn()) {
        Ok(_) => {}
        Err(e) => log::error!("restart failed: {e}"),
    }
}

/// Runs the main-thread event loop until the user quits. Returns `true` to restart.
pub fn run(ui: &Ui, machine: Machine, commands: Sender<Command>, paths: &Paths) -> Result<bool> {
    let _hook = hook::start(machine, commands.clone())?;
    let _returns = session::Returns::watch(ui.hwnd());

    let status_item = MenuItem::new("Starting…", false, None);
    let copy_item = MenuItem::new("Copy last dictation", false, None);
    let settings_item = MenuItem::new("Settings…", true, None);
    let log_item = MenuItem::new("Open log", true, None);
    let autostart_item = CheckMenuItem::new("Start with Windows", true, autostart::is_enabled(), None);
    let update_item =
        MenuItem::new(format!("Check for updates (v{})", crate::update::Version::current()), true, None);
    let restart_item = MenuItem::new("Restart", true, None);
    let quit_item = MenuItem::new("Quit Dictum", true, None);
    let menu = Menu::new();
    menu.append_items(&[
        &status_item,
        &copy_item,
        &PredefinedMenuItem::separator(),
        &settings_item,
        &log_item,
        &autostart_item,
        &update_item,
        &PredefinedMenuItem::separator(),
        &restart_item,
        &quit_item,
    ])
    .context("failed to build the tray menu")?;

    let icons: Vec<(Status, Icon)> = Status::ALL
        .into_iter()
        .filter_map(|s| {
            Icon::from_rgba(crate::icons::rgba(s), crate::icons::SIZE, crate::icons::SIZE)
                .ok()
                .map(|i| (s, i))
        })
        .collect();
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("Dictum")
        .with_icon(icons[0].1.clone())
        .build()
        .context("failed to create the tray icon")?;

    MAIN.with(|m| {
        let copy_item = copy_item.clone();
        *m.borrow_mut() = Some(MainState { ui: ui.clone(), tray: Some(tray), status_item, copy_item, icons });
    });
    unsafe { PostMessageW(ui.hwnd(), WM_STATUS, 0, 0) };

    let mut restart = false;
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    loop {
        let got = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
        if got == 0 || got == -1 {
            break;
        }
        if msg.message == WM_RESTART {
            restart = true;
            let _ = commands.send(Command::Quit);
            unsafe { PostQuitMessage(0) };
            continue;
        }
        if !settings::dialog_message(&msg) {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        while TrayIconEvent::receiver().try_recv().is_ok() {}
        while let Ok(event) = MenuEvent::receiver().try_recv() {
            let id = event.id();
            if id == copy_item.id() {
                let _ = commands.send(Command::CopyLast);
            } else if id == settings_item.id() {
                settings::open(&paths.config_file);
            } else if id == log_item.id() {
                open(&paths.log_file);
            } else if id == autostart_item.id() {
                // Registry writes are quick; the checkbox already shows the new state.
                let enable = autostart_item.is_checked();
                if let Err(e) = autostart::set(enable) {
                    log::error!("{e:#}");
                    autostart_item.set_checked(!enable);
                }
            } else if id == update_item.id() {
                updates::check(ui);
            } else if id == restart_item.id() {
                restart = true;
                let _ = commands.send(Command::Quit);
                unsafe { PostQuitMessage(0) };
            } else if id == quit_item.id() {
                let _ = commands.send(Command::Quit);
                unsafe { PostQuitMessage(0) };
            }
        }
        if let Some(changed) = settings::take_saved() {
            // The settings window can change "Start with Windows" too.
            autostart_item.set_checked(autostart::is_enabled());
            if changed {
                restart = true;
                let _ = commands.send(Command::Quit);
                unsafe { PostQuitMessage(0) };
            }
        }
    }
    // Removes the tray icon before the process exits.
    MAIN.with(|m| m.borrow_mut().take());
    Ok(restart)
}

/// Serialises the background snapshot, pastes and the restores after them (see `paste.rs`).
static PASTE: Gate = Gate::new();
static SNAPSHOTS: Tickets = Tickets::new();
static SNAPSHOT: Mutex<Option<clipboard::Saved>> = Mutex::new(None);

/// A dictation that will paste and restore the clipboard has started: save the clipboard in the
/// background while the user talks, so the paste doesn't have to.
///
/// Reading the clipboard means opening it, and while it is open other apps can't write to it: a
/// Ctrl+C elsewhere fails (most apps retry for a moment, some give up silently). The paste has
/// always done that; doing it while the user talks makes it more likely to meet a copy. So the
/// snapshot waits out [`SNAPSHOT_DELAY`] and lets go of the clipboard between formats
/// ([`clipboard::save_yielding`]), which bounds the lock-out to reading one format; a copy that
/// lands in a gap just makes the paste save afresh.
pub fn snapshot_clipboard(ui: &Ui) -> SnapshotTicket {
    let owner = ui.hwnd;
    let ticket = SNAPSHOTS.issue();
    SNAPSHOT.lock().unwrap().take();
    spawn("clipboard snapshot", move || {
        std::thread::sleep(SNAPSHOT_DELAY);
        if !SNAPSHOTS.is_valid(ticket) {
            return;
        }
        let _pass = PASTE.enter();
        if !SNAPSHOTS.is_valid(ticket) {
            return;
        }
        let started = Instant::now();
        match clipboard::save_yielding(owner as HWND) {
            Ok(Some(saved)) => {
                log::debug!("clipboard saved in the background in {:.0?}", started.elapsed());
                let mut slot = SNAPSHOT.lock().unwrap();
                if SNAPSHOTS.is_valid(ticket) {
                    *slot = Some(saved);
                }
            }
            Ok(None) => log::debug!("clipboard changed while saving it in the background"),
            Err(e) => log::debug!("could not save the clipboard in the background: {e:#}"),
        }
    });
    ticket
}

/// The dictation `ticket` was issued for won't paste: drop its clipboard snapshot. Does nothing
/// if a newer dictation has taken one since.
pub fn discard_clipboard_snapshot(ticket: SnapshotTicket) {
    let mut slot = SNAPSHOT.lock().unwrap();
    if SNAPSHOTS.revoke_if(ticket) {
        slot.take();
    }
}

/// The window that was in front at some moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target(usize);

pub fn front_window() -> Target {
    Target(unsafe { GetForegroundWindow() } as usize)
}

impl Target {
    /// Whether this window is (still, or again) the one the user types into. When Windows can't
    /// tell, it is given the benefit of the doubt.
    pub fn is_in_front(self) -> bool {
        // For a moment while windows are being switched, none is in front.
        let deadline = Instant::now() + Duration::from_millis(200);
        let mut now = front_window();
        while now.0 == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
            now = front_window();
        }
        self.0 == 0 || now.0 == 0 || now == self
    }
}

/// Puts `text` on the clipboard for the user to paste. Like all dictated text it stays out of the
/// clipboard history and the cloud clipboard: it is there to be pasted now, not kept.
pub fn copy_text(ui: &Ui, text: &str) -> Result<()> {
    let _pass = PASTE.enter();
    clipboard::set_text(ui.hwnd(), text).map(|_| ())
}

/// Inserts `text` into the focused app. When pasting with `restore_clipboard`, this returns once
/// the app has read the text; the previous clipboard is put back in the background right after.
pub fn insert_text(
    ui: &Ui,
    text: &str,
    method: InsertMethod,
    restore_clipboard: bool,
) -> Result<(), NotInserted> {
    match method {
        InsertMethod::Type => Ok(input::type_text(text)?),
        InsertMethod::Paste => {
            let owner = ui.hwnd();
            let pass = PASTE.enter();
            if !restore_clipboard {
                clipboard::set_text(owner, text)?;
                return NotInserted::left_on_clipboard(input::paste());
            }
            let snapshot = {
                let mut slot = SNAPSHOT.lock().unwrap();
                SNAPSHOTS.revoke();
                slot.take()
            };
            let saved = match snapshot {
                Some(saved) if saved.is_current() => saved,
                _ => match clipboard::save(owner) {
                    Ok(saved) => saved,
                    Err(e) => {
                        log::warn!("could not save the clipboard, it won't be restored: {e:#}");
                        clipboard::set_text(owner, text)?;
                        return NotInserted::left_on_clipboard(input::paste());
                    }
                },
            };
            clipboard::offer_text(owner, text)?;
            clipboard::arm();
            if let Err(e) = input::paste() {
                // Nothing was pasted: don't leave our text in place of the user's clipboard.
                if let Err(e) = clipboard::restore(owner, &saved) {
                    log::warn!("could not restore the clipboard: {e:#}");
                }
                return Err(e.into());
            }
            // Restore as soon as the target app has read the text (or give up waiting). The app
            // is still inside its paste with the clipboard open when it asks for the data.
            let (consumed, sequence) = clipboard::wait_consumed(Duration::from_millis(1500));
            if !consumed {
                // Leave the dictated text on the clipboard (rendered concretely, not delayed) so
                // the user can still press Ctrl+V manually instead of losing what they said.
                let kept = clipboard::set_text(owner, text);
                if let Err(e) = &kept {
                    log::warn!("could not keep unpasted text on the clipboard: {e:#}");
                }
                let reason = anyhow!("the focused app did not read the pasted text");
                return Err(NotInserted { reason, on_clipboard: kept.is_ok() });
            }
            // The text is in place: restore off the caller's clock. The pass keeps the next paste
            // (and snapshot) out until that is done.
            let owner = owner as usize;
            spawn("clipboard restore", move || {
                let _pass = pass;
                std::thread::sleep(RESTORE_MARGIN);
                if clipboard::sequence() != sequence {
                    log::debug!("clipboard changed after paste; not restoring");
                } else if let Err(e) = clipboard::restore(owner as HWND, &saved) {
                    // The text is already in place; only the old clipboard couldn't be put back.
                    log::warn!("could not restore the clipboard: {e:#}");
                }
            });
            Ok(())
        }
    }
}
