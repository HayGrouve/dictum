//! Wires the pieces together:
//!
//! ```text
//! keyboard hook ─Command─► controller ─Job─► worker ─Done─► output
//! (main thread)            mic + VAD          Parakeet       wait for keys up, insert text
//! ```

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, select};
use dictum_engine::{Parakeet, Vad};

use crate::activity::{self, Activity};
use crate::audio::Mic;
use crate::config::{Config, InsertMethod};
use crate::hotkey::{Action, Hotkey, Style};
use crate::paths::Paths;
use crate::pipeline::{Dictation, Done, Preview, SessionId, SpecControl, Stopped, Worker};
use crate::platform::{self, SnapshotTicket, Ui};
use crate::polish::{Pending, Polisher};
use crate::ui::Cue;

#[derive(Debug)]
pub enum Command {
    Hotkey(Action),
    Quit,
}

/// Turns app state into the tray icon + tooltip and the indicator.
pub struct Board {
    ui: Ui,
    hotkey: String,
    state: Mutex<Activity>,
}

impl Board {
    fn update(&self, f: impl FnOnce(&mut Activity)) {
        let mut state = self.state.lock().unwrap();
        f(&mut state);
        let view = state.view(&self.hotkey);
        self.ui.set_caption(&view.caption);
        self.ui.set_status(view.status, view.tooltip, view.phase, view.fresh_wait);
    }
}

pub fn run() -> Result<()> {
    let paths = Paths::new()?;
    crate::logging::init(&paths.log_file).context("failed to open the log file")?;
    let Some(_instance) = platform::single_instance() else {
        log::info!("another instance is already running");
        return Ok(());
    };
    std::panic::set_hook(Box::new(|info| log::error!("panic: {info}")));
    remove_update_leftovers();

    let (config, config_error) = match Config::load_or_create(&paths.config_file) {
        Ok(c) => (c, None),
        Err(e) => {
            log::error!("{e:#}");
            (Config::default(), Some(format!("settings error, using defaults ({e})")))
        }
    };
    let (bindings, key_problems) = config.bindings();
    for problem in &key_problems {
        log::warn!("{problem}");
    }
    let config_error =
        config_error.or_else(|| key_problems.first().map(|problem| format!("settings: {problem}")));
    log::info!(
        "hotkey: {} (hands-free: {:?}, cancel: {:?})",
        bindings.hotkey,
        bindings.hands_free,
        bindings.cancel
    );
    let mut polish_error = None;
    let polisher = match &bindings.polish {
        None => None,
        Some(hotkey) => match Polisher::from_config(&config.polish, &config.vocabulary) {
            Ok(polisher) => {
                log::info!("polish hotkey: {hotkey} (model {})", config.polish.model);
                Some(polisher)
            }
            Err(e) => {
                log::error!("polish hotkey {hotkey} inserts plain text: {e:#}");
                polish_error = Some(format!("polish unavailable ({e})"));
                None
            }
        },
    };

    let ui = platform::create_ui(config.sounds, config.indicator)?;
    let board = Arc::new(Board {
        ui: ui.clone(),
        hotkey: match &bindings.polish {
            Some(polish) => format!("{} (or {polish} for a polished prompt)", bindings.hotkey),
            None => bindings.hotkey.to_string(),
        },
        state: Mutex::new(Activity::starting(config_error.or(polish_error))),
    });
    board.update(|_| {});

    let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<Command>();
    let (job_tx, job_rx) = crossbeam_channel::unbounded();
    let (done_tx, done_rx) = crossbeam_channel::unbounded::<Done>();
    let spec = SpecControl::new()?;
    let ready = Arc::new(AtomicBool::new(false));

    // Worker: make sure the model is there, load it, then transcribe jobs forever.
    {
        let config = config.clone();
        let board = board.clone();
        let ready = ready.clone();
        let spec = spec.clone();
        let polisher = polisher.clone();
        let models_dir = config.model_dir.clone().unwrap_or(paths.models_dir.clone());
        let preview: Option<Preview> = (config.indicator && config.live_preview).then(|| {
            let board = board.clone();
            Box::new(move |session, text: &str| board.update(|s| s.previewed(session, text))) as Preview
        });
        spawn("worker", move || {
            // Retry with backoff: the first run may happen offline or on a flaky connection.
            let mut delay = Duration::from_secs(15);
            let engine = loop {
                match load_engine(&config, &models_dir, &board) {
                    Ok(engine) => break engine,
                    Err(e) => {
                        log::error!("{e:#}; retrying in {}s", delay.as_secs());
                        board.update(|s| {
                            s.loading = None;
                            s.error = Some(format!("{e}; retrying in {}s", delay.as_secs()));
                        });
                        std::thread::sleep(delay);
                        delay = (delay * 2).min(Duration::from_secs(300));
                        board.update(|s| s.error = None);
                    }
                }
            };
            ready.store(true, Ordering::SeqCst);
            board.update(|s| s.loading = None);
            Worker::new(engine, spec, config.text_options(), config.trailing_space)
                .with_polisher(polisher)
                .with_preview(preview)
                .run(job_rx, done_tx);
        });
    }

    let snapshot_owner = SnapshotOwner::default();

    // Output: insert finished dictations in order.
    {
        let config = config.clone();
        let board = board.clone();
        let ui = ui.clone();
        let snapshot_owner = snapshot_owner.clone();
        spawn("output", move || {
            for done in done_rx {
                let text = match (done.text, done.polish) {
                    (Some(plain), Some(pending)) => {
                        Some(polished_or_plain(done.session, plain, pending, &ui))
                    }
                    (text, _) => text,
                };
                if let Some(text) = text {
                    platform::wait_for_modifiers_released(Duration::from_millis(1500));
                    let started = Instant::now();
                    match platform::insert_text(&ui, &text, config.insert_method, config.restore_clipboard) {
                        Ok(()) => log::info!(
                            "inserted {} chars (text ready {:.0?} after release, {}, insert took {:.0?})",
                            text.chars().count(),
                            done.latency,
                            done.speculation,
                            started.elapsed()
                        ),
                        Err(e) => {
                            log::error!("failed to insert text: {e:#}");
                            ui.cue(Cue::Error);
                        }
                    }
                } else {
                    log::info!("nothing recognised");
                    // Only this dictation's snapshot: a newer one may be recording already.
                    let owner = *snapshot_owner.lock().unwrap();
                    if let Some((session, ticket)) = owner
                        && session == done.session
                    {
                        platform::discard_clipboard_snapshot(ticket);
                    }
                }
                // Covers the wait for the rewrite too: the indicator stays violet until now.
                board.update(Activity::finished);
            }
        });
    }

    // Controller: mic + recording state machine.
    {
        let board = board.clone();
        let ui = ui.clone();
        let hotkeys = Hotkeys { plain: bindings.hotkey.clone(), polish: bindings.polish.clone() };
        let config = config.clone();
        spawn("controller", move || {
            let vad = match Vad::new() {
                Ok(vad) => Some(vad),
                Err(e) => {
                    log::error!("VAD unavailable, recordings won't be trimmed: {e:#}");
                    None
                }
            };
            let dictation = Dictation::new(job_tx, spec, vad);
            let mic = Mic::new(&config.microphone);
            Controller {
                config,
                hotkeys,
                style: Style::Plain,
                ui,
                board,
                ready,
                mic,
                dictation,
                mode: Mode::Idle,
                polisher,
                warm_at: None,
                snapshot: None,
                snapshot_owner,
            }
            .run(cmd_rx);
        });
    }

    let restart = platform::run(&ui, bindings, cmd_tx, &paths)?;
    drop(_instance);
    if restart {
        log::info!("restarting");
        platform::relaunch();
    } else {
        log::info!("quitting");
    }
    Ok(())
}

