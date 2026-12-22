//! What the tray and the indicator show, from what the app is doing (the app's `Board` keeps an
//! [`Activity`] and shows its [`Activity::view`]).

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use crate::config::Mistake;
use crate::hotkey::Style;
use crate::indicator::Phase;
use crate::notice::{self, Notice, Tone};
use crate::pipeline::SessionId;
use crate::ui::Status;

/// What a dictation's text will become, as the tray and the indicator show it: the polish
/// hotkey without a working polisher (no API key, say) inserts plain text, and they say so.
pub fn shown(style: Style, polishes: bool) -> Style {
    match style {
        Style::Polish if polishes => Style::Polish,
        _ => Style::Plain,
    }
}

/// What the tray says when the settings file can't be used; the message on screen says more.
pub fn settings_ignored(error: &anyhow::Error) -> String {
    match error.downcast_ref::<Mistake>() {
        Some(mistake) => format!("settings ignored: {}", mistake.short()),
        None => "settings ignored: the file can't be opened".into(),
    }
}

pub fn polish_unavailable(error: &anyhow::Error) -> String {
    format!("polish unavailable ({error})")
}

pub fn microphone_unavailable(error: &anyhow::Error) -> String {
    format!("microphone unavailable ({error})")
}

/// What the speech model is still busy with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Loading {
    Downloading { percent: u64, total_mb: u64 },
    Model,
}

impl Loading {
    fn text(self) -> String {
        match self {
            Self::Downloading { percent, total_mb } => {
                format!("downloading the speech model: {percent}% of {total_mb} MB")
            }
            Self::Model => "loading the speech model…".into(),
        }
    }
}

/// What an error is about, the most pressing first. Each kind is cleared by what resolves it, and
/// only by that.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Problem {
    /// No speech model: until it is loaded after all.
    Model,
    /// The microphone can't be used: until a recording starts.
    Microphone,
    /// The settings file: until Dictum starts again with other settings.
    Settings,
    /// The polish hotkey inserts plain text: likewise.
    Polish,
}

/// What the app is doing, as far as the tray and the indicator tell. A style here is what the
/// text will become: `Polish` only if it will really be polished (the polish hotkey with a
/// working polisher), so the indicator never promises a rewrite that won't happen.
#[derive(Debug, Default)]
pub struct Activity {
    /// The dictation hotkey, and the one for polished prompts.
    hotkey: String,
    polish_hotkey: Option<String>,
    /// Whether dictations show on screen (the `indicator` setting). Messages always do.
    indicator: bool,
    loading: Option<Loading>,
    /// Say when Dictum is ready: on the first run, or when somebody tried too early.
    announce_ready: bool,
    /// As the tray shows them, so in few words.
    errors: BTreeMap<Problem, String>,
    /// The model's error in full, for a message.
    model_error: String,
    /// The recording under way.
    recording: Option<Style>,
    /// The session of the recording under way (or of the last one).
    session: SessionId,
    hands_free: bool,
    /// Something wrong with the recording under way, shown in place of its caption.
    warning: Option<String>,
    /// Stopped dictations whose text is not inserted yet, in order: the first is the one being
    /// finished (transcribed, polished, inserted).
    pending: VecDeque<(SessionId, Style)>,
    /// The first pending dictation is the recording that just ended, with nothing before it.
    fresh: bool,
    /// The latest text so far of each dictation that is recording or pending.
    previews: Vec<(SessionId, String)>,
    /// The message to show once no dictation is on screen, and since when it has been visible.
    notice: Option<(Notice, Option<Instant>)>,
}

/// What [`Activity::view`] shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    pub status: Status,
    pub tooltip: String,
    pub phase: Phase,
    /// The wait shown is for the recording that just ended (see `indicator::Timeline::set`).
    pub fresh_wait: bool,
    /// The text so far of the dictation the indicator shows, or the message; empty for none.
    pub caption: String,
    /// The caption is a message, not what was dictated.
    pub tone: Option<Tone>,
}

impl Activity {
    /// Starting up. `first_run`: tell the user when they can begin, and how.
    pub fn starting(hotkey: String, polish_hotkey: Option<String>, indicator: bool, first_run: bool) -> Self {
        Self {
            hotkey,
            polish_hotkey,
            indicator,
            loading: Some(Loading::Model),
            announce_ready: first_run,
            ..Default::default()
        }
    }

