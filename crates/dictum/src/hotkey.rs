//! Platform-independent hotkey logic: parsing hotkey specs and turning raw key events into
//! dictation actions (hold-to-talk, hands-free lock, cancel). A second, optional hotkey starts
//! dictations whose text is polished by an LLM before it is inserted; a third, also optional,
//! copies the last dictation.

use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

use crate::flight::Flight;

/// A physical key, as reported by the platform keyboard hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Key {
    LCtrl,
    RCtrl,
    LShift,
    RShift,
    LAlt,
    RAlt,
    LMeta,
    RMeta,
    Fn,
    CapsLock,
    Space,
    Escape,
    Enter,
    Tab,
    Backspace,
    F(u8),
    Char(char),
    /// Anything else, by platform key code.
    Other(u32),
}

impl Key {
    fn is_modifier(self) -> bool {
        matches!(
            self,
            Key::LCtrl
                | Key::RCtrl
                | Key::LShift
                | Key::RShift
                | Key::LAlt
                | Key::RAlt
                | Key::LMeta
                | Key::RMeta
                | Key::Fn
        )
    }

    /// Keys that type or edit something on their own.
    fn types(self) -> bool {
        matches!(
            self,
            Key::Char(_) | Key::Space | Key::Enter | Key::Tab | Key::Backspace | Key::Escape | Key::Other(_)
        )
    }

    /// Why `os` never tells apps that this key is being held, if it doesn't.
    fn unseen(self, os: Os) -> Option<String> {
        match (self, os) {
            (Key::Fn, Os::Windows) => {
                Some("the keyboard handles Fn itself, so Windows never sees it".to_string())
            }
            (Key::CapsLock, Os::MacOs) => {
                Some("macOS only reports Caps Lock when it switches, not while it is held".to_string())
            }
            (Key::F(n), Os::MacOs) if n > 20 => Some(format!("macOS has no F{n} key")),
            (Key::Char(c), _) if !c.is_ascii_lowercase() && !c.is_ascii_digit() => {
                Some("of the keys that type, only A–Z and 0–9 can be used".to_string())
            }
            _ => None,
        }
    }
}

/// The system whose keyboard a hotkey has to work with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // each build uses its own
pub enum Os {
    Windows,
    MacOs,
}

impl Os {
    pub const HERE: Os = if cfg!(target_os = "macos") { Os::MacOs } else { Os::Windows };
}

/// Why a hotkey shouldn't be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// Follows "… can't be the hotkey: ", or "… works badly as the hotkey: " if it fires.
    pub reason: String,
    /// It does work, just badly: a config file that already has it keeps it.
    pub fires: bool,
}

/// One element of a hotkey combo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyMatch {
    Ctrl,
    Shift,
    Alt,
    /// Windows key / Command key.
    Meta,
    Exact(Key),
}

impl KeyMatch {
    pub fn matches(self, key: Key) -> bool {
        match self {
            KeyMatch::Ctrl => matches!(key, Key::LCtrl | Key::RCtrl),
            KeyMatch::Shift => matches!(key, Key::LShift | Key::RShift),
            KeyMatch::Alt => matches!(key, Key::LAlt | Key::RAlt),
            KeyMatch::Meta => matches!(key, Key::LMeta | Key::RMeta),
            KeyMatch::Exact(k) => k == key,
        }
    }

    /// The keys it stands for.
    fn keys(self) -> Vec<Key> {
        match self {
            KeyMatch::Ctrl => vec![Key::LCtrl, Key::RCtrl],
            KeyMatch::Shift => vec![Key::LShift, Key::RShift],
            KeyMatch::Alt => vec![Key::LAlt, Key::RAlt],
            KeyMatch::Meta => vec![Key::LMeta, Key::RMeta],
            KeyMatch::Exact(key) => vec![key],
        }
    }

    fn exact(self) -> Option<Key> {
        match self {
            KeyMatch::Exact(key) => Some(key),
            _ => None,
        }
    }

    fn is_modifier(self) -> bool {
        self.exact().is_none_or(Key::is_modifier)
    }

    /// Shift only changes what a key types; the other modifiers make it a shortcut.
    fn is_shift(self) -> bool {
        matches!(self, KeyMatch::Shift | KeyMatch::Exact(Key::LShift | Key::RShift))
    }
}

#[derive(Debug, Clone)]
pub struct Hotkey {
    pub combo: Vec<KeyMatch>,
}

/// The order doesn't matter: `win+ctrl` is `ctrl+win`.
impl PartialEq for Hotkey {
    fn eq(&self, other: &Self) -> bool {
        // No key is in a combo twice.
        self.combo.len() == other.combo.len() && self.combo.iter().all(|m| other.combo.contains(m))
    }
}

impl Eq for Hotkey {}

impl Hotkey {
    /// Parses specs like `ctrl+win`, `right_ctrl`, `ctrl+alt+d`, `f13`, `fn`.
    pub fn parse(spec: &str) -> Result<Self> {
        let mut combo = Vec::new();
        for part in spec.split('+').map(|p| p.trim().to_ascii_lowercase()) {
            if part.is_empty() {
                bail!("there is a “+” without a key next to it");
            }
            let m = match part.as_str() {
                "ctrl" | "control" => KeyMatch::Ctrl,
                "shift" => KeyMatch::Shift,
                "alt" | "option" => KeyMatch::Alt,
                "win" | "super" | "meta" | "cmd" | "command" => KeyMatch::Meta,
                other => KeyMatch::Exact(parse_key(other)?),
            };
            if combo.contains(&m) {
                bail!("{} is in it twice", quoted(&part));
            }
            combo.push(m);
        }
        if combo.is_empty() {
            bail!("hotkey is empty");
        }
        Ok(Self { combo })
    }

    pub fn contains(&self, key: Key) -> bool {
        self.combo.iter().any(|m| m.matches(key))
    }

    fn satisfied_by(&self, down: &HashSet<Key>) -> bool {
        self.combo.iter().all(|m| down.iter().any(|&k| m.matches(k)))
    }

    /// Whether a hands-free lock or a cancel can't work, the hotkey would go off while typing, or
    /// `os` never lets us see it.
    pub fn refusal(&self, os: Os, hands_free: Key, cancel: Key) -> Option<Refusal> {
        if let Some(refusal) = self.never_fires(os) {
            return Some(refusal);
        }
        if self.goes_off_while_typing() {
            let reason = "it goes off while you type; add Ctrl or Alt, or use a key that types nothing";
            return Some(Refusal { reason: reason.into(), fires: true });
        }
        // Pressed while the hotkey is held, a key of the hotkey itself does nothing more.
        for (key, lost) in
            [(hands_free, "hands-free isn't available"), (cancel, "it can't be cancelled while you hold it")]
        {
            if self.contains(key) {
                let reason = format!("{lost}, because {} is part of it", key_name(key));
                return Some(Refusal { reason, fires: true });
            }
        }
        None
    }

    pub fn goes_off_while_typing(&self) -> bool {
        let shortcut = self.combo.iter().any(|m| m.is_modifier() && !m.is_shift());
        !shortcut && self.combo.iter().filter_map(|m| m.exact()).any(Key::types)
    }

    /// Whether the same key presses can mean both: `ctrl` and `right_ctrl`, say.
    pub fn overlaps(&self, other: &Hotkey) -> bool {
        let theirs = other.ways();
        self.ways().iter().any(|way| theirs.contains(way))
    }

    /// Whether exactly the same key presses mean both.
    pub fn same_presses(&self, other: &Hotkey) -> bool {
        self.covers(other) && other.covers(self)
    }

