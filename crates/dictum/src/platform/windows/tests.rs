//! Integration tests against the real Windows desktop: clipboard, text insertion into a live
//! edit control, and the global keyboard hook. GitHub's Windows runners provide an interactive
//! session; anywhere without one these tests report "SKIPPED" and pass.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::Receiver;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, SetFocus, VK_C, VK_ESCAPE,
    VK_LCONTROL, VK_LMENU, VK_RCONTROL, VK_SPACE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CB_SETCURSEL, CBN_SELCHANGE, CreateWindowExW, DestroyWindow, DispatchMessageW, GetDlgItem,
    GetForegroundWindow, GetWindowTextW, IDCANCEL, IDOK, MSG, PM_REMOVE, PeekMessageW, SW_SHOW,
    SendDlgItemMessageW, SendMessageW, SetForegroundWindow, ShowWindow, TranslateMessage, WM_COMMAND,
    WM_KEYDOWN, WM_SYSKEYDOWN, WS_BORDER, WS_POPUP, WS_VISIBLE, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
};

use super::settings::{self as window, *};
use super::*;
use crate::api_key::Store;
use crate::config::Config;
use crate::flight::Flight;
use crate::hotkey::{Action, Hotkey, Key, Style};
use crate::indicator::Phase;

/// The clipboard, focus and keyboard are global: run these one at a time.
static DESKTOP: Mutex<()> = Mutex::new(());

/// Kills the test process with a clear message if a desktop test hangs (a stuck SendMessage
/// would otherwise hang CI silently).
struct Watchdog(Option<crossbeam_channel::Sender<()>>);

impl Watchdog {
    fn new(name: &'static str) -> Self {
        let (tx, rx) = crossbeam_channel::bounded::<()>(1);
        std::thread::spawn(move || {
            if let Err(crossbeam_channel::RecvTimeoutError::Timeout) =
                rx.recv_timeout(Duration::from_secs(60))
            {
                eprintln!("WATCHDOG: {name} hung for 60 s; aborting");
                std::process::exit(101);
            }
        });
        Self(Some(tx))
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.0.take();
    }
}

fn step(name: &str) {
    eprintln!("  .. {name}");
}

fn pump_for(duration: Duration) {
    let deadline = Instant::now() + duration;
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    while Instant::now() < deadline {
        while unsafe { PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn key_event(vk: u16, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: if up { KEYEVENTF_KEYUP } else { 0 },
                time: 0,
                // Not our marker: the hook must treat these like real key presses.
                dwExtraInfo: 0,
            },
        },
    }
}

fn press(inputs: &[INPUT]) -> bool {
    unsafe {
        SendInput(inputs.len() as u32, inputs.as_ptr(), size_of::<INPUT>() as i32) as usize == inputs.len()
    }
}

/// A focused, empty top-level edit control, or `None` without an interactive desktop.
fn focused_edit() -> Option<HWND> {
    focused("EDIT")
}

/// A focused top-level window of this class, or `None` without an interactive desktop.
fn focused(class: &str) -> Option<HWND> {
    let class = wide(class);
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class.as_ptr(),
            wide("").as_ptr(),
            // No system menu: a stray Alt must not put the window into modal menu mode.
            WS_POPUP | WS_BORDER | WS_VISIBLE,
            100,
            100,
            600,
            200,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        return None;
    }
    if bring_to_front(hwnd) {
        return Some(hwnd);
    }
    unsafe { DestroyWindow(hwnd) };
    None
}

fn bring_to_front(hwnd: HWND) -> bool {
    for _ in 0..20 {
        // Synthetic input makes this process the last one to receive input, which lets it take
        // the foreground. An unassigned key has no side effects (Alt would enter menu mode).
        press(&[key_event(0xE8, false), key_event(0xE8, true)]);
        unsafe {
            ShowWindow(hwnd, SW_SHOW);
            SetForegroundWindow(hwnd);
            SetFocus(hwnd);
        }
        pump_for(Duration::from_millis(50));
        if unsafe { GetForegroundWindow() } == hwnd {
            return true;
        }
    }
    false
}

fn window_text(hwnd: HWND) -> String {
    let mut buf = vec![0u16; 4096];
    let len = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..len.max(0) as usize])
}

/// Pumps this thread's messages until `done`: clipboard work on other threads may be waiting on
/// a message to a window this thread owns.
fn pump_until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        pump_for(Duration::from_millis(10));
    }
}

/// Inserts each text in turn on a helper thread (as the app's output thread does) while this
/// thread pumps the edit control, waits for the clipboard restore, and returns what arrived.
fn insert_and_read(ui: &Ui, method: InsertMethod, texts: &[&str]) -> Option<String> {
    insert_and_read_timed(ui, method, texts).map(|(text, _)| text)
}