    pub fn loading(&mut self, what: Loading) {
        self.loading = Some(what);
        self.errors.remove(&Problem::Model);
        if matches!(what, Loading::Downloading { .. }) {
            self.announce_ready = true;
        }
    }

    /// Getting the model failed; it is tried again in `retry`. `short`: the error in a few words.
    pub fn loading_failed(&mut self, error: &str, short: &str, retry: Duration) {
        self.loading = None;
        self.fail(
            Problem::Model,
            format!("no speech model ({short}); trying again in {} s", retry.as_secs()),
        );
        self.model_error = format!("{error}. Trying again in {} s", retry.as_secs());
        self.notify(notice::model_failed(&self.model_error));
        self.announce_ready = true;
    }

    pub fn loaded(&mut self) {
        self.loading = None;
        self.errors.remove(&Problem::Model);
    }

    /// The hotkey was pressed before the model was there.
    pub fn pressed_too_early(&mut self) {
        // With this, the loading message shows (it always does while downloading).
        self.announce_ready = true;
        if self.errors.contains_key(&Problem::Model) {
            self.notify(notice::model_failed(&self.model_error));
        }
    }

    /// Shows `error` in the tray until its kind is resolved.
    pub fn fail(&mut self, problem: Problem, error: String) {
        self.errors.insert(problem, error);
    }

    pub fn resolved(&mut self, problem: Problem) {
        self.errors.remove(&problem);
    }

    /// Shows a message on screen, in place of an earlier one, as soon as no dictation is there.
    pub fn notify(&mut self, notice: Notice) {
        self.notice = Some((notice, None));
    }

    /// A recording started.
    pub fn started(&mut self, session: SessionId, style: Style) {
        self.recording = Some(style);
        self.session = session;
        self.hands_free = false;
        self.warning = None;
        self.announce_ready = false;
        self.errors.remove(&Problem::Microphone);
        // One that has been seen is done with; one that hasn't waits for its turn.
        self.notice.take_if(|(_, since)| since.is_some());
    }

    /// The recording's text will become something else after all.
    pub fn restyled(&mut self, style: Style) {
        if self.recording.is_some() {
            self.recording = Some(style);
        }
    }

    pub fn locked_hands_free(&mut self) {
        self.hands_free = self.recording.is_some();
    }

    /// Warns about the recording under way (`None`: all is well again).
    pub fn warn(&mut self, warning: Option<String>) {
        self.warning = warning.filter(|_| self.recording.is_some());
    }

    /// The recording ended and its text is on its way.
    pub fn stopped(&mut self, style: Style) {
        self.end_recording();
        self.pending.push_back((self.session, style));
        self.fresh = self.pending.len() == 1;
    }

    /// The recording ended without anything to insert (cancelled, too short).
    pub fn discarded(&mut self) {
        self.end_recording();
        self.fresh = false;
        self.forget_previews();
    }

    fn end_recording(&mut self) {
        self.recording = None;
        self.hands_free = false;
        self.warning = None;
    }

    /// The dictation is over: its text is in, or there won't be any.
    pub fn finished(&mut self, session: SessionId) {
        self.drop_pending(|s| s == session);
    }

    /// Takes the dictations `over` says are over off the list.
    pub fn drop_pending(&mut self, over: impl Fn(SessionId) -> bool) {
        self.pending.retain(|&(session, _)| !over(session));
        self.fresh = false;
        self.forget_previews();
    }

    /// A dictation's text so far; ignored once it is neither recording nor pending.
    pub fn previewed(&mut self, session: SessionId, text: &str) {
        if !self.is_live(session) {
            return;
        }
        match self.previews.iter_mut().find(|(s, _)| *s == session) {
            Some((_, preview)) => text.clone_into(preview),
            None => self.previews.push((session, text.to_owned())),
        }
    }

    fn is_live(&self, session: SessionId) -> bool {
        (self.recording.is_some() && session == self.session)
            || self.pending.iter().any(|&(s, _)| s == session)
    }

    /// Drops the previews of dictations that are over.
    fn forget_previews(&mut self) {
        let previews = std::mem::take(&mut self.previews);
        self.previews = previews.into_iter().filter(|&(session, _)| self.is_live(session)).collect();
    }

