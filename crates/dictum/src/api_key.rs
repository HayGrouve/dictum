//! Where the API key for polished prompts is kept: in the system's credential store.
//!
//! `config.toml` is a way in. A key written there by hand, by an older version, or because the store
//! failed is used, and moved on the next start: it is stored, read back, and only then taken out of
//! the file, so at every moment it is in one of the two. The file's key is the newer one, so it
//! replaces a stored one. Without either, `ANTHROPIC_API_KEY` counts (`config.rs`).
//!
//! A store that can't be read at the start is asked again when the key is needed ([`Source`]).

use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result, bail, ensure};

use crate::config::{self, Config};

/// The system's credential store, or rather Dictum's one entry in it.
pub trait Store {
    /// What the system calls it, to go in a sentence.
    fn name(&self) -> &'static str;
    /// What the user can do when it can't be read: one sentence, without the full stop.
    fn when_unread(&self) -> &'static str;
    /// `None` if there is no key in it; an error if that can't be told.
    fn read(&self) -> Result<Option<String>>;
    /// Replaces the key that is there, if any.
    fn write(&self, key: &str) -> Result<()>;
    /// Fine if there is none.
    fn delete(&self) -> Result<()>;
}

/// Where polishing gets the key from.
pub struct Source(Mutex<State>);

enum State {
    Known(String),
    /// Still in the store, which couldn't be read so far.
    Stored(Box<dyn Store + Send>),
}

impl Source {
    /// Fails if `key` isn't one.
    pub fn known(key: Option<String>) -> Result<Self> {
        Ok(Self(Mutex::new(State::Known(usable(key)?))))
    }

    pub fn stored(store: Box<dyn Store + Send>) -> Self {
        Self(Mutex::new(State::Stored(store)))
    }

    /// The key. As long as it isn't known, this asks the store, which can take seconds: not for the
    /// UI thread. Others who want it meanwhile wait for the same answer.
    pub fn get(&self) -> Result<String> {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let key = match &*state {
            State::Known(key) => return Ok(key.clone()),
            State::Stored(store) => {
                let key = store.read().with_context(|| format!("no API key from {}", store.name()))?;
                let key = usable(key)?;
                log::info!("got the API key from {}", store.name());
                key
            }
        };
        *state = State::Known(key.clone());
        Ok(key)
    }
}

fn usable(key: Option<String>) -> Result<String> {
    let key = key.map(|key| key.trim().to_string()).filter(|key| !key.is_empty());
    let key = key.context("no API key: enter it in Settings → Polished prompts")?;
    if key.starts_with(config::KEY_ID_PREFIX) {
        bail!("the API key is a key ID, not a key (it should start with “sk-ant-”)");
    }
    Ok(key)
}

/// Stores `key` and makes sure that it can be read again.
pub fn keep(store: &dyn Store, key: &str) -> Result<()> {
    store.write(key)?;
    let kept = store.read().context("it can't be read again")?;
    ensure!(kept.as_deref() == Some(key), "what comes back is not what was stored");
    Ok(())
}

/// What a stored value says. Dictum writes UTF-8; the Windows dialog for editing an entry, UTF-16.
pub fn decode(bytes: &[u8]) -> Option<String> {
    let text = if bytes.contains(&0) {
        let (units, rest) = bytes.as_chunks::<2>();
        if !rest.is_empty() {
            return None;
        }
        String::from_utf16(&units.iter().map(|unit| u16::from_le_bytes(*unit)).collect::<Vec<_>>()).ok()?
    } else {
        String::from_utf8(bytes.to_vec()).ok()?
    };
    Some(text.trim_matches(|c: char| c == '\0' || c.is_whitespace()).to_string())
}

/// The stored key, for the settings window: `None` too if the file has one or it can't be read.
pub fn stored(config: &Config, store: &dyn Store) -> Option<String> {
    if !config.polish.api_key.trim().is_empty() {
        return None;
    }
    store.read().unwrap_or_else(|e| {
        log::warn!("cannot read the API key from {}: {e:#}", store.name());
        None
    })
}