/// [`insert_and_read`], plus how long the inserts took (what the user waits for).
fn insert_and_read_timed(ui: &Ui, method: InsertMethod, texts: &[&str]) -> Option<(String, Duration)> {
    step("focus an edit control");
    let edit = focused_edit()?;
    step("insert");
    let worker = {
        let ui = ui.clone();
        let texts: Vec<String> = texts.iter().map(|t| t.to_string()).collect();
        std::thread::spawn(move || {
            let started = Instant::now();
            texts.iter().try_for_each(|text| insert_text(&ui, text, method, true)).map(|()| started.elapsed())
        })
    };
    pump_until("the insert", || worker.is_finished());
    let took = worker.join().unwrap().unwrap();
    step("wait for the clipboard restore");
    pump_until("the clipboard restore", || !PASTE.is_busy());
    step("read back");
    pump_for(Duration::from_millis(200));
    let result = window_text(edit);
    unsafe { DestroyWindow(edit) };
    Some((result, took))
}

/// A 4K, 32-bit screenshot as CF_DIB data (about 33 MB).
fn screenshot_dib() -> Vec<u8> {
    let (width, height) = (3840i32, 2160i32);
    let pixels = (width * height * 4) as usize;
    let mut dib = Vec::with_capacity(40 + pixels);
    for field in [40u32.to_le_bytes(), width.to_le_bytes(), height.to_le_bytes()] {
        dib.extend_from_slice(&field);
    }
    dib.extend_from_slice(&1u16.to_le_bytes()); // planes
    dib.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
    dib.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    dib.extend_from_slice(&(pixels as u32).to_le_bytes());
    dib.extend_from_slice(&[0; 16]); // resolution, palette
    dib.extend((0..pixels).map(|i| (i % 251) as u8));
    dib
}

#[test]
fn clipboard_round_trip_preserves_previous_contents() {
    let _desktop = DESKTOP.lock().unwrap_or_else(|e| e.into_inner());
    let _watchdog = Watchdog::new("clipboard_round_trip");
    let owner = create_message_window().unwrap();
    step("set original");
    if clipboard::set_text(owner, "original clipboard ✓").is_err() {
        eprintln!("SKIPPED: no clipboard");
        return;
    }
    step("save");
    let saved = clipboard::save(owner).unwrap();
    step("set dictated");
    let sequence = clipboard::set_text(owner, "dictated text").unwrap();
    assert_eq!(clipboard::read_text(owner).as_deref(), Some("dictated text"));
    assert_eq!(clipboard::sequence(), sequence);
    step("restore");
    clipboard::restore(owner, &saved).unwrap();
    assert_eq!(clipboard::read_text(owner).as_deref(), Some("original clipboard ✓"));
    // Only the Unicode text was kept; Windows makes the 8-bit versions from it again.
    let ansi = clipboard::read_format(owner, clipboard::CF_TEXT).expect("CF_TEXT available after restore");
    assert!(ansi.starts_with(b"original clipboard "), "{ansi:?}");
    assert!(
        clipboard::read_format(owner, clipboard::CF_OEMTEXT).is_some(),
        "CF_OEMTEXT available after restore"
    );
}

#[test]
fn paste_inserts_text_and_restores_clipboard() {
    let _desktop = DESKTOP.lock().unwrap_or_else(|e| e.into_inner());
    let _watchdog = Watchdog::new("paste_inserts_text");
    let owner = create_message_window().unwrap();
    if clipboard::set_text(owner, "keep me").is_err() {
        eprintln!("SKIPPED: no clipboard");
        return;
    }
    let text = "Hello from Dictum — ünïcödé ✓, line one. ";
    let ui = create_ui(false).unwrap();
    let Some(inserted) = insert_and_read(&ui, InsertMethod::Paste, &[text]) else {
        eprintln!("SKIPPED: no interactive desktop");
        return;
    };
    assert_eq!(inserted, text);
    assert_eq!(clipboard::read_text(owner).as_deref(), Some("keep me"), "clipboard restored");
}

#[test]
fn async_destroy_clipboard_does_not_wipe_new_offer() {
    let _desktop = DESKTOP.lock().unwrap_or_else(|e| e.into_inner());
    let _watchdog = Watchdog::new("async_destroy_clipboard");
    let ui = create_ui(false).unwrap();
    let owner = ui.hwnd();
    // Make `owner` (this thread) the current clipboard owner, just as `restore` leaves it after
    // a previous dictation.
    if clipboard::set_text(owner, "previous").is_err() {
        eprintln!("SKIPPED: no clipboard");
        return;
    }
    // Offer delayed text from a worker thread while the main thread is NOT pumping messages, so
    // the asynchronous WM_DESTROYCLIPBOARD queued by EmptyClipboard() arrives after offer_text()
    // has installed the new deferred text.
    let offer = {
        let owner = owner as usize;
        std::thread::spawn(move || clipboard::offer_text(owner as HWND, "fresh dictation"))
    };
    // Pause briefly without pumping so an async WM_DESTROYCLIPBOARD lands after offer_text sets
    // DEFERRED, then pump in case Windows ever delivers it synchronously.
    std::thread::sleep(Duration::from_millis(20));
    pump_until("offer_text", || offer.is_finished());
    offer.join().unwrap().unwrap();
    // Dispatch any queued WM_DESTROYCLIPBOARD on the main thread.
    pump_for(Duration::from_millis(50));
    // Reading CF_UNICODETEXT must still render the new text (not NULL).
    let reader = {
        let owner = owner as usize;
        std::thread::spawn(move || clipboard::read_text(owner as HWND))
    };
    pump_until("delayed render", || reader.is_finished());
    assert_eq!(reader.join().unwrap().as_deref(), Some("fresh dictation"));
}