    /// Nothing about a dictation is on screen, so a message can be.
    fn has_room_for_notice(&self) -> bool {
        self.warning.is_none() && !(self.indicator && (self.recording.is_some() || !self.pending.is_empty()))
    }

    /// Moves the messages along: call it often. `blocked`: the hotkey can't work yet (macOS
    /// hasn't allowed it), so Dictum isn't ready whatever the model says. Returns whether what
    /// is shown may have changed.
    pub fn tick(&mut self, now: Instant, blocked: bool) -> bool {
        if !self.has_room_for_notice() {
            return false;
        }
        match &mut self.notice {
            Some((notice, Some(since))) if now.saturating_duration_since(*since) >= notice.stays => {
                self.notice = None;
                true
            }
            Some((_, since @ None)) => {
                *since = Some(now);
                true
            }
            Some(_) => false,
            None => {
                let ready = self.loading.is_none() && !self.errors.contains_key(&Problem::Model);
                let announce = self.announce_ready && ready && !blocked;
                if announce {
                    self.announce_ready = false;
                    self.notice = Some((notice::ready(&self.hotkey), Some(now)));
                }
                announce
            }
        }
    }

    /// The message on screen when no dictation is.
    fn message(&self) -> Option<(Tone, String)> {
        if let Some(warning) = &self.warning {
            return Some((Tone::Problem, warning.clone()));
        }
        if let Some((notice, _)) = &self.notice {
            return Some((notice.tone, notice.text.clone()));
        }
        let loading = self.loading.filter(|_| self.announce_ready)?;
        Some((Tone::Info, notice::capitalised(&loading.text())))
    }

    /// The tray icon, its tooltip and what is on screen. A recording outranks waiting for an
    /// earlier one's text, and either outranks messages.
    pub fn view(&self) -> View {
        let dictating = match (self.recording, self.pending.front()) {
            (Some(style), _) if self.hands_free => Some((Phase::HandsFree(style), self.session)),
            (Some(style), _) => Some((Phase::Listening(style), self.session)),
            (None, Some(&(session, style))) => Some((Phase::Transcribing(style), session)),
            (None, None) => None,
        };
        let (phase, caption, tone) = match dictating.filter(|_| self.indicator) {
            Some((phase, session)) => {
                let preview = self.previews.iter().find(|(s, _)| *s == session).map(|(_, text)| text);
                let tone = self.warning.as_ref().map(|_| Tone::Problem);
                (phase, self.warning.as_ref().or(preview).cloned().unwrap_or_default(), tone)
            }
            None => match self.message() {
                Some((tone, text)) => (Phase::Notice, text, Some(tone)),
                None => (Phase::Hidden, String::new(), None),
            },
        };
        let (status, tooltip) = self.tray(dictating.map(|(phase, _)| phase));
        let tooltip = fitting(tooltip);
        View { status, tooltip, phase, fresh_wait: self.fresh, caption, tone }
    }

    fn tray(&self, dictating: Option<Phase>) -> (Status, String) {
        let polished = |style| if style == Style::Polish { " (polished prompt)" } else { "" };
        let by_style = |style, plain, polish| if style == Style::Polish { polish } else { plain };
        match dictating {
            Some(Phase::Listening(style) | Phase::HandsFree(style)) => {
                let status = by_style(style, Status::Recording, Status::RecordingPolish);
                return (status, format!("Dictum: listening{}…", polished(style)));
            }
            Some(Phase::Transcribing(style)) => {
                let status = by_style(style, Status::Transcribing, Status::TranscribingPolish);
                return (status, format!("Dictum: transcribing{}…", polished(style)));
            }
            _ => {}
        }
        if let Some(error) = self.errors.values().next() {
            return (Status::Error, format!("Dictum: {error}"));
        }
        if let Some(loading) = self.loading {
            return (Status::Loading, format!("Dictum: {}", loading.text()));
        }
        let polish = match &self.polish_hotkey {
            Some(polish) => format!(" (or {polish} for a polished prompt)"),
            None => String::new(),
        };
        (Status::Ready, format!("Dictum: hold {}{polish} to dictate", self.hotkey))
    }
}

/// Windows has room for this many UTF-16 units in a tray icon's tooltip, and cuts off the rest.
const TOOLTIP_MAX: usize = 127;

