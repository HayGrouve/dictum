//! Wires the pieces together:
//!
//! ```text
//! keyboard hook ─Command─► controller ─Job─► worker ─Done─► output
//! (own thread)             mic + VAD          Parakeet       wait for keys up, insert text
//! ```

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, select};
use dictum_engine::model::DownloadProblem;
use dictum_engine::{Parakeet, Vad};

use crate::activity::{self, Activity, Loading, Problem};
use crate::api_key;
use crate::audio::Mic;
use crate::config::{Config, InsertMethod};
use crate::flight::Flight;
use crate::hotkey::{Action, Hotkey, Machine, Style};
use crate::notice::{self, CopyHint, Notice};
use crate::paths::Paths;
use crate::pipeline::{Dictation, Done, Preview, SessionId, SpecControl, Stopped, Worker};
use crate::platform::{self, SnapshotTicket, Target, Ui};
use crate::polish::Polisher;
use crate::ui::Cue;
use crate::watch::{Event, Watch};

#[derive(Debug)]
pub enum Command {
    Hotkey(Action),
    /// Tray menu → Copy last dictation.
    CopyLast,
    Quit,
}

/// Turns app state into the tray icon + tooltip and what is on screen.
pub struct Board {
    ui: Ui,
    state: Mutex<Activity>,
}

impl Board {
    fn update(&self, f: impl FnOnce(&mut Activity)) {
        let mut state = self.state.lock().unwrap();
        f(&mut state);
        self.show(&state);
    }

    fn notify(&self, notice: Notice) {
        self.update(|s| s.notify(notice));
    }

    /// Moves the messages on screen along; call it often.
    fn tick(&self) {
        let blocked = self.ui.blocked();
        let mut state = self.state.lock().unwrap();
        if state.tick(Instant::now(), blocked) {
            self.show(&state);
        }
    }

    fn show(&self, state: &Activity) {
        let view = state.view();
        self.ui.set_caption(&view.caption, view.tone);
        self.ui.set_status(view.status, view.tooltip, view.phase, view.fresh_wait);
    }
}

/// The last finished dictation, for when its text ended up nowhere (or in the wrong place). In
/// memory only: it is never written to disk or to the log, and gone when Dictum quits.
type LastDictation = Arc<Mutex<Option<String>>>;

