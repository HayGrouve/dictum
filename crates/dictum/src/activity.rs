//! What the tray and the indicator show, from what the app is doing (the app's `Board` keeps an
//! [`Activity`] and shows its [`Activity::view`]).

use std::collections::VecDeque;

use crate::hotkey::Style;
use crate::indicator::Phase;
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

/// What the app is doing, as far as the tray and the indicator tell. A style here is what the
/// text will become: `Polish` only if it will really be polished (the polish hotkey with a
/// working polisher), so the indicator never promises a rewrite that won't happen.
#[derive(Debug, Default)]
pub struct Activity {
    pub loading: Option<String>,
    pub error: Option<String>,
    /// The recording under way.
    pub recording: Option<Style>,
    /// The session of the recording under way (or of the last one).
    pub session: SessionId,
    pub hands_free: bool,
    /// Stopped dictations whose text is not inserted yet, in order: the first is the one being
    /// finished (transcribed, polished, inserted).
    pending: VecDeque<(SessionId, Style)>,
    /// The first pending dictation is the recording that just ended, with nothing before it.
    fresh: bool,
    /// The latest text so far of each dictation that is recording or pending.
    previews: Vec<(SessionId, String)>,
}

/// What [`Activity::view`] shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    pub status: Status,
    pub tooltip: String,
    pub phase: Phase,
    /// The wait shown is for the recording that just ended (see `indicator::Timeline::set`).
    pub fresh_wait: bool,
    /// The text so far of the dictation the indicator shows; empty for none.
    pub caption: String,
}

impl Activity {
    /// Starting up, with an error to show already, if any.
    pub fn starting(error: Option<String>) -> Self {
        Self { loading: Some("starting…".into()), error, ..Default::default() }
    }

    /// The recording ended and its text is on its way.
    pub fn stopped(&mut self, style: Style) {
        self.recording = None;
        self.hands_free = false;
        self.pending.push_back((self.session, style));
        self.fresh = self.pending.len() == 1;
    }

    /// The recording ended without anything to insert (cancelled, too short).
    pub fn discarded(&mut self) {
        self.recording = None;
        self.hands_free = false;
        self.fresh = false;
        self.forget_preview();
    }

    /// Undoes [`Self::stopped`]: no text will come for that recording after all.
    pub fn unqueue_last(&mut self) {
        self.pending.pop_back();
        self.fresh = false;
        self.forget_preview();
    }