/// What went wrong with the key at the start.
#[derive(Debug, PartialEq, Eq)]
pub struct Trouble {
    /// What to tell the user.
    pub text: String,
    /// There may be a key in the store, but it couldn't be read, and there is no other.
    pub unread: bool,
}

/// At the start: moves the key from the file into the store, or gets it from there. Whatever goes
/// wrong, `config` ends up with the key if there is one within reach.
pub fn prepare(config: &mut Config, config_file: &Path, store: &dyn Store) -> Option<Trouble> {
    let trouble = |text| Some(Trouble { text, unread: false });
    let name = store.name();
    let key = config.polish.api_key.trim().to_string();
    if key.is_empty() {
        // Don't bother the system for nothing: it may ask the user for a password.
        if config.polish.hotkey.trim().is_empty() {
            return None;
        }
        let error = match store.read() {
            Ok(key) => {
                config.polish.api_key = key.unwrap_or_default();
                return None;
            }
            Err(e) => e,
        };
        log::warn!("cannot read the API key from {name}: {error:#}");
        // Then the environment's does.
        return config.polish.api_key().is_none().then(|| Trouble {
            text: format!("{name} doesn't give out your API key. {}", store.when_unread()),
            unread: true,
        });
    }
    // Not a key at all: polishing says so, and it is easier to put right where it was written.
    if key.starts_with(config::KEY_ID_PREFIX) {
        return None;
    }
    if let Err(e) = keep(store, &key) {
        log::warn!("the API key stays in the settings file; {name} did not take it: {e:#}");
        return trouble(format!("{name} didn't take your API key, so it stays in config.toml"));
    }
    if let Err(e) = config::clear_api_key(config_file, &key) {
        log::warn!("the API key is in {name}, but also still in the settings file: {e:#}");
        return trouble(format!("your API key is in {name} now, but couldn't be removed from config.toml"));
    }
    log::info!("moved the API key from the settings file to {name}");
    None
}

/// A store in memory that can fail in every way.
#[cfg(test)]
pub mod testing {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use anyhow::bail;

    use super::*;

    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
    pub enum Fault {
        #[default]
        None,
        Read,
        Write,
        Delete,
        /// Takes the key, but has nothing afterwards.
        Forgets,
        /// Gives back something else.
        Garbles,
    }

    #[derive(Default, Clone)]
    pub struct Memory {
        pub key: Rc<RefCell<Option<String>>>,
        pub fault: Rc<Cell<Fault>>,
    }

    impl Memory {
        pub fn with(key: &str) -> Self {
            Self { key: Rc::new(RefCell::new(Some(key.into()))), ..Self::default() }
        }

        pub fn failing(fault: Fault) -> Self {
            Self { fault: Rc::new(Cell::new(fault)), ..Self::default() }
        }

        pub fn key(&self) -> Option<String> {
            self.key.borrow().clone()
        }
    }

    impl Store for Memory {
        fn name(&self) -> &'static str {
            "the test's store"
        }