#[test]
fn back_to_back_pastes_wait_for_the_restore() {
    let _desktop = DESKTOP.lock().unwrap_or_else(|e| e.into_inner());
    let _watchdog = Watchdog::new("back_to_back_pastes");
    let ui = create_ui(false).unwrap();
    if clipboard::set_text(ui.hwnd(), "keep me too").is_err() {
        eprintln!("SKIPPED: no clipboard");
        return;
    }
    // The second paste must not save the first one's text as "the previous clipboard".
    let Some(inserted) = insert_and_read(&ui, InsertMethod::Paste, &["First. ", "Second. "]) else {
        eprintln!("SKIPPED: no interactive desktop");
        return;
    };
    assert_eq!(inserted, "First. Second. ");
    assert_eq!(clipboard::read_text(ui.hwnd()).as_deref(), Some("keep me too"), "clipboard restored");
}

#[test]
fn paste_reuses_the_snapshot_taken_while_talking() {
    let _desktop = DESKTOP.lock().unwrap_or_else(|e| e.into_inner());
    let _watchdog = Watchdog::new("paste_reuses_snapshot");
    let ui = create_ui(false).unwrap();
    let owner = ui.hwnd();
    if clipboard::set_text(owner, "before dictation").is_err() {
        eprintln!("SKIPPED: no clipboard");
        return;
    }

    step("snapshot while talking");
    snapshot_clipboard(&ui);
    pump_until("the snapshot", || SNAPSHOT.lock().unwrap().is_some());
    // Mark the copy: if the paste restores this text, it used the snapshot instead of saving.
    clipboard::replace_saved_text(SNAPSHOT.lock().unwrap().as_mut().unwrap(), "from the snapshot");
    let Some(inserted) = insert_and_read(&ui, InsertMethod::Paste, &["Snapshot one. "]) else {
        eprintln!("SKIPPED: no interactive desktop");
        return;
    };
    assert_eq!(inserted, "Snapshot one. ");
    assert_eq!(clipboard::read_text(owner).as_deref(), Some("from the snapshot"), "snapshot reused");
    assert!(SNAPSHOT.lock().unwrap().is_none(), "dropped after use");

    step("clipboard changes after the snapshot");
    clipboard::set_text(owner, "before dictation").unwrap();
    snapshot_clipboard(&ui);
    pump_until("the snapshot", || SNAPSHOT.lock().unwrap().is_some());
    clipboard::set_text(owner, "copied while talking").unwrap();
    let inserted = insert_and_read(&ui, InsertMethod::Paste, &["Snapshot two. "]).unwrap();
    assert_eq!(inserted, "Snapshot two. ");
    assert_eq!(
        clipboard::read_text(owner).as_deref(),
        Some("copied while talking"),
        "saved afresh instead of restoring the stale snapshot"
    );

    step("cancelling drops the snapshot");
    let ticket = snapshot_clipboard(&ui);
    pump_until("the snapshot", || SNAPSHOT.lock().unwrap().is_some());
    discard_clipboard_snapshot(ticket);
    assert!(SNAPSHOT.lock().unwrap().is_none());

    step("cancelling before the snapshot means none is taken");
    let ticket = snapshot_clipboard(&ui);
    discard_clipboard_snapshot(ticket);
    // Long after it would have been saved (a text clipboard takes well under a millisecond).
    pump_for(SNAPSHOT_DELAY + Duration::from_millis(400));
    assert!(SNAPSHOT.lock().unwrap().is_none());

    step("an older dictation can't drop a newer one's snapshot");
    let older = snapshot_clipboard(&ui);
    let _newer = snapshot_clipboard(&ui);
    pump_until("the snapshot", || SNAPSHOT.lock().unwrap().is_some());
    discard_clipboard_snapshot(older);
    assert!(SNAPSHOT.lock().unwrap().is_some(), "the newer dictation keeps its snapshot");
    let inserted = insert_and_read(&ui, InsertMethod::Paste, &["Snapshot three. "]).unwrap();
    assert_eq!(inserted, "Snapshot three. ");
    assert!(SNAPSHOT.lock().unwrap().is_none(), "dropped after use");
}