pub fn run() -> Result<()> {
    let paths = Paths::new()?;
    crate::logging::init(&paths.log_file).context("failed to open the log file")?;
    let Some(_instance) = platform::single_instance() else {
        log::info!("another instance is already running");
        return Ok(());
    };
    std::panic::set_hook(Box::new(|info| log::error!("panic: {info}")));
    remove_update_leftovers();

    let first_run = !paths.config_file.exists();
    // What is wrong with the settings: for the tray, and for a message.
    let mut settings_errors: Vec<(String, String)> = Vec::new();
    let mut config = Config::load_or_create(&paths.config_file).unwrap_or_else(|e| {
        log::error!("{e:#}");
        let cause = e.root_cause();
        settings_errors.push((
            activity::settings_ignored(&e),
            format!("settings not loaded, using the defaults: {cause}"),
        ));
        Config::default()
    });
    let key_trouble = api_key::prepare(&mut config, &paths.config_file, &platform::key_store());
    let (bindings, key_problems) = config.bindings();
    for problem in &key_problems {
        log::warn!("{problem}");
        // One that works, if badly, is only worth a line in the log and in the settings window.
        if !problem.works {
            settings_errors.push((problem.short(), problem.to_string()));
        }
    }
    log::info!(
        "hotkey: {} (hands-free: {:?}, cancel: {:?})",
        bindings.hotkey,
        bindings.hands_free,
        bindings.cancel
    );
    let mut polish_error = None;
    let api_key = match &key_trouble {
        // The first polished dictation asks the store again, in the background.
        Some(trouble) if trouble.unread => Ok(api_key::Source::stored(Box::new(platform::key_store()))),
        _ => api_key::Source::known(config.polish.api_key()),
    };
    let polisher = match &bindings.polish {
        None => None,
        Some(hotkey) => match api_key {
            Ok(api_key) => {
                log::info!("polish hotkey: {hotkey} (model {})", config.polish.model);
                Some(Polisher::claude(&config.polish, &config.vocabulary, api_key))
            }
            Err(e) => {
                log::error!("polish hotkey {hotkey} inserts plain text: {e:#}");
                polish_error = Some(activity::polish_unavailable(&e));
                None
            }
        },
    };

    let ui = platform::create_ui(config.sounds)?;
    let mut activity = Activity::starting(
        bindings.hotkey.to_string(),
        bindings.polish.as_ref().map(Hotkey::to_string),
        config.indicator,
        first_run,
    );
    if let Some((short, error)) = settings_errors.first() {
        activity.fail(Problem::Settings, short.clone());
        activity.notify(notice::settings(error));
    } else if let Some(trouble) = &key_trouble {
        activity.notify(notice::settings(&trouble.text));
    }
    if let Some(error) = polish_error {
        activity.fail(Problem::Polish, error);
    }
    let board = Arc::new(Board { ui: ui.clone(), state: Mutex::new(activity) });
    board.update(|_| {});

    let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<Command>();
    let (job_tx, job_rx) = crossbeam_channel::unbounded();
    let (done_tx, done_rx) = crossbeam_channel::unbounded::<Done>();
    let spec = SpecControl::new()?;
    let ready = Arc::new(AtomicBool::new(false));
    let flight = Arc::new(Flight::default());

    // Worker: make sure the model is there, load it, then transcribe jobs forever.
    {
        let config = config.clone();
        let board = board.clone();
        let ready = ready.clone();
        let spec = spec.clone();
        let polisher = polisher.clone();
        let flight = flight.clone();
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
                        // For a failed download, also why; the log has all of it.
                        let why = e.downcast_ref::<DownloadProblem>();
                        let error = why.map_or_else(|| e.to_string(), |why| format!("{e}: {why}"));
                        let short = why.map_or("it doesn't load", |why| why.short());
                        board.update(|s| s.loading_failed(&error, short, delay));
                        std::thread::sleep(delay);
                        delay = (delay * 2).min(Duration::from_secs(300));
                    }
                }
            };
            ready.store(true, Ordering::SeqCst);
            board.update(Activity::loaded);
            Worker::new(engine, spec, config.text_options(), config.trailing_space)
                .with_polisher(polisher)
                .with_preview(preview)
                .with_flight(flight)
                .run(job_rx, done_tx);
        });
    }

    let last = LastDictation::default();
    let stopped = StoppedDictations::default();

    // Output: insert finished dictations in order.
    {
        let output = Output {
            method: config.insert_method,
            restore_clipboard: config.restore_clipboard,
            copy_hint: CopyHint { hotkey: bindings.copy_last.as_ref().map(Hotkey::to_string) },
            ui: ui.clone(),
            board: board.clone(),
            flight: flight.clone(),
            last: last.clone(),
            stopped: stopped.clone(),
        };
        spawn("output", move || {
            for done in done_rx {
                let session = done.session;
                output.deliver(done);
                // Covers the wait for the rewrite too: the indicator stays violet until now.
                output.board.update(|s| s.finished(session));
            }
        });
    }

    // Controller: mic + recording state machine.
    {
        let board = board.clone();
        let ui = ui.clone();
        let hotkeys = Hotkeys { plain: bindings.hotkey.clone(), polish: bindings.polish.clone() };
        let config = config.clone();
        let flight = flight.clone();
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
                watch: Watch::new(Instant::now()),
                dictation,
                mode: Mode::Idle,
                polisher,
                warm_at: None,
                snapshot: None,
                stopped,
                flight,
                last,
            }
            .run(cmd_rx);
        });
    }

    let machine = Machine::new(bindings.hotkey, bindings.hands_free, bindings.cancel)
        .with_polish(bindings.polish)
        .with_copy(bindings.copy_last)
        .with_flight(flight);
    let restart = platform::run(&ui, machine, cmd_tx, &paths)?;
    drop(_instance);
    if restart {
        log::info!("restarting");
        platform::relaunch();
    } else {
        log::info!("quitting");
    }
    Ok(())
}

/// What the output needs to know about a dictation that was stopped, besides its text.
struct StoppedDictation {
    session: SessionId,
    /// Its clipboard snapshot, to drop if it doesn't paste.
    snapshot: Option<SnapshotTicket>,
    /// Where its text belongs, for a polished prompt: that one takes seconds, so the user may
    /// have moved on to another window meanwhile.
    target: Option<Target>,
}

type StoppedDictations = Arc<Mutex<Vec<StoppedDictation>>>;

