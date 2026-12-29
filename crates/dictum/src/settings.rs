//! The settings window, minus the drawing: which settings it shows and how, in what order, how
//! each one is read from and written back to the config, validation, and saving. Every platform
//! draws its window from this, so the windows stay the same everywhere and are tested here.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::api_key::{self, Store};
use crate::config::{self, Config, InsertMethod, KeyProblem, KeySetting};
use crate::hotkey::{self, Hotkey, Os};

pub const TITLE: &str = "Dictum settings";

/// Offered in the hotkey drop-down; any other spec can still be typed in.
pub const HOTKEY_PRESETS: [&str; 5] = hotkey_presets(Os::HERE);

const fn hotkey_presets(os: Os) -> [&'static str; 5] {
    match os {
        Os::MacOs => ["fn", "right_cmd", "right_option", "ctrl+cmd", "ctrl+option"],
        Os::Windows => ["ctrl+win", "right_ctrl", "right_alt", "ctrl+alt", "f13"],
    }
}

const HOTKEY_HINT: &str = "Pick one from the list, or type keys joined by “+”, like ctrl+alt+f9.";

/// Offered for the polish hotkey, after [`POLISH_OFF`]. A preset that contains the dictation
/// hotkey (`fn+shift` with `fn`) works when the extra key follows within 300 ms.
pub const POLISH_PRESETS: [&str; 5] = polish_presets(Os::HERE);

const fn polish_presets(os: Os) -> [&'static str; 5] {
    match os {
        Os::MacOs => ["right_option", "right_cmd", "fn+shift", "ctrl+option", "f13"],
        Os::Windows => ["right_alt", "right_ctrl", "ctrl+win+shift", "ctrl+alt", "f14"],
    }
}

/// The first entry of the polish hotkey list: no polish hotkey.
pub const POLISH_OFF: &str = "Off";

/// The insert method choices, in [`InsertMethod`] order: paste, type.
const INSERT_METHODS: [&str; 2] =
    ["Pasting (fast; your clipboard is kept)", "Typing (never touches the clipboard)"];

const AUTOSTART: &str = if cfg!(windows) { "Start with Windows" } else { "Start at login" };

/// Shown in the empty API key field.
pub const API_KEY_PLACEHOLDER: &str = "Paste your Anthropic API key";

pub const CONTROLS_TITLE: &str = "Controls";
pub const CONTROLS_NOTE: &str = "The hands-free and cancel keys can be changed in the config file.";
pub const OPEN_FILE: &str = "&Open config file";
pub const SAVE_NOTE: &str = "Saving restarts Dictum to apply the changes.";
pub const SAVE: &str = "Save";
pub const CANCEL: &str = "Cancel";

/// Line breaks in multi-line fields: Windows edit controls want CRLF.
const NEWLINE: &str = if cfg!(windows) { "\r\n" } else { "\n" };

/// A titled group of fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Dictation,
    Text,
    Polish,
    Vocabulary,
}

impl Section {
    /// In the order the window shows them.
    pub const ALL: [Section; 4] = [Section::Dictation, Section::Text, Section::Polish, Section::Vocabulary];

    pub fn title(self) -> &'static str {
        match self {
            Section::Dictation => "Dictation",
            Section::Text => "Text",
            Section::Polish => "Polished prompts",
            Section::Vocabulary => "Vocabulary",
        }
    }

    pub fn fields(self) -> &'static [Field] {
        use Field::*;
        match self {
            Section::Dictation => &[Hotkey, Microphone, Indicator, Sounds, Autostart],
            Section::Text => {
                &[InsertMethod, RestoreClipboard, RemoveFillers, RemoveStutters, VoiceCommands, TrailingSpace]
            }
            Section::Polish => &[PolishHotkey, ApiKey],
            Section::Vocabulary => &[Vocabulary, Replacements],
        }
    }
}

/// Every setting the window edits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Hotkey,
    Microphone,
    Indicator,
    Sounds,
    Autostart,
    InsertMethod,
    RestoreClipboard,
    RemoveFillers,
    RemoveStutters,
    VoiceCommands,
    TrailingSpace,
    PolishHotkey,
    ApiKey,
    Vocabulary,
    Replacements,
}

/// How a field is edited. Labels mark their keyboard access key with `&`, as Windows does; use
/// [`plain`] where there are none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    /// A drop-down list. Editable ones also take typed text and are read back as [`Value::Text`],
    /// the others as [`Value::Choice`].
    Choice {
        label: &'static str,
        editable: bool,
    },
    Check {
        label: &'static str,
    },
    /// One line of text, with `placeholder` shown while it is empty.
    Text {
        label: &'static str,
        placeholder: &'static str,
    },
    /// Multi-line text, explained by `label` above it.
    Lines {
        label: &'static str,
    },
}

impl Field {
    pub fn control(self) -> Control {
        let check = |label| Control::Check { label };
        match self {
            Field::Hotkey => Control::Choice { label: "&Hotkey:", editable: true },
            Field::Microphone => Control::Choice { label: "&Microphone:", editable: false },
            Field::Indicator => check("Show an indicator on screen while dictating"),
            Field::Sounds => check("Play a sound when recording starts and stops"),
            Field::Autostart => check(AUTOSTART),
            Field::InsertMethod => Control::Choice { label: "&Insert text by:", editable: false },
            Field::RestoreClipboard => check("Put the clipboard back after pasting"),
            Field::RemoveFillers => check("Remove filler words (um, uh, ъм)"),
            Field::RemoveStutters => check("Remove stutters (“I I I want” → “I want”)"),
            Field::VoiceCommands => check("Voice commands: “new line”, “нов ред”, …"),
            Field::TrailingSpace => check("Add a space after each dictation"),
            Field::PolishHotkey => Control::Choice { label: "Ho&tkey:", editable: true },
            Field::ApiKey => Control::Text { label: "API &key:", placeholder: API_KEY_PLACEHOLDER },
            Field::Vocabulary => Control::Lines {
                label: "&Words and names recognition tends to get wrong, one per line, spelled the way you \
                        want them:",
            },
            Field::Replacements => Control::Lines {
                label: "&Replacements for anything else, one per line:  heard\u{a0}=\u{a0}written",
            },
        }
    }
}

/// `label` without its access-key marker.
#[cfg_attr(windows, allow(dead_code))] // Windows shows access keys
pub fn plain(label: &str) -> String {
    label.replace('&', "")
}

/// What a field holds in the window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Check(bool),
    /// The selected entry of a drop-down list.
    Choice(Option<usize>),
    Text(String),
}

impl Value {
    fn check(&self) -> bool {
        matches!(self, Value::Check(true))
    }

    fn choice(&self) -> Option<usize> {
        match self {
            Value::Choice(selected) => *selected,
            _ => None,
        }
    }

    fn text(&self) -> &str {
        match self {
            Value::Text(text) => text,
            _ => "",
        }
    }
}

/// What the user asked for, read from the window.
#[derive(Debug, Clone)]
pub struct Changes {
    pub config: Config,
    pub autostart: bool,
}