#[test]
fn background_save_renders_delayed_formats() {
    let _desktop = DESKTOP.lock().unwrap_or_else(|e| e.into_inner());
    let _watchdog = Watchdog::new("background_save_delayed");
    // Our own window offers text with delayed rendering, like Office or a browser would.
    let ui = create_ui(false).unwrap();
    let owner = ui.hwnd();
    if clipboard::offer_text(owner, "rendered on request").is_err() {
        eprintln!("SKIPPED: no clipboard");
        return;
    }
    step("save in the background while this thread renders");
    let worker = {
        let owner = owner as usize;
        std::thread::spawn(move || clipboard::save_yielding(owner as HWND).map(|s| s.map(|s| s.is_current())))
    };
    pump_until("the background save", || worker.is_finished());
    let current = worker.join().unwrap().unwrap();
    assert_eq!(current, Some(true), "rendering for us between the gaps isn't mistaken for a change");

    step("a copy made after the snapshot makes it stale");
    let saved = clipboard::save_yielding(owner).unwrap().unwrap();
    clipboard::set_text(owner, "copied meanwhile").unwrap();
    assert!(!saved.is_current(), "the paste would save afresh");
    clipboard::restore(owner, &saved).unwrap();
    assert_eq!(clipboard::read_text(owner).as_deref(), Some("rendered on request"));
}

const CF_DIB: u32 = 8;

/// The clipboard holds `dib` as CF_DIB, byte for byte.
fn assert_screenshot_intact(owner: HWND, dib: &[u8], after: &str) {
    let now = clipboard::read_format(owner, CF_DIB).unwrap_or_else(|| panic!("{after}: no CF_DIB"));
    // GlobalSize may round the allocation up; everything we put in must be there unchanged.
    assert!(now.len() >= dib.len(), "{after}: {} of {} bytes", now.len(), dib.len());
    assert_eq!(now[..40], dib[..40], "{after}: header");
    assert!(now[..dib.len()] == dib[..], "{after}: pixels differ");
}

#[test]
fn paste_with_a_screenshot_on_the_clipboard() {
    let _desktop = DESKTOP.lock().unwrap_or_else(|e| e.into_inner());
    let _watchdog = Watchdog::new("paste_with_a_screenshot");
    let ui = create_ui(false).unwrap();
    let owner = ui.hwnd();
    let dib = screenshot_dib();
    if clipboard::set_raw(owner, CF_DIB, &dib).is_err() {
        eprintln!("SKIPPED: no clipboard");
        return;
    }
    let restored = |after: &str| assert_screenshot_intact(owner, &dib, after);
    step("what saving and restoring cost");
    let started = Instant::now();
    let saved = clipboard::save(owner).unwrap();
    let save = started.elapsed();
    let started = Instant::now();
    clipboard::restore(owner, &saved).unwrap();
    let restore = started.elapsed();
    drop(saved);
    restored("plain restore");

    step("paste, saving at paste time");
    let Some((inserted, fresh)) = insert_and_read_timed(&ui, InsertMethod::Paste, &["Fresh. "]) else {
        eprintln!("SKIPPED: no interactive desktop");
        return;
    };
    assert_eq!(inserted, "Fresh. ");
    restored("fresh save");

    step("paste with the snapshot");
    snapshot_clipboard(&ui);
    pump_until("the snapshot", || SNAPSHOT.lock().unwrap().is_some());
    let (inserted, reused) = insert_and_read_timed(&ui, InsertMethod::Paste, &["Snapshot. "]).unwrap();
    assert_eq!(inserted, "Snapshot. ");
    assert!(SNAPSHOT.lock().unwrap().is_none(), "dropped after use");
    restored("paste with the snapshot");
    eprintln!(
        "TIMING (33 MB screenshot on the clipboard): save {save:.0?}, restore {restore:.0?}; \
         paste until read: {fresh:.0?} saving then, {reused:.0?} with the snapshot \
         (the {RESTORE_MARGIN:.0?} margin and the restore happen after the paste returns)"
    );
}

#[test]
fn typing_inserts_text_without_touching_clipboard() {
    let _desktop = DESKTOP.lock().unwrap_or_else(|e| e.into_inner());
    let _watchdog = Watchdog::new("typing_inserts_text");
    let owner = create_message_window().unwrap();
    let _ = clipboard::set_text(owner, "untouched");
    let text = "Typed by Dictum: ünïcödé ✓ 😀 ";
    let ui = create_ui(false).unwrap();
    let Some(inserted) = insert_and_read(&ui, InsertMethod::Type, &[text]) else {
        eprintln!("SKIPPED: no interactive desktop");
        return;
    };
    assert_eq!(inserted, text);
    assert_eq!(clipboard::read_text(owner).as_deref(), Some("untouched"));
}

/// The hook with `right_ctrl` as the hotkey and `ctrl+alt+c` to copy, and what it reports.
fn started_hook(flight: Arc<Flight>) -> (hook::Hook, Receiver<Command>) {
    let (tx, rx) = crossbeam_channel::unbounded();
    let machine = Machine::new(Hotkey::parse("right_ctrl").unwrap(), Key::Space, Key::Escape)
        .with_copy(Some(Hotkey::parse("ctrl+alt+c").unwrap()))
        .with_flight(flight);
    (hook::start(machine, tx).unwrap(), rx)
}

/// The next action the hook reports. This thread pumps no messages meanwhile, like a main thread
/// that is busy: the hook must not need it.
fn next_action(commands: &Receiver<Command>) -> Option<Action> {
    match commands.recv_timeout(Duration::from_secs(2)) {
        Ok(Command::Hotkey(action)) => Some(action),
        _ => None,
    }
}