    /// The first pending dictation's text is in (or there was none).
    pub fn finished(&mut self) {
        self.pending.pop_front();
        self.fresh = false;
        self.forget_preview();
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
    fn forget_preview(&mut self) {
        let previews = std::mem::take(&mut self.previews);
        self.previews = previews.into_iter().filter(|&(session, _)| self.is_live(session)).collect();
    }

    /// The tray icon, its tooltip and the indicator's phase. `hotkey` names the hotkeys for the
    /// idle tooltip. A recording outranks waiting for an earlier one's text.
    pub fn view(&self, hotkey: &str) -> View {
        let (phase, shown) = match (self.recording, self.pending.front()) {
            (Some(style), _) if self.hands_free => (Phase::HandsFree(style), Some(self.session)),
            (Some(style), _) => (Phase::Listening(style), Some(self.session)),
            (None, Some(&(session, style))) => (Phase::Transcribing(style), Some(session)),
            (None, None) => (Phase::Hidden, None),
        };
        let caption = self
            .previews
            .iter()
            .find(|&&(session, _)| Some(session) == shown)
            .map_or_else(String::new, |(_, text)| text.clone());
        let polished = |style| if style == Style::Polish { " (polished prompt)" } else { "" };
        let by_style = |style, plain, polish| if style == Style::Polish { polish } else { plain };
        let (status, tooltip) = if let Some(error) = &self.error {
            (Status::Error, format!("Dictum: {error}"))
        } else if let Some(loading) = &self.loading {
            (Status::Loading, format!("Dictum: {loading}"))
        } else {
            match phase {
                Phase::Listening(style) | Phase::HandsFree(style) => (
                    by_style(style, Status::Recording, Status::RecordingPolish),
                    format!("Dictum: listening{}…", polished(style)),
                ),
                Phase::Transcribing(style) => (
                    by_style(style, Status::Transcribing, Status::TranscribingPolish),
                    format!("Dictum: transcribing{}…", polished(style)),
                ),
                Phase::Hidden => (Status::Ready, format!("Dictum: hold {hotkey} to dictate")),
            }
        };
        View { status, tooltip, phase, fresh_wait: self.fresh, caption }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(activity: &Activity) -> (Status, String, Phase) {
        let view = activity.view("fn");
        (view.status, view.tooltip, view.phase)
    }

    #[test]
    fn polish_without_a_polisher_shows_plain() {
        assert_eq!(shown(Style::Polish, true), Style::Polish);
        assert_eq!(shown(Style::Polish, false), Style::Plain, "no API key: plain text is inserted");
        assert_eq!(shown(Style::Plain, true), Style::Plain);
        assert_eq!(shown(Style::Plain, false), Style::Plain);
    }

    #[test]
    fn idle_and_errors() {
        assert_eq!(
            view(&Activity::default()),
            (Status::Ready, "Dictum: hold fn to dictate".into(), Phase::Hidden)
        );
        let mut activity = Activity::starting(None);
        assert_eq!(view(&activity), (Status::Loading, "Dictum: starting…".into(), Phase::Hidden));
        activity.error = Some("microphone unavailable".into());
        assert_eq!(view(&activity).0, Status::Error, "errors outrank loading");
        // The indicator follows dictations whatever the tray says.
        activity.recording = Some(Style::Plain);
        assert_eq!(view(&activity).2, Phase::Listening(Style::Plain));
    }

    #[test]
    fn a_polished_dictation_stays_violet_until_its_text_is_in() {
        let mut activity = Activity { recording: Some(Style::Plain), ..Default::default() };
        assert_eq!(
            view(&activity),
            (Status::Recording, "Dictum: listening…".into(), Phase::Listening(Style::Plain))
        );
        // fn, then fn+shift within 300 ms: the same recording becomes a polished prompt.
        activity.recording = Some(Style::Polish);
        assert_eq!(
            view(&activity),
            (
                Status::RecordingPolish,
                "Dictum: listening (polished prompt)…".into(),
                Phase::Listening(Style::Polish)
            )
        );
        activity.hands_free = true;
        assert_eq!(view(&activity).2, Phase::HandsFree(Style::Polish));
        // Released: transcribing, then waiting for Claude, until the text is inserted.
        activity.stopped(Style::Polish);
        assert_eq!(
            activity.view("fn"),
            View {
                status: Status::TranscribingPolish,
                tooltip: "Dictum: transcribing (polished prompt)…".into(),
                phase: Phase::Transcribing(Style::Polish),
                fresh_wait: true,
                caption: String::new(),
            }
        );
        activity.finished();
        assert_eq!(view(&activity).2, Phase::Hidden);
    }

    #[test]
    fn the_recording_wins_over_earlier_dictations() {
        let mut activity = Activity { recording: Some(Style::Polish), ..Default::default() };
        activity.stopped(Style::Polish);
        activity.recording = Some(Style::Plain);
        assert_eq!(view(&activity).0, Status::Recording);
        assert_eq!(view(&activity).2, Phase::Listening(Style::Plain));
        activity.stopped(Style::Plain);
        assert_eq!(view(&activity).2, Phase::Transcribing(Style::Polish), "the one being finished");
        assert!(!activity.view("fn").fresh_wait, "its wait has been going on");
        activity.finished();
        assert_eq!(view(&activity).2, Phase::Transcribing(Style::Plain));
        assert!(!activity.view("fn").fresh_wait);
    }

    #[test]
    fn the_caption_follows_the_dictation_on_screen() {
        let caption = |activity: &Activity| activity.view("fn").caption;
        let mut activity = Activity { recording: Some(Style::Plain), session: 1, ..Default::default() };
        activity.previewed(1, "And so");
        assert_eq!(caption(&activity), "And so");
        activity.previewed(1, "And so, my fellow");
        assert_eq!(caption(&activity), "And so, my fellow");
        // Released: the text so far stays while the rest is transcribed, then goes with it.
        activity.stopped(Style::Plain);
        assert_eq!(caption(&activity), "And so, my fellow");
        activity.previewed(1, "And so, my fellow Americans.");
        assert_eq!(caption(&activity), "And so, my fellow Americans.");

        // Dictation 2 starts while 1's text is awaited: 1's caption isn't 2's.
        activity.recording = Some(Style::Polish);
        activity.session = 2;
        assert_eq!(caption(&activity), "");
        activity.previewed(2, "ask not");
        assert_eq!(caption(&activity), "ask not");
        activity.previewed(1, "And so, my fellow Americans, ask");
        assert_eq!(caption(&activity), "ask not", "1 finishing doesn't show over 2");
        activity.finished();
        activity.previewed(1, "late");
        assert_eq!(caption(&activity), "ask not", "1 is over");
        activity.discarded();
        assert_eq!(caption(&activity), "");
        assert_eq!(activity.view("fn").phase, Phase::Hidden);
        activity.previewed(2, "too late");
        assert!(activity.previews.is_empty(), "nothing kept for a cancelled dictation");
    }

    #[test]
    fn only_the_wait_for_the_recording_that_just_ended_is_fresh() {
        // A waits; B records; B is cancelled: A's wait is no fresh one.
        let mut activity = Activity { recording: Some(Style::Plain), ..Default::default() };
        activity.stopped(Style::Plain);
        assert!(activity.view("fn").fresh_wait);
        activity.recording = Some(Style::Polish);
        activity.discarded();
        assert!(!activity.view("fn").fresh_wait);

        // A's text goes in while B still records; then B stops: B's wait is fresh, so a
        // quick result doesn't flash it.
        activity.recording = Some(Style::Polish);
        activity.finished();
        activity.stopped(Style::Polish);
        let view = activity.view("fn");
        assert_eq!((view.phase, view.fresh_wait), (Phase::Transcribing(Style::Polish), true));

        // Stopping failed after all: nothing is awaited.
        activity.unqueue_last();
        assert_eq!(activity.view("fn").phase, Phase::Hidden);
    }
}
