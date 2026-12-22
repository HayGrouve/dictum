//! The short messages Dictum shows on screen, where the indicator appears: what happened and what
//! to do about it. They stand on their own for a few seconds, never take the focus, and are kept
//! to one sentence or two.

use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// Something to know.
    Info,
    /// Something went wrong.
    Problem,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub text: String,
    pub tone: Tone,
    /// How long it is shown, from when it can first be seen.
    pub stays: Duration,
}

/// Where the last dictation can be copied from, and how to paste.
#[derive(Debug, Clone, Default)]
pub struct CopyHint {
    /// The `copy_last_hotkey`, if one is set.
    pub hotkey: Option<String>,
}

const TRAY: &str = if cfg!(target_os = "macos") { "Dictum's menu bar icon" } else { "Dictum's tray icon" };
const PASTE: &str = if cfg!(target_os = "macos") { "Cmd+V" } else { "Ctrl+V" };

fn info(text: String, secs: u64) -> Notice {
    Notice { text, tone: Tone::Info, stays: Duration::from_secs(secs) }
}

/// Long enough to look up from the keyboard, read it and act.
fn problem(text: String) -> Notice {
    Notice { text, tone: Tone::Problem, stays: Duration::from_secs(10) }
}

impl CopyHint {
    fn text(&self) -> String {
        match &self.hotkey {
            Some(hotkey) => format!("Press {hotkey} to copy it, then paste it where you want it."),
            None => format!("To get it: {TRAY} → Copy last dictation, then {PASTE}."),
        }
    }
}

pub fn ready(hotkey: &str) -> Notice {
    info(format!("Ready. Hold {hotkey} and speak."), 8)
}

/// The model couldn't be downloaded or loaded; `error` says which.
pub fn model_failed(error: &str) -> Notice {
    problem(sentence(error))
}

/// Something in the settings is wrong; `problem` says what and what Dictum does about it.
pub fn settings(text: &str) -> Notice {
    Notice { stays: Duration::from_secs(12), ..problem(sentence(text)) }
}

pub fn no_microphone(error: &str) -> Notice {
    problem(format!("{} Is it plugged in, and may Dictum use it?", sentence(error)))
}

/// Nothing but digital silence arrived from the microphone `name`.
pub fn silent(name: &str) -> String {
    format!("No sound from {}. Is it muted?", short(name))
}

pub fn was_silent(name: &str) -> Notice {
    problem(silent(name))
}

/// Not even silence arrives from the microphone `name` while the hotkey is held.
pub fn no_audio(name: &str) -> String {
    format!("No audio comes from {}. Is it connected?", short(name))
}

pub fn had_no_audio(name: &str) -> Notice {
    problem(format!(
        "No audio came from {}, so nothing was recorded. Try again, or check that it is connected.",
        short(name)
    ))
}

/// The microphone went away while the hotkey is held.
pub fn microphone_lost() -> String {
    "The microphone stopped working. Release to insert what you said until then.".into()
}

/// The microphone went away while recording hands-free, which ends the recording.
pub fn microphone_lost_hands_free() -> Notice {
    problem("The microphone stopped working. Only what you said until then was used.".into())
}

/// The text couldn't be put into the app.
pub fn not_inserted(on_clipboard: bool, copy: &CopyHint) -> Notice {
    problem(if on_clipboard {
        format!("If your text didn't appear, press {PASTE}: it is on the clipboard.")
    } else {
        format!("Your text couldn't be inserted. {}", copy.text())
    })
}

/// Another window came to the front while the text was being polished.
pub fn other_window(copy: &CopyHint) -> Notice {
    problem(format!("You switched windows, so your text was not inserted. {}", copy.text()))
}

pub fn copied() -> Notice {
    info(format!("Last dictation copied. Paste it with {PASTE}."), 4)
}

pub fn nothing_to_copy() -> Notice {
    info("Nothing to copy: no dictation since Dictum started.".into(), 4)
}

pub fn not_copied() -> Notice {
    problem("The last dictation couldn't be copied: another app is using the clipboard. Try again.".into())
}

/// `text` with a capital letter at its start and a full stop at its end.
fn sentence(text: &str) -> String {
    let mut out = capitalised(text.trim());
    if !out.ends_with(['.', '!', '?', '…']) {
        out.push('.');
    }
    out
}

pub fn capitalised(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().into_iter().flat_map(char::to_uppercase).chain(chars).collect()
}

/// A device name that leaves room for the rest of the message.
fn short(name: &str) -> String {
    const MAX: usize = 60;
    if name.chars().count() <= MAX {
        return name.to_string();
    }
    let cut: String = name.chars().take(MAX - 1).collect();
    format!("{}…", cut.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_become_sentences() {
        assert_eq!(sentence("no microphone found"), "No microphone found.");
        assert_eq!(sentence("Retrying in 15 s."), "Retrying in 15 s.");
        assert_eq!(sentence("ябълка"), "Ябълка.");
        assert_eq!(sentence(""), ".");
        assert_eq!(
            no_microphone("no microphone found").text,
            "No microphone found. Is it plugged in, and may Dictum use it?"
        );
    }

    #[test]
    fn a_lost_text_says_where_it_is() {
        let none = CopyHint::default();
        let hotkey = CopyHint { hotkey: Some("Ctrl+Alt+C".into()) };
        for notice in [not_inserted(false, &none), other_window(&none)] {
            assert!(notice.text.contains("Copy last dictation") && notice.tone == Tone::Problem);
        }
        for notice in [not_inserted(false, &hotkey), other_window(&hotkey)] {
            assert!(notice.text.contains("Press Ctrl+Alt+C to copy it"), "{}", notice.text);
        }
        assert!(not_inserted(true, &none).text.contains("on the clipboard"));
    }

    #[test]
    fn device_names_are_kept_short() {
        assert_eq!(silent("Blue Yeti"), "No sound from Blue Yeti. Is it muted?");
        let long = silent(&"Микрофон ".repeat(20));
        assert!(long.chars().count() < 100 && long.contains('…'), "{long}");
    }
}