/// The rewrite if it arrives in time, otherwise the plain text.
fn polished_or_plain(session: SessionId, plain: String, pending: Pending, ui: &Ui) -> String {
    let started = Instant::now();
    match pending.wait() {
        Ok(mut polished) => {
            log::info!(
                "dictation {session}: polished text arrived {:.0?} after the transcript",
                started.elapsed()
            );
            if plain.ends_with(char::is_whitespace) {
                polished.push(' ');
            }
            polished
        }
        Err(e) => {
            log::warn!("dictation {session}: polish failed, inserting the plain text: {e:#}");
            ui.cue(Cue::Error);
            plain
        }
    }
}

/// The previous version's files can stay locked for a moment after an update restart.
fn remove_update_leftovers() {
    let Some(target) = crate::update::install_target() else { return };
    spawn("cleanup", move || {
        for _ in 0..30 {
            if crate::update::remove_leftovers(&target) == 0 {
                return;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        log::warn!("could not remove what the last update left at {}", target.display());
    });
}

/// Starts a named thread (the app's own, and the platform code's helpers).
pub(crate) fn spawn(name: &str, f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new().name(name.into()).spawn(f).expect("failed to spawn thread");
}

fn load_engine(config: &Config, models_dir: &std::path::Path, board: &Board) -> Result<Parakeet> {
    let spec = config.model.spec();
    let dir = spec.dir_in(models_dir);
    if !spec.is_installed(&dir) {
        log::info!("downloading speech model to {}", dir.display());
        let total_mb = spec.total_size() / 1_000_000;
        let mut last_percent = u64::MAX;
        spec.download(&dir, &AtomicBool::new(false), |done, total| {
            let percent = done * 100 / total.max(1);
            if percent != last_percent {
                last_percent = percent;
                board.update(|s| {
                    s.loading = Some(format!("downloading speech model ({percent}% of {total_mb} MB)…"))
                });
            }
        })
        .context("could not download the speech model")?;
    }
    board.update(|s| s.loading = Some("loading speech model…".into()));
    let started = Instant::now();
    let engine = Parakeet::load(&dir, &config.engine_options())?;
    log::info!("speech model ready in {:.2?}", started.elapsed());
    Ok(engine)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Idle,
    Holding { since: Instant },
    HandsFree,
}

/// Taps shorter than this are treated as accidental.
const MIN_HOLD: Duration = Duration::from_millis(250);
/// A polished dictation pre-connects to the API once it has lasted this long: past the 300 ms in
/// which the hotkey can still turn out to be part of another shortcut (Option+E and the like).
const WARM_AFTER: Duration = Duration::from_millis(350);
/// Hotkey physically up this long without a release event from the hook: stop anyway.
const MISSED_RELEASE: Duration = Duration::from_millis(500);

struct Hotkeys {
    plain: Hotkey,
    polish: Option<Hotkey>,
}

struct Controller {
    config: Config,
    hotkeys: Hotkeys,
    /// Style of the current (or last) recording.
    style: Style,
    ui: Ui,
    board: Arc<Board>,
    ready: Arc<AtomicBool>,
    mic: Mic,
    dictation: Dictation,
    mode: Mode,
    /// Pre-connects once a polished dictation has outlived the other-shortcut window.
    polisher: Option<Arc<Polisher>>,
    warm_at: Option<Instant>,
    /// The current recording's clipboard snapshot (pasting with `restore_clipboard`).
    snapshot: Option<SnapshotTicket>,
    snapshot_owner: SnapshotOwner,
}

/// The stopped dictation the clipboard snapshot was taken for, so the output thread can drop it
/// if that dictation recognises nothing.
type SnapshotOwner = Arc<Mutex<Option<(SessionId, SnapshotTicket)>>>;

impl Controller {
    fn run(mut self, commands: Receiver<Command>) {
        self.mic.warm_up();
        let chunks = self.mic.chunks().clone();
        let mut released_since: Option<Instant> = None;
        loop {
            select! {
                recv(commands) -> cmd => match cmd {
                    Ok(Command::Hotkey(action)) => self.on_action(action),
                    Ok(Command::Quit) | Err(_) => break,
                },
                recv(chunks) -> chunk => {
                    if let Ok(chunk) = chunk
                        && self.dictation.is_recording() {
                            self.ui.level(&chunk);
                            if let Err(e) = self.dictation.feed(&chunk) {
                                log::error!("audio processing failed: {e:#}");
                            }
                        }
                },
                default(Duration::from_millis(100)) => {}
            }

            if !self.dictation.is_recording() {
                continue;
            }
            if let Some(at) = self.warm_at
                && Instant::now() >= at
            {
                if self.style == Style::Polish {
                    if let Some(polisher) = &self.polisher {
                        polisher.warm();
                    }
                    // Keep the pooled connection alive across long dictations without pauses;
                    // `Polisher::warm` is a no-op if a rewrite already ran recently.
                    self.warm_at = Some(Instant::now() + crate::polish::WARM_INTERVAL);
                } else {
                    self.warm_at = None;
                }
            }
            // Safety net: a missed key-up must not leave the mic on forever. Normal releases
            // arrive from the hook within milliseconds, long before this fires.
            if matches!(self.mode, Mode::Holding { .. }) && !platform::hotkey_held(self.hotkey()) {
                let since = *released_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= MISSED_RELEASE {
                    log::warn!("hotkey {} no longer held but no release seen; stopping", self.hotkey());
                    released_since = None;
                    self.ui.reset_hotkey();
                    // Released (at the latest) when first seen up: latency counts from there.
                    self.stop(since);
                }
            } else {
                released_since = None;
            }
            if self.dictation.recorded().as_secs() >= u64::from(self.config.max_recording_secs) {
                log::warn!("maximum recording length reached");
                self.ui.reset_hotkey();
                self.on_action(Action::Stop);
            }
        }
    }

    /// What the current recording's text will become, as the tray and the indicator show it.
    fn shown_style(&self) -> Style {
        activity::shown(self.style, self.polisher.is_some())
    }

    /// The hotkey that started the current recording.
    fn hotkey(&self) -> &Hotkey {
        match (self.style, &self.hotkeys.polish) {
            (Style::Polish, Some(polish)) => polish,
            _ => &self.hotkeys.plain,
        }
    }

    fn on_action(&mut self, action: Action) {
        match action {
            // A longer hotkey completed right after the start: same recording, other style.
            Action::Start(style) if self.dictation.is_recording() => {
                self.style = style;
                self.dictation.set_style(style);
                let shown = self.shown_style();
                self.board.update(|s| s.recording = Some(shown));
                if style == Style::Polish {
                    self.warm_at.get_or_insert_with(|| Instant::now() + WARM_AFTER);
                }
                log::debug!("switched to {style:?}");
            }
            Action::Start(style) => self.start(style),
            Action::LockHandsFree => {
                if self.dictation.is_recording() {
                    self.mode = Mode::HandsFree;
                    self.board.update(|s| s.hands_free = true);
                    self.ui.cue(Cue::Lock);
                }
            }
            Action::Stop => self.stop(Instant::now()),
            Action::Cancel => {
                if self.dictation.is_recording() {
                    self.discard();
                    self.ui.cue(Cue::Cancel);
                    log::info!("recording cancelled");
                }
            }
            Action::Abort => {
                if self.dictation.is_recording() {
                    self.discard();
                    log::debug!("hotkey was part of another shortcut");
                }
            }
            // Handled once the app keeps the last dictation.
            Action::CancelPending | Action::CopyLast => {}
        }
    }

    fn start(&mut self, style: Style) {
        if !self.ready.load(Ordering::SeqCst) {
            self.ui.cue(Cue::Error);
            log::warn!("dictation requested before the speech model is ready");
            return;
        }
        match self.mic.start() {
            Ok(rate) => {
                self.style = style;
                self.dictation.start(rate, style);
                log::debug!("recording started with {} ({style:?})", self.hotkey());
                self.mode = Mode::Holding { since: Instant::now() };
                self.warm_at = (style == Style::Polish).then(|| Instant::now() + WARM_AFTER);
                let shown = self.shown_style();
                let session = self.dictation.session();
                self.board.update(|s| {
                    s.recording = Some(shown);
                    s.session = session;
                });
                self.ui.cue(Cue::Start);
                let restores =
                    self.config.insert_method == InsertMethod::Paste && self.config.restore_clipboard;
                self.snapshot = restores.then(|| platform::snapshot_clipboard(&self.ui));
            }
            Err(e) => {
                log::error!("cannot record: {e:#}");
                self.ui.reset_hotkey();
                self.ui.cue(Cue::Error);
                self.board.update(|s| s.error = Some(format!("microphone unavailable ({e})")));
            }
        }
    }

    /// Ends the recording; the hotkey was released at `released`.
    fn stop(&mut self, released: Instant) {
        if !self.dictation.is_recording() {
            return;
        }
        if let Mode::Holding { since } = self.mode
            && since.elapsed() < MIN_HOLD
        {
            self.discard();
            return;
        }
        self.mic.stop();
        // Audio captured right before the release is still in the channel.
        while let Ok(chunk) = self.mic.chunks().try_recv() {
            let _ = self.dictation.feed(&chunk);
        }
        let recorded = self.dictation.recorded();
        let kind = if self.style == Style::Polish { " for a polished prompt" } else { "" };
        self.mode = Mode::Idle;
        self.warm_at = None;
        // Every successful stop sends the worker exactly one `Finish`, and the output thread
        // takes the pending entry off when that result is done. A short dictation can come back
        // before `dictation.stop` even returns, so the entry goes in first: added afterwards it
        // could be taken off before it was there, leaving the indicator waiting for ever. A
        // failed stop sends nothing, so its entry comes off again; it is still the last one, as
        // only this thread adds entries.
        let shown = self.shown_style();
        self.board.update(|s| {
            s.error = None;
            s.stopped(shown);
        });
        let stopped = self.dictation.stop(released);
        if stopped.is_err() {
            self.board.update(Activity::unqueue_last);
        }
        match stopped {
            Ok(Stopped::Pending(session)) => {
                if let Some(ticket) = self.snapshot.take() {
                    *self.snapshot_owner.lock().unwrap() = Some((session, ticket));
                }
                self.ui.cue(Cue::Stop);
                log::info!("recorded {:.1}s{kind}", recorded.as_secs_f64());
            }
            Ok(Stopped::NoSpeech) => {
                self.discard_snapshot();
                self.ui.cue(Cue::Cancel);
                log::info!("recorded {:.1}s{kind} without speech", recorded.as_secs_f64());
            }
            Err(e) => {
                self.discard_snapshot();
                self.ui.cue(Cue::Error);
                log::error!("failed to finish recording: {e:#}");
            }
        }
        if let Some(name) = self.mic.device_name() {
            log::debug!("microphone was {name}");
        }
    }

    fn discard(&mut self) {
        self.mic.stop();
        self.dictation.cancel();
        self.discard_snapshot();
        self.mode = Mode::Idle;
        self.warm_at = None;
        self.board.update(Activity::discarded);
    }

    /// The current recording won't paste: drop its clipboard snapshot.
    fn discard_snapshot(&mut self) {
        if let Some(ticket) = self.snapshot.take() {
            platform::discard_clipboard_snapshot(ticket);
        }
    }
}