    /// Whether this is a special case of `other`: `right_ctrl` of `ctrl`.
    fn is_narrower_than(&self, other: &Hotkey) -> bool {
        other.covers(self) && !self.covers(other)
    }

    /// Whether every way to press `other` is also one to press this.
    fn covers(&self, other: &Hotkey) -> bool {
        let ways = self.ways();
        other.ways().iter().all(|way| ways.contains(way))
    }

    /// Every set of keys to press it with: left or right Ctrl, and so on.
    fn ways(&self) -> Vec<HashSet<Key>> {
        self.combo.iter().fold(vec![HashSet::new()], |ways, m| {
            let with = |way: &HashSet<Key>, key| way.iter().copied().chain([key]).collect();
            ways.iter().flat_map(|way| m.keys().into_iter().map(move |key| with(way, key))).collect()
        })
    }

    /// Whether `longer` has all keys of this hotkey, so that this one goes off on the way to it.
    pub fn is_part_of(&self, longer: &Hotkey) -> bool {
        let has =
            |m: &KeyMatch| longer.combo.iter().any(|l| l == m || l.exact().is_some_and(|k| m.matches(k)));
        self.combo.iter().all(has)
    }

    /// Like [`Self::refusal`], for the hotkey that copies the last dictation. That one is pressed
    /// like any shortcut, so it needs a key besides modifiers, which is then hidden from the app.
    pub fn copy_refusal(&self, os: Os, hands_free: Key, cancel: Key) -> Option<Refusal> {
        let refuse = |reason: &str| Some(Refusal { reason: reason.into(), fires: false });
        if let Some(refusal) = self.never_fires(os) {
            return Some(refusal);
        }
        let keys: Vec<Key> =
            self.combo.iter().filter(|m| !m.is_modifier()).filter_map(|m| m.exact()).collect();
        let shortcut = self.combo.iter().any(|m| m.is_modifier() && !m.is_shift());
        match keys[..] {
            [key] if key == hands_free || key == cancel => refuse("the hands-free and cancel keys are taken"),
            [Key::F(_)] => None,
            [_] if shortcut => None,
            [_] => refuse("it would go off while you type; add Ctrl or Alt"),
            _ => refuse("it needs exactly one key besides Ctrl, Shift, Alt and the like"),
        }
    }

    fn never_fires(&self, os: Os) -> Option<Refusal> {
        if let Some(reason) = self.combo.iter().filter_map(|m| m.exact()).find_map(|k| k.unseen(os)) {
            return Some(Refusal { reason, fires: false });
        }
        let locks = self.combo.len() == 2
            && self.combo.contains(&KeyMatch::Exact(Key::Char('l')))
            && self.combo.iter().any(|m| m.matches(Key::LMeta) || m.matches(Key::RMeta));
        (os == Os::Windows && locks)
            .then(|| Refusal { reason: "Windows locks the screen with it".into(), fires: false })
    }

    /// Whether releasing this combo would open the Start menu / a menu bar (Win, Alt).
    pub fn needs_menu_mask(&self) -> bool {
        self.combo.iter().any(|m| {
            matches!(
                m,
                KeyMatch::Meta
                    | KeyMatch::Alt
                    | KeyMatch::Exact(Key::LMeta | Key::RMeta | Key::LAlt | Key::RAlt)
            )
        })
    }
}

impl fmt::Display for Hotkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<String> = self
            .combo
            .iter()
            .map(|m| match m {
                KeyMatch::Ctrl => "Ctrl".to_string(),
                KeyMatch::Shift => "Shift".to_string(),
                KeyMatch::Alt => if cfg!(target_os = "macos") { "Option" } else { "Alt" }.to_string(),
                KeyMatch::Meta => if cfg!(target_os = "macos") { "Cmd" } else { "Win" }.to_string(),
                KeyMatch::Exact(k) => key_name(*k),
            })
            .collect();
        f.write_str(&names.join("+"))
    }
}

pub fn parse_key(name: &str) -> Result<Key> {
    // Spaces count as underscores, so display names ("Right Ctrl") parse too.
    let name = name.trim().to_ascii_lowercase().replace(' ', "_");
    Ok(match name.as_str() {
        "left_ctrl" | "lctrl" => Key::LCtrl,
        "right_ctrl" | "rctrl" => Key::RCtrl,
        "left_shift" | "lshift" => Key::LShift,
        "right_shift" | "rshift" => Key::RShift,
        "left_alt" | "lalt" | "left_option" => Key::LAlt,
        "right_alt" | "ralt" | "altgr" | "right_option" => Key::RAlt,
        "left_win" | "lwin" | "left_cmd" => Key::LMeta,
        "right_win" | "rwin" | "right_cmd" => Key::RMeta,
        "fn" | "globe" => Key::Fn,
        "capslock" | "caps_lock" => Key::CapsLock,
        "space" => Key::Space,
        "escape" | "esc" => Key::Escape,
        "enter" | "return" => Key::Enter,
        "tab" => Key::Tab,
        "backspace" => Key::Backspace,
        n if n.len() > 1
            && n.starts_with('f')
            && n[1..].parse::<u8>().is_ok_and(|x| (1..=24).contains(&x)) =>
        {
            Key::F(n[1..].parse().unwrap())
        }
        n if n.chars().count() == 1 => Key::Char(n.chars().next().unwrap()),
        other => bail!("there is no key called {}", quoted(other)),
    })
}

/// What the user wrote, unless it is too long to be a key name: that could be anything pasted by
/// mistake, such as an API key, and these messages are logged.
pub fn quoted(text: &str) -> String {
    let text = text.trim();
    if text.chars().count() <= 24 && !text.contains("sk-") { format!("“{text}”") } else { "that".into() }
}

pub fn key_name(key: Key) -> String {
    match key {
        Key::LCtrl => "Left Ctrl".into(),
        Key::RCtrl => "Right Ctrl".into(),
        Key::LShift => "Left Shift".into(),
        Key::RShift => "Right Shift".into(),
        Key::LAlt => if cfg!(target_os = "macos") { "Left Option" } else { "Left Alt" }.into(),
        Key::RAlt => if cfg!(target_os = "macos") { "Right Option" } else { "Right Alt" }.into(),
        Key::LMeta => if cfg!(target_os = "macos") { "Left Cmd" } else { "Left Win" }.into(),
        Key::RMeta => if cfg!(target_os = "macos") { "Right Cmd" } else { "Right Win" }.into(),
        Key::Fn => "Fn".into(),
        Key::CapsLock => "Caps Lock".into(),
        Key::Space => "Space".into(),
        Key::Escape => "Esc".into(),
        Key::Enter => "Enter".into(),
        Key::Tab => "Tab".into(),
        Key::Backspace => "Backspace".into(),
        Key::F(n) => format!("F{n}"),
        Key::Char(c) => c.to_uppercase().to_string(),
        Key::Other(code) => format!("key {code}"),
    }
}

/// Which hotkey started a dictation, and so what happens to its text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    /// Inserted as recognised (after the local clean-up).
    Plain,
    /// Rewritten by the LLM into a clean prompt before it is inserted.
    Polish,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// A hotkey pressed: start recording (hold-to-talk). Sent again with the new style when a
    /// longer hotkey is completed right after a shorter one it contains (`fn`, then `fn+shift`),
    /// or the plain one at any time after the polish one.
    Start(Style),
    /// Hotkey released (or pressed again in hands-free mode): transcribe and insert.
    Stop,
    /// Hands-free key pressed while holding the hotkey: keep recording after release.
    LockHandsFree,
    /// Cancel key: discard the recording.
    Cancel,
    /// The hotkey turned out to be part of another shortcut: discard silently.
    Abort,
    /// Cancel key pressed while text was still on its way; it won't be inserted any more.
    CancelPending,
    /// Put the last dictation on the clipboard.
    CopyLast,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub action: Option<Action>,
    /// Hide this key event from other applications.
    pub swallow: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Idle,
    Holding {
        since: Instant,
    },
    HandsFree {
        released: bool,
    },
    /// Ignore everything until the combo is fully released.
    WaitRelease,
}