/// Why the settings can't be saved, and the field to fix (if it is one field's fault).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub field: Option<Field>,
    pub message: String,
}

impl Problem {
    fn new(field: impl Into<Option<Field>>, message: String) -> Self {
        Self { field: field.into(), message }
    }
}

/// The open window's data: the settings it started from and the entries behind its lists.
pub struct Form {
    /// The file's settings when the window opened: only fields that differ get written.
    original: Config,
    autostart: bool,
    /// The `microphone` setting behind each microphone entry.
    microphones: Vec<String>,
    /// Where the API key belongs. `original` has the key itself, wherever it is.
    key_store: Option<Box<dyn Store>>,
    /// The API key in the file: none, unless the store failed.
    key_in_file: String,
}

impl Form {
    pub fn new(original: Config, autostart: bool) -> Self {
        let (choices, _) = microphone_choices(&original.microphone, None);
        let microphones = choices.into_iter().map(|(_, setting)| setting).collect();
        let key_in_file = original.polish.api_key.clone();
        Self { original, autostart, microphones, key_store: None, key_in_file }
    }

    /// Saves a new API key in `store`, which has the key `stored` ([`api_key::stored`]). Without a
    /// store, or while it fails, the key goes into the file.
    pub fn with_key_store(mut self, store: Box<dyn Store>, stored: Option<String>) -> Self {
        if let Some(key) = stored {
            self.original.polish.api_key = key;
        }
        self.key_store = Some(store);
        self
    }

    /// The entries of a drop-down list.
    pub fn options(&self, field: Field) -> Vec<String> {
        match field {
            Field::Hotkey => HOTKEY_PRESETS.iter().map(|spec| hotkey_label(spec)).collect(),
            Field::PolishHotkey => std::iter::once(POLISH_OFF.to_string())
                .chain(POLISH_PRESETS.iter().map(|spec| hotkey_label(spec)))
                .collect(),
            Field::Microphone => microphone_choices(&self.original.microphone, None)
                .0
                .into_iter()
                .map(|(label, _)| label)
                .collect(),
            Field::InsertMethod => INSERT_METHODS.map(String::from).to_vec(),
            _ => Vec::new(),
        }
    }

    /// What a field shows when the window opens.
    pub fn initial(&self, field: Field) -> Value {
        let c = &self.original;
        match field {
            Field::Hotkey => Value::Text(hotkey_label(&c.hotkey)),
            Field::Microphone => Value::Choice(Some(microphone_choices(&c.microphone, None).1)),
            Field::Indicator => Value::Check(c.indicator),
            Field::Sounds => Value::Check(c.sounds),
            Field::Autostart => Value::Check(self.autostart),
            Field::InsertMethod => Value::Choice(Some(match c.insert_method {
                InsertMethod::Paste => 0,
                InsertMethod::Type => 1,
            })),
            Field::RestoreClipboard => Value::Check(c.restore_clipboard),
            Field::RemoveFillers => Value::Check(c.remove_fillers),
            Field::RemoveStutters => Value::Check(c.remove_stutters),
            Field::VoiceCommands => Value::Check(c.voice_commands),
            Field::TrailingSpace => Value::Check(c.trailing_space),
            Field::PolishHotkey => Value::Text(match c.polish.hotkey.trim() {
                "" => POLISH_OFF.to_string(),
                spec => hotkey_label(spec),
            }),
            Field::ApiKey => Value::Text(masked_key(&c.polish.api_key)),
            Field::Vocabulary => Value::Text(vocabulary_text(&c.vocabulary)),
            Field::Replacements => Value::Text(replacements_text(&c.replacements)),
        }
    }

    /// The connected microphones arrived: the new microphone entries and the one to select, given
    /// the entry selected now.
    pub fn devices_found(&mut self, devices: &[String], selected: Option<usize>) -> (Vec<String>, usize) {
        let current = selected.and_then(|i| self.microphones.get(i)).cloned().unwrap_or_default();
        let (choices, selected) = microphone_choices(&current, Some(devices));
        let (labels, values) = choices.into_iter().unzip();
        self.microphones = values;
        (labels, selected)
    }

    /// The "Controls" lines for the hotkeys in the window; `None` while one is not a valid hotkey
    /// (still being typed), when the lines should stay as they are.
    pub fn controls(&self, hotkey: &str, polish: &str) -> Option<[String; CONTROLS_LINES]> {
        let mut config = self.original.clone();
        // Left alone, one that can't be read is a problem to show, not one being typed.
        if hotkey != self.initial(Field::Hotkey).text() {
            config.hotkey = hotkey_spec(hotkey, &self.original.hotkey).ok()?;
        }
        if polish != self.initial(Field::PolishHotkey).text() {
            config.polish.hotkey = polish_hotkey_spec(polish, &self.original.polish.hotkey).ok()?;
        }
        Some(controls_help(&config))
    }

    /// Whether a field can be changed, given what the window shows.
    pub fn enabled(field: Field, value: impl Fn(Field) -> Value) -> bool {
        match field {
            Field::RestoreClipboard => value(Field::InsertMethod).choice() == Some(0),
            _ => true,
        }
    }

    /// Reads the window back into settings.
    pub fn read(&self, value: impl Fn(Field) -> Value) -> Result<Changes, Problem> {
        let mut changes = Changes { config: self.original.clone(), autostart: self.autostart };
        for field in Section::ALL.iter().flat_map(|s| s.fields()) {
            self.apply(&mut changes, *field, &value(*field))?;
        }
        self.check_keys(&changes.config)?;
        Ok(changes)
    }

    /// Refuses hotkeys that can't work, only badly, or not with the other keys. What was wrong
    /// before stays allowed: it must not keep anybody from changing another setting.
    fn check_keys(&self, config: &Config) -> Result<(), Problem> {
        let before = self.original.bindings().1;
        let known =
            |p: &KeyProblem| before.iter().any(|b| (b.setting, &b.message) == (p.setting, &p.message));
        let Some(problem) = config.bindings().1.into_iter().find(|p| !known(p)) else { return Ok(()) };
        let field = match problem.setting {
            KeySetting::Hotkey => Field::Hotkey,
            KeySetting::PolishHotkey => Field::PolishHotkey,
            // Not in the window, so it is the hotkey just picked that is in its way.
            _ if config.hotkey != self.original.hotkey => Field::Hotkey,
            _ => Field::PolishHotkey,
        };
        Err(Problem::new(field, format!("{}\n\n{HOTKEY_HINT}", problem.message)))
    }