/// Presses and releases the hotkey for `ms`; returns what the hook made of it.
fn tap_hotkey(commands: &Receiver<Command>, ms: u64) -> Vec<Action> {
    press(&[key_event(VK_RCONTROL, false)]);
    let mut actions = Vec::from_iter(next_action(commands));
    std::thread::sleep(Duration::from_millis(ms));
    press(&[key_event(VK_RCONTROL, true)]);
    actions.extend(next_action(commands));
    std::thread::sleep(Duration::from_millis(50));
    actions.extend(commands.try_iter().filter_map(|c| match c {
        Command::Hotkey(action) => Some(action),
        _ => None,
    }));
    actions
}

const TAP: [Action; 2] = [Action::Start(Style::Plain), Action::Stop];

#[test]
fn keyboard_hook_drives_hotkey_actions() {
    let _desktop = DESKTOP.lock().unwrap_or_else(|e| e.into_inner());
    let _watchdog = Watchdog::new("keyboard_hook");
    let (_hook, rx) = started_hook(Arc::default());
    let next = || next_action(&rx);

    if !press(&[key_event(VK_RCONTROL, false)]) {
        eprintln!("SKIPPED: input injection unavailable");
        return;
    }
    let Some(first) = next() else {
        press(&[key_event(VK_RCONTROL, true)]);
        eprintln!("SKIPPED: hook received no events (no interactive desktop)");
        return;
    };
    assert_eq!(first, Action::Start(Style::Plain));
    assert!(hotkey_held(&Hotkey::parse("right_ctrl").unwrap()), "held key is visible to the watchdog");
    std::thread::sleep(Duration::from_millis(400));
    press(&[key_event(VK_SPACE, false), key_event(VK_SPACE, true)]);
    assert_eq!(next(), Some(Action::LockHandsFree));
    press(&[key_event(VK_RCONTROL, true)]);
    std::thread::sleep(Duration::from_millis(100));
    assert!(rx.try_recv().is_err(), "releasing in hands-free mode keeps recording");

    // The app ends that dictation by itself (`Ui::reset_hotkey`): the next press starts anew.
    hook::reset();
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(tap_hotkey(&rx, 100), TAP);
}

#[test]
fn keyboard_hook_is_renewed_and_removed() {
    let _desktop = DESKTOP.lock().unwrap_or_else(|e| e.into_inner());
    let _watchdog = Watchdog::new("keyboard_hook_renewed");
    let (hook, rx) = started_hook(Arc::default());
    let _returns = session::Returns::watch(create_message_window().unwrap());
    if tap_hotkey(&rx, 50) != TAP {
        eprintln!("SKIPPED: hook received no events (no interactive desktop)");
        return;
    }

    step("unlocking the session installs a new hook");
    let installed = || hook::INSTALLED.load(Ordering::SeqCst);
    let before = installed();
    let window = create_message_window().unwrap();
    unsafe { SendMessageW(window, WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK as usize, 0) };
    unsafe { SendMessageW(window, WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK as usize, 0) };
    pump_until("the new hook", || installed() == before + 1);
    assert_eq!(tap_hotkey(&rx, 50), TAP, "each key counts once: the old hook is gone");

    step("also in the middle of a dictation");
    press(&[key_event(VK_RCONTROL, false)]);
    assert_eq!(next_action(&rx), Some(TAP[0]));
    hook::reinstall();
    pump_until("the new hook", || installed() == before + 2);
    press(&[key_event(VK_RCONTROL, true)]);
    assert_eq!(next_action(&rx), Some(Action::Stop));

    step("quitting removes it");
    let started = Instant::now();
    drop(hook);
    assert!(started.elapsed() < Duration::from_secs(1), "its thread ends at once");
    press(&[key_event(VK_RCONTROL, false), key_event(VK_RCONTROL, true)]);
    assert!(rx.recv_timeout(Duration::from_millis(200)).is_err(), "nobody listens any more");
    hook::reinstall(); // nobody there: must not do anything
    let (_hook, rx) = started_hook(Arc::default());
    assert_eq!(tap_hotkey(&rx, 50), TAP, "and it can be started again");
}