/// Puts finished dictations where they belong.
struct Output {
    method: InsertMethod,
    restore_clipboard: bool,
    copy_hint: CopyHint,
    ui: Ui,
    board: Arc<Board>,
    flight: Arc<Flight>,
    last: LastDictation,
    stopped: StoppedDictations,
}

impl Output {
    fn deliver(&self, done: Done) {
        let session = done.session;
        let stopped = {
            let mut stopped = self.stopped.lock().unwrap();
            stopped.iter().position(|s| s.session == session).map(|i| stopped.remove(i))
        };
        let (snapshot, target) = stopped.map_or((None, None), |s| (s.snapshot, s.target));
        if !self.insert(done, target)
            && let Some(ticket) = snapshot
        {
            // Only this dictation's: a newer one may be recording already.
            platform::discard_clipboard_snapshot(ticket);
        }
    }

    /// Returns whether an insertion was attempted.
    fn insert(&self, done: Done, target: Option<Target>) -> bool {
        let session = done.session;
        let cancelled = || {
            log::info!("dictation {session} cancelled before its text was in");
            false
        };
        let (latency, speculation) = (done.latency, done.speculation);
        let Some(text) = done.text else {
            // From here on, Esc is the app's again.
            if !self.flight.land(session) {
                return cancelled();
            }
            log::info!("nothing recognised");
            return false;
        };
        let text = match done.polish {
            None => text,
            Some(pending) => {
                let started = Instant::now();
                match pending.wait_unless(|| self.flight.is_cancelled(session)) {
                    None => return cancelled(),
                    Some(Ok(mut polished)) => {
                        log::info!(
                            "dictation {session}: polished text arrived {:.0?} after the transcript",
                            started.elapsed()
                        );
                        if text.ends_with(char::is_whitespace) {
                            polished.push(' ');
                        }
                        polished
                    }
                    Some(Err(e)) => {
                        log::warn!("dictation {session}: polish failed, inserting the plain text: {e:#}");
                        self.ui.cue(Cue::Error);
                        text
                    }
                }
            }
        };
        platform::wait_for_modifiers_released(Duration::from_millis(1500));
        // The last moment to cancel: once this succeeds, Esc goes to the app again.
        if !self.flight.land(session) {
            return cancelled();
        }
        *self.last.lock().unwrap() = Some(text.clone());
        self.ui.enable_copy_last();
        if target.is_some_and(|target| !target.is_in_front()) {
            log::warn!("dictation {session}: another window is in front now; not inserted");
            self.ui.cue(Cue::Error);
            self.board.notify(notice::other_window(&self.copy_hint));
            return false;
        }
        let started = Instant::now();
        match platform::insert_text(&self.ui, &text, self.method, self.restore_clipboard) {
            Ok(()) => log::info!(
                "inserted {} chars (text ready {latency:.0?} after release, {speculation}, insert took {:.0?})",
                text.chars().count(),
                started.elapsed()
            ),
            Err(e) => {
                log::error!("failed to insert text: {e}");
                self.ui.cue(Cue::Error);
                self.board.notify(notice::not_inserted(e.on_clipboard, &self.copy_hint));
            }
        }
        true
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
        board.update(|s| s.loading(Loading::Downloading { percent: 0, total_mb }));
        let mut last_percent = u64::MAX;
        spec.download(&dir, &AtomicBool::new(false), |done, total| {
            let percent = done * 100 / total.max(1);
            if percent != last_percent {
                last_percent = percent;
                board.update(|s| s.loading(Loading::Downloading { percent, total_mb }));
            }
        })
        .context("could not download the speech model")?;
    }
    board.update(|s| s.loading(Loading::Model));
    let started = Instant::now();
    let engine = Parakeet::load(&dir, &config.engine_options()).context("could not load the speech model")?;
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
/// A polished dictation pre-connects to the API once it has lasted this long: its hotkey can turn
/// out to be part of another shortcut (Option+E and the like).
const WARM_AFTER: Duration = crate::hotkey::SETTLED;
/// How often to look for a working (or the preferred) microphone between recordings.
const RECOVER_EVERY: Duration = Duration::from_secs(3);
const TICK: Duration = Duration::from_millis(100);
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
    /// Whether the microphone delivers, for the current recording.
    watch: Watch,
    dictation: Dictation,
    mode: Mode,
    /// Pre-connects once a polished dictation has outlived the other-shortcut window.
    polisher: Option<Arc<Polisher>>,
    warm_at: Option<Instant>,
    /// The current recording's clipboard snapshot (pasting with `restore_clipboard`).
    snapshot: Option<SnapshotTicket>,
    stopped: StoppedDictations,
    flight: Arc<Flight>,
    last: LastDictation,
}

