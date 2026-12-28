//! User settings: a commented TOML file, created with defaults on first run.

use std::collections::BTreeMap;
use std::fmt;
use std::io::Write;
use std::ops::Range;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use toml_edit::{Array, DocumentMut, Item, Table, Value};

use crate::hotkey::{self, Hotkey, Key, Os, Refusal};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InsertMethod {
    /// Put the text on the clipboard and press Ctrl+V / Cmd+V (fast, works almost everywhere).
    Paste,
    /// Type the text as synthetic key presses (never touches the clipboard).
    Type,
}

impl InsertMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            InsertMethod::Paste => "paste",
            InsertMethod::Type => "type",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceSetting {
    Cpu,
    Gpu,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
pub enum ModelSetting {
    /// Parakeet TDT 0.6B v3 (25 European languages, including English and Bulgarian).
    #[default]
    #[serde(rename = "parakeet-v3", alias = "multilingual")]
    ParakeetV3,
    /// Parakeet TDT 0.6B v2 (English-only; lower English WER and smaller decoder).
    #[serde(rename = "parakeet-v2", alias = "english")]
    ParakeetV2,
}

impl ModelSetting {
    pub fn spec(self) -> &'static dictum_engine::model::ModelSpec {
        match self {
            ModelSetting::ParakeetV3 => &dictum_engine::model::PARAKEET_TDT_V3_INT8,
            ModelSetting::ParakeetV2 => &dictum_engine::model::PARAKEET_TDT_V2_INT8,
        }
    }
}

/// The second hotkey: dictations rewritten by Claude into a clean coding prompt.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct PolishConfig {
    /// Empty: no polish hotkey.
    pub hotkey: String,
    /// Anthropic API key. In the file only until it has been moved to the system's credential store
    /// (`api_key.rs`); empty means the `ANTHROPIC_API_KEY` environment variable.
    pub api_key: String,
    pub model: String,
    /// After this long past the release, the unpolished text is inserted instead.
    pub timeout_ms: u64,
    /// Added to the built-in instructions, e.g. the project's stack or preferred structure.
    pub instructions: String,
}

/// By hand, so the key can't end up in a log or an error through a `{:?}`.
impl fmt::Debug for PolishConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PolishConfig")
            .field("hotkey", &self.hotkey)
            .field("api_key", &if self.api_key.is_empty() { "none" } else { "set" })
            .field("model", &self.model)
            .field("timeout_ms", &self.timeout_ms)
            .finish_non_exhaustive()
    }
}

impl Default for PolishConfig {
    fn default() -> Self {
        Self {
            hotkey: String::new(),
            api_key: String::new(),
            model: "claude-haiku-5-5".to_string(),
            timeout_ms: 4000,
            instructions: String::new(),
        }
    }
}

/// What the Console lists for each key ("apikey_01…"); the key itself starts with "sk-ant-".
pub const KEY_ID_PREFIX: &str = "apikey_";

/// Why a pasted API key can't be right.
pub const KEY_ID_HINT: &str = "That is the key's ID from the Console's list of keys, not the key \
    itself. An API key starts with “sk-ant-”; the Console shows it only once, when you create it.";

impl PolishConfig {
    /// The configured key, or `ANTHROPIC_API_KEY` from the environment.
    pub fn api_key(&self) -> Option<String> {
        let key = self.api_key.trim();
        if !key.is_empty() {
            return Some(key.to_string());
        }
        std::env::var("ANTHROPIC_API_KEY").ok().map(|k| k.trim().to_string()).filter(|k| !k.is_empty())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    pub hotkey: String,
    pub hands_free_key: String,
    pub cancel_key: String,
    /// Empty: no hotkey for it (the tray menu always has it).
    pub copy_last_hotkey: String,
    pub insert_method: InsertMethod,
    pub restore_clipboard: bool,
    pub trailing_space: bool,
    pub remove_fillers: bool,
    pub remove_stutters: bool,
    pub voice_commands: bool,
    pub sounds: bool,
    pub indicator: bool,
    pub live_preview: bool,
    pub microphone: String,
    pub device: DeviceSetting,
    pub model: ModelSetting,
    pub threads: usize,
    pub model_dir: Option<PathBuf>,
    pub max_recording_secs: u32,
    pub vocabulary: Vec<String>,
    pub replacements: BTreeMap<String, String>,
    pub polish: PolishConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            hotkey: default_hotkey(Os::HERE).to_string(),
            hands_free_key: "space".to_string(),
            cancel_key: "escape".to_string(),
            copy_last_hotkey: String::new(),
            insert_method: InsertMethod::Paste,
            restore_clipboard: true,
            trailing_space: true,
            remove_fillers: true,
            remove_stutters: true,
            voice_commands: false,
            sounds: true,
            indicator: true,
            live_preview: true,
            microphone: String::new(),
            device: DeviceSetting::Cpu,
            model: ModelSetting::ParakeetV3,
            threads: 0,
            model_dir: None,
            max_recording_secs: 600,
            vocabulary: Vec::new(),
            replacements: BTreeMap::new(),
            polish: PolishConfig::default(),
        }
    }
}

/// Ready-to-use key bindings.
#[derive(Debug, Clone)]
pub struct Bindings {
    pub hotkey: Hotkey,
    /// The hotkey for polished dictations, if one is set.
    pub polish: Option<Hotkey>,
    /// The hotkey that copies the last dictation, if one is set.
    pub copy_last: Option<Hotkey>,
    pub hands_free: Key,
    pub cancel: Key,
}

/// A setting that names keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeySetting {
    Hotkey,
    PolishHotkey,
    CopyLastHotkey,
    HandsFreeKey,
    CancelKey,
}

/// Something wrong with a [`KeySetting`], in whole sentences.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyProblem {
    pub setting: KeySetting,
    pub message: String,
    /// What Dictum does about it, or the user could.
    pub meanwhile: String,
    /// The setting is in use all the same; it only works badly.
    pub works: bool,
}

impl KeyProblem {
    /// For the tray's tooltip, which has little room: without the reason.
    pub fn short(&self) -> String {
        format!("{}. {}", self.what(), self.meanwhile)
    }