    fn apply(&self, changes: &mut Changes, field: Field, value: &Value) -> Result<(), Problem> {
        let c = &mut changes.config;
        match field {
            // Left alone, even if it is one that can't be read.
            Field::Hotkey | Field::PolishHotkey if *value == self.initial(field) => {}
            Field::Hotkey => {
                c.hotkey = hotkey_spec(value.text(), &self.original.hotkey)
                    .map_err(|e| Problem::new(field, format!("{e:#}\n\n{HOTKEY_HINT}")))?;
            }
            Field::Microphone => {
                c.microphone =
                    value.choice().and_then(|i| self.microphones.get(i)).cloned().unwrap_or_default();
            }
            Field::Indicator => c.indicator = value.check(),
            Field::Sounds => c.sounds = value.check(),
            Field::Autostart => changes.autostart = value.check(),
            Field::InsertMethod => {
                c.insert_method =
                    if value.choice() == Some(1) { InsertMethod::Type } else { InsertMethod::Paste };
            }
            Field::RestoreClipboard => c.restore_clipboard = value.check(),
            Field::RemoveFillers => c.remove_fillers = value.check(),
            Field::RemoveStutters => c.remove_stutters = value.check(),
            Field::VoiceCommands => c.voice_commands = value.check(),
            Field::TrailingSpace => c.trailing_space = value.check(),
            Field::PolishHotkey => {
                c.polish.hotkey = polish_hotkey_spec(value.text(), &self.original.polish.hotkey)
                    .map_err(|e| Problem::new(field, format!("{e:#}\n\n{HOTKEY_HINT}")))?;
            }
            Field::ApiKey => {
                c.polish.api_key = api_key(value.text(), &self.original.polish.api_key)
                    .map_err(|e| Problem::new(field, format!("{e:#}")))?;
            }
            Field::Vocabulary => c.vocabulary = parse_vocabulary(value.text()),
            Field::Replacements => {
                c.replacements =
                    parse_replacements(value.text()).map_err(|e| Problem::new(field, format!("{e:#}")))?;
            }
        }
        Ok(())
    }

    /// Applies the changes: start at login through `set_autostart`, the rest into the config
    /// file. Returns whether the file changed (Dictum then restarts to use it).
    pub fn save(
        &mut self,
        config_file: &Path,
        changes: &Changes,
        set_autostart: impl FnOnce(bool) -> Result<()>,
    ) -> Result<bool, Problem> {
        if changes.autostart != self.autostart {
            set_autostart(changes.autostart).map_err(|e| {
                log::error!("{e:#}");
                Problem::new(Field::Autostart, format!("Could not change “{AUTOSTART}”: {e:#}"))
            })?;
            self.autostart = changes.autostart;
        }
        let (mut from, mut to) = (self.original.clone(), changes.config.clone());
        let new_key = (from.polish.api_key != to.polish.api_key).then(|| to.polish.api_key.clone());
        from.polish.api_key = self.key_in_file.clone();
        to.polish.api_key = self.key_in_file.clone();
        let mut stored_before = None;
        if let Some(key) = &new_key {
            stored_before = self.key_store.as_ref().and_then(|store| store.read().ok());
            to.polish.api_key = self.store_key(key)?;
        }
        let changed = config::save_changes(config_file, &from, &to).map_err(|e| {
            log::error!("{e:#}");
            // Nothing was saved, so not the key either.
            if let (Some(store), Some(before)) = (&self.key_store, stored_before) {
                let undone = before.map_or_else(|| store.delete(), |key| store.write(&key));
                if let Err(e) = undone {
                    log::error!("the new API key stays in {}: {e:#}", store.name());
                }
            }
            Problem::new(None, format!("Could not save the settings: {e:#}"))
        })? || new_key.is_some();
        if changed {
            log::info!("settings saved");
        }
        Ok(changed)
    }

    /// Puts a new `key` into the store, or removes the stored one if it is empty. Returns what the
    /// file has to hold: the key only if the store didn't take it (the next start then says so).
    fn store_key(&self, key: &str) -> Result<String, Problem> {
        let Some(store) = &self.key_store else { return Ok(key.to_string()) };
        if key.is_empty() {
            store.delete().map_err(|e| {
                log::error!("cannot remove the API key: {e:#}");
                let message = format!("Could not remove the API key from {}: {e:#}", store.name());
                Problem::new(Field::ApiKey, message)
            })?;
        } else if let Err(e) = api_key::keep(store.as_ref(), key) {
            log::warn!("the API key goes into the settings file; {} did not take it: {e:#}", store.name());
            return Ok(key.to_string());
        }
        Ok(String::new())
    }
}

/// How a hotkey spec is shown: `right_ctrl` → `Right Ctrl`. Invalid specs are shown as written.
pub fn hotkey_label(spec: &str) -> String {
    Hotkey::parse(spec).map_or_else(|_| spec.to_string(), |h| h.to_string())
}

/// How many lines [`controls_help`] returns.
pub const CONTROLS_LINES: usize = 4;

/// The "Controls" lines: how to dictate, dictate a polished prompt, go hands-free and cancel with
/// the keys that are in use for `config`, and what is wrong with the ones it names. (That is all
/// Dictum says about a hotkey that works, if badly: no message at every start.)
fn controls_help(config: &Config) -> [String; CONTROLS_LINES] {
    let (keys, problems) = config.bindings();
    let problem = |setting| problems.iter().find(|p| p.setting == setting);
    // After a sentence about the key used instead.
    let note = |setting| problem(setting).map(|p| format!(" ({})", p.what()));
    let (hotkey, hands_free, cancel) =
        (&keys.hotkey, hotkey::key_name(keys.hands_free), hotkey::key_name(keys.cancel));
    [
        match problem(KeySetting::Hotkey) {
            Some(p) if !p.works => p.short(),
            Some(p) if hotkey.goes_off_while_typing() => p.message.clone(),
            // The keys it takes away are in the lines about those.
            _ => format!("Hold {hotkey} and speak; release to insert the text."),
        },
        match (problem(KeySetting::PolishHotkey), &keys.polish) {
            (Some(p), _) if p.works => p.message.clone(),
            (Some(p), _) => p.short(),
            (None, Some(polish)) => {
                format!("Hold {polish} instead for a polished prompt: cleaned up and structured by Claude.")
            }
            (None, None) => {
                "Pick a hotkey under “Polished prompts” to also dictate prompts Claude cleans up.".into()
            }
        },
        if hotkey.contains(keys.hands_free) {
            format!("Hands-free isn't available with {hotkey}, because {hands_free} is part of it.")
        } else if hotkey.contains(keys.cancel) {
            format!(
                "While holding, tap {hands_free} to go hands-free; pressing the hotkey again discards it."
            )
        } else if let Some(note) = note(KeySetting::HandsFreeKey) {
            format!("While holding, tap {hands_free} to keep recording hands-free{note}.")
        } else {
            format!(
                "While holding, tap {hands_free} to keep recording hands-free; press the hotkey again to finish."
            )
        },
        if hotkey.contains(keys.cancel) {
            format!("Press {cancel} after releasing the hotkey, until the text is in, to discard it.")
        } else {
            let note = note(KeySetting::CancelKey).unwrap_or_default();
            format!("Press {cancel} while recording, or until the text is in, to discard it{note}.")
        },
    ]
}

/// Reads the hotkey field back into a spec. `current` is kept as written when the field still
/// means the same hotkey; presets are written the way they are listed.
pub fn hotkey_spec(text: &str, current: &str) -> Result<String> {
    spec_from(text, current, &HOTKEY_PRESETS)
}