/// Another key pressed this soon after the hotkey means it was a different shortcut
/// (e.g. Ctrl+Win+Right to switch desktops), not dictation.
const SHORTCUT_WINDOW: Duration = Duration::from_millis(300);
/// Once a dictation has lasted this long, past [`SHORTCUT_WINDOW`] with some room for the key's
/// way here, its hotkey is unlikely to become another. Nothing goes to the LLM's API before.
pub const SETTLED: Duration = Duration::from_millis(350);

pub struct Machine {
    /// The plain hotkey first, then the polish hotkey if there is one.
    hotkeys: Vec<(Style, Hotkey)>,
    /// Index into `hotkeys` of the one that started the current dictation.
    active: usize,
    hands_free: Key,
    cancel: Key,
    /// Copies the last dictation.
    copy: Option<Hotkey>,
    /// The dictations the cancel key can still stop once the hotkey is released.
    flight: Arc<Flight>,
    down: HashSet<Key>,
    swallowed: HashSet<Key>,
    state: State,
}

impl Machine {
    pub fn new(hotkey: Hotkey, hands_free: Key, cancel: Key) -> Self {
        Self {
            hotkeys: vec![(Style::Plain, hotkey)],
            active: 0,
            hands_free,
            cancel,
            copy: None,
            flight: Arc::default(),
            down: HashSet::new(),
            swallowed: HashSet::new(),
            state: State::Idle,
        }
    }

    /// Adds the hotkey for polished dictations.
    pub fn with_polish(mut self, hotkey: Option<Hotkey>) -> Self {
        self.hotkeys.truncate(1);
        if let Some(hotkey) = hotkey {
            self.hotkeys.push((Style::Polish, hotkey));
        }
        self
    }

    /// Adds the hotkey that copies the last dictation.
    pub fn with_copy(mut self, hotkey: Option<Hotkey>) -> Self {
        self.copy = hotkey;
        self
    }

    /// Lets the cancel key stop dictations whose text is still on its way.
    pub fn with_flight(mut self, flight: Arc<Flight>) -> Self {
        self.flight = flight;
        self
    }