    /// Only what is wrong, without the reason or a full stop.
    pub fn what(&self) -> &str {
        self.message.split_once(": ").map_or(self.message.as_str(), |(what, _)| what).trim_end_matches('.')
    }
}

impl fmt::Display for KeyProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.message, self.meanwhile)
    }
}

impl Config {
    /// The bindings to use, and what is wrong with the settings behind them. A bad setting never
    /// keeps Dictum from working: a hotkey that fires stays in use, and one that can't is
    /// replaced by the default (or left out, if it is an optional one).
    pub fn bindings(&self) -> (Bindings, Vec<KeyProblem>) {
        self.bindings_on(Os::HERE)
    }

    /// [`Self::bindings`] for a given system, so each one's rules are tested everywhere.
    pub fn bindings_on(&self, os: Os) -> (Bindings, Vec<KeyProblem>) {
        let mut problems = Vec::new();
        let mut add = |setting, message, meanwhile, works| {
            problems.push(KeyProblem { setting, message, meanwhile, works });
        };

        let mut key = |setting, name: &str, spec: &str, default: Key| {
            let parsed = hotkey::parse_key(spec).map_err(|e| format!("{e:#}")).and_then(|key| {
                let alone = Hotkey { combo: vec![hotkey::KeyMatch::Exact(key)] };
                // Only whether it can fire matters: Space on its own is fine here.
                match alone.refusal(os, Key::Escape, Key::Escape) {
                    Some(Refusal { reason, fires: false }) => Err(reason),
                    _ => Ok(key),
                }
            });
            parsed.unwrap_or_else(|reason| {
                let using = format!("Using {} instead.", hotkey::key_name(default));
                add(setting, format!("`{name}` can't be used: {reason}."), using, false);
                default
            })
        };
        let mut hands_free =
            key(KeySetting::HandsFreeKey, "hands_free_key", &self.hands_free_key, Key::Space);
        let mut cancel = key(KeySetting::CancelKey, "cancel_key", &self.cancel_key, Key::Escape);
        if hands_free == cancel {
            let message = "`hands_free_key` and `cancel_key` are the same key.".to_string();
            add(KeySetting::HandsFreeKey, message, "Using Space and Esc instead.".into(), false);
            (hands_free, cancel) = (Key::Space, Key::Escape);
        }

        const PICK: &str = "Pick another one in Settings.";
        let hotkey = match usable(&self.hotkey, |h| h.refusal(os, hands_free, cancel)) {
            Ok(hotkey) => hotkey,
            Err((Some(hotkey), reason)) => {
                add(
                    KeySetting::Hotkey,
                    format!("{hotkey} works badly as the hotkey: {reason}."),
                    PICK.into(),
                    true,
                );
                hotkey
            }
            Err((None, reason)) => {
                let default = Hotkey::parse(default_hotkey(os)).expect("the default hotkey is valid");
                let message = format!("{} can't be the hotkey: {reason}.", shown(&self.hotkey));
                add(KeySetting::Hotkey, message, format!("Using {default} instead."), false);
                if default.contains(hands_free) || default.contains(cancel) {
                    (hands_free, cancel) = (Key::Space, Key::Escape);
                }
                default
            }
        };

        let polish = match self.polish.hotkey.trim() {
            "" => None,
            spec => match usable(spec, |h| h.refusal(os, hands_free, cancel)) {
                // Dictations meant to stay here must not go to the LLM, so the plain one wins. If
                // any press tells them apart, `hotkey::Machine` does.
                Ok(polish) | Err((Some(polish), _)) if polish.same_presses(&hotkey) => {
                    let message = format!("{polish} is already the dictation hotkey.");
                    add(KeySetting::PolishHotkey, message, "Polished prompts are off.".into(), false);
                    None
                }
                Ok(polish) => Some(polish),
                Err((Some(polish), mut reason)) => {
                    // Then the plain one goes off on the way to this one.
                    if hotkey.is_part_of(&polish) {
                        for (key, does) in [(hands_free, "makes it hands-free"), (cancel, "cancels it")] {
                            if polish.contains(key) {
                                let key = hotkey::key_name(key);
                                reason = format!("{hotkey} starts first, and {key} then {does}");
                                break;
                            }
                        }
                    }
                    add(
                        KeySetting::PolishHotkey,
                        format!("{polish} works badly for polished prompts: {reason}."),
                        PICK.into(),
                        true,
                    );
                    Some(polish)
                }
                Err((None, reason)) => {
                    let message =
                        format!("{} can't be the hotkey for polished prompts: {reason}.", shown(spec));
                    add(KeySetting::PolishHotkey, message, "Polished prompts are off.".into(), false);
                    None
                }
            },
        };

        let copy_last = match self.copy_last_hotkey.trim() {
            "" => None,
            spec => match usable(spec, |h| h.copy_refusal(os, hands_free, cancel)) {
                Ok(copy) if copy.overlaps(&hotkey) || polish.as_ref().is_some_and(|p| copy.overlaps(p)) => {
                    let message = format!("`copy_last_hotkey` is {copy}, which already dictates.");
                    add(KeySetting::CopyLastHotkey, message, "It is off.".into(), false);
                    None
                }
                Ok(copy) => Some(copy),
                Err((_, reason)) => {
                    let message = format!("`copy_last_hotkey` can't be {}: {reason}.", shown(spec));
                    add(KeySetting::CopyLastHotkey, message, "It is off.".into(), false);
                    None
                }
            },
        };
        (Bindings { hotkey, polish, copy_last, hands_free, cancel }, problems)
    }

    pub fn text_options(&self) -> dictum_engine::text::TextOptions {
        dictum_engine::text::TextOptions {
            remove_fillers: self.remove_fillers,
            remove_stutters: self.remove_stutters,
            voice_commands: self.voice_commands,
            vocabulary: self.vocabulary.clone(),
            replacements: self.replacements.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        }
    }