/// Presses and releases `keys` with `held` down; returns how often `vk` got to the focused window.
fn arrivals(vk: u16, held: &[u16]) -> usize {
    let down: Vec<INPUT> = held.iter().chain([&vk]).map(|&k| key_event(k, false)).collect();
    let up: Vec<INPUT> = [&vk].into_iter().chain(held.iter().rev()).map(|&k| key_event(k, true)).collect();
    press(&down);
    press(&up);
    let deadline = Instant::now() + Duration::from_millis(300);
    let mut arrived = 0;
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    while Instant::now() < deadline {
        while unsafe { PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
            let pressed = matches!(msg.message, WM_KEYDOWN | WM_SYSKEYDOWN);
            arrived += usize::from(pressed && msg.wParam == usize::from(vk));
            unsafe { DispatchMessageW(&msg) };
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    arrived
}

#[test]
fn esc_and_the_copy_hotkey_are_hidden_only_when_they_did_something() {
    let _desktop = DESKTOP.lock().unwrap_or_else(|e| e.into_inner());
    let _watchdog = Watchdog::new("esc_and_copy");
    let flight = Arc::new(Flight::default());
    let (_hook, rx) = started_hook(flight.clone());
    let Some(edit) = focused_edit() else {
        eprintln!("SKIPPED: no interactive desktop");
        return;
    };
    if arrivals(VK_ESCAPE, &[]) != 1 {
        eprintln!("SKIPPED: key presses don't arrive");
        return;
    }
    assert!(rx.try_recv().is_err(), "nothing to cancel: the app's Esc");

    step("a text is on its way");
    flight.takes_off(1);
    assert_eq!(arrivals(VK_ESCAPE, &[]), 0, "ours");
    assert_eq!(next_action(&rx), Some(Action::CancelPending));
    assert!(!flight.land(1), "it will not be inserted");
    assert_eq!(arrivals(VK_ESCAPE, &[]), 1, "the app's again");

    step("it is in already");
    flight.takes_off(2);
    assert!(flight.land(2));
    assert_eq!(arrivals(VK_ESCAPE, &[]), 1);
    assert!(rx.try_recv().is_err());

    step("copy the last dictation");
    assert_eq!(arrivals(VK_C, &[VK_LCONTROL, VK_LMENU]), 0);
    assert_eq!(next_action(&rx), Some(Action::CopyLast));
    assert!(wait_until(|| !hotkey_held(&Hotkey::parse("ctrl").unwrap())), "no modifier is stuck");
    assert!(!hotkey_held(&Hotkey::parse("alt").unwrap()));
    unsafe { DestroyWindow(edit) };
}

fn wait_until(done: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(1);
    while !done() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    done()
}

#[test]
fn a_window_switch_is_noticed() {
    let _desktop = DESKTOP.lock().unwrap_or_else(|e| e.into_inner());
    let _watchdog = Watchdog::new("window_switch");
    let Some(first) = focused_edit() else {
        eprintln!("SKIPPED: no interactive desktop");
        return;
    };
    let target = front_window();
    assert!(target.is_in_front());
    let second = focused_edit().expect("a second window comes to the front too");
    assert!(!target.is_in_front(), "the text would go into the wrong window");
    assert!(front_window().is_in_front());
    unsafe { DestroyWindow(second) };
    assert!(bring_to_front(first));
    assert!(target.is_in_front(), "back where it was dictated");
    unsafe { DestroyWindow(first) };
}

#[test]
fn text_nobody_took_stays_on_the_clipboard() {
    let _desktop = DESKTOP.lock().unwrap_or_else(|e| e.into_inner());
    let _watchdog = Watchdog::new("text_nobody_took");
    let ui = create_ui(false).unwrap();
    if clipboard::set_text(ui.hwnd(), "before").is_err() {
        eprintln!("SKIPPED: no clipboard");
        return;
    }
    // A label: it can have the focus, but ignores Ctrl+V.
    let Some(label) = focused("STATIC") else {
        eprintln!("SKIPPED: no interactive desktop");
        return;
    };
    let worker = {
        let ui = ui.clone();
        std::thread::spawn(move || insert_text(&ui, "nobody wants me", InsertMethod::Paste, true))
    };
    pump_until("the insert", || worker.is_finished());
    let Err(error) = worker.join().unwrap() else {
        eprintln!("SKIPPED: something else on this machine reads the clipboard");
        return;
    };
    assert!(error.on_clipboard, "{error}");
    assert_eq!(clipboard::read_text(ui.hwnd()).as_deref(), Some("nobody wants me"));
    unsafe { DestroyWindow(label) };
}

#[test]
fn copying_the_last_dictation_stays_out_of_the_clipboard_history() {
    let _desktop = DESKTOP.lock().unwrap_or_else(|e| e.into_inner());
    let _watchdog = Watchdog::new("copy_last");
    let ui = create_ui(false).unwrap();
    if copy_text(&ui, "последната диктовка").is_err() {
        eprintln!("SKIPPED: no clipboard");
        return;
    }
    assert_eq!(clipboard::read_text(ui.hwnd()).as_deref(), Some("последната диктовка"));
    let format = unsafe { RegisterClipboardFormatW(wide("CanIncludeInClipboardHistory").as_ptr()) };
    let flag = clipboard::read_format(ui.hwnd(), format).expect("the exclusion mark is there");
    assert_eq!(flag[..4], [0; 4], "not to be included");
    assert!(!PASTE.is_busy());
}

#[test]
fn hotkey_state_is_read_from_the_keyboard() {
    let _desktop = DESKTOP.lock().unwrap_or_else(|e| e.into_inner());
    assert!(!hotkey_held(&Hotkey::parse("ctrl+shift+f13").unwrap()));
}

/// A config file of its own, removed afterwards.
struct TempConfig(std::path::PathBuf);

impl TempConfig {
    fn new(name: &str, text: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("dictum-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.toml"), text).unwrap();
        Self(dir)
    }

    fn path(&self) -> std::path::PathBuf {
        self.0.join("config.toml")
    }

    fn text(&self) -> String {
        std::fs::read_to_string(self.path()).unwrap()
    }
}

impl Drop for TempConfig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The real Credential Manager, in an entry of its own.
#[test]
fn the_credential_manager_keeps_a_key() {
    let _desktop = DESKTOP.lock().unwrap_or_else(|e| e.into_inner());
    let store = key_store();
    store.delete().unwrap();
    store.delete().expect("nothing to delete is fine");
    assert_eq!(store.read().unwrap(), None);
    for key in ["sk-ant-first", "sk-ant-api03-SECRET_1-a"] {
        crate::api_key::keep(&store, key).unwrap();
        assert_eq!(store.read().unwrap().as_deref(), Some(key));
    }
    assert!(store.write(&"x".repeat(5000)).is_err());
    // As the Credential Manager's own window saves it.
    let wide: Vec<u8> = "sk-ant-api03-SECRET_1-a".encode_utf16().flat_map(u16::to_le_bytes).collect();
    credentials::write(&wide).unwrap();
    assert_eq!(store.read().unwrap().as_deref(), Some("sk-ant-api03-SECRET_1-a"));

    step("the settings window shows it, and removes it");
    let config = TempConfig::new("settings-key", SETTINGS_FILE);
    window::open(&config.path());
    let dialog = window::window().expect("settings window opens");
    assert_eq!(text(dialog, ID_API_KEY), "********_1-a");
    set_text(dialog, ID_API_KEY, "");
    click(dialog, IDOK);
    assert_eq!(window::take_saved(), Some(true), "asks for a restart");
    assert_eq!(config.text(), SETTINGS_FILE, "file untouched");
    assert_eq!(store.read().unwrap(), None);
}

fn click(dialog: HWND, id: i32) {
    unsafe { SendMessageW(dialog, WM_COMMAND, id as usize, 0) };
}

const SETTINGS_FILE: &str = "# Mine\nhotkey = \"right_ctrl\"\nthreads = 2\nvocabulary = [\"Vercel\"]\n\n[replacements]\n\"get hub\" = \"GitHub\"\n";

#[test]
fn settings_window_saves_changes_into_the_file() {
    let _desktop = DESKTOP.lock().unwrap_or_else(|e| e.into_inner());
    let _watchdog = Watchdog::new("settings_window_saves");
    let config = TempConfig::new("settings-save", SETTINGS_FILE);
    window::open(&config.path());
    let dialog = window::window().expect("settings window opens");
    pump_for(Duration::from_millis(300));

    step("fields show the file");
    assert_eq!(text(dialog, ID_HOTKEY), "Right Ctrl");
    assert!(checked(dialog, ID_SOUNDS) && checked(dialog, ID_FILLERS) && !checked(dialog, ID_COMMANDS));
    assert_eq!(selection(dialog, ID_MICROPHONE), Some(0), "system default");
    assert_eq!(selection(dialog, ID_INSERT), Some(0), "paste");
    assert_eq!(text(dialog, ID_VOCABULARY), "Vercel");
    assert_eq!(text(dialog, ID_REPLACEMENTS), "get hub = GitHub");
    assert!(checked(dialog, ID_STUTTERS));
    assert_eq!(text(dialog, ID_CONTROLS[0]), "Hold Right Ctrl and speak; release to insert the text.");
    assert_eq!(text(dialog, ID_POLISH_HOTKEY), "Off");
    assert!(text(dialog, ID_CONTROLS[1]).contains("Pick a hotkey"));
    assert!(text(dialog, ID_CONTROLS[2]).contains("tap Space"));
    assert!(text(dialog, ID_CONTROLS[3]).contains("Esc"));

    step("the controls follow the hotkeys being picked");
    unsafe { SendDlgItemMessageW(dialog, ID_HOTKEY, CB_SETCURSEL, 0, 0) };
    click(dialog, ID_HOTKEY | (CBN_SELCHANGE as i32) << 16);
    assert!(text(dialog, ID_CONTROLS[0]).contains("Hold Ctrl+Win"));
    unsafe { SendDlgItemMessageW(dialog, ID_POLISH_HOTKEY, CB_SETCURSEL, 1, 0) };
    click(dialog, ID_POLISH_HOTKEY | (CBN_SELCHANGE as i32) << 16);
    assert!(text(dialog, ID_CONTROLS[1]).contains("Hold Right Alt instead"));

    step("choosing typing disables the clipboard option");
    let restore = unsafe { GetDlgItem(dialog, ID_RESTORE) };
    assert_ne!(unsafe { IsWindowEnabled(restore) }, 0);
    unsafe { SendDlgItemMessageW(dialog, ID_INSERT, CB_SETCURSEL, 1, 0) };
    click(dialog, ID_INSERT | (CBN_SELCHANGE as i32) << 16);
    assert_eq!(unsafe { IsWindowEnabled(restore) }, 0);

    step("edit and save");
    set_text(dialog, ID_HOTKEY, "Ctrl+Shift+F9");
    check(dialog, ID_SOUNDS, false);
    check(dialog, ID_COMMANDS, true);
    check(dialog, ID_STUTTERS, false);
    set_text(dialog, ID_VOCABULARY, "Vercel\r\nClaude Code\r\n");
    click(dialog, IDOK);
    assert_eq!(window::take_saved(), Some(true), "saved and asks for a restart");
    assert!(window::window().is_none(), "window closed");

    let text = config.text();
    assert!(text.starts_with("# Mine\nhotkey = \"ctrl+shift+f9\"\nthreads = 2\n"), "{text}");
    let saved = Config::parse(&text).unwrap();
    assert!(!saved.sounds && saved.voice_commands && saved.remove_fillers && !saved.remove_stutters);
    assert_eq!(saved.insert_method, InsertMethod::Type);
    assert_eq!(saved.vocabulary, ["Vercel", "Claude Code"]);
    assert_eq!(saved.replacements.get("get hub").map(String::as_str), Some("GitHub"));
    assert_eq!(saved.threads, 2);
    assert_eq!(saved.polish.hotkey, "right_alt");
}

#[test]
fn settings_window_rejects_an_invalid_hotkey() {
    let _desktop = DESKTOP.lock().unwrap_or_else(|e| e.into_inner());
    let _watchdog = Watchdog::new("settings_window_rejects");
    let config = TempConfig::new("settings-reject", SETTINGS_FILE);
    window::open(&config.path());
    let dialog = window::window().expect("settings window opens");
    set_text(dialog, ID_HOTKEY, "ctrl+banana");

    click(dialog, IDOK);
    let warnings = WARNINGS.with(|w| w.take());
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("“ctrl+banana” is not a valid hotkey"), "{}", warnings[0]);
    assert_eq!(window::take_saved(), None);
    assert_eq!(window::window(), Some(dialog), "still open for a fix");
    assert_eq!(config.text(), SETTINGS_FILE, "file untouched");

    click(dialog, IDCANCEL);
    assert!(window::window().is_none());
    assert_eq!(window::take_saved(), None);
    assert_eq!(config.text(), SETTINGS_FILE);
}