/// The texts are written to fit; this is for what they quote (a driver's error, say).
fn fitting(mut text: String) -> String {
    if text.encode_utf16().count() > TOOLTIP_MAX {
        while text.encode_utf16().count() >= TOOLTIP_MAX {
            text.pop();
        }
        text.truncate(text.trim_end().len());
        text.push('…');
    }
    text
}

#[cfg(test)]
mod tests {
    use dictum_engine::model::DownloadProblem;

    use super::*;
    use crate::config::Config;

    const PLAIN: Style = Style::Plain;
    const POLISH: Style = Style::Polish;

    /// Loaded and idle, with the indicator on.
    fn idle() -> Activity {
        let mut activity = Activity::starting("fn".into(), None, true, false);
        activity.loaded();
        activity
    }

    fn view(activity: &Activity) -> (Status, String, Phase) {
        let view = activity.view();
        (view.status, view.tooltip, view.phase)
    }

    fn message(activity: &Activity) -> Option<String> {
        let view = activity.view();
        (view.phase == Phase::Notice).then_some(view.caption)
    }

    #[test]
    fn polish_without_a_polisher_shows_plain() {
        assert_eq!(shown(Style::Polish, true), Style::Polish);
        assert_eq!(shown(Style::Polish, false), Style::Plain, "no API key: plain text is inserted");
        assert_eq!(shown(Style::Plain, true), Style::Plain);
        assert_eq!(shown(Style::Plain, false), Style::Plain);
    }

    #[test]
    fn idle_loading_and_errors() {
        assert_eq!(view(&idle()), (Status::Ready, "Dictum: hold fn to dictate".into(), Phase::Hidden));
        let mut activity = Activity::starting("fn".into(), Some("fn+Shift".into()), true, false);
        assert_eq!(
            view(&activity),
            (Status::Loading, "Dictum: loading the speech model…".into(), Phase::Hidden),
            "an ordinary start says nothing on screen"
        );
        activity.fail(Problem::Settings, "bad line 3".into());
        assert_eq!(view(&activity).0, Status::Error, "errors outrank loading");
        activity.errors.clear();
        activity.loaded();
        assert_eq!(view(&activity).1, "Dictum: hold fn (or fn+Shift for a polished prompt) to dictate");
    }