/// Reads the polish hotkey field back into a spec, like [`hotkey_spec`]; [`POLISH_OFF`] or an
/// empty field is no polish hotkey (an empty spec).
pub fn polish_hotkey_spec(text: &str, current: &str) -> Result<String> {
    let text = text.trim();
    if text.is_empty() || text.eq_ignore_ascii_case(POLISH_OFF) {
        return Ok(String::new());
    }
    spec_from(text, current, &POLISH_PRESETS)
}

fn spec_from(text: &str, current: &str, presets: &[&str]) -> Result<String> {
    let hotkey = Hotkey::parse(text).with_context(|| format!("“{}” is not a valid hotkey", text.trim()))?;
    if Hotkey::parse(current).is_ok_and(|c| c == hotkey) {
        return Ok(current.to_string());
    }
    if let Some(preset) = presets.iter().find(|p| Hotkey::parse(p).is_ok_and(|p| p == hotkey)) {
        return Ok(preset.to_string());
    }
    Ok(text.split('+').map(|p| p.trim().to_ascii_lowercase().replace(' ', "_")).collect::<Vec<_>>().join("+"))
}

/// How the API key is shown: stars and its last 4 characters, which is how the Console lists
/// keys too. Enough to tell that a key is there, and which.
pub fn masked_key(key: &str) -> String {
    const SHOWN: usize = 4;
    let length = key.chars().count();
    if length == 0 {
        return String::new();
    }
    // Of something too short to be a key, nothing: 4 characters would be most of it.
    let shown = if length >= 3 * SHOWN { SHOWN } else { 0 };
    "*".repeat(8) + &key.chars().skip(length - shown).collect::<String>()
}

/// Reads the API key field back. The masked key as shown means "keep the current one"; anything
/// else is a newly pasted key, and an empty field removes it.
pub fn api_key(text: &str, current: &str) -> Result<String> {
    let text = text.trim();
    if !current.is_empty() && text == masked_key(current) {
        return Ok(current.to_string());
    }
    if text.contains('*') {
        bail!("Paste the whole API key: the field still has stars from the hidden one. Clear it first.");
    }
    if text.chars().any(char::is_whitespace) {
        bail!("An API key has no spaces or line breaks in it.");
    }
    if text.starts_with(config::KEY_ID_PREFIX) {
        bail!("{}", config::KEY_ID_HINT);
    }
    Ok(text.to_string())
}

/// Entries for the microphone drop-down as (label, setting), and the one to select. `devices` is
/// `None` until the device list has been read.
pub fn microphone_choices(current: &str, devices: Option<&[String]>) -> (Vec<(String, String)>, usize) {
    let mut choices = vec![("System default".to_string(), String::new())];
    if current.trim().is_empty() {
        choices.extend(devices.unwrap_or_default().iter().map(|d| (d.clone(), d.clone())));
        return (choices, 0);
    }
    let Some(devices) = devices else {
        choices.push((current.to_string(), current.to_string()));
        return (choices, 1);
    };
    choices.extend(devices.iter().map(|d| (d.clone(), d.clone())));
    // The device the setting picks (the first whose name contains it) keeps the setting as written.
    let wanted = current.trim().to_lowercase();
    match choices.iter().skip(1).position(|(name, _)| name.to_lowercase().contains(&wanted)) {
        Some(i) => {
            choices[i + 1].1 = current.to_string();
            (choices, i + 1)
        }
        None => {
            choices.push((format!("{current} (not connected)"), current.to_string()));
            let last = choices.len() - 1;
            (choices, last)
        }
    }
}

/// One term per line.
pub fn vocabulary_text(terms: &[String]) -> String {
    terms.join(NEWLINE)
}

/// One term per line; blank lines and repeats are dropped.
pub fn parse_vocabulary(text: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if !terms.iter().any(|t| t == line) {
            terms.push(line.to_string());
        }
    }
    terms
}

/// One `heard = written` pair per line.
pub fn replacements_text(replacements: &BTreeMap<String, String>) -> String {
    replacements
        .iter()
        .map(|(heard, written)| format!("{heard} = {written}"))
        .collect::<Vec<_>>()
        .join(NEWLINE)
}

