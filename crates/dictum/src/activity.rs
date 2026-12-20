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
    pub pending: VecDeque<Style>,
}

impl Activity {
    /// The tray icon, its tooltip and the indicator's phase. `hotkey` names the hotkeys for the
    /// idle tooltip. A recording outranks waiting for an earlier one's text.
    pub fn view(&self, hotkey: &str) -> (Status, String, Phase) {
        let phase = match (self.recording, self.pending.front()) {
            (Some(style), _) if self.hands_free => Phase::HandsFree(style),
            (Some(style), _) => Phase::Listening(style),
            (None, Some(&style)) => Phase::Transcribing(style),
            (None, None) => Phase::Hidden,
        };
        let polished = |style| if style == Style::Polish { " (polished prompt)" } else { "" };
        let (status, text) = if let Some(error) = &self.error {
            (Status::Error, format!("Dictum: {error}"))
        } else if let Some(loading) = &self.loading {
            (Status::Loading, format!("Dictum: {loading}"))
        } else {
            match phase {
                Phase::Listening(style) | Phase::HandsFree(style) => {
                    let status =
                        if style == Style::Polish { Status::RecordingPolish } else { Status::Recording };
                    (status, format!("Dictum: listening{}…", polished(style)))
                }
                Phase::Transcribing(style) => {
                    let status = if style == Style::Polish {
                        Status::TranscribingPolish
                    } else {
                        Status::Transcribing
                    };
                    (status, format!("Dictum: transcribing{}…", polished(style)))
                }
                Phase::Hidden => (Status::Ready, format!("Dictum: hold {hotkey} to dictate")),
            }
        };
        (status, text, phase)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(activity: &Activity) -> (Status, String, Phase) {
        activity.view("fn")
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
        let mut activity = Activity::default();
        assert_eq!(view(&activity), (Status::Ready, "Dictum: hold fn to dictate".into(), Phase::Hidden));
        activity.loading = Some("loading speech model…".into());
        assert_eq!(view(&activity).0, Status::Loading);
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
        activity.recording = None;
        activity.hands_free = false;
        activity.pending.push_back(Style::Polish);
        assert_eq!(
            view(&activity),
            (
                Status::TranscribingPolish,
                "Dictum: transcribing (polished prompt)…".into(),
                Phase::Transcribing(Style::Polish)
            )
        );
        activity.pending.pop_front();
        assert_eq!(view(&activity).2, Phase::Hidden);
    }

    #[test]
    fn the_recording_wins_over_earlier_dictations() {
        let mut activity = Activity::default();
        activity.pending.extend([Style::Polish, Style::Plain]);
        activity.recording = Some(Style::Plain);
        assert_eq!(view(&activity).0, Status::Recording);
        assert_eq!(view(&activity).2, Phase::Listening(Style::Plain));
        activity.recording = None;
        assert_eq!(view(&activity).2, Phase::Transcribing(Style::Polish), "the one being finished");
        activity.pending.pop_front();
        assert_eq!(view(&activity).2, Phase::Transcribing(Style::Plain));
    }
}