    #[test]
    fn every_tray_tooltip_fits() {
        let whole = |activity: &Activity| {
            let tooltip = view(activity).1;
            assert!(tooltip.encode_utf16().count() <= TOOLTIP_MAX, "{tooltip}");
            assert!(!tooltip.ends_with('…') || activity.recording.is_some(), "cut: {tooltip}");
        };
        // Ready, with long hotkeys.
        let long = || "Right Ctrl+Right Shift+F13".to_string();
        let mut activity = Activity::starting(long(), Some(long()), true, false);
        activity.loaded();
        whole(&activity);
        activity.loading(Loading::Downloading { percent: 100, total_mb: 725 });
        whole(&activity);
        for problem in DownloadProblem::ALL {
            activity.loading_failed(&problem.to_string(), problem.short(), Duration::from_secs(300));
            whole(&activity);
            assert!(view(&activity).1.ends_with("trying again in 300 s"));
        }
        activity.loaded();
        activity.started(1, POLISH);
        whole(&activity);
        activity.stopped(POLISH);
        assert!(view(&activity).1.len() < TOOLTIP_MAX);
        activity.finished(1);
        // Every key setting that can be wrong, with a reason that is long.
        for unseen in ["fn+shift", "f21+shift", "caps_lock+shift", "ctrl+win+banana", "win+l"] {
            let config = Config::parse(&format!(
                "hotkey = \"{unseen}\"\nhands_free_key = \"nope\"\ncancel_key = \"nope\"\n\
                 copy_last_hotkey = \"{unseen}\"\n[polish]\nhotkey = \"{unseen}\"\n"
            ));
            for problem in config.unwrap().bindings().1 {
                activity.fail(Problem::Settings, problem.short());
                whole(&activity);
            }
        }
        // Hotkeys that collide.
        for (hotkey, polish) in [
            ("ctrl+shift+alt+f13", "alt+shift+ctrl+f13"),
            ("right_ctrl+right_shift+f13", "f13+right_shift+right_ctrl"),
        ] {
            let text = format!(
                "hotkey = \"{hotkey}\"\ncopy_last_hotkey = \"{hotkey}\"\nhands_free_key = \"escape\"\n\
                 [polish]\nhotkey = \"{polish}\"\n"
            );
            let problems = Config::parse(&text).unwrap().bindings().1;
            assert_eq!(problems.len(), 3, "{problems:?}");
            for problem in problems {
                activity.fail(Problem::Settings, problem.short());
                whole(&activity);
            }
        }
        // A mistake in the file, at any setting: a wrong value, or no value at all.
        let file = crate::config::default_file();
        let mut mistakes = 0;
        for (i, line) in file.lines().enumerate().filter(|(_, l)| !l.starts_with('#') && l.contains('=')) {
            let name = line.split_once('=').unwrap().0.trim();
            for value in ["{ x = 1 }", "sk-ant-oops oops"] {
                let mut lines: Vec<String> = vec!["# far down".into(); 1000];
                lines.extend(file.lines().map(String::from));
                lines[1000 + i] = format!("{name} = {value}");
                let error = Config::parse(&lines.join("\n")).unwrap_err().context("error in a file");
                activity.fail(Problem::Settings, settings_ignored(&error));
                whole(&activity);
                let tooltip = view(&activity).1;
                assert!(tooltip.contains(&format!("line {} (`{name}`)", 1001 + i)), "{tooltip}");
                mistakes += 1;
            }
        }
        assert!(mistakes > 30, "{mistakes}");
        activity.fail(Problem::Settings, settings_ignored(&anyhow::anyhow!("access denied")));
        whole(&activity);
        activity.resolved(Problem::Settings);
        // Polishing that isn't set up.
        let mut polish = Config::default().polish;
        for api_key in ["", "apikey_01abc"] {
            polish.api_key = api_key.into();
            // Without a key in the file, one may still be in the environment.
            if let Err(error) = crate::polish::Polisher::from_config(&polish, &[]) {
                activity.fail(Problem::Polish, polish_unavailable(&error));
                whole(&activity);
            }
        }
        activity.fail(Problem::Microphone, microphone_unavailable(&anyhow::anyhow!("no microphone found")));
        whole(&activity);
        // Whatever a driver says is cut off, if need be.
        let error = anyhow::anyhow!("грешка 😀 ".repeat(40));
        activity.fail(Problem::Microphone, microphone_unavailable(&error));
        let tooltip = view(&activity).1;
        assert!(tooltip.encode_utf16().count() <= TOOLTIP_MAX && tooltip.ends_with('…'), "{tooltip}");
    }

    #[test]
    fn only_what_resolves_an_error_clears_it() {
        let mut activity = idle();
        activity.fail(Problem::Polish, "no API key".into());
        activity.fail(Problem::Settings, "bad line 3".into());
        activity.fail(Problem::Microphone, "no microphone".into());
        assert_eq!(view(&activity).1, "Dictum: no microphone");
        activity.started(1, PLAIN);
        assert_eq!(view(&activity).0, Status::Recording, "the tray shows the dictation meanwhile");
        activity.stopped(PLAIN);
        activity.finished(1);
        assert_eq!(view(&activity), (Status::Error, "Dictum: bad line 3".into(), Phase::Hidden));

        activity.loading_failed("no internet", "offline", Duration::from_secs(15));
        assert_eq!(view(&activity).1, "Dictum: no speech model (offline); trying again in 15 s");
        activity.loading(Loading::Model);
        activity.loaded();
        assert_eq!(view(&activity).1, "Dictum: bad line 3");
    }

    #[test]
    fn the_first_run_shows_the_download_and_then_how_to_begin() {
        let start = Instant::now();
        // Even without the indicator: how else would a new user know.
        let mut activity = Activity::starting("Ctrl+Win".into(), None, false, true);
        assert_eq!(message(&activity).as_deref(), Some("Loading the speech model…"));
        activity.loading(Loading::Downloading { percent: 42, total_mb: 725 });
        assert!(!activity.tick(start, false));
        assert_eq!(message(&activity).as_deref(), Some("Downloading the speech model: 42% of 725 MB"));
        assert_eq!(view(&activity).0, Status::Loading);
        activity.loading(Loading::Model);
        activity.loaded();
        assert!(!activity.tick(start, true), "macOS hasn't allowed the hotkey yet");
        assert_eq!(message(&activity), None);
        assert!(activity.tick(start, false));
        assert_eq!(message(&activity).as_deref(), Some("Ready. Hold Ctrl+Win and speak."));
        assert!(!activity.tick(start + Duration::from_secs(5), false));
        assert!(activity.tick(start + Duration::from_secs(9), false));
        assert_eq!(message(&activity), None);
        assert!(!activity.tick(start + Duration::from_secs(10), false), "said once");
    }

