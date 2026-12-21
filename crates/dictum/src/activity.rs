//! What the tray and the indicator show, from what the app is doing (the app's `Board` keeps an
//! [`Activity`] and shows its [`Activity::view`]).

use std::collections::VecDeque;

use crate::hotkey::Style;
use crate::indicator::Phase;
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
    pub hands_free: bool,
    /// Stopped dictations whose text is not inserted yet, in order: the first is the one being
    /// finished (transcribed, polished, inserted).
    pending: VecDeque<Style>,
    /// The first pending dictation is the recording that just ended, with nothing before it.
    fresh: bool,
}

/// What [`Activity::view`] shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    pub status: Status,
    pub tooltip: String,
    pub phase: Phase,
    /// The wait shown is for the recording that just ended (see `indicator::Timeline::set`).
    pub fresh_wait: bool,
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
        self.pending.push_back(style);
        self.fresh = self.pending.len() == 1;
    }

    /// The recording ended without anything to insert (cancelled, too short).
    pub fn discarded(&mut self) {
        self.recording = None;
        self.hands_free = false;
        self.fresh = false;
    }

    /// Undoes [`Self::stopped`]: no text will come for that recording after all.
    pub fn unqueue_last(&mut self) {
        self.pending.pop_back();
        self.fresh = false;
    }

    /// The first pending dictation's text is in (or there was none).
    pub fn finished(&mut self) {
        self.pending.pop_front();
        self.fresh = false;
    }

    /// The tray icon, its tooltip and the indicator's phase. `hotkey` names the hotkeys for the
    /// idle tooltip. A recording outranks waiting for an earlier one's text.
    pub fn view(&self, hotkey: &str) -> View {
        let phase = match (self.recording, self.pending.front()) {
            (Some(style), _) if self.hands_free => Phase::HandsFree(style),
            (Some(style), _) => Phase::Listening(style),
            (None, Some(&style)) => Phase::Transcribing(style),
            (None, None) => Phase::Hidden,
        };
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
        View { status, tooltip, phase, fresh_wait: self.fresh }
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