    /// Whether the keys behind `action` would open the Start menu / a menu bar when released.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn needs_menu_mask(&self, action: Action) -> bool {
        match action {
            Action::Start(style) => self.hotkey_for(style),
            Action::CopyLast => self.copy.as_ref(),
            _ => None,
        }
        .is_some_and(Hotkey::needs_menu_mask)
    }

    fn hotkey_for(&self, style: Style) -> Option<&Hotkey> {
        self.hotkeys.iter().find(|(s, _)| *s == style).map(|(_, h)| h)
    }

    /// The hotkey of the current (or last) dictation.
    fn current(&self) -> &Hotkey {
        &self.hotkeys[self.active].1
    }

    /// The hotkey that is held with nothing else, if `key` is part of it. If that could be both,
    /// it is the narrower one (`right_ctrl` rather than `ctrl`), and the plain one if neither is:
    /// what was said must not go to the LLM by mistake.
    fn started_by(&self, key: Key) -> Option<usize> {
        let held = |(_, h): &(Style, Hotkey)| {
            h.contains(key) && h.satisfied_by(&self.down) && self.down.iter().all(|&k| h.contains(k))
        };
        let first = self.hotkeys.iter().position(held)?;
        let narrower = |(_, h): &(Style, Hotkey)| h.is_narrower_than(&self.hotkeys[first].1);
        Some(self.hotkeys.iter().rposition(|h| held(h) && narrower(h)).unwrap_or(first))
    }

    /// Whether `key` completes the plain hotkey while a polished dictation's keys are held: with
    /// `ctrl+shift+win` and, to polish, `ctrl+win`, that is Shift after Ctrl and Win. Whatever else
    /// is down by now doesn't matter: a stray key within [`SHORTCUT_WINDOW`] has ended the dictation
    /// already, and one after it is ignored, like the hands-free key that is still down from its tap.
    /// Only when the polish hotkey has a key the plain one doesn't are they two separate hotkeys, and
    /// the first one pressed counts.
    fn completes_plain(&self, key: Key) -> bool {
        let plain = &self.hotkeys[0].1;
        let held_before = |m: &KeyMatch| self.down.iter().any(|&k| k != key && m.matches(k));
        self.active != 0
            && plain.contains(key)
            && plain.satisfied_by(&self.down)
            && !plain.combo.iter().all(held_before)
            && self.down.iter().all(|&k| plain.contains(k) || !self.current().contains(k))
    }

    /// Drops keys the platform reports as no longer held (missed key-up events, e.g. after the
    /// secure desktop or a lock screen took the keyboard).
    pub fn resync(&mut self, is_down: impl Fn(Key) -> bool) {
        self.down.retain(|&k| is_down(k));
        let down = &self.down;
        self.swallowed.retain(|k| down.contains(k));
        if !self.current().satisfied_by(&self.down) {
            match self.state {
                State::WaitRelease => self.state = State::Idle,
                State::HandsFree { .. } => self.state = State::HandsFree { released: true },
                _ => {}
            }
        }
    }

    /// The app finished the dictation on its own (timeout, error): forget hands-free mode.
    pub fn reset(&mut self) {
        self.state = if self.current().satisfied_by(&self.down) { State::WaitRelease } else { State::Idle };
    }

    pub fn on_key(&mut self, key: Key, pressed: bool, now: Instant) -> Outcome {
        if pressed {
            if !self.down.insert(key) {
                // Auto-repeat.
                return Outcome { action: None, swallow: self.swallowed.contains(&key) };
            }
            // A fresh press: only hide its release if we decide to hide this press.
            self.swallowed.remove(&key);
        } else {
            self.down.remove(&key);
            if self.swallowed.remove(&key) {
                let mut outcome = self.on_release(key);
                outcome.swallow = true;
                return outcome;
            }
            return self.on_release(key);
        }

        let active = self.current().satisfied_by(&self.down);
        if !key.is_modifier()
            && let Some(copy) = &self.copy
            && copy.satisfied_by(&self.down)
            && self.down.iter().all(|&k| copy.contains(k))
        {
            // `ctrl+win+c` starts as the hotkey `ctrl+win`: then that wasn't a dictation.
            match self.state {
                State::Holding { since } if now.duration_since(since) < SHORTCUT_WINDOW => {
                    self.state = State::WaitRelease;
                    return self.swallow(key, Action::CopyLast);
                }
                State::Holding { .. } => {}
                _ => return self.swallow(key, Action::CopyLast),
            }
        }
        // However late, and whatever else the key does: what is meant to stay here must not go to
        // the LLM. (Once hands-free and released, the keys only end the dictation.)
        if matches!(self.state, State::Holding { .. } | State::HandsFree { released: false })
            && self.completes_plain(key)
        {
            self.active = 0;
            return self.act(Action::Start(self.hotkeys[0].0), false);
        }
        match self.state {
            State::Idle => {
                // On its own only: Ctrl+Esc and the like belong to the system. The key is hidden
                // exactly when it did cancel something, so it never gets lost.
                if key == self.cancel && self.down.len() == 1 && self.flight.cancel() {
                    return self.swallow(key, Action::CancelPending);
                }
                if let Some(index) = self.started_by(key) {
                    self.active = index;
                    self.state = State::Holding { since: now };
                    return self.act(Action::Start(self.hotkeys[index].0), false);
                }
            }
            State::Holding { since } => {
                if self.current().contains(key) {
                    return Outcome::default();
                }
                if key == self.cancel {
                    self.state = State::WaitRelease;
                    return self.swallow(key, Action::Cancel);
                }
                if key == self.hands_free {
                    self.state = State::HandsFree { released: false };
                    return self.swallow(key, Action::LockHandsFree);
                }
                // `fn` started a plain dictation and `shift` completes `fn+shift`: switch.
                if now.duration_since(since) < SHORTCUT_WINDOW
                    && let Some(index) = self.started_by(key)
                    && index != self.active
                {
                    self.active = index;
                    return self.act(Action::Start(self.hotkeys[index].0), false);
                }
                if now.duration_since(since) < SHORTCUT_WINDOW {
                    self.state = State::WaitRelease;
                    return self.act(Action::Abort, false);
                }
            }
            State::HandsFree { released } => {
                if key == self.cancel {
                    self.state = if active { State::WaitRelease } else { State::Idle };
                    return self.swallow(key, Action::Cancel);
                }
                if released && active && self.current().contains(key) {
                    self.state = State::WaitRelease;
                    return self.act(Action::Stop, false);
                }
            }
            State::WaitRelease => {}
        }
        Outcome::default()
    }

    fn on_release(&mut self, key: Key) -> Outcome {
        let active = self.current().satisfied_by(&self.down);
        match self.state {
            State::Holding { .. } if self.current().contains(key) && !active => {
                self.state = State::Idle;
                self.act(Action::Stop, false)
            }
            State::HandsFree { released: false } if !active => {
                self.state = State::HandsFree { released: true };
                Outcome::default()
            }
            State::WaitRelease if !active => {
                self.state = State::Idle;
                Outcome::default()
            }
            _ => Outcome::default(),
        }
    }

    fn act(&self, action: Action, swallow: bool) -> Outcome {
        Outcome { action: Some(action), swallow }
    }

    fn swallow(&mut self, key: Key, action: Action) -> Outcome {
        self.swallowed.insert(key);
        self.act(action, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Harness {
        m: Machine,
        t: Instant,
    }

    impl Harness {
        fn new(spec: &str) -> Self {
            Self { m: Machine::new(Hotkey::parse(spec).unwrap(), Key::Space, Key::Escape), t: Instant::now() }
        }
        fn wait(&mut self, ms: u64) {
            self.t += Duration::from_millis(ms);
        }
        fn down(&mut self, k: Key) -> Outcome {
            self.m.on_key(k, true, self.t)
        }
        fn up(&mut self, k: Key) -> Outcome {
            self.m.on_key(k, false, self.t)
        }
        fn act(&mut self, k: Key, pressed: bool) -> Option<Action> {
            self.m.on_key(k, pressed, self.t).action
        }
    }

    #[test]
    fn parses_specs() {
        assert_eq!(Hotkey::parse("Ctrl+Win").unwrap().combo, vec![KeyMatch::Ctrl, KeyMatch::Meta]);
        assert_eq!(Hotkey::parse("right_ctrl").unwrap().combo, vec![KeyMatch::Exact(Key::RCtrl)]);
        assert_eq!(
            Hotkey::parse("ctrl + shift + space").unwrap().combo,
            vec![KeyMatch::Ctrl, KeyMatch::Shift, KeyMatch::Exact(Key::Space)]
        );
        assert_eq!(Hotkey::parse("f13").unwrap().combo, vec![KeyMatch::Exact(Key::F(13))]);
        assert!(Hotkey::parse("ctrl+").is_err());
        assert!(Hotkey::parse("ctrl+ctrl").is_err());
        assert!(Hotkey::parse("hyper").is_err());
        assert!(Hotkey::parse("f99").is_err());
    }

    #[test]
    fn displays_specs() {
        if cfg!(not(target_os = "macos")) {
            assert_eq!(Hotkey::parse("ctrl+win").unwrap().to_string(), "Ctrl+Win");
        }
        assert_eq!(Hotkey::parse("right_ctrl").unwrap().to_string(), "Right Ctrl");
    }

    #[test]
    fn display_names_parse_back() {
        for spec in [
            "ctrl+win",
            "right_ctrl",
            "left_alt+space",
            "right_alt",
            "right_cmd",
            "ctrl+shift+f13",
            "caps_lock",
            "esc",
            "ctrl+k",
            "fn",
        ] {
            let hotkey = Hotkey::parse(spec).unwrap();
            assert_eq!(Hotkey::parse(&hotkey.to_string()).unwrap(), hotkey, "{spec}");
        }
    }

    #[test]
    fn errors_never_repeat_something_long_or_secret() {
        for spec in ["sk-ant-api03-abcdefghijklmnop", "ctrl+sk-ant-1", "ctrl+a-very-long-thing-pasted-here"] {
            let error = Hotkey::parse(spec).unwrap_err().to_string();
            assert!(!error.contains("sk-") && !error.contains("pasted"), "{error}");
        }
        assert!(Hotkey::parse("ctrl+banana").unwrap_err().to_string().contains("“banana”"));
    }

    fn refusal(spec: &str, os: Os) -> Option<Refusal> {
        Hotkey::parse(spec).unwrap().refusal(os, Key::Space, Key::Escape)
    }

    #[test]
    fn usable_hotkeys_are_accepted() {
        for spec in ["ctrl+win", "right_ctrl", "right_alt", "ctrl+alt", "f13", "f5", "ctrl+alt+d", "shift+f9"]
        {
            assert_eq!(refusal(spec, Os::Windows), None, "{spec}");
            assert_eq!(refusal(spec, Os::MacOs), None, "{spec}");
        }
        assert_eq!(refusal("fn", Os::MacOs), None);
        assert_eq!(refusal("caps_lock", Os::Windows), None);
        assert_eq!(refusal("f24", Os::Windows), None);
        assert_eq!(refusal("fn+shift", Os::MacOs), None);
    }

    #[test]
    fn hotkeys_that_cannot_fire_are_refused() {
        for (spec, os, why) in [
            ("fn", Os::Windows, "never sees it"),
            ("fn+shift", Os::Windows, "never sees it"),
            ("f21", Os::MacOs, "no F21"),
            ("caps_lock", Os::MacOs, "Caps Lock"),
            ("ctrl+ф", Os::Windows, "A–Z"),
            ("ctrl+;", Os::MacOs, "A–Z"),
            ("win+l", Os::Windows, "locks"),
            ("right_win+l", Os::Windows, "locks"),
        ] {
            let refusal = refusal(spec, os).unwrap_or_else(|| panic!("{spec} accepted"));
            assert!(!refusal.fires && refusal.reason.contains(why), "{spec}: {refusal:?}");
        }
        assert_eq!(refusal("cmd+l", Os::MacOs), None);
    }

    #[test]
    fn hotkeys_that_get_in_the_way_are_refused_but_fire() {
        for (spec, why) in [
            ("d", "while you type"),
            ("shift+d", "while you type"),
            ("space", "while you type"),
            ("enter", "while you type"),
            ("a+b", "while you type"),
            ("ctrl+shift+space", "hands-free isn't available, because Space is part of it"),
            ("ctrl+escape", "can't be cancelled while you hold it, because Esc is part of it"),
        ] {
            let refusal = refusal(spec, Os::Windows).unwrap_or_else(|| panic!("{spec} accepted"));
            assert!(refusal.fires && refusal.reason.contains(why), "{spec}: {refusal:?}");
        }
    }

    /// What the reasons of [`Hotkey::refusal`] and the settings window say about such hotkeys.
    #[test]
    fn a_hotkey_with_the_hands_free_or_cancel_key_does_what_we_say() {
        let mut h = Harness::new("ctrl+shift+space");
        h.down(Key::LCtrl);
        h.down(Key::LShift);
        assert_eq!(h.act(Key::Space, true), Some(Action::Start(Style::Plain)));
        h.wait(1000);
        assert_eq!(h.act(Key::Space, true), None, "auto-repeat");
        assert_eq!(h.act(Key::Space, false), Some(Action::Stop), "no hands-free");

        // The cancel key: not while holding; hands-free, pressing the hotkey again discards.
        let mut h = Harness::new("ctrl+escape");
        h.down(Key::LCtrl);
        assert_eq!(h.act(Key::Escape, true), Some(Action::Start(Style::Plain)));
        h.wait(1000);
        assert_eq!(h.act(Key::Space, true), Some(Action::LockHandsFree));
        h.up(Key::Space);
        h.up(Key::Escape);
        h.up(Key::LCtrl);
        h.down(Key::LCtrl);
        assert_eq!(h.act(Key::Escape, true), Some(Action::Cancel));

        // A longer hotkey with the key in it: the shorter one goes off first.
        let mut h = Harness::new("ctrl+alt");
        h.m = Machine::new(Hotkey::parse("ctrl+alt").unwrap(), Key::Space, Key::Escape)
            .with_polish(Some(Hotkey::parse("ctrl+alt+space").unwrap()));
        h.down(Key::LCtrl);
        assert_eq!(h.act(Key::LAlt, true), Some(Action::Start(Style::Plain)));
        assert_eq!(h.act(Key::Space, true), Some(Action::LockHandsFree));
    }

    #[test]
    fn what_could_be_the_plain_hotkey_is_never_polished() {
        let machine = |plain: &str, polish: &str| {
            let mut h = Harness::new(plain);
            h.m = Machine::new(Hotkey::parse(plain).unwrap(), Key::Space, Key::Escape)
                .with_polish(Some(Hotkey::parse(polish).unwrap()));
            h
        };
        // Neither is a special case of the other, and these keys can be both.
        let mut h = machine("right_ctrl+win", "ctrl+left_win");
        h.down(Key::RCtrl);
        assert_eq!(h.act(Key::LMeta, true), Some(Action::Start(Style::Plain)));
        // The polish hotkey on the way to the plain one, quickly or slowly, even if the last key
        // is the hands-free key.
        for (plain, polish, first, last) in [
            ("ctrl+win", "right_ctrl", vec![Key::RCtrl], Key::LMeta),
            ("ctrl+alt", "right_alt", vec![Key::RAlt], Key::LCtrl),
            ("ctrl+alt+space", "ctrl+alt", vec![Key::LCtrl, Key::LAlt], Key::Space),
        ] {
            for wait in [50, 2000] {
                let mut h = machine(plain, polish);
                let started = first.iter().filter_map(|&key| h.act(key, true)).last();
                assert_eq!(started, Some(Action::Start(Style::Polish)));
                h.wait(wait);
                assert_eq!(h.act(last, true), Some(Action::Start(Style::Plain)), "{plain} after {wait} ms");
                h.wait(1000);
                assert_eq!(h.act(last, false), Some(Action::Stop));
            }
        }
    }

    /// `ctrl` with `right_ctrl` to polish: the right one polishes, as in 0.9.0. And vice versa.
    #[test]
    fn a_press_means_the_narrower_hotkey() {
        use Style::{Plain, Polish};
        for (plain, polish, presses) in [
            ("ctrl", "right_ctrl", vec![(vec![Key::LCtrl], Plain), (vec![Key::RCtrl], Polish)]),
            ("right_ctrl", "ctrl", vec![(vec![Key::LCtrl], Polish), (vec![Key::RCtrl], Plain)]),
            (
                "ctrl+win",
                "right_ctrl+win",
                vec![
                    (vec![Key::LCtrl, Key::LMeta], Plain),
                    (vec![Key::RCtrl, Key::LMeta], Polish),
                    (vec![Key::RMeta, Key::RCtrl], Polish),
                ],
            ),
        ] {
            for (keys, style) in presses {
                let mut h = Harness::new(plain);
                h.m = Machine::new(Hotkey::parse(plain).unwrap(), Key::Space, Key::Escape)
                    .with_polish(Some(Hotkey::parse(polish).unwrap()));
                let started = keys.iter().filter_map(|&key| h.act(key, true)).last();
                assert_eq!(started, Some(Action::Start(style)), "{plain}, {polish}: {keys:?}");
                h.wait(1000);
                assert_eq!(h.act(keys[0], false), Some(Action::Stop));
            }
        }
    }

    /// `ctrl+shift+win` dictates and `ctrl+win` polishes.
    fn polish_within_plain() -> Harness {
        let mut h = Harness::new("ctrl+shift+win");
        h.m = Machine::new(Hotkey::parse("ctrl+shift+win").unwrap(), Key::Space, Key::Escape)
            .with_polish(Some(Hotkey::parse("ctrl+win").unwrap()));
        h
    }

    #[test]
    fn a_polish_hotkey_within_the_plain_one_works() {
        let (ctrl, win) = (Key::LCtrl, Key::LMeta);
        for keys in [[ctrl, win], [win, ctrl]] {
            for release in [[ctrl, win], [win, ctrl]] {
                // Held, for however long.
                for wait in [260, 3000] {
                    let mut h = polish_within_plain();
                    assert_eq!(h.act(keys[0], true), None);
                    assert_eq!(h.act(keys[1], true), Some(Action::Start(Style::Polish)));
                    h.wait(wait);
                    assert_eq!(h.act(release[0], false), Some(Action::Stop));
                    assert_eq!(h.act(release[1], false), None);
                }
                // Hands-free, ended by the same hotkey.
                let mut h = polish_within_plain();
                h.down(keys[0]);
                h.down(keys[1]);
                h.wait(500);
                assert_eq!(
                    h.down(Key::Space),
                    Outcome { action: Some(Action::LockHandsFree), swallow: true }
                );
                assert_eq!(h.act(Key::Space, false), None);
                assert_eq!(h.act(release[0], false), None);
                assert_eq!(h.act(release[1], false), None);
                h.wait(5000);
                assert_eq!(h.act(keys[0], true), None);
                assert_eq!(h.act(keys[1], true), Some(Action::Stop));
                h.up(release[0]);
                h.up(release[1]);
                // Cancelled.
                h.down(keys[0]);
                assert_eq!(h.act(keys[1], true), Some(Action::Start(Style::Polish)));
                h.wait(500);
                assert_eq!(h.down(Key::Escape), Outcome { action: Some(Action::Cancel), swallow: true });
                h.up(Key::Escape);
                assert_eq!(h.act(release[0], false), None);
                assert_eq!(h.act(release[1], false), None);
            }
        }
    }

    #[test]
    fn completing_the_plain_hotkey_is_plain_in_any_order() {
        let (ctrl, shift, win) = (Key::LCtrl, Key::LShift, Key::LMeta);
        let orders = [
            [ctrl, shift, win],
            [ctrl, win, shift],
            [shift, ctrl, win],
            [shift, win, ctrl],
            [win, ctrl, shift],
            [win, shift, ctrl],
        ];
        for press in orders {
            for release in orders {
                for wait in [20, 290, 310, 4000] {
                    let mut h = polish_within_plain();
                    let mut last = None;
                    for key in press {
                        h.wait(wait);
                        last = h.act(key, true);
                    }
                    assert_eq!(last, Some(Action::Start(Style::Plain)), "{press:?}, {wait} ms apart");
                    h.wait(500);
                    let released: Vec<_> = release.iter().map(|&key| h.act(key, false)).collect();
                    assert_eq!(released, [Some(Action::Stop), None, None], "{press:?}, {release:?}");
                }
            }
        }
        // Also with the hands-free key tapped first, and even if that is still down.
        for space_up in [true, false] {
            let mut h = polish_within_plain();
            h.down(ctrl);
            assert_eq!(h.act(win, true), Some(Action::Start(Style::Polish)));
            h.wait(400);
            assert_eq!(h.act(Key::Space, true), Some(Action::LockHandsFree));
            if space_up {
                h.up(Key::Space);
            }
            assert_eq!(h.act(shift, true), Some(Action::Start(Style::Plain)));
            for key in [Key::Space, shift, win, ctrl] {
                assert_eq!(h.act(key, false), None);
            }
            h.down(ctrl);
            h.down(shift);
            assert_eq!(h.act(win, true), Some(Action::Stop));
        }
        // Another shortcut stays one, though it has all keys of the plain hotkey.
        let mut h = Harness::new("ctrl+alt");
        h.m = Machine::new(Hotkey::parse("ctrl+alt").unwrap(), Key::Space, Key::Escape)
            .with_polish(Some(Hotkey::parse("ctrl+shift").unwrap()));
        h.down(ctrl);
        assert_eq!(h.act(shift, true), Some(Action::Start(Style::Polish)));
        assert_eq!(h.act(Key::LAlt, true), Some(Action::Abort));
    }

    /// Every order of Ctrl, Shift, Win and a stray key, at every kind of pace, with both hotkeys.
    /// What each must come to follows from the times alone.
    #[test]
    fn a_stray_key_does_not_change_which_hotkey_it_is() {
        const WINDOW: u64 = SHORTCUT_WINDOW.as_millis() as u64;
        let (ctrl, shift, win) = (Key::LCtrl, Key::LShift, Key::LMeta);
        let strays =
            [Key::Char('x'), Key::LAlt, Key::Tab, Key::Fn, Key::CapsLock, Key::F(5), Key::Other(173)];
        let gaps = [0, 40, WINDOW - 1, WINDOW, WINDOW + 1, 2000];
        let mut late_shifts = 0;
        for stray in strays {
            for plain_too in [true, false] {
                let keys = if plain_too { vec![ctrl, shift, win, stray] } else { vec![ctrl, win, stray] };
                for order in orders(&keys) {
                    for paces in
                        gaps.iter().flat_map(|a| gaps.iter().flat_map(move |b| gaps.map(|c| [*a, *b, c])))
                    {
                        let mut h = polish_within_plain();
                        let (mut at, mut times) = (0, Vec::new());
                        let mut style = None;
                        for (i, &key) in order.iter().enumerate() {
                            if i > 0 {
                                at += paces[i - 1];
                                h.wait(paces[i - 1]);
                            }
                            times.push((key, at));
                            match h.act(key, true) {
                                Some(Action::Start(started)) => style = Some(started),
                                Some(Action::Abort) => style = None,
                                None => {}
                                other => panic!("{order:?}, {paces:?}: {other:?}"),
                            }
                        }
                        // The dictation starts with the later one of Ctrl and Win.
                        let time = |key| times.iter().position(|(k, _)| *k == key).map(|i| (i, times[i].1));
                        let (started, since) = time(ctrl).max(time(win)).unwrap();
                        let (pressed, stray_at) = time(stray).unwrap();
                        let expected = if pressed < started || stray_at - since < WINDOW {
                            // Another shortcut, and a Shift after it doesn't start a dictation.
                            None
                        } else if plain_too {
                            late_shifts += usize::from(time(shift).unwrap().0 > pressed);
                            Some(Style::Plain)
                        } else {
                            Some(Style::Polish)
                        };
                        assert_eq!(style, expected, "{order:?}, {paces:?}");
                        // The release ends it once, stray key or not.
                        h.wait(1000);
                        let stops = order.iter().filter_map(|&key| h.act(key, false)).collect::<Vec<_>>();
                        let one = if expected.is_some() { vec![Action::Stop] } else { vec![] };
                        assert_eq!(stops, one, "{order:?}, {paces:?}");
                    }
                }
            }
        }
        assert!(late_shifts > 0, "Ctrl+Win, a stray key, then Shift");
    }

    /// The same once it is hands-free, which only a dictation can be: even a stray key right after
    /// the hotkey doesn't matter then.
    #[test]
    fn a_stray_key_does_not_matter_hands_free_either() {
        for (tap, wait) in [(50, 50), (50, 2000), (400, 50), (400, 2000)] {
            for space_up in [true, false] {
                let mut h = polish_within_plain();
                h.down(Key::LCtrl);
                assert_eq!(h.act(Key::LMeta, true), Some(Action::Start(Style::Polish)));
                h.wait(tap);
                assert_eq!(h.act(Key::Space, true), Some(Action::LockHandsFree));
                if space_up {
                    h.up(Key::Space);
                }
                h.wait(wait);
                assert_eq!(h.act(Key::Char('x'), true), None);
                assert_eq!(h.act(Key::LShift, true), Some(Action::Start(Style::Plain)));
            }
        }
    }

    /// A stray key doesn't turn a dictation into a polished one, however the hotkeys are nested.
    #[test]
    fn a_stray_key_never_makes_a_dictation_polished() {
        for wait in [0, 100, 299, 300, 2000] {
            let mut h = with_polish("ctrl+win", "ctrl+shift+win");
            h.down(Key::LCtrl);
            assert_eq!(h.act(Key::LMeta, true), Some(Action::Start(Style::Plain)));
            h.wait(wait);
            let stray = h.act(Key::Char('x'), true);
            assert_eq!(stray, (wait < 300).then_some(Action::Abort), "{wait} ms");
            assert_eq!(h.act(Key::LShift, true), None, "{wait} ms");
        }
        // Two separate hotkeys: the first one pressed counts, with a stray key or without.
        for stray in [true, false] {
            let mut h = with_polish("ctrl+alt", "ctrl+shift");
            h.down(Key::LCtrl);
            assert_eq!(h.act(Key::LShift, true), Some(Action::Start(Style::Polish)));
            h.wait(1000);
            if stray {
                h.down(Key::Char('x'));
            }
            assert_eq!(h.act(Key::LAlt, true), None);
        }
    }

    fn orders(keys: &[Key]) -> Vec<Vec<Key>> {
        if keys.is_empty() {
            return vec![vec![]];
        }
        let with_first = |i: usize| {
            let mut rest = keys.to_vec();
            let first = rest.remove(i);
            orders(&rest).into_iter().map(move |order| [vec![first], order].concat())
        };
        (0..keys.len()).flat_map(with_first).collect()
    }

    #[test]
    fn hotkeys_are_compared_by_their_keys() {
        let parse = |spec: &str| Hotkey::parse(spec).unwrap();
        assert_eq!(parse("win+ctrl"), parse("ctrl+win"));
        assert_ne!(parse("ctrl"), parse("right_ctrl"));
        assert_ne!(parse("ctrl+win"), parse("ctrl+win+shift"));
        for (a, b, same) in [
            ("ctrl+win", "win+ctrl", true),
            ("ctrl", "right_ctrl", true),
            ("win+right_ctrl", "ctrl+left_win", true),
            ("right_ctrl+alt", "ctrl+left_alt", true),
            ("left_ctrl", "right_ctrl", false),
            ("ctrl+win", "right_ctrl", false),
            ("fn", "fn+shift", false),
        ] {
            assert_eq!(parse(a).overlaps(&parse(b)), same, "{a}, {b}");
            assert_eq!(parse(b).overlaps(&parse(a)), same, "{b}, {a}");
        }
        assert!(parse("win+ctrl").same_presses(&parse("ctrl+win")));
        assert!(!parse("ctrl").same_presses(&parse("right_ctrl")));
        assert!(parse("right_ctrl").is_narrower_than(&parse("ctrl")));
        assert!(!parse("ctrl").is_narrower_than(&parse("right_ctrl")));
        assert!(!parse("ctrl").is_narrower_than(&parse("ctrl")));
    }

    #[test]
    fn hotkeys_within_hotkeys() {
        let part = |a: &str, b: &str| Hotkey::parse(a).unwrap().is_part_of(&Hotkey::parse(b).unwrap());
        assert!(part("ctrl+alt", "ctrl+alt+space") && part("ctrl", "right_ctrl+space"));
        assert!(!part("ctrl+win", "ctrl+alt+space") && !part("right_ctrl", "ctrl+space"));
    }

    #[test]
    fn the_copy_hotkey_is_an_ordinary_shortcut() {
        let refused = |spec: &str| {
            Hotkey::parse(spec).unwrap().copy_refusal(Os::Windows, Key::Space, Key::Escape).is_some()
        };
        for spec in ["ctrl+alt+c", "ctrl+win+c", "f14", "shift+f8", "right_alt+1"] {
            assert!(!refused(spec), "{spec}");
        }
        for spec in
            ["c", "shift+c", "ctrl+alt", "ctrl+space", "ctrl+escape", "ctrl+a+b", "fn+c", "right_ctrl"]
        {
            assert!(refused(spec), "{spec}");
        }
    }

    #[test]
    fn copy_hotkey_fires_and_hides_only_its_key() {
        let mut h = Harness::new("ctrl+win");
        h.m = h.m.with_copy(Some(Hotkey::parse("ctrl+alt+c").unwrap()));
        assert_eq!(h.down(Key::LCtrl), Outcome::default());
        assert_eq!(h.down(Key::LAlt), Outcome::default());
        let copied = Outcome { action: Some(Action::CopyLast), swallow: true };
        assert_eq!(h.down(Key::Char('c')), copied);
        assert_eq!(h.down(Key::Char('c')), Outcome { action: None, swallow: true }, "auto-repeat");
        assert!(h.up(Key::Char('c')).swallow);
        assert!(!h.up(Key::LAlt).swallow && !h.up(Key::LCtrl).swallow, "modifiers are never hidden");
        assert_eq!(h.down(Key::Char('c')), Outcome::default());
        h.up(Key::Char('c'));
        // With another modifier it is another shortcut.
        for key in [Key::LCtrl, Key::LAlt, Key::LShift] {
            h.down(key);
        }
        assert_eq!(h.down(Key::Char('c')), Outcome::default());
        assert!(h.m.needs_menu_mask(Action::CopyLast), "Alt would open the menu bar");
    }

    #[test]
    fn copy_hotkey_may_contain_the_dictation_hotkey() {
        let mut h = Harness::new("ctrl+win");
        h.m = h.m.with_copy(Some(Hotkey::parse("ctrl+win+c").unwrap()));
        h.down(Key::LCtrl);
        assert_eq!(h.act(Key::LMeta, true), Some(Action::Start(Style::Plain)));
        h.wait(120);
        assert_eq!(h.act(Key::Char('c'), true), Some(Action::CopyLast));
        assert_eq!(h.act(Key::Char('c'), false), None);
        assert_eq!(h.act(Key::LMeta, false), None, "that was no dictation");
        assert_eq!(h.act(Key::LCtrl, false), None);

        // In the middle of a dictation it is a stray key.
        h.down(Key::LCtrl);
        h.down(Key::LMeta);
        h.wait(1_000);
        assert_eq!(h.down(Key::Char('c')), Outcome::default());
        h.up(Key::Char('c'));
        assert_eq!(h.act(Key::LMeta, false), Some(Action::Stop));
        h.up(Key::LCtrl);

        // Hands-free, it copies and the recording goes on.
        h.down(Key::LCtrl);
        h.down(Key::LMeta);
        h.down(Key::Space);
        for key in [Key::Space, Key::LMeta, Key::LCtrl] {
            h.up(key);
        }
        h.m.hotkeys[0].1 = Hotkey::parse("f13").unwrap(); // so ctrl+win isn't "finish"
        h.down(Key::LCtrl);
        h.down(Key::LMeta);
        assert_eq!(h.act(Key::Char('c'), true), Some(Action::CopyLast));
        assert_eq!(h.act(Key::F(13), true), Some(Action::Stop));
    }

    #[test]
    fn escape_cancels_text_still_on_its_way() {
        let flight = Arc::new(Flight::default());
        let mut h = Harness::new("ctrl+win");
        h.m = h.m.with_flight(flight.clone());
        assert_eq!(h.down(Key::Escape), Outcome::default(), "nothing under way");
        assert_eq!(h.up(Key::Escape), Outcome::default());

        flight.takes_off(1);
        h.down(Key::LCtrl);
        assert_eq!(h.down(Key::Escape), Outcome::default(), "Ctrl+Esc is the system's");
        h.up(Key::Escape);
        h.up(Key::LCtrl);
        let cancelled = Outcome { action: Some(Action::CancelPending), swallow: true };
        assert_eq!(h.down(Key::Escape), cancelled);
        assert_eq!(h.down(Key::Escape), Outcome { action: None, swallow: true }, "auto-repeat");
        assert!(h.up(Key::Escape).swallow);
        assert!(!flight.land(1), "not inserted any more");
        assert_eq!(h.down(Key::Escape), Outcome::default(), "once; the next Esc is the app's");
        h.up(Key::Escape);

        // Being inserted already: too late, and the app gets its Esc.
        flight.takes_off(2);
        assert!(flight.land(2));
        assert_eq!(h.down(Key::Escape), Outcome::default());
    }

    #[test]
    fn menu_mask_only_for_win_and_alt() {
        assert!(Hotkey::parse("ctrl+win").unwrap().needs_menu_mask());
        assert!(Hotkey::parse("right_alt").unwrap().needs_menu_mask());
        assert!(!Hotkey::parse("right_ctrl").unwrap().needs_menu_mask());
    }

    #[test]
    fn hold_to_talk_either_order() {
        let mut h = Harness::new("ctrl+win");
        assert_eq!(h.act(Key::LCtrl, true), None);
        assert_eq!(h.act(Key::LMeta, true), Some(Action::Start(Style::Plain)));
        h.wait(2_000);
        assert_eq!(h.act(Key::LMeta, true), None, "auto-repeat is ignored");
        assert_eq!(h.act(Key::LCtrl, false), Some(Action::Stop));
        assert_eq!(h.act(Key::LMeta, false), None);

        assert_eq!(h.act(Key::RMeta, true), None);
        assert_eq!(h.act(Key::RCtrl, true), Some(Action::Start(Style::Plain)));
        h.wait(500);
        assert_eq!(h.act(Key::RMeta, false), Some(Action::Stop));
        assert_eq!(h.act(Key::RCtrl, false), None);
    }

    #[test]
    fn other_shortcut_aborts() {
        let mut h = Harness::new("ctrl+win");
        h.down(Key::LCtrl);
        assert_eq!(h.act(Key::LMeta, true), Some(Action::Start(Style::Plain)));
        h.wait(80);
        let o = h.down(Key::Char('d'));
        assert_eq!(o, Outcome { action: Some(Action::Abort), swallow: false });
        assert_eq!(h.act(Key::Char('d'), false), None);
        assert_eq!(h.act(Key::LMeta, false), None);
        assert_eq!(h.act(Key::LCtrl, false), None);
        // Works again afterwards.
        h.down(Key::LCtrl);
        assert_eq!(h.act(Key::LMeta, true), Some(Action::Start(Style::Plain)));
    }

    #[test]
    fn stray_key_late_in_dictation_is_ignored() {
        let mut h = Harness::new("ctrl+win");
        h.down(Key::LCtrl);
        h.down(Key::LMeta);
        h.wait(1_500);
        assert_eq!(h.act(Key::Char('x'), true), None);
        assert_eq!(h.act(Key::LCtrl, false), Some(Action::Stop));
    }

    #[test]
    fn does_not_start_when_extra_modifier_is_held() {
        let mut h = Harness::new("ctrl+win");
        h.down(Key::LShift);
        h.down(Key::LCtrl);
        assert_eq!(h.act(Key::LMeta, true), None);
    }

    #[test]
    fn hands_free_lock_and_stop() {
        let mut h = Harness::new("ctrl+win");
        h.down(Key::LCtrl);
        assert_eq!(h.act(Key::LMeta, true), Some(Action::Start(Style::Plain)));
        let o = h.down(Key::Space);
        assert_eq!(o, Outcome { action: Some(Action::LockHandsFree), swallow: true });
        assert!(h.up(Key::Space).swallow, "space release is hidden too");
        assert_eq!(h.act(Key::LMeta, false), None, "keeps recording after release");
        assert_eq!(h.act(Key::LCtrl, false), None);
        h.wait(10_000);
        assert_eq!(h.act(Key::Char('a'), true), None, "typing does not stop hands-free mode");
        h.up(Key::Char('a'));
        h.down(Key::LCtrl);
        assert_eq!(h.act(Key::LMeta, true), Some(Action::Stop));
        assert_eq!(h.act(Key::LMeta, false), None);
        assert_eq!(h.act(Key::LCtrl, false), None);
        // Next press starts a fresh dictation.
        h.down(Key::LCtrl);
        assert_eq!(h.act(Key::LMeta, true), Some(Action::Start(Style::Plain)));
    }

    #[test]
    fn escape_cancels_and_is_swallowed() {
        let mut h = Harness::new("ctrl+win");
        h.down(Key::LCtrl);
        h.down(Key::LMeta);
        let o = h.down(Key::Escape);
        assert_eq!(o, Outcome { action: Some(Action::Cancel), swallow: true });
        assert!(h.up(Key::Escape).swallow);
        assert_eq!(h.act(Key::LCtrl, false), None, "release after cancel does nothing");
        assert_eq!(h.act(Key::LMeta, false), None);
        assert_eq!(h.down(Key::Escape), Outcome::default(), "escape is untouched when idle");
    }

    #[test]
    fn escape_cancels_hands_free() {
        let mut h = Harness::new("right_ctrl");
        h.down(Key::RCtrl);
        h.down(Key::Space);
        h.up(Key::Space);
        h.up(Key::RCtrl);
        assert_eq!(h.act(Key::Escape, true), Some(Action::Cancel));
        h.up(Key::Escape);
        assert_eq!(h.act(Key::RCtrl, true), Some(Action::Start(Style::Plain)));
    }

    #[test]
    fn single_key_hotkey() {
        let mut h = Harness::new("right_ctrl");
        assert_eq!(h.act(Key::RCtrl, true), Some(Action::Start(Style::Plain)));
        h.wait(900);
        assert_eq!(h.act(Key::RCtrl, false), Some(Action::Stop));
        assert_eq!(h.act(Key::LCtrl, true), None, "left ctrl is a different key");
    }

    fn with_polish(plain: &str, polish: &str) -> Harness {
        let mut h = Harness::new(plain);
        h.m = Machine::new(Hotkey::parse(plain).unwrap(), Key::Space, Key::Escape)
            .with_polish(Some(Hotkey::parse(polish).unwrap()));
        h
    }

    #[test]
    fn polish_hotkey_starts_polished_dictations() {
        let mut h = with_polish("fn", "right_alt");
        assert_eq!(h.act(Key::RAlt, true), Some(Action::Start(Style::Polish)));
        h.wait(1_000);
        assert_eq!(h.act(Key::Fn, true), None, "the other hotkey does nothing while recording");
        h.up(Key::Fn);
        assert_eq!(h.act(Key::RAlt, false), Some(Action::Stop));
        assert_eq!(h.act(Key::Fn, true), Some(Action::Start(Style::Plain)));
        h.wait(1_000);
        assert_eq!(h.act(Key::Fn, false), Some(Action::Stop));
    }

    #[test]
    fn longer_polish_hotkey_switches_a_fresh_dictation() {
        let mut h = with_polish("fn", "fn+shift");
        assert_eq!(h.act(Key::Fn, true), Some(Action::Start(Style::Plain)));
        h.wait(100);
        assert_eq!(h.act(Key::LShift, true), Some(Action::Start(Style::Polish)));
        h.wait(1_000);
        assert_eq!(h.act(Key::LShift, false), Some(Action::Stop));
        assert_eq!(h.act(Key::Fn, false), None);

        // Shift first starts the polished dictation directly.
        h.down(Key::LShift);
        assert_eq!(h.act(Key::Fn, true), Some(Action::Start(Style::Polish)));
        h.wait(1_000);
        assert_eq!(h.act(Key::Fn, false), Some(Action::Stop));
        h.up(Key::LShift);

        // Too late to be part of the hotkey: just a key pressed during dictation.
        h.down(Key::Fn);
        h.wait(1_000);
        assert_eq!(h.act(Key::LShift, true), None);
    }

    #[test]
    fn polish_hands_free_stops_with_its_own_hotkey() {
        let mut h = with_polish("fn", "right_alt");
        h.down(Key::RAlt);
        assert_eq!(h.act(Key::Space, true), Some(Action::LockHandsFree));
        h.up(Key::Space);
        h.up(Key::RAlt);
        h.wait(5_000);
        assert_eq!(h.act(Key::RAlt, true), Some(Action::Stop));
    }

    #[test]
    fn resync_recovers_from_missed_key_up() {
        let mut h = Harness::new("ctrl+win");
        h.down(Key::LCtrl);
        assert_eq!(h.act(Key::LMeta, true), Some(Action::Start(Style::Plain)));
        h.down(Key::Space); // hands-free
        // Key-ups were swallowed by the secure desktop; the platform says nothing is held now.
        h.m.resync(|_| false);
        h.down(Key::LCtrl);
        assert_eq!(h.act(Key::LMeta, true), Some(Action::Stop));
        // The lost Space release must not cause a later Space release to be hidden.
        h.up(Key::LMeta);
        h.up(Key::LCtrl);
        h.down(Key::Space);
        assert!(!h.up(Key::Space).swallow);
    }
}