impl Controller {
    fn run(mut self, commands: Receiver<Command>) {
        self.mic.warm_up();
        let chunks = self.mic.chunks().clone();
        let mut released_since: Option<Instant> = None;
        let mut recovered = Instant::now();
        let mut ticked = Instant::now();
        loop {
            select! {
                recv(commands) -> cmd => match cmd {
                    Ok(Command::Hotkey(action)) => self.on_action(action),
                    Ok(Command::CopyLast) => self.copy_last(),
                    Ok(Command::Quit) | Err(_) => break,
                },
                recv(chunks) -> chunk => {
                    if let Ok(chunk) = chunk
                        && self.dictation.is_recording() {
                            self.ui.level(&chunk);
                            self.watch.audio(&chunk, Instant::now());
                            if let Err(e) = self.dictation.feed(&chunk) {
                                log::error!("audio processing failed: {e:#}");
                            }
                        }
                },
                default(TICK) => {}
            }

            if ticked.elapsed() >= TICK {
                ticked = Instant::now();
                self.board.tick();
            }
            if !self.dictation.is_recording() {
                if recovered.elapsed() >= RECOVER_EVERY {
                    if self.mic.recover(Instant::now()) {
                        self.board.update(|s| s.resolved(Problem::Microphone));
                    }
                    recovered = Instant::now();
                }
                continue;
            }
            self.check_microphone();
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

    /// Tells the user about a microphone that is silent or gone while they speak.
    fn check_microphone(&mut self) {
        let Some(event) = self.watch.check(Instant::now(), self.mic.has_failed()) else { return };
        match event {
            Event::Silent => {
                log::warn!("no sound from {}", self.mic_name());
                let warning = notice::silent(&self.mic_name());
                self.board.update(|s| s.warn(Some(warning)));
            }
            Event::SoundAgain => self.board.update(|s| s.warn(None)),
            Event::Stalled => {
                log::error!("{} stopped sending audio", self.mic_name());
                // The next recording opens a microphone afresh, another one if there is one.
                self.mic.stalled(Instant::now());
                if self.mode == Mode::HandsFree {
                    // Nobody is holding a key: end it here, with what there is.
                    self.ui.cue(Cue::Error);
                    self.ui.reset_hotkey();
                    self.stop(Instant::now());
                    if self.watch.got_audio() {
                        self.board.notify(notice::microphone_lost_hands_free());
                    }
                } else {
                    let warning = if self.watch.got_audio() {
                        notice::microphone_lost()
                    } else {
                        notice::no_audio(&self.mic_name())
                    };
                    self.board.update(|s| s.warn(Some(warning)));
                }
            }
        }
    }

    fn mic_name(&self) -> String {
        self.mic.device_name().unwrap_or("the microphone").to_string()
    }

    /// Puts the last dictation on the clipboard, off this thread: another app may be holding it.
    fn copy_last(&self) {
        let Some(text) = self.last.lock().unwrap().clone() else {
            self.board.notify(notice::nothing_to_copy());
            return;
        };
        let (ui, board) = (self.ui.clone(), self.board.clone());
        spawn("copy last", move || {
            board.notify(match platform::copy_text(&ui, &text) {
                Ok(()) => {
                    log::info!("copied the last dictation");
                    notice::copied()
                }
                Err(e) => {
                    log::error!("could not copy the last dictation: {e:#}");
                    ui.cue(Cue::Error);
                    notice::not_copied()
                }
            });
        });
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
            // The keys pressed became the other hotkey: same recording, other style.
            Action::Start(style) if self.dictation.is_recording() => {
                self.style = style;
                self.dictation.set_style(style);
                let shown = self.shown_style();
                self.board.update(|s| s.restyled(shown));
                if style == Style::Polish {
                    self.warm_at.get_or_insert_with(|| Instant::now() + WARM_AFTER);
                } else {
                    self.warm_at = None;
                }
                log::debug!("switched to {style:?}");
            }
            Action::Start(style) => self.start(style),
            Action::LockHandsFree => {
                if self.dictation.is_recording() {
                    self.mode = Mode::HandsFree;
                    self.board.update(Activity::locked_hands_free);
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
            Action::CancelPending => {
                self.board.update(|s| s.drop_pending(|session| self.flight.is_cancelled(session)));
                self.ui.cue(Cue::Cancel);
                log::info!("cancelled the text on its way");
            }
            Action::CopyLast => {
                // `ctrl+win+c` starts out as the hotkey `ctrl+win`: that wasn't a dictation.
                if matches!(self.mode, Mode::Holding { .. }) {
                    self.discard();
                }
                self.copy_last();
            }
        }
    }

    fn start(&mut self, style: Style) {
        if !self.ready.load(Ordering::SeqCst) {
            self.ui.cue(Cue::Error);
            self.board.update(Activity::pressed_too_early);
            log::warn!("dictation requested before the speech model is ready");
            return;
        }
        match self.mic.start(Instant::now()) {
            Ok(rate) => {
                self.style = style;
                self.dictation.start(rate, style);
                log::debug!("recording started with {} ({style:?})", self.hotkey());
                self.mode = Mode::Holding { since: Instant::now() };
                self.watch = Watch::new(Instant::now());
                self.warm_at = (style == Style::Polish).then(|| Instant::now() + WARM_AFTER);
                let shown = self.shown_style();
                let session = self.dictation.session();
                self.board.update(|s| s.started(session, shown));
                self.ui.cue(Cue::Start);
                let restores =
                    self.config.insert_method == InsertMethod::Paste && self.config.restore_clipboard;
                self.snapshot = restores.then(|| platform::snapshot_clipboard(&self.ui));
            }
            Err(e) => {
                log::error!("cannot record: {e:#}");
                self.ui.reset_hotkey();
                self.ui.cue(Cue::Error);
                self.board.update(|s| {
                    s.fail(Problem::Microphone, activity::microphone_unavailable(&e));
                    s.notify(notice::no_microphone(&e.to_string()));
                });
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
        let session = self.dictation.session();
        // First of all, so that an Esc from now on is about this dictation.
        self.flight.takes_off(session);
        self.mic.stop(self.watch.got_audio(), Instant::now());
        // Audio captured right before the release is still in the channel.
        while let Ok(chunk) = self.mic.chunks().try_recv() {
            self.watch.audio(&chunk, Instant::now());
            let _ = self.dictation.feed(&chunk);
        }
        let recorded = self.dictation.recorded();
        let kind = if self.style == Style::Polish { " for a polished prompt" } else { "" };
        self.mode = Mode::Idle;
        self.warm_at = None;
        // Every successful stop sends the worker exactly one `Finish`, and the output thread
        // takes these entries off when that result is done. A short dictation can come back
        // before `dictation.stop` even returns, so they go in first: added afterwards they could
        // be looked for before they were there, leaving the indicator waiting for ever. A failed
        // stop sends nothing, so they come off again.
        let shown = self.shown_style();
        let target = (shown == Style::Polish).then(platform::front_window);
        let snapshot = self.snapshot.take();
        self.stopped.lock().unwrap().push(StoppedDictation { session, snapshot, target });
        self.board.update(|s| s.stopped(shown));
        match self.dictation.stop(released) {
            Ok(Stopped::Pending(_)) => {
                self.ui.cue(Cue::Stop);
                log::info!("recorded {:.1}s{kind}", recorded.as_secs_f64());
            }
            Ok(Stopped::NoSpeech) => {
                self.ui.cue(Cue::Cancel);
                log::info!("recorded {:.1}s{kind} without speech", recorded.as_secs_f64());
                let name = self.mic_name();
                if !self.watch.got_audio() {
                    self.board.notify(notice::had_no_audio(&name));
                } else if self.watch.was_silent(Instant::now()) {
                    self.board.notify(notice::was_silent(&name));
                }
            }
            Err(e) => {
                self.flight.land(session);
                self.stopped.lock().unwrap().retain(|s| s.session != session);
                self.board.update(|s| s.finished(session));
                if let Some(ticket) = snapshot {
                    platform::discard_clipboard_snapshot(ticket);
                }
                self.ui.cue(Cue::Error);
                log::error!("failed to finish recording: {e:#}");
            }
        }
        if let Some(name) = self.mic.device_name() {
            log::debug!("microphone was {name}");
        }
    }

    fn discard(&mut self) {
        self.mic.stop(self.watch.got_audio(), Instant::now());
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