    pub fn engine_options(&self) -> dictum_engine::EngineOptions {
        dictum_engine::EngineOptions {
            device: match self.device {
                DeviceSetting::Cpu => dictum_engine::Device::Cpu,
                DeviceSetting::Gpu => dictum_engine::Device::Gpu,
            },
            threads: self.threads,
            vocabulary: self.vocabulary.clone(),
        }
    }

    /// The settings in `text`. Whether the keys they name can be used is up to
    /// [`Self::bindings`].
    pub fn parse(text: &str) -> Result<Self> {
        toml::from_str(text).map_err(|e: toml::de::Error| anyhow!(Mistake::find(text, e.span())))
    }

    /// Loads the config, writing the commented default file if there is none.
    pub fn load_or_create(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text).with_context(|| format!("error in {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Some(dir) = path.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                write_file(path, &default_file())
                    .with_context(|| format!("failed to write {}", path.display()))?;
                Ok(Self::default())
            }
            Err(e) => Err(e).with_context(|| format!("failed to read {}", path.display())),
        }
    }
}

fn default_hotkey(os: Os) -> &'static str {
    match os {
        Os::Windows => "ctrl+win",
        Os::MacOs => "fn",
    }
}

/// A hotkey as Dictum names it, or as written if it isn't one.
fn shown(spec: &str) -> String {
    Hotkey::parse(spec).map_or_else(|_| hotkey::quoted(spec), |h| h.to_string())
}

/// The hotkey `spec` names, or why it shouldn't be used and the hotkey if it fires all the same.
fn usable(
    spec: &str,
    refusal: impl Fn(&Hotkey) -> Option<Refusal>,
) -> Result<Hotkey, (Option<Hotkey>, String)> {
    let hotkey = Hotkey::parse(spec).map_err(|e| (None, format!("{e:#}")))?;
    match refusal(&hotkey) {
        None => Ok(hotkey),
        Some(refusal) => Err((refusal.fires.then_some(hotkey), refusal.reason)),
    }
}

/// Where a settings file is wrong. Neither the file is quoted nor the parser's message, which
/// does: the line could hold the API key, and this goes to the log and into dialogs. Only names
/// of settings that exist are repeated.
#[derive(Debug)]
pub struct Mistake {
    line: Option<usize>,
    setting: Option<String>,
    /// The file can't be read at all from there on; otherwise it is the value that is wrong.
    syntax: bool,
}

impl Mistake {
    fn find(text: &str, span: Option<Range<usize>>) -> Self {
        let syntax = text.parse::<DocumentMut>().is_err();
        let Some(before) = span.and_then(|span| text.get(..span.start.min(text.len()))) else {
            return Self { line: None, setting: None, syntax };
        };
        let line = before.matches('\n').count();
        let name = text.lines().nth(line).and_then(|l| l.split_once('=')).map(|(name, _)| name.trim());
        let setting = name.filter(|name| is_setting(name)).map(String::from);
        Self { line: Some(line + 1), setting, syntax }
    }

    /// For the tray's tooltip, which has little room.
    pub fn short(&self) -> String {
        format!("{} {}", self.place(), if self.syntax { "can't be read" } else { "has a wrong value" })
    }

    fn place(&self) -> String {
        match (self.line, &self.setting) {
            (Some(line), Some(name)) => format!("line {line} (`{name}`)"),
            (Some(line), None) => format!("line {line}"),
            (None, _) => "a setting".into(),
        }
    }
}

impl fmt::Display for Mistake {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let what = if self.syntax {
            "can't be read (text needs quotes, and every setting goes on its own line: name = value)"
        } else {
            "has a value of the wrong kind or one Dictum doesn't know"
        };
        write!(f, "{} {what}", self.place())
    }
}

impl std::error::Error for Mistake {}

fn is_setting(name: &str) -> bool {
    let known = |table: &Table| table.contains_key(name);
    let defaults: DocumentMut = default_file().parse().expect("the default file is valid");
    name == "model_dir" || known(&defaults) || defaults["polish"].as_table().is_some_and(known)
}