    #[test]
    fn pressing_the_hotkey_too_early_gets_an_answer() {
        let now = Instant::now();
        let mut activity = Activity::starting("fn".into(), None, true, false);
        activity.pressed_too_early();
        assert_eq!(message(&activity).as_deref(), Some("Loading the speech model…"));
        activity.loaded();
        activity.tick(now, false);
        assert_eq!(message(&activity).as_deref(), Some("Ready. Hold fn and speak."));

        let mut activity = Activity::starting("fn".into(), None, true, false);
        activity.loading_failed("no internet", "offline", Duration::from_secs(15));
        activity.tick(now, false);
        assert_eq!(message(&activity).as_deref(), Some("No internet. Trying again in 15 s."));
        activity.tick(now + Duration::from_secs(20), false);
        assert_eq!(message(&activity), None);
        activity.pressed_too_early();
        assert_eq!(message(&activity).as_deref(), Some("No internet. Trying again in 15 s."));
    }

    #[test]
    fn messages_wait_for_dictations_and_give_way_to_them() {
        let now = Instant::now();
        let mut activity = idle();
        activity.started(1, PLAIN);
        activity.stopped(PLAIN);
        activity.started(2, PLAIN);
        activity.notify(notice::copied());
        activity.finished(1);
        assert!(!activity.tick(now, false));
        assert_eq!(activity.view().phase, Phase::Listening(PLAIN), "2 is still recording");
        activity.stopped(PLAIN);
        activity.finished(2);
        // Its time only starts now that it can be seen.
        let later = now + Duration::from_secs(60);
        assert!(activity.tick(later, false));
        assert_eq!(message(&activity), Some(notice::copied().text));
        activity.started(3, PLAIN);
        assert_eq!(activity.view().caption, "");
        activity.discarded();
        assert_eq!(message(&activity), None, "seen, so not shown again");
    }

    #[test]
    fn a_warning_about_the_recording_replaces_its_caption() {
        let mut activity = idle();
        activity.warn(Some("late".into()));
        assert_eq!(message(&activity), None, "nothing is recording");
        activity.started(1, PLAIN);
        activity.previewed(1, "And so");
        activity.warn(Some("No sound".into()));
        let shown = activity.view();
        assert_eq!((shown.phase, shown.caption.as_str()), (Phase::Listening(PLAIN), "No sound"));
        activity.warn(None);
        assert_eq!(activity.view().caption, "And so");
        activity.warn(Some("No sound".into()));
        activity.stopped(PLAIN);
        assert_eq!(activity.view().caption, "And so");

        // Without the indicator, only the warning shows.
        let mut activity = Activity { indicator: false, ..idle() };
        activity.started(1, PLAIN);
        assert_eq!(view(&activity).0, Status::Recording);
        assert_eq!(activity.view().phase, Phase::Hidden);
        activity.warn(Some("No sound".into()));
        assert_eq!((activity.view().phase, activity.view().tone), (Phase::Notice, Some(Tone::Problem)));
        activity.discarded();
        assert_eq!(activity.view().phase, Phase::Hidden);
    }

    #[test]
    fn a_polished_dictation_stays_violet_until_its_text_is_in() {
        let mut activity = idle();
        activity.started(1, PLAIN);
        assert_eq!(
            view(&activity),
            (Status::Recording, "Dictum: listening…".into(), Phase::Listening(Style::Plain))
        );
        // fn, then fn+shift within 300 ms: the same recording becomes a polished prompt.
        activity.restyled(POLISH);
        assert_eq!(
            view(&activity),
            (
                Status::RecordingPolish,
                "Dictum: listening (polished prompt)…".into(),
                Phase::Listening(Style::Polish)
            )
        );
        activity.locked_hands_free();
        assert_eq!(view(&activity).2, Phase::HandsFree(Style::Polish));
        // Released: transcribing, then waiting for Claude, until the text is inserted.
        activity.stopped(Style::Polish);
        assert_eq!(
            activity.view(),
            View {
                status: Status::TranscribingPolish,
                tooltip: "Dictum: transcribing (polished prompt)…".into(),
                phase: Phase::Transcribing(Style::Polish),
                fresh_wait: true,
                caption: String::new(),
                tone: None,
            }
        );
        activity.finished(1);
        assert_eq!(view(&activity).2, Phase::Hidden);
    }