        fn when_unread(&self) -> &'static str {
            "Do something"
        }

        fn read(&self) -> Result<Option<String>> {
            match self.fault.get() {
                Fault::Read => bail!("locked"),
                Fault::Garbles => Ok(Some("something else".into())),
                _ => Ok(self.key()),
            }
        }

        fn write(&self, key: &str) -> Result<()> {
            match self.fault.get() {
                Fault::Write => bail!("denied"),
                Fault::Forgets => {}
                _ => *self.key.borrow_mut() = Some(key.into()),
            }
            Ok(())
        }

        fn delete(&self) -> Result<()> {
            ensure!(self.fault.get() != Fault::Delete, "denied");
            *self.key.borrow_mut() = None;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::testing::{Fault, Memory};
    use super::*;

    const KEY: &str = "sk-ant-api03-SECRET_1-a";
    const FILE: &str = "# Mine\nhotkey = \"f13\" # yes\n\n[polish] # Claude\nhotkey = \"f14\"\n\
                        # the key\napi_key = \"sk-ant-api03-SECRET_1-a\"  # from the Console\n";

    struct TempFile(PathBuf);

    impl TempFile {
        fn new(name: &str, text: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("dictum-key-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let file = Self(dir.join("config.toml"));
            std::fs::write(&file.0, text).unwrap();
            file
        }

        fn load(&self) -> Config {
            Config::load_or_create(&self.0).unwrap()
        }

        fn text(&self) -> String {
            std::fs::read_to_string(&self.0).unwrap()
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.0.parent().unwrap());
        }
    }

    #[test]
    fn a_key_in_the_file_moves_into_the_store() {
        let file = TempFile::new("moves", FILE);
        // The one in the file is newer.
        for store in [Memory::default(), Memory::with("sk-ant-old")] {
            std::fs::write(&file.0, FILE).unwrap();
            let mut config = file.load();
            assert_eq!(prepare(&mut config, &file.0, &store), None);
            assert_eq!(config.polish.api_key().as_deref(), Some(KEY));
            assert_eq!(store.key().as_deref(), Some(KEY));
            assert_eq!(file.text(), FILE.replace(KEY, ""), "nothing else changed");
            // The next start.
            let mut config = file.load();
            assert_eq!(prepare(&mut config, &file.0, &store), None);
            assert_eq!(config.polish.api_key().as_deref(), Some(KEY));
            assert_eq!(file.text(), FILE.replace(KEY, ""));
        }
    }

    #[test]
    fn a_key_the_store_does_not_keep_stays_in_the_file() {
        let file = TempFile::new("stays", FILE);
        for fault in [Fault::Read, Fault::Write, Fault::Forgets, Fault::Garbles] {
            let store = Memory::failing(fault);
            let mut config = file.load();
            let Trouble { text: told, unread } = prepare(&mut config, &file.0, &store).unwrap();
            assert!(!unread, "the key is there");
            assert!(told.contains("stays in config.toml") && !told.contains("SECRET"), "{told}");
            assert_eq!(config.polish.api_key().as_deref(), Some(KEY), "{fault:?}: works as before");
            assert_eq!(file.text(), FILE, "{fault:?}");
        }
        // It moves as soon as the store works.
        let store = Memory::default();
        assert_eq!(prepare(&mut file.load(), &file.0, &store), None);
        assert_eq!((store.key().as_deref(), file.text()), (Some(KEY), FILE.replace(KEY, "")));
    }

    #[test]
    fn a_file_that_cannot_be_changed_keeps_the_key() {
        let file = TempFile::new("locked", FILE);
        let store = Memory::default();
        let mut config = file.load();
        // Edited since it was read: that key is not the one in the store.
        let edited = FILE.replace(KEY, "sk-ant-newer");
        std::fs::write(&file.0, &edited).unwrap();
        let Trouble { text: told, unread } = prepare(&mut config, &file.0, &store).unwrap();
        assert!(!unread, "the key is there");
        assert!(told.contains("couldn't be removed") && !told.contains("SECRET"), "{told}");
        assert_eq!(config.polish.api_key().as_deref(), Some(KEY));
        assert_eq!(file.text(), edited);
        // The next start takes the newer one.
        assert_eq!(prepare(&mut file.load(), &file.0, &store), None);
        assert_eq!(store.key().as_deref(), Some("sk-ant-newer"));
    }

    #[test]
    fn without_a_key_in_the_file_the_stored_one_counts() {
        let empty = FILE.replace(KEY, "");
        let file = TempFile::new("stored", &empty);
        let mut config = file.load();
        assert_eq!(prepare(&mut config, &file.0, &Memory::with(KEY)), None);
        assert_eq!(config.polish.api_key().as_deref(), Some(KEY));

        // No key anywhere is not a problem of the store.
        let mut config = file.load();
        assert_eq!(prepare(&mut config, &file.0, &Memory::default()), None);
        assert_eq!(config.polish.api_key, "");

        // One that can't be read is, unless there is one in the environment.
        let told = prepare(&mut file.load(), &file.0, &Memory::failing(Fault::Read));
        let text = "the test's store doesn't give out your API key. Do something".into();
        let wanted =
            std::env::var_os("ANTHROPIC_API_KEY").is_none().then_some(Trouble { text, unread: true });
        assert_eq!(told, wanted);
        // Nobody asks for it while polishing is off.
        let mut config = file.load();
        config.polish.hotkey.clear();
        assert_eq!(prepare(&mut config, &file.0, &Memory::failing(Fault::Read)), None);
        assert_eq!(file.text(), empty);
    }

    /// Answers as listed, last first, and nothing after that.
    struct Answers(Mutex<Vec<Result<Option<String>>>>);

    impl Answers {
        fn source(answers: impl IntoIterator<Item = Result<Option<String>>>) -> Source {
            let mut answers: Vec<_> = answers.into_iter().collect();
            answers.reverse();
            Source::stored(Box::new(Self(Mutex::new(answers))))
        }
    }

    impl Store for Answers {
        fn name(&self) -> &'static str {
            "the test's store"
        }

        fn when_unread(&self) -> &'static str {
            unreachable!()
        }

        fn read(&self) -> Result<Option<String>> {
            self.0.lock().unwrap().pop().expect("not asked again")
        }

        fn write(&self, _: &str) -> Result<()> {
            unreachable!()
        }

        fn delete(&self) -> Result<()> {
            unreachable!()
        }
    }

    #[test]
    fn a_store_that_did_not_answer_is_asked_until_it_does() {
        let source = Answers::source([Err(anyhow::anyhow!("locked")), Ok(None), Ok(Some(KEY.into()))]);
        assert_eq!(format!("{:#}", source.get().unwrap_err()), "no API key from the test's store: locked");
        assert!(source.get().unwrap_err().to_string().contains("enter it in Settings"));
        for _ in 0..3 {
            assert_eq!(source.get().unwrap(), KEY, "and then never again");
        }
    }

    #[test]
    fn only_a_key_is_used() {
        for (key, why) in [
            (None, "enter it in Settings"),
            (Some(" "), "enter it in Settings"),
            (Some("apikey_01abc"), "key ID"),
        ] {
            let key = key.map(String::from);
            let late = Answers::source([Ok(key.clone())]).get().unwrap_err();
            for error in [Source::known(key).err().unwrap(), late] {
                assert!(error.to_string().contains(why), "{error}");
            }
        }
        assert_eq!(Source::known(Some(format!(" {KEY}\n"))).unwrap().get().unwrap(), KEY);
    }

    #[test]
    fn stored_values_are_read_in_either_encoding() {
        let wide = |text: &str| text.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<u8>>();
        for bytes in
            [KEY.as_bytes().to_vec(), wide(KEY), wide(&format!("{KEY}\0")), wide(&format!(" {KEY}\r\n"))]
        {
            assert_eq!(decode(&bytes).as_deref(), Some(KEY));
        }
        assert_eq!(decode(b"").as_deref(), Some(""));
        assert_eq!(decode(&[0xff, 0xfe, 0xfd]), None);
        assert_eq!(decode(&[b's', 0, b'k']), None, "cut off");
    }

    #[test]
    fn the_id_of_a_key_is_left_where_it_was_written() {
        let text = FILE.replace(KEY, "apikey_01abc");
        let file = TempFile::new("id", &text);
        let store = Memory::with(KEY);
        assert_eq!(prepare(&mut file.load(), &file.0, &store), None);
        assert_eq!((store.key().as_deref(), file.text()), (Some(KEY), text));
    }
}