/// Replaces the file at `path` in one step, so a crash can't leave half of it behind. It holds the
/// API key: a new file is readable by its owner only, and an existing one keeps its permissions.
fn write_file(path: &Path, text: &str) -> std::io::Result<()> {
    // Behind a link (say, into a dotfiles folder), the file itself is replaced, not the link.
    let path = &std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let temp = path.with_extension("toml.tmp");
    // Left by a crash; opening it below must make a new file, with our permissions.
    let _ = std::fs::remove_file(&temp);
    let written = write_new(&temp, path, text).and_then(|()| replace(path, &temp));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

/// Writes the new file `temp`, which will replace `path`.
fn write_new(temp: &Path, path: &Path, text: &str) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(temp)?;
    #[cfg(unix)]
    if let Ok(current) = std::fs::metadata(path) {
        file.set_permissions(current.permissions())?;
    }
    #[cfg(not(unix))]
    let _ = path; // `replace` keeps its permissions
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

#[cfg(not(windows))]
fn replace(path: &Path, temp: &Path) -> std::io::Result<()> {
    std::fs::rename(temp, path)
}

/// Renaming would give the file the folder's access rights; `ReplaceFileW` keeps its own.
#[cfg(windows)]
fn replace(path: &Path, temp: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;

    if !path.exists() {
        return std::fs::rename(temp, path);
    }
    let wide = |path: &Path| path.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<u16>>();
    let replaced = unsafe {
        ReplaceFileW(
            wide(path).as_ptr(),
            wide(temp).as_ptr(),
            std::ptr::null(),
            0,
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if replaced == 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
}

/// Writes the settings that differ between `from` and `to` into the config file, keeping its
/// comments, layout and every other setting. Returns whether the file changed.
pub fn save_changes(path: &Path, from: &Config, to: &Config) -> Result<bool> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => default_file(),
        Err(e) => return Err(e).with_context(|| format!("failed to read {}", path.display())),
    };
    let updated = edit(&text, from, to).with_context(|| format!("error in {}", path.display()))?;
    if updated == text {
        return Ok(false);
    }
    Config::parse(&updated).context("the new settings are invalid")?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    write_file(path, &updated).with_context(|| format!("failed to write {}", path.display()))?;
    Ok(true)
}

/// Takes the API key out of the file, which must still have `key`, and changes nothing else in it.
pub fn clear_api_key(path: &Path, key: &str) -> Result<()> {
    let text = std::fs::read_to_string(path).context("cannot read it")?;
    write_file(path, &without_api_key(&text, key)?).context("cannot write it")
}

fn without_api_key(text: &str, key: &str) -> Result<String> {
    // Errors must not carry the parser's message, which quotes the file.
    let doc = toml_edit::Document::parse(text).ok().context("it can't be read any more")?;
    let value = doc.get("polish").and_then(|polish| polish.get("api_key")).and_then(Item::as_value);
    let value = value.filter(|v| v.as_str().is_some_and(|v| v.trim() == key));
    let span = value.and_then(Value::span).context("it has another key now")?;
    let mut cleared = text.to_string();
    cleared.replace_range(span, "\"\"");
    let kept = Config::parse(&cleared)?.polish.api_key;
    if !kept.is_empty() {
        bail!("the key can't be found in it");
    }
    Ok(cleared)
}

/// The settings window's fields, written into `text` where they changed.
fn edit(text: &str, from: &Config, to: &Config) -> Result<String> {
    let mut doc: DocumentMut =
        text.parse().map_err(|e: toml_edit::TomlError| anyhow!(Mistake::find(text, e.span())))?;
    let root = doc.as_table_mut();
    let mut set = |key: &str, changed: bool, value: Value| {
        if changed {
            set_value(root, key, value);
        }
    };
    set("hotkey", from.hotkey != to.hotkey, to.hotkey.as_str().into());
    set("insert_method", from.insert_method != to.insert_method, to.insert_method.as_str().into());
    set("restore_clipboard", from.restore_clipboard != to.restore_clipboard, to.restore_clipboard.into());
    set("trailing_space", from.trailing_space != to.trailing_space, to.trailing_space.into());
    set("remove_fillers", from.remove_fillers != to.remove_fillers, to.remove_fillers.into());
    set("remove_stutters", from.remove_stutters != to.remove_stutters, to.remove_stutters.into());
    set("voice_commands", from.voice_commands != to.voice_commands, to.voice_commands.into());
    set("sounds", from.sounds != to.sounds, to.sounds.into());
    set("indicator", from.indicator != to.indicator, to.indicator.into());
    set("microphone", from.microphone != to.microphone, to.microphone.as_str().into());
    set("vocabulary", from.vocabulary != to.vocabulary, string_array(&to.vocabulary));

    if from.replacements != to.replacements {
        let item = root.entry("replacements").or_insert_with(toml_edit::table);
        let Some(table) = item.as_table_like_mut() else { bail!("`replacements` is not a table") };
        let stale: Vec<String> =
            table.iter().map(|(k, _)| k.to_string()).filter(|k| !to.replacements.contains_key(k)).collect();
        for key in stale {
            table.remove(&key);
        }
        for (heard, written) in &to.replacements {
            if table.get(heard).and_then(Item::as_str) != Some(written) {
                table.insert(heard, toml_edit::value(written));
            }
        }
    }

    if from.polish.hotkey != to.polish.hotkey || from.polish.api_key != to.polish.api_key {
        // Files from before the polish hotkey end with `[replacements]` and a commented example:
        // a new table goes after that comment, not between it and its table.
        let trailing = doc.trailing().as_str().unwrap_or_default().to_string();
        if !doc.contains_key("polish") {
            let mut table = Table::new();
            table.decor_mut().set_prefix(format!("{trailing}\n"));
            doc.insert("polish", Item::Table(table));
            doc.set_trailing("");
        }
        let Some(table) = doc["polish"].as_table_mut() else { bail!("`polish` is not a table") };
        if from.polish.hotkey != to.polish.hotkey {
            set_value(table, "hotkey", to.polish.hotkey.as_str().into());
        }
        if from.polish.api_key != to.polish.api_key {
            set_value(table, "api_key", to.polish.api_key.as_str().into());
        }
    }
    Ok(doc.to_string())
}

/// Replaces a value in place, keeping the comments around it.
fn set_value(table: &mut Table, key: &str, mut value: Value) {
    if let Some(old) = table.get(key).and_then(Item::as_value) {
        *value.decor_mut() = old.decor().clone();
    }
    table[key] = Item::Value(value);
}

/// An inline array, or one item per line when that would get long.
fn string_array(items: &[String]) -> Value {
    let mut array: Array = items.iter().map(String::as_str).collect();
    if array.to_string().len() > 80 {
        for item in array.iter_mut() {
            item.decor_mut().set_prefix("\n    ");
            item.decor_mut().set_suffix("");
        }
        array.set_trailing("\n");
        array.set_trailing_comma(true);
    }
    Value::Array(array)
}

pub fn default_file() -> String {
    let hotkey = Config::default().hotkey;
    format!(
        r#"# Dictum settings. Most are also in tray menu → Settings…; after editing this file by hand,
# restart Dictum (tray menu → Restart).

# Hold this to dictate; release to insert the text.
# Examples: "ctrl+win", "right_ctrl", "right_alt", "ctrl+alt", "f13", "fn" (macOS).
# Not a plain letter (it would go off while you type), nor one with the two keys below.
hotkey = "{hotkey}"

# While holding the hotkey, tap this to keep recording hands-free.
# Press the hotkey again to finish.
hands_free_key = "space"

# Discards the current recording, or one whose text isn't in yet. Otherwise your apps get the key.
cancel_key = "escape"

# Puts the last dictation on the clipboard, like tray menu → Copy last dictation. Empty: no hotkey.
# Needs a key besides Ctrl, Shift, Alt and the like. Example: "ctrl+alt+c".
copy_last_hotkey = ""

# "paste": clipboard + Ctrl+V (fast, works almost everywhere).
# "type": synthetic key presses (never touches the clipboard; slower for long text).
insert_method = "paste"

# Put your previous clipboard contents back after pasting.
restore_clipboard = true

# Add a space after each dictation so consecutive dictations flow together.
trailing_space = true

# Drop hesitations like "um", "uh" and "ъм".
remove_fillers = true

# Drop stuttered repeats: "I I I want to" -> "I want to", "w- want" -> "want".
remove_stutters = true

# Say "new line" or "new paragraph" („нов ред“, „нов абзац“) to insert line breaks.
voice_commands = false

# Short sounds when recording starts and stops.
sounds = true

# A small bar at the bottom of the screen while Dictum listens (with live levels) and transcribes.
# Without it, only short messages still show there: the first start, and when something went wrong
# (no sound from the microphone, or text that could not be inserted and where it is).
indicator = true

# Above the indicator, the words recognised so far, updated at each short pause while you speak.
# The text goes into the app only when you finish, as always.
live_preview = true

# Microphone to use: empty for the system default, or part of the device name.
microphone = ""

# "cpu" (default, fast everywhere) or "gpu" (DirectML on Windows, CoreML on macOS).
device = "cpu"

# "parakeet-v3" (default, 25 European languages) or "parakeet-v2" (English-only, lower English WER).
model = "parakeet-v3"

# Threads for speech recognition; 0 = automatic.
threads = 0

# Recordings stop automatically after this many seconds.
max_recording_secs = 600

# Words and names you use that speech recognition tends to get wrong, written the way you want
# them. Recognition favours them when the audio is ambiguous, and close misses are corrected
# ("versal" -> "Vercel", "turbo repo" -> "Turborepo"). Very short terms get a gentler nudge.
# Example: vocabulary = ["Claude Code", "Vercel", "shadcn", "TanStack", "Convex", "pnpm"]
vocabulary = []

# Personal dictionary: "what the model hears" = "what you want".
[replacements]
# "get hub" = "GitHub"

# A second hotkey whose dictations Claude rewrites into a clean coding prompt: self-corrections
# ("actually, scratch that") applied, sentences fixed, longer requests structured as a goal plus
# bullet points. The text is sent to Anthropic's API; audio never leaves this computer.
[polish]
# Empty turns it off. Examples: "right_option", "right_cmd", "fn+shift" (macOS), "right_ctrl".
# It may be part of the hotkey above, or contain it: with "ctrl+shift+win" above and "ctrl+win"
# here, adding Shift makes it a normal dictation.
hotkey = ""

# Anthropic API key (console.anthropic.com). Best set in Settings…. If you put it here, Dictum moves
# it to the system's credential store (Windows Credential Manager or macOS Keychain) at the next
# start and empties this again. Without a key there or here: the ANTHROPIC_API_KEY environment
# variable.
api_key = ""

model = "claude-haiku-5-5"

# If the polished text isn't back this long after you release the key, the plain text is
# inserted instead.
timeout_ms = 4000

# Extra instructions for the rewrite, e.g. "We use Next.js App Router, Tailwind and Convex."
instructions = ""
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_file_parses_to_defaults() {
        let parsed = Config::parse(&default_file()).unwrap();
        let defaults = Config::default();
        assert_eq!(parsed.hotkey, defaults.hotkey);
        assert_eq!(parsed.insert_method, InsertMethod::Paste);
        assert!(parsed.replacements.is_empty());
        assert!(parsed.vocabulary.is_empty());
        assert_eq!(parsed.max_recording_secs, 600);
    }

    #[test]
    fn partial_file_keeps_defaults() {
        let c = Config::parse("hotkey = \"right_ctrl\"\n[replacements]\n\"get hub\" = \"GitHub\"\n").unwrap();
        assert_eq!(c.hotkey, "right_ctrl");
        assert!(c.sounds);
        assert_eq!(c.text_options().replacements, vec![("get hub".to_string(), "GitHub".to_string())]);
    }

    #[test]
    fn vocabulary_reaches_engine_and_text() {
        let c = Config::parse("vocabulary = [\"Claude Code\", \"Vercel\"]\n").unwrap();
        let expected = vec!["Claude Code".to_string(), "Vercel".to_string()];
        assert_eq!(c.engine_options().vocabulary, expected);
        assert_eq!(c.text_options().vocabulary, expected);
    }

    #[test]
    fn model_setting_selects_spec() {
        assert_eq!(Config::parse("").unwrap().model, ModelSetting::ParakeetV3);
        assert_eq!(Config::parse("model = \"multilingual\"\n").unwrap().model, ModelSetting::ParakeetV3);
        let en = Config::parse("model = \"parakeet-v2\"\n").unwrap();
        assert_eq!(en.model, ModelSetting::ParakeetV2);
        assert_eq!(en.model.spec().id, dictum_engine::model::PARAKEET_TDT_V2_INT8.id);
        assert_eq!(Config::parse("model = \"english\"\n").unwrap().model, ModelSetting::ParakeetV2);
    }

    #[test]
    fn invalid_values_are_rejected() {
        assert!(Config::parse("insert_method = \"teleport\"").is_err());
        assert!(Config::parse("sounds = 3").is_err());
    }

    const BOTH: [Os; 2] = [Os::Windows, Os::MacOs];

    /// The bindings on `os`, whichever system this runs on: that one's default hotkey, too.
    fn on(os: Os, text: &str) -> (Bindings, Vec<KeyProblem>) {
        let mut config = Config::parse(text).unwrap();
        if !text.parse::<DocumentMut>().unwrap().contains_key("hotkey") {
            config.hotkey = default_hotkey(os).into();
        }
        config.bindings_on(os)
    }

    fn key(spec: &str) -> Hotkey {
        Hotkey::parse(spec).unwrap()
    }

    #[test]
    fn the_defaults_have_no_problems() {
        for os in BOTH {
            let (bindings, problems) = on(os, "");
            assert_eq!((bindings.hotkey, problems), (key(default_hotkey(os)), vec![]), "{os:?}");
        }
    }

    #[test]
    fn a_bad_hotkey_never_stops_dictation() {
        // Nonsense, or a key the system never shows us: the default takes over.
        for (os, text, says) in [
            (Os::Windows, "hotkey = \"ctrl+banana\"", "“banana”"),
            (Os::MacOs, "hotkey = \"ctrl+banana\"", "“banana”"),
            (Os::Windows, "hotkey = \"\"", "key"),
            (Os::MacOs, "hotkey = \"\"", "key"),
            (Os::Windows, "hotkey = \"fn\"", "never sees it"),
            (Os::MacOs, "hotkey = \"caps_lock\"", "Caps Lock"),
        ] {
            let default = key(default_hotkey(os));
            let (bindings, problems) = on(os, text);
            assert_eq!(bindings.hotkey, default);
            assert_eq!(problems.len(), 1, "{problems:?}");
            assert!(problems[0].setting == KeySetting::Hotkey && !problems[0].works);
            assert!(problems[0].message.contains(says), "{}", problems[0]);
            assert_eq!(problems[0].meanwhile, format!("Using {default} instead."));
        }
        let (bindings, problems) = on(Os::MacOs, "hotkey = \"fn\"");
        assert_eq!((bindings.hotkey, problems.len()), (key("fn"), 0));
    }

    #[test]
    fn presets_of_earlier_versions_keep_working() {
        for os in BOTH {
            let (bindings, problems) =
                on(os, "hotkey = \"ctrl+shift+space\"\n[polish]\nhotkey = \"ctrl+f9+space\"\n");
            assert_eq!(bindings.hotkey, key("ctrl+shift+space"));
            assert_eq!(bindings.polish, Some(key("ctrl+f9+space")));
            assert!(problems.iter().all(|p| p.works), "{problems:?}");
            let messages: Vec<&str> = problems.iter().map(|p| p.message.as_str()).collect();
            assert_eq!(
                messages,
                [
                    "Ctrl+Shift+Space works badly as the hotkey: hands-free isn't available, because \
                     Space is part of it.",
                    "Ctrl+F9+Space works badly for polished prompts: hands-free isn't available, because \
                     Space is part of it.",
                ]
            );
            let (_, problems) = on(os, "hotkey = \"ctrl+f9\"\n[polish]\nhotkey = \"ctrl+f9+space\"\n");
            assert_eq!(
                problems[0].message,
                "Ctrl+F9+Space works badly for polished prompts: Ctrl+F9 starts first, and Space then \
                 makes it hands-free."
            );
        }
    }

    #[test]
    fn a_polish_hotkey_that_is_the_dictation_hotkey_is_off() {
        for os in BOTH {
            for (hotkey, polish) in
                [("ctrl+win", "win+ctrl"), ("right_ctrl", "right_ctrl"), ("ctrl+shift+f9", "f9+ctrl+shift")]
            {
                let (bindings, problems) =
                    on(os, &format!("hotkey = \"{hotkey}\"\n[polish]\nhotkey = \"{polish}\"\n"));
                assert_eq!(bindings.hotkey, key(hotkey));
                assert!(bindings.polish.is_none(), "{hotkey}, {polish}");
                let problem = problems.iter().find(|p| p.setting == KeySetting::PolishHotkey).unwrap();
                assert!(
                    !problem.works && problem.message.contains("is already the dictation hotkey."),
                    "{problem}"
                );
            }
            // One within the other is fine, either way round, and so is a special case.
            for (hotkey, polish) in [
                ("ctrl+shift+win", "ctrl+win"),
                ("ctrl+alt+f9", "alt+ctrl"),
                ("ctrl+win", "right_ctrl"),
                ("ctrl+alt", "ctrl+alt+shift"),
                ("ctrl+win", "ctrl+win+alt"),
                ("ctrl", "right_ctrl"),
                ("right_ctrl", "ctrl"),
            ] {
                let (bindings, problems) =
                    on(os, &format!("hotkey = \"{hotkey}\"\n[polish]\nhotkey = \"{polish}\"\n"));
                assert_eq!((bindings.hotkey, bindings.polish), (key(hotkey), Some(key(polish))));
                assert!(problems.is_empty(), "{hotkey}, {polish}: {problems:?}");
            }
            // Space completes the plain one here, so all there is to say is that it can't lock it.
            let (bindings, problems) =
                on(os, "hotkey = \"ctrl+alt+space\"\n[polish]\nhotkey = \"ctrl+alt\"\n");
            assert_eq!(bindings.polish, Some(key("ctrl+alt")));
            assert!(problems.iter().all(|p| p.works && p.setting == KeySetting::Hotkey), "{problems:?}");
        }
    }

    #[test]
    fn bad_optional_keys_fall_back_too() {
        for (os, unseen) in [(Os::Windows, "fn"), (Os::MacOs, "f21")] {
            let (bindings, problems) = on(
                os,
                &format!(
                    "hands_free_key = \"{unseen}\"\ncancel_key = \"nope\"\ncopy_last_hotkey = \"c\"\n\
                     [polish]\nhotkey = \"{unseen}+shift\"\n"
                ),
            );
            assert_eq!((bindings.hands_free, bindings.cancel), (Key::Space, Key::Escape));
            assert!(bindings.polish.is_none() && bindings.copy_last.is_none());
            let settings: Vec<KeySetting> = problems.iter().map(|p| p.setting).collect();
            assert_eq!(
                settings,
                [
                    KeySetting::HandsFreeKey,
                    KeySetting::CancelKey,
                    KeySetting::PolishHotkey,
                    KeySetting::CopyLastHotkey
                ]
            );

            let (bindings, problems) = on(os, "hands_free_key = \"f9\"\ncancel_key = \"f9\"\n");
            assert_eq!((bindings.hands_free, bindings.cancel, problems.len()), (Key::Space, Key::Escape, 1));
            // The default hotkey takes over, and the polish hotkey was the same.
            let default = default_hotkey(os);
            let (bindings, problems) =
                on(os, &format!("hotkey = \"{unseen}\"\n[polish]\nhotkey = \"{default}\"\n"));
            assert_eq!(bindings.hotkey, key(default));
            assert!(bindings.polish.is_none());
            assert_eq!(problems.len(), 2);

            let (bindings, problems) = on(os, "copy_last_hotkey = \"ctrl+win+c\"\n");
            assert_eq!(bindings.copy_last, Some(key("ctrl+win+c")));
            assert!(problems.is_empty());
        }
    }

    #[test]
    fn errors_name_the_line_and_setting_but_never_quote_the_file() {
        const KEY: &str = "sk-ant-api03-SECRET";
        for (text, says) in [
            // Forgot the quotes, or one of them.
            (format!("sounds = true\n\n[polish]\napi_key = {KEY}\n"), "line 4 (`api_key`) can't be read"),
            (format!("[polish]\napi_key = \"{KEY}\nmodel = \"m\"\n"), "line 2 (`api_key`) can't be read"),
            // The key on a line of its own, as a name, as another setting, as the whole table.
            (format!("sounds = true\n{KEY}\n"), "line 2 can't be read"),
            (format!("{KEY} = \n"), "line 1 can't be read"),
            (format!("insert_method = \"{KEY}\"\n"), "line 1 (`insert_method`) has a value"),
            (format!("polish = \"{KEY}\"\n"), "line 1"),
            (format!("[polish]\napi_key = [\"{KEY}\"]\n"), "line 2 (`api_key`) has a value"),
        ] {
            let error = format!("{:#}", Config::parse(&text).unwrap_err());
            assert!(error.contains(says), "{text}\n-> {error}");
            assert!(!error.contains("SECRET") && !error.contains("sk-ant"), "{error}");

            // The same through loading and saving, whose errors are logged and shown.
            let dir = TempDir::new("secret");
            std::fs::write(dir.file(), &text).unwrap();
            let (from, mut to) = (Config::default(), Config::default());
            to.sounds = false;
            for error in [
                format!("{:?}", Config::load_or_create(&dir.file()).unwrap_err()),
                format!("{:?}", save_changes(&dir.file(), &from, &to).unwrap_err()),
            ] {
                assert!(error.contains("line ") && !error.contains("SECRET"), "{error}");
            }
        }
        let mut config = Config::default();
        config.polish.api_key = KEY.into();
        assert!(!format!("{config:?}").contains("SECRET"));
        config.hotkey = KEY.into();
        assert!(!config.bindings().1[0].to_string().contains("SECRET"));
    }

    #[cfg(unix)]
    #[test]
    fn saving_keeps_permissions_and_new_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new("mode");
        let mode = || std::fs::metadata(dir.file()).unwrap().permissions().mode() & 0o777;
        let mut from = Config::load_or_create(&dir.file()).unwrap();
        assert_eq!(mode(), 0o600, "it may hold the API key");
        for wanted in [0o600, 0o640, 0o400] {
            std::fs::set_permissions(dir.file(), std::fs::Permissions::from_mode(wanted)).unwrap();
            let mut to = from.clone();
            to.sounds = !to.sounds;
            assert!(save_changes(&dir.file(), &from, &to).unwrap());
            assert_eq!(mode(), wanted);
            from = to;
        }
        // A link (to a dotfiles folder) stays a link.
        let real = dir.0.join("real.toml");
        std::fs::rename(dir.file(), &real).unwrap();
        std::os::unix::fs::symlink(&real, dir.file()).unwrap();
        let mut to = from.clone();
        to.sounds = !to.sounds;
        assert!(save_changes(&dir.file(), &from, &to).unwrap());
        assert!(std::fs::symlink_metadata(dir.file()).unwrap().is_symlink());
        assert_eq!(Config::load_or_create(&real).unwrap().sounds, to.sounds);
    }

    /// A folder for a config file of its own, removed afterwards.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("dictum-config-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn file(&self) -> PathBuf {
            self.0.join("config.toml")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn polish_section_is_optional_and_validated() {
        let (bindings, problems) = on(Os::MacOs, "hotkey = \"fn\"\n");
        assert!(bindings.polish.is_none() && problems.is_empty());
        assert_eq!(Config::default().polish.model, "claude-haiku-5-5");

        let text = "hotkey = \"fn\"\n[polish]\nhotkey = \"right_option\"\napi_key = \" sk-test \"\n";
        assert_eq!(on(Os::MacOs, text).0.polish, Some(Hotkey::parse("right_alt").unwrap()));
        let c = Config::parse(text).unwrap();
        assert_eq!(c.polish.api_key().as_deref(), Some("sk-test"));
        assert_eq!(c.polish.timeout_ms, 4000);

        for text in ["hotkey = \"fn\"\n[polish]\nhotkey = \"fn\"\n", "[polish]\nhotkey = \"banana\"\n"] {
            let (bindings, problems) = on(Os::MacOs, text);
            assert!(bindings.polish.is_none());
            assert_eq!(problems[0].setting, KeySetting::PolishHotkey);
        }
    }

    #[test]
    fn edits_keep_comments_and_untouched_settings() {
        let text = "# My settings\n\n# Hold this.\nhotkey = \"control+super\" # mine\nthreads = 3\nsounds = true\n\n[replacements]\n# keep me\n\"get hub\" = \"GitHub\"\n\"versal\" = \"Vercel\"\n";
        let from = Config::parse(text).unwrap();
        let mut to = from.clone();
        to.hotkey = "right_ctrl".into();
        to.sounds = false;
        to.insert_method = InsertMethod::Type;
        to.vocabulary = vec!["Claude Code".into(), "pnpm".into()];
        to.replacements.remove("versal");
        to.replacements.insert("turbo repo".into(), "Turborepo".into());

        let edited = edit(text, &from, &to).unwrap();
        let expected = "# My settings\n\n# Hold this.\nhotkey = \"right_ctrl\" # mine\nthreads = 3\nsounds = false\ninsert_method = \"type\"\nvocabulary = [\"Claude Code\", \"pnpm\"]\n\n[replacements]\n# keep me\n\"get hub\" = \"GitHub\"\n\"turbo repo\" = \"Turborepo\"\n";
        assert_eq!(edited, expected);
        let reparsed = Config::parse(&edited).unwrap();
        assert_eq!(reparsed.threads, 3);
        assert_eq!(reparsed.vocabulary, to.vocabulary);
        assert_eq!(reparsed.replacements, to.replacements);

        // Nothing changed: the text comes back byte for byte.
        assert_eq!(edit(text, &from, &from).unwrap(), text);
    }

    #[test]
    fn edits_the_default_file() {
        let text = default_file();
        let from = Config::parse(&text).unwrap();
        let mut to = from.clone();
        to.remove_fillers = false;
        to.vocabulary =
            ["Claude Code", "Vercel", "shadcn", "TanStack", "Convex", "pnpm", "Turborepo", "Next.js"]
                .map(String::from)
                .to_vec();
        to.replacements.insert("get hub".into(), "GitHub".into());
        let edited = edit(&text, &from, &to).unwrap();
        assert!(
            edited.contains("# Drop hesitations like \"um\", \"uh\" and \"ъм\".\nremove_fillers = false\n")
        );
        assert!(edited.contains("vocabulary = [\n    \"Claude Code\",\n    \"Vercel\","));
        assert!(edited.contains("    \"Next.js\",\n]\n"));
        assert_eq!(
            edited.lines().filter(|l| l.starts_with('#')).count(),
            text.lines().filter(|l| l.starts_with('#')).count()
        );
        let reparsed = Config::parse(&edited).unwrap();
        assert!(!reparsed.remove_fillers);
        assert_eq!(reparsed.vocabulary, to.vocabulary);
        assert_eq!(reparsed.replacements, to.replacements);
    }

    #[test]
    fn api_key_is_written_into_the_polish_table() {
        // The default file has the table: the key replaces the empty one in place.
        let text = default_file();
        let from = Config::parse(&text).unwrap();
        let mut to = from.clone();
        to.polish.api_key = "sk-ant-test".into();
        let edited = edit(&text, &from, &to).unwrap();
        assert!(edited.contains("environment\n# variable.\napi_key = \"sk-ant-test\"\n"));
        assert_eq!(edited.matches("api_key").count(), text.matches("api_key").count());
        assert_eq!(Config::parse(&edited).unwrap().polish.api_key, "sk-ant-test");

        // An older file without one gets a new table at the end, after `[replacements]` and the
        // example under it.
        let text = "hotkey = \"fn\"\n\n[replacements]\n# \"get hub\" = \"GitHub\"\n";
        let from = Config::parse(text).unwrap();
        let mut to = from.clone();
        to.polish.hotkey = "right_cmd".into();
        let edited = edit(text, &from, &to).unwrap();
        assert_eq!(edited, format!("{text}\n[polish]\nhotkey = \"right_cmd\"\n"));

        let text = "hotkey = \"fn\"\n\n[replacements]\n\"get hub\" = \"GitHub\"\n";
        let from = Config::parse(text).unwrap();
        let mut to = from.clone();
        to.polish.api_key = "sk-ant-test".into();
        let edited = edit(text, &from, &to).unwrap();
        assert!(edited.starts_with(text));
        let reparsed = Config::parse(&edited).unwrap();
        assert_eq!(reparsed.polish.api_key, "sk-ant-test");
        assert_eq!(reparsed.replacements, from.replacements);

        // The hotkey goes into the same table, next to the key.
        let mut again = to.clone();
        again.polish.hotkey = "right_option".into();
        let twice = edit(&edited, &to, &again).unwrap();
        assert_eq!(twice.matches("[polish]").count(), 1);
        assert_eq!(Config::parse(&twice).unwrap().polish.hotkey, "right_option");
    }

    #[test]
    fn the_api_key_is_cut_out_of_any_file() {
        const KEY: &str = "sk-ant-api03-SECRET";
        for text in [
            "[polish]\napi_key = \"KEY\"\n",
            "\u{feff}# Мой\r\nhotkey=\"f13\"\r\n\r\n[polish]\r\n  api_key  =  'KEY'   # ключ\r\nmodel = \"m\"",
            "polish = { hotkey = \"f14\", api_key = \"KEY\" }\nsounds = false\n",
            "polish.api_key = \"\"\"KEY\"\"\"\npolish.timeout_ms = 1\n",
            "[polish]\napi_key = \" KEY \"\n[replacements]\n\"a\" = \"b\"\n",
        ] {
            let text = text.replace("KEY", KEY);
            let cleared = without_api_key(&text, KEY).unwrap();
            assert_eq!(Config::parse(&cleared).unwrap().polish.api_key, "");
            // The rest is the same, byte for byte.
            let quoted = ["\"\"\"KEY\"\"\"", "\" KEY \"", "\"KEY\"", "'KEY'"].map(|q| q.replace("KEY", KEY));
            let quoted = quoted.iter().find(|q| text.contains(q.as_str())).unwrap();
            assert_eq!(cleared, text.replace(quoted, "\"\""));

            let error = format!("{:?}", without_api_key(&text, "sk-ant-other").unwrap_err());
            assert!(error.contains("another key") && !error.contains("SECRET"), "{error}");
        }
        for text in [
            "",
            "[polish]\n",
            "api_key = \"sk-ant-api03-SECRET\"\n",
            "[polish]\napi_key = \"sk-ant-api03-SECRET\n",
        ] {
            let error = format!("{:?}", without_api_key(text, KEY).unwrap_err());
            assert!(!error.contains("SECRET"), "{error}");
        }
    }

    #[test]
    fn saves_only_when_something_changed() {
        let dir = std::env::temp_dir().join(format!("dictum-config-save-{}", std::process::id()));
        let path = dir.join("config.toml");
        let _ = std::fs::remove_dir_all(&dir);
        let from = Config::load_or_create(&path).unwrap();
        assert!(!save_changes(&path, &from, &from).unwrap());
        let mut to = from.clone();
        to.microphone = "USB".into();
        assert!(save_changes(&path, &from, &to).unwrap());
        assert_eq!(Config::load_or_create(&path).unwrap().microphone, "USB");
        assert!(!dir.join("config.toml.tmp").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn creates_file_on_first_run() {
        let dir = std::env::temp_dir().join(format!("dictum-config-test-{}", std::process::id()));
        let path = dir.join("config.toml");
        let _ = std::fs::remove_dir_all(&dir);
        let c = Config::load_or_create(&path).unwrap();
        assert_eq!(c.hotkey, Config::default().hotkey);
        assert!(path.exists());
        assert!(Config::load_or_create(&path).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