#[test]
fn indicator_shows_without_taking_focus() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetWindowLongPtrW, IsWindowVisible, WS_EX_NOACTIVATE, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
    };
    let _desktop = DESKTOP.lock().unwrap_or_else(|e| e.into_inner());
    let _watchdog = Watchdog::new("indicator");
    let ui = create_ui(false).unwrap();
    let indicator = ui.indicator as HWND;
    assert!(!indicator.is_null(), "indicator window created");
    let ex_style = unsafe { GetWindowLongPtrW(indicator, GWL_EXSTYLE) } as u32;
    let wanted = WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_TOPMOST;
    assert_eq!(ex_style & wanted, wanted, "click-through, topmost, never activated");
    let Some(edit) = focused_edit() else {
        eprintln!("SKIPPED: no interactive desktop");
        return;
    };

    step("listening");
    ui.set_status(Status::Recording, "Dictum: listening…".into(), Phase::Listening(Style::Plain), false);
    ui.level(&[0.1; 480]);
    pump_for(Duration::from_millis(300));
    assert_ne!(unsafe { IsWindowVisible(indicator) }, 0, "shown");
    assert_eq!(unsafe { GetForegroundWindow() }, edit, "focus stays in the app being dictated into");

    step("hands-free, then transcribing, then done");
    ui.set_status(
        Status::RecordingPolish,
        "Dictum: listening…".into(),
        Phase::HandsFree(Style::Polish),
        false,
    );
    pump_for(Duration::from_millis(100));
    ui.set_status(
        Status::TranscribingPolish,
        "Dictum: transcribing…".into(),
        Phase::Transcribing(Style::Polish),
        true,
    );
    pump_for(Duration::from_millis(300));
    assert_ne!(unsafe { IsWindowVisible(indicator) }, 0);
    assert_eq!(unsafe { GetForegroundWindow() }, edit);
    ui.set_status(Status::Ready, "Dictum".into(), Phase::Hidden, false);
    pump_for(Duration::from_millis(100));
    assert_eq!(unsafe { IsWindowVisible(indicator) }, 0, "hidden when idle");

    step("a message on its own");
    ui.set_caption("No sound from Headset Microphone. Is it muted?", Some(Tone::Problem));
    ui.set_status(Status::Ready, "Dictum".into(), Phase::Notice, false);
    pump_for(Duration::from_millis(200));
    assert_ne!(unsafe { IsWindowVisible(indicator) }, 0, "shown");
    assert_eq!(unsafe { GetForegroundWindow() }, edit, "and the focus stays where it was");
    ui.set_caption("", None);
    ui.set_status(Status::Ready, "Dictum".into(), Phase::Hidden, false);
    pump_for(Duration::from_millis(100));
    assert_eq!(unsafe { IsWindowVisible(indicator) }, 0);
    unsafe { DestroyWindow(edit) };
}