    #[test]
    fn the_recording_wins_over_earlier_dictations() {
        let mut activity = idle();
        activity.started(1, POLISH);
        activity.stopped(POLISH);
        activity.started(2, PLAIN);
        assert_eq!(view(&activity).0, Status::Recording);
        assert_eq!(view(&activity).2, Phase::Listening(Style::Plain));
        activity.stopped(PLAIN);
        assert_eq!(view(&activity).2, Phase::Transcribing(Style::Polish), "the one being finished");
        assert!(!activity.view().fresh_wait, "its wait has been going on");
        activity.finished(1);
        assert_eq!(view(&activity).2, Phase::Transcribing(Style::Plain));
        assert!(!activity.view().fresh_wait);
    }

    #[test]
    fn cancelled_dictations_leave_the_screen_before_their_results_come_in() {
        let mut activity = idle();
        activity.started(1, PLAIN);
        activity.stopped(PLAIN);
        activity.started(2, PLAIN);
        activity.stopped(PLAIN);
        activity.drop_pending(|session| session <= 2);
        assert_eq!(activity.view().phase, Phase::Hidden);
        activity.started(3, PLAIN);
        activity.stopped(PLAIN);
        activity.finished(1);
        activity.finished(2);
        assert_eq!(activity.view().phase, Phase::Transcribing(PLAIN), "3 is still on its way");
        activity.finished(3);
        assert_eq!(activity.view().phase, Phase::Hidden);
    }

    #[test]
    fn the_caption_follows_the_dictation_on_screen() {
        let caption = |activity: &Activity| activity.view().caption;
        let mut activity = idle();
        activity.started(1, PLAIN);
        activity.previewed(1, "And so");
        assert_eq!(caption(&activity), "And so");
        activity.previewed(1, "And so, my fellow");
        assert_eq!(caption(&activity), "And so, my fellow");
        // Released: the text so far stays while the rest is transcribed, then goes with it.
        activity.stopped(PLAIN);
        assert_eq!(caption(&activity), "And so, my fellow");
        activity.previewed(1, "And so, my fellow Americans.");
        assert_eq!(caption(&activity), "And so, my fellow Americans.");

        // Dictation 2 starts while 1's text is awaited: 1's caption isn't 2's.
        activity.started(2, POLISH);
        assert_eq!(caption(&activity), "");
        activity.previewed(2, "ask not");
        assert_eq!(caption(&activity), "ask not");
        activity.previewed(1, "And so, my fellow Americans, ask");
        assert_eq!(caption(&activity), "ask not", "1 finishing doesn't show over 2");
        activity.finished(1);
        activity.previewed(1, "late");
        assert_eq!(caption(&activity), "ask not", "1 is over");
        activity.discarded();
        assert_eq!(caption(&activity), "");
        assert_eq!(activity.view().phase, Phase::Hidden);
        activity.previewed(2, "too late");
        assert!(activity.previews.is_empty(), "nothing kept for a cancelled dictation");
    }

    #[test]
    fn only_the_wait_for_the_recording_that_just_ended_is_fresh() {
        // A waits; B records; B is cancelled: A's wait is no fresh one.
        let mut activity = idle();
        activity.started(1, PLAIN);
        activity.stopped(PLAIN);
        assert!(activity.view().fresh_wait);
        activity.started(2, POLISH);
        activity.discarded();
        assert!(!activity.view().fresh_wait);

        // A's text goes in while B still records; then B stops: B's wait is fresh, so a
        // quick result doesn't flash it.
        activity.started(3, POLISH);
        activity.finished(1);
        activity.stopped(POLISH);
        let view = activity.view();
        assert_eq!((view.phase, view.fresh_wait), (Phase::Transcribing(Style::Polish), true));

        // Stopping failed after all: nothing is awaited.
        activity.finished(3);
        assert_eq!(activity.view().phase, Phase::Hidden);
    }
}