/// Parses `heard = written` lines; blank lines are skipped and a later line wins over an earlier
/// one for the same phrase.
pub fn parse_replacements(text: &str) -> Result<BTreeMap<String, String>> {
    let mut replacements = BTreeMap::new();
    for (i, line) in text.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
        let Some((heard, written)) = line.split_once('=') else {
            bail!("replacement on line {} needs an “=”, as in: get hub = GitHub", i + 1);
        };
        let heard = heard.trim();
        if heard.is_empty() {
            bail!("replacement on line {} has nothing before the “=”", i + 1);
        }
        replacements.insert(heard.to_string(), written.trim().to_string());
    }
    Ok(replacements)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api_key::testing::{Fault, Memory};

    #[test]
    fn hotkey_round_trip() {
        assert_eq!(hotkey_label("right_ctrl"), "Right Ctrl");
        assert_eq!(hotkey_label("ctrl+banana"), "ctrl+banana");
        for spec in HOTKEY_PRESETS {
            assert_eq!(hotkey_spec(&hotkey_label(spec), "ctrl+k").unwrap(), spec);
        }
        // Unchanged hotkeys keep the user's spelling.
        assert_eq!(hotkey_spec("Ctrl+Win", "control+super").unwrap(), "control+super");
        assert_eq!(hotkey_spec(" Left Alt + Space ", "ctrl+win").unwrap(), "left_alt+space");
        let preset = if cfg!(target_os = "macos") { "ctrl+cmd" } else { "ctrl+win" };
        assert_eq!(hotkey_spec("control+super", "f13").unwrap(), preset);
        assert!(hotkey_spec("ctrl+banana", "ctrl+win").is_err());
        assert!(hotkey_spec("", "ctrl+win").is_err());
    }

    #[test]
    fn controls_help_names_the_keys() {
        let help = |text: &str| controls_help(&Config::parse(text).unwrap());
        let [hold, polish, hands_free, cancel] = help("hotkey = \"right_ctrl\"");
        assert_eq!(hold, "Hold Right Ctrl and speak; release to insert the text.");
        assert!(polish.contains("Pick a hotkey"));
        assert!(hands_free.contains("tap Space") && hands_free.contains("press the hotkey again"));
        assert_eq!(cancel, "Press Esc while recording, or until the text is in, to discard it.");
        let [_, polish, hands_free, _] =
            help("hotkey = \"ctrl+alt\"\nhands_free_key = \"f9\"\n[polish]\nhotkey = \"f14\"\n");
        assert!(polish.starts_with("Hold F14 instead") && polish.contains("polished prompt"));
        assert!(hands_free.contains("tap F9"));
    }

    #[test]
    fn the_controls_show_the_keys_in_use_and_what_is_wrong() {
        let default = Hotkey::parse(&Config::default().hotkey).unwrap().to_string();
        let unseen = if Os::HERE == Os::MacOs { "caps_lock" } else { "fn" };
        let text = format!(
            "hotkey = \"{unseen}\"\nhands_free_key = \"nope\"\ncancel_key = \"nope\"\n\
             [polish]\nhotkey = \"{unseen}+shift\"\n"
        );
        let form = Form::new(Config::parse(&text).unwrap(), false);
        let window = Window::open(&form);
        let shown = |field| window.get(field).text().to_string();
        let unseen = hotkey_label(unseen);
        assert_eq!(
            form.controls(&shown(Field::Hotkey), &shown(Field::PolishHotkey)).unwrap(),
            [
                format!("{unseen} can't be the hotkey. Using {default} instead."),
                format!("{unseen}+Shift can't be the hotkey for polished prompts. Polished prompts are off."),
                "While holding, tap Space to keep recording hands-free (`hands_free_key` can't be used).".into(),
                "Press Esc while recording, or until the text is in, to discard it (`cancel_key` can't be used)."
                    .into(),
            ]
        );
        // Not readable at all, and left alone.
        let form = old("ctrl+banana", "f14");
        let [hold, polish, ..] = form.controls("ctrl+banana", "F14").unwrap();
        assert!(hold.contains("banana") && hold.ends_with(&format!("Using {default} instead.")), "{hold}");
        assert!(polish.starts_with("Hold F14"));
        // Both on the same keys.
        let [_, polish, ..] = old("ctrl+alt", "").controls("Ctrl+Alt", "alt+ctrl").unwrap();
        assert!(polish.contains("is already the dictation hotkey. Polished prompts are off."), "{polish}");
    }

    /// The Windows dialog has one line for each, 412 units wide: some 130 characters of Segoe UI.
    #[test]
    fn the_controls_fit_their_lines() {
        let hotkeys =
            HOTKEY_PRESETS.into_iter().chain(["ctrl+shift+space", "ctrl+escape", "shift+space", "fn"]);
        for hotkey in hotkeys {
            for polish in POLISH_PRESETS.into_iter().chain(["", "ctrl+alt+space", "ctrl+shift", "fn"]) {
                let text = format!(
                    "hotkey = \"{hotkey}\"\nhands_free_key = \"space\"\n[polish]\nhotkey = \"{polish}\"\n"
                );
                for line in controls_help(&Config::parse(&text).unwrap()) {
                    assert!(line.chars().count() <= 120, "{}: {line}", line.chars().count());
                }
            }
        }
    }

    #[test]
    fn the_same_hotkey_cannot_be_picked_twice() {
        let form = old("ctrl+alt", "");
        let mut window = Window::open(&form);
        window.set(Field::PolishHotkey, Value::Text("alt+ctrl".into()));
        let problem = form.read(|f| window.get(f)).unwrap_err();
        assert_eq!(problem.field, Some(Field::PolishHotkey));
        assert!(problem.message.contains("is already the dictation hotkey"), "{}", problem.message);

        // `win+ctrl` is the preset, and the one in the file keeps its spelling.
        assert_eq!(hotkey_spec("F13+Ctrl", "ctrl+f13").unwrap(), "ctrl+f13");
        let form = old("ctrl+win", "f14");
        let mut window = Window::open(&form);
        window.set(Field::PolishHotkey, Value::Text("win+ctrl".into()));
        assert!(form.read(|f| window.get(f)).is_err());
    }

    /// A setup in use since 0.9: Shift turns the polish hotkey into the plain one.
    #[test]
    fn a_polish_hotkey_within_the_plain_one_is_fine() {
        const TEXT: &str = "hotkey = \"ctrl+shift+win\"\n\n[polish]\nhotkey = \"ctrl+win\"\n";
        let dir = std::env::temp_dir().join(format!("dictum-settings-within-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, TEXT).unwrap();
        let config = Config::load_or_create(&path).unwrap();
        for os in [Os::Windows, Os::MacOs] {
            let (bindings, problems) = config.bindings_on(os);
            assert!(problems.is_empty(), "{problems:?}");
            assert_eq!(bindings.polish, Some(Hotkey::parse("ctrl+win").unwrap()));
        }
        let mut form = Form::new(config, false);
        let mut window = Window::open(&form);
        let shown = |field| window.get(field).text().to_string();
        let [hold, polish, ..] = form.controls(&shown(Field::Hotkey), &shown(Field::PolishHotkey)).unwrap();
        assert_eq!(
            hold,
            format!("Hold {} and speak; release to insert the text.", hotkey_label("ctrl+shift+win"))
        );
        assert!(polish.starts_with(&format!("Hold {} instead", hotkey_label("ctrl+win"))), "{polish}");
        window.set(Field::Sounds, Value::Check(false));
        let changes = form.read(|f| window.get(f)).unwrap();
        assert_eq!(form.save(&path, &changes, |_| unreachable!()), Ok(true));
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("hotkey = \"ctrl+shift+win\"") && saved.contains("hotkey = \"ctrl+win\""));
        assert!(saved.contains("sounds = false"), "{saved}");
        // And it can be picked afresh.
        let form = old("ctrl+shift+win", "");
        let mut window = Window::open(&form);
        window.set(Field::PolishHotkey, Value::Text(hotkey_label("ctrl+win")));
        let picked = form.read(|f| window.get(f)).unwrap().config.bindings();
        assert_eq!((picked.0.polish, picked.1.len()), (Some(Hotkey::parse("ctrl+win").unwrap()), 0));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn every_preset_can_be_saved() {
        for os in [Os::Windows, Os::MacOs] {
            for hotkey in hotkey_presets(os) {
                for polish in polish_presets(os).into_iter().filter(|p| *p != hotkey) {
                    let mut config = Config { hotkey: hotkey.into(), ..Config::default() };
                    config.polish.hotkey = polish.into();
                    assert_eq!(config.bindings_on(os).1, [], "{hotkey} with {polish} on {os:?}");
                }
            }
        }
    }

    /// Settings as older versions wrote them, with hotkeys that are refused now.
    fn old(hotkey: &str, polish: &str) -> Form {
        let text = format!("hotkey = \"{hotkey}\"\n[polish]\nhotkey = \"{polish}\"\n");
        Form::new(Config::parse(&text).unwrap(), false)
    }

    #[test]
    fn a_refused_hotkey_from_before_does_not_block_other_settings() {
        for (hotkey, polish) in [
            ("ctrl+shift+space", ""),
            ("ctrl+shift+space", "ctrl+alt+space"),
            ("f13", "ctrl+alt+space"),
            ("f13", "f13"),
            ("ctrl+banana", "ctrl+banana"),
        ] {
            let form = old(hotkey, polish);
            let mut window = Window::open(&form);
            window.set(Field::Sounds, Value::Check(false));
            let config = form.read(|f| window.get(f)).unwrap().config;
            assert_eq!((config.hotkey.as_str(), config.polish.hotkey.as_str()), (hotkey, polish));
            assert!(!config.sounds);
        }
        // Fixing one of two works too.
        let form = old("ctrl+shift+space", "ctrl+alt+space");
        let mut window = Window::open(&form);
        window.set(Field::Hotkey, Value::Text("F13".into()));
        assert_eq!(form.read(|f| window.get(f)).unwrap().config.polish.hotkey, "ctrl+alt+space");
        // Another bad one doesn't, nor does moving onto the one of the other field.
        for (spec, field) in [("Shift+Space", Field::Hotkey), ("ctrl+alt+space", Field::Hotkey)] {
            window.set(Field::Hotkey, Value::Text(spec.into()));
            assert_eq!(form.read(|f| window.get(f)).unwrap_err().field, Some(field), "{spec}");
        }
    }

    #[test]
    fn a_new_hotkey_may_not_be_the_copy_hotkey() {
        let config = Config::parse("hotkey = \"f13\"\ncopy_last_hotkey = \"ctrl+alt+c\"\n").unwrap();
        let form = Form::new(config, false);
        for field in [Field::Hotkey, Field::PolishHotkey] {
            let mut window = Window::open(&form);
            window.set(field, Value::Text("Ctrl+Alt+C".into()));
            assert_eq!(form.read(|f| window.get(f)).unwrap_err().field, Some(field));
        }
    }

    #[test]
    fn the_controls_say_what_is_wrong_with_a_hotkey_that_works_badly() {
        let form = old("ctrl+shift+space", "right_ctrl+space");
        let [hold, polish, hands_free, cancel] =
            form.controls("Ctrl+Shift+Space", "Right Ctrl+Space").unwrap();
        assert!(hold.starts_with("Hold Ctrl+Shift+Space"));
        assert!(polish.starts_with("Right Ctrl+Space works badly for polished prompts"), "{polish}");
        assert_eq!(
            hands_free,
            "Hands-free isn't available with Ctrl+Shift+Space, because Space is part of it."
        );
        assert!(cancel.starts_with("Press Esc while recording"));

        let [_, _, hands_free, cancel] = form.controls("Ctrl+Esc", POLISH_OFF).unwrap();
        assert!(hands_free.contains("pressing the hotkey again discards it"), "{hands_free}");
        assert!(cancel.starts_with("Press Esc after releasing the hotkey"), "{cancel}");
        // Typing, and Space is part of it as well.
        let [hold, _, hands_free, _] = form.controls("Shift+Space", POLISH_OFF).unwrap();
        assert!(hold.contains("works badly as the hotkey: it goes off while you type"), "{hold}");
        assert!(hands_free.starts_with("Hands-free isn't available"), "{hands_free}");

        let [hold, polish, hands_free, _] = form.controls("F13", POLISH_OFF).unwrap();
        assert!(hold.starts_with("Hold F13") && polish.contains("Pick a hotkey"));
        assert!(hands_free.contains("tap Space"));
    }

    #[test]
    fn polish_hotkey_round_trip() {
        for spec in POLISH_PRESETS {
            assert_eq!(polish_hotkey_spec(&hotkey_label(spec), "").unwrap(), spec);
        }
        assert_eq!(polish_hotkey_spec(POLISH_OFF, "right_alt").unwrap(), "");
        assert_eq!(polish_hotkey_spec("  ", "right_alt").unwrap(), "");
        assert_eq!(polish_hotkey_spec("Right Alt", "ralt").unwrap(), "ralt", "unchanged keeps the spelling");
        assert!(polish_hotkey_spec("ctrl+banana", "").is_err());
    }

    #[test]
    fn polish_hotkey_field_is_read_and_checked() {
        let form = Form::new(sample(), false);
        let mut window = Window::open(&form);
        assert_eq!(window.get(Field::PolishHotkey), Value::Text(POLISH_OFF.into()));
        assert_eq!(form.options(Field::PolishHotkey)[0], POLISH_OFF);
        assert_eq!(form.options(Field::PolishHotkey).len(), POLISH_PRESETS.len() + 1);
        assert_eq!(form.read(|f| window.get(f)).unwrap().config.polish.hotkey, "");

        window.set(Field::PolishHotkey, Value::Text(hotkey_label(POLISH_PRESETS[0])));
        assert_eq!(form.read(|f| window.get(f)).unwrap().config.polish.hotkey, POLISH_PRESETS[0]);

        // The same key as the dictation hotkey, or one using the hands-free key, can't be saved.
        window.set(Field::PolishHotkey, Value::Text("Right Ctrl".into()));
        assert_eq!(form.read(|f| window.get(f)).unwrap_err().field, Some(Field::PolishHotkey));
        window.set(Field::PolishHotkey, Value::Text("right_alt+space".into()));
        assert_eq!(form.read(|f| window.get(f)).unwrap_err().field, Some(Field::PolishHotkey));
        // ...unless the dictation hotkey moves out of the way.
        window.set(Field::PolishHotkey, Value::Text("Right Ctrl".into()));
        window.set(Field::Hotkey, Value::Text("F13".into()));
        assert_eq!(form.read(|f| window.get(f)).unwrap().config.polish.hotkey, "right_ctrl");
    }

    #[test]
    fn microphone_choices_keep_the_setting() {
        let devices = ["Microphone (Realtek Audio)".to_string(), "Headset (USB Audio)".to_string()];
        let (choices, selected) = microphone_choices("", Some(&devices));
        assert_eq!(choices.len(), 3);
        assert_eq!((choices[0].1.as_str(), selected), ("", 0));

        let (choices, selected) = microphone_choices("usb", Some(&devices));
        assert_eq!(selected, 2);
        assert_eq!(choices[2], ("Headset (USB Audio)".to_string(), "usb".to_string()));
        assert_eq!(choices[1].1, "Microphone (Realtek Audio)");

        let (choices, selected) = microphone_choices("Blue Yeti", Some(&devices));
        assert_eq!(choices[selected], ("Blue Yeti (not connected)".to_string(), "Blue Yeti".to_string()));

        let (choices, selected) = microphone_choices("Blue Yeti", None);
        assert_eq!(choices[selected], ("Blue Yeti".to_string(), "Blue Yeti".to_string()));
    }

    #[test]
    fn vocabulary_round_trip() {
        let terms = vec!["Claude Code".to_string(), "shadcn".to_string()];
        assert_eq!(parse_vocabulary(&vocabulary_text(&terms)), terms);
        assert_eq!(parse_vocabulary("  Vercel \r\n\r\nConvex\nVercel\n"), vec!["Vercel", "Convex"]);
        assert!(parse_vocabulary(" \r\n").is_empty());
    }

    /// The window as a platform would show it: every field's initial value, editable.
    struct Window {
        values: Vec<(Field, Value)>,
    }

    impl Window {
        fn open(form: &Form) -> Self {
            let fields = Section::ALL.iter().flat_map(|s| s.fields());
            Self { values: fields.map(|&f| (f, form.initial(f))).collect() }
        }

        fn get(&self, field: Field) -> Value {
            self.values.iter().find(|(f, _)| *f == field).unwrap().1.clone()
        }

        fn set(&mut self, field: Field, value: Value) {
            self.values.iter_mut().find(|(f, _)| *f == field).unwrap().1 = value;
        }
    }

    fn sample() -> Config {
        Config::parse(
            "hotkey = \"right_ctrl\"\nvocabulary = [\"Vercel\", \"Claude Code\"]\n\
             [replacements]\n\"get hub\" = \"GitHub\"\n",
        )
        .unwrap()
    }

    #[test]
    fn every_field_appears_once() {
        let fields: Vec<Field> = Section::ALL.iter().flat_map(|s| s.fields()).copied().collect();
        for field in &fields {
            assert_eq!(fields.iter().filter(|f| *f == field).count(), 1, "{field:?}");
            let (Control::Choice { label, .. }
            | Control::Check { label }
            | Control::Text { label, .. }
            | Control::Lines { label }) = field.control();
            assert!(!plain(label).contains('&'));
        }
        assert_eq!(fields.len(), 15);
    }

    #[test]
    fn unchanged_window_reads_back_the_same_settings() {
        let original = sample();
        let form = Form::new(original.clone(), true);
        let window = Window::open(&form);
        assert_eq!(window.get(Field::Hotkey), Value::Text("Right Ctrl".into()));
        assert_eq!(window.get(Field::Microphone), Value::Choice(Some(0)));
        assert_eq!(form.options(Field::InsertMethod).len(), 2);
        assert_eq!(form.options(Field::Hotkey).len(), HOTKEY_PRESETS.len());

        let changes = form.read(|f| window.get(f)).unwrap();
        assert!(changes.autostart);
        let c = &changes.config;
        assert_eq!(c.hotkey, original.hotkey);
        assert_eq!(c.vocabulary, original.vocabulary);
        assert_eq!(c.replacements, original.replacements);
        assert_eq!(
            (c.sounds, c.indicator, c.insert_method),
            (original.sounds, original.indicator, original.insert_method)
        );
        assert_eq!(c.microphone, "");
    }

    #[test]
    fn edits_reach_the_settings() {
        let form = Form::new(sample(), false);
        let mut window = Window::open(&form);
        window.set(Field::Hotkey, Value::Text("Ctrl+Shift+F9".into()));
        window.set(Field::Sounds, Value::Check(false));
        window.set(Field::InsertMethod, Value::Choice(Some(1)));
        window.set(Field::Autostart, Value::Check(true));
        window.set(Field::Vocabulary, Value::Text("pnpm\nVercel\n\npnpm".into()));
        let changes = form.read(|f| window.get(f)).unwrap();
        assert_eq!(changes.config.hotkey, "ctrl+shift+f9");
        assert!(!changes.config.sounds);
        assert_eq!(changes.config.insert_method, InsertMethod::Type);
        assert!(changes.autostart);
        assert_eq!(changes.config.vocabulary, vec!["pnpm", "Vercel"]);
    }

    #[test]
    fn problems_name_the_field() {
        let form = Form::new(sample(), false);
        let mut window = Window::open(&form);
        window.set(Field::Hotkey, Value::Text("ctrl+banana".into()));
        let problem = form.read(|f| window.get(f)).unwrap_err();
        assert_eq!(problem.field, Some(Field::Hotkey));
        assert!(problem.message.contains("ctrl+banana") && problem.message.contains(HOTKEY_HINT));

        // Valid, but it would fire while typing, or use the hands-free key.
        for (spec, why) in [("d", "while you type"), ("Ctrl+Shift+Space", "hands-free")] {
            window.set(Field::Hotkey, Value::Text(spec.into()));
            let problem = form.read(|f| window.get(f)).unwrap_err();
            assert_eq!(problem.field, Some(Field::Hotkey));
            assert!(problem.message.contains(why), "{}", problem.message);
        }

        window.set(Field::Hotkey, Value::Text("Right Ctrl".into()));
        window.set(Field::Replacements, Value::Text("no equals sign".into()));
        assert_eq!(form.read(|f| window.get(f)).unwrap_err().field, Some(Field::Replacements));
    }

    #[test]
    fn restore_clipboard_only_applies_to_pasting() {
        let form = Form::new(sample(), false);
        let mut window = Window::open(&form);
        assert!(Form::enabled(Field::RestoreClipboard, |f| window.get(f)));
        window.set(Field::InsertMethod, Value::Choice(Some(1)));
        assert!(!Form::enabled(Field::RestoreClipboard, |f| window.get(f)));
        assert!(Form::enabled(Field::Sounds, |f| window.get(f)));
    }

    #[test]
    fn found_microphones_keep_the_selection() {
        let mut form = Form::new(Config::parse("microphone = \"usb\"").unwrap(), false);
        assert_eq!(form.initial(Field::Microphone), Value::Choice(Some(1)));
        let devices = ["Built-in Microphone".to_string(), "Headset (USB Audio)".to_string()];
        let (labels, selected) = form.devices_found(&devices, Some(1));
        assert_eq!((labels.len(), selected), (3, 2));
        let mut window = Window::open(&form);
        window.set(Field::Microphone, Value::Choice(Some(selected)));
        assert_eq!(form.read(|f| window.get(f)).unwrap().config.microphone, "usb");
        window.set(Field::Microphone, Value::Choice(Some(1)));
        assert_eq!(form.read(|f| window.get(f)).unwrap().config.microphone, "Built-in Microphone");
    }

    #[test]
    fn controls_follow_the_hotkey() {
        let form = Form::new(sample(), false);
        assert!(form.controls("Right Ctrl", POLISH_OFF).unwrap()[0].contains("Hold Right Ctrl"));
        assert!(form.controls("Right Ctrl", "F14").unwrap()[1].contains("Hold F14"));
        assert!(form.controls("ctrl+", POLISH_OFF).is_none(), "still being typed");
        assert!(form.controls("Right Ctrl", "f14+").is_none(), "still being typed");
    }

    #[test]
    fn saving_writes_only_changes_and_sets_autostart() {
        let dir = std::env::temp_dir().join(format!("dictum-settings-save-{}", std::process::id()));
        let path = dir.join("config.toml");
        let _ = std::fs::remove_dir_all(&dir);
        let mut form = Form::new(Config::load_or_create(&path).unwrap(), false);
        let window = Window::open(&form);
        let mut changes = form.read(|f| window.get(f)).unwrap();
        assert_eq!(form.save(&path, &changes, |_| unreachable!("autostart unchanged")), Ok(false));

        changes.autostart = true;
        changes.config.sounds = false;
        let mut asked = None;
        let saved = form.save(&path, &changes, |on| {
            asked = Some(on);
            Ok(())
        });
        assert_eq!(saved, Ok(true));
        assert_eq!(asked, Some(true));
        assert!(!Config::load_or_create(&path).unwrap().sounds);

        let failed = form.save(&path, &Changes { autostart: false, ..changes }, |_| bail!("denied"));
        assert_eq!(failed.unwrap_err().field, Some(Field::Autostart));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn api_key_shows_its_end_and_round_trips() {
        assert_eq!(masked_key("sk-ant-abcdefgh"), "********efgh");
        assert_eq!(masked_key("abc"), "********");
        assert_eq!(masked_key(""), "");

        let current = "sk-ant-api03-secret";
        assert_eq!(api_key(&masked_key(current), current).unwrap(), current, "untouched");
        assert_eq!(api_key(" sk-ant-new \n", current).unwrap(), "sk-ant-new", "pasted");
        assert_eq!(api_key("", current).unwrap(), "", "cleared");
        assert!(api_key("sk-ant-api0******x", current).is_err(), "edited the stars");
        assert!(api_key("sk-ant new", "").is_err());
        let id = api_key("apikey_01Rj2N8SVvo6BePZj99NhmiT", current).unwrap_err().to_string();
        assert!(id.contains("ID") && id.contains("sk-ant-"), "{id}");
        // An ID saved before this check is shown masked and kept until it is replaced.
        assert_eq!(api_key(&masked_key("apikey_01abc"), "apikey_01abc").unwrap(), "apikey_01abc");
    }

    #[test]
    fn api_key_field_keeps_replaces_and_saves_the_key() {
        let original = Config::parse("[polish]\napi_key = \"sk-ant-api03-secret\"\n").unwrap();
        let form = Form::new(original, false);
        let mut window = Window::open(&form);
        assert_eq!(window.get(Field::ApiKey), Value::Text("********cret".into()));
        assert_eq!(form.read(|f| window.get(f)).unwrap().config.polish.api_key, "sk-ant-api03-secret");

        window.set(Field::ApiKey, Value::Text("sk-ant-api03-other".into()));
        assert_eq!(form.read(|f| window.get(f)).unwrap().config.polish.api_key, "sk-ant-api03-other");

        window.set(Field::ApiKey, Value::Text("sk-ant-api***".into()));
        assert_eq!(form.read(|f| window.get(f)).unwrap_err().field, Some(Field::ApiKey));
    }

    /// Opens the window on `text`, sets the API key field and saves. Returns the outcome and the file.
    fn save_key(name: &str, text: &str, store: &Memory, field: &str) -> (Result<bool, Problem>, String) {
        let dir = std::env::temp_dir().join(format!("dictum-settings-key-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, text).unwrap();
        let config = Config::load_or_create(&path).unwrap();
        let stored = api_key::stored(&config, store);
        let mut form = Form::new(config, false).with_key_store(Box::new(store.clone()), stored);
        let mut window = Window::open(&form);
        window.set(Field::ApiKey, Value::Text(field.into()));
        let changes = form.read(|f| window.get(f)).unwrap();
        let saved = form.save(&path, &changes, |_| unreachable!());
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        (saved, text)
    }

    #[test]
    fn a_new_api_key_goes_into_the_store() {
        const EMPTY: &str = "[polish]\nhotkey = \"f14\" # mine\napi_key = \"\"\n";
        const OLD: &str = "sk-ant-api03-old1";
        let in_file = EMPTY.replace("\"\"", "\"sk-ant-api03-old1\"");
        // Shown masked, and left alone if it is.
        let store = Memory::with(OLD);
        assert_eq!(save_key("same", EMPTY, &store, "********old1"), (Ok(false), EMPTY.into()));
        assert_eq!(store.key().as_deref(), Some(OLD));
        // A new one never touches the file, but asks for the restart all the same.
        for (store, text) in
            [(Memory::default(), EMPTY), (Memory::with(OLD), EMPTY), (Memory::default(), &in_file)]
        {
            assert_eq!(save_key("new", text, &store, "sk-ant-new"), (Ok(true), EMPTY.into()));
            assert_eq!(store.key().as_deref(), Some("sk-ant-new"));
        }
        // Removed for good, wherever it was.
        for (store, text) in [(Memory::with(OLD), EMPTY), (Memory::with(OLD), &in_file)] {
            assert_eq!(save_key("remove", text, &store, ""), (Ok(true), EMPTY.into()));
            assert_eq!(store.key(), None);
        }
        // No table is added for nothing.
        let store = Memory::default();
        assert_eq!(
            save_key("bare", "sounds = true\n", &store, "sk-ant-new"),
            (Ok(true), "sounds = true\n".into())
        );
    }

    #[test]
    fn a_store_that_fails_loses_no_key() {
        const EMPTY: &str = "[polish]\napi_key = \"\"\n";
        let with_key = |key: &str| EMPTY.replace("\"\"", &format!("\"{key}\""));
        for fault in [Fault::Write, Fault::Read, Fault::Forgets, Fault::Garbles] {
            let (saved, text) = save_key("fails", EMPTY, &Memory::failing(fault), "sk-ant-new");
            assert_eq!((saved, text), (Ok(true), with_key("sk-ant-new")), "{fault:?}");
        }
        // One that can't be read is not removed by saving something else.
        let store = Memory::with("sk-ant-old");
        store.fault.set(Fault::Read);
        assert_eq!(save_key("unread", EMPTY, &store, ""), (Ok(false), EMPTY.into()));
        assert_eq!(store.key().as_deref(), Some("sk-ant-old"));
        // Whoever removes a key must know if it is still there.
        let store = Memory::with("sk-ant-api03-old1");
        store.fault.set(Fault::Delete);
        let (saved, text) = save_key("undeleted", EMPTY, &store, "");
        assert_eq!((saved.unwrap_err().field, text.as_str()), (Some(Field::ApiKey), EMPTY));
    }

    #[test]
    fn a_failed_save_leaves_the_stored_key_alone() {
        for before in [None, Some("sk-ant-api03-old1")] {
            let store = before.map_or_else(Memory::default, Memory::with);
            let stored = api_key::stored(&sample(), &store);
            let mut form = Form::new(sample(), false).with_key_store(Box::new(store.clone()), stored);
            let mut window = Window::open(&form);
            window.set(Field::ApiKey, Value::Text("sk-ant-new".into()));
            let changes = form.read(|f| window.get(f)).unwrap();
            // The settings file is a folder: it can't be read or written. (Not `temp_dir()`: that
            // ends in a backslash on Windows, which then says that there is no such file.)
            let folder = Path::new(env!("CARGO_MANIFEST_DIR"));
            let saved = form.save(folder, &changes, |_| unreachable!());
            assert!(saved.unwrap_err().message.contains("Could not save"));
            assert_eq!(store.key().as_deref(), before);
        }
    }

    #[test]
    fn replacements_round_trip() {
        let map: BTreeMap<String, String> =
            [("get hub", "GitHub"), ("versal", "Vercel")].map(|(a, b)| (a.into(), b.into())).into();
        assert_eq!(parse_replacements(&replacements_text(&map)).unwrap(), map);
        let parsed = parse_replacements("get hub=GitHub\r\n\r\n  um =  \nget hub = Github\n").unwrap();
        assert_eq!(parsed["get hub"], "Github");
        assert_eq!(parsed["um"], "");
        assert!(parse_replacements("ok = fine\nmissing equals").unwrap_err().to_string().contains("line 2"));
        assert!(parse_replacements(" = GitHub").is_err());
    }
}
