//! Dictum's entry in the macOS Keychain, through `/usr/bin/security`.
//!
//! Not through the Keychain API: macOS ties an entry to the program that made it, and tells programs
//! without an Apple developer certificate, such as Dictum, apart by the hash of their code. After
//! every update it would ask for the login password before it gives out the key. `security` is part of
//! macOS, so nothing changes for it. The entry is as open as one in the Windows Credential Manager:
//! other programs of the same user can read it, too.
//!
//! It only starts a program, so it is built and tested wherever there are shell scripts.

use std::cell::Cell;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

use crate::api_key::Store;

/// `errSecItemNotFound` as an exit code.
const NOT_FOUND: i32 = 44;

pub struct Keychain {
    program: PathBuf,
    service: &'static str,
    /// How long to wait for an answer. A locked keychain makes macOS ask for its password, and
    /// Dictum has to start and its window to react meanwhile.
    patience: Duration,
    /// When it last didn't answer. Reading, writing and comparing are several calls, and they
    /// shouldn't each wait: for a while, the others fail at once.
    stalled: Cell<Option<Instant>>,
}

/// For how long.
const STALL: Duration = Duration::from_secs(10);

impl Keychain {
    pub fn new() -> Self {
        Self {
            program: "/usr/bin/security".into(),
            // The tests must not touch the real one.
            service: if cfg!(test) {
                "com.github.haygrouve.dictum.test"
            } else {
                "com.github.haygrouve.dictum"
            },
            patience: Duration::from_secs(3),
            stalled: Cell::new(None),
        }
    }

    /// Runs `security`; returns its exit code and output. Errors never quote either: the output can
    /// be the key.
    fn run(&self, args: &[&str], input: &str) -> Result<(i32, String)> {
        ensure!(self.stalled.get().is_none_or(|at| at.elapsed() >= STALL), "the Keychain did not answer");
        let mut child = Command::new(&self.program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("cannot start /usr/bin/security")?;
        // It ends without reading its input if something is wrong; then the exit code says what.
        let _ = child.stdin.take().expect("piped").write_all(input.as_bytes());
        let deadline = Instant::now() + self.patience;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                self.stalled.set(Some(Instant::now()));
                bail!("the Keychain did not answer");
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let mut output = String::new();
        child.stdout.take().expect("piped").read_to_string(&mut output).context("unreadable answer")?;
        Ok((status.code().context("/usr/bin/security was killed")?, output))
    }
}

const ACCOUNT: &str = "anthropic-api-key";

impl Store for Keychain {
    fn name(&self) -> &'static str {
        "the macOS Keychain"
    }

    fn when_unread(&self) -> &'static str {
        "Unlock it; Dictum tries again at your next polished prompt"
    }

    fn read(&self) -> Result<Option<String>> {
        let args = ["find-generic-password", "-s", self.service, "-a", ACCOUNT, "-w"];
        match self.run(&args, "")? {
            (0, key) => Ok(Some(key.trim_end_matches('\n').to_string())),
            (NOT_FOUND, _) => Ok(None),
            (code, _) => bail!("the Keychain refused to read it (error {code})"),
        }
    }

    fn write(&self, key: &str) -> Result<()> {
        // `security` splits its input into words, so nothing may need quoting. Real keys don't.
        let plain = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
        ensure!(!key.is_empty() && key.len() <= 1024 && key.chars().all(plain), "it doesn't look like a key");
        // Not as an argument, which every program on the computer could see.
        let command = format!(
            "add-generic-password -U -s {} -a {ACCOUNT} -l \"Dictum: Anthropic API key\" -w {key}\n",
            self.service
        );
        match self.run(&["-i"], &command)? {
            (0, _) => Ok(()),
            (code, _) => bail!("the Keychain refused to store it (error {code})"),
        }
    }

    fn delete(&self) -> Result<()> {
        match self.run(&["delete-generic-password", "-s", self.service, "-a", ACCOUNT], "")? {
            (0 | NOT_FOUND, _) => Ok(()),
            (code, _) => bail!("the Keychain refused to delete it (error {code})"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    const KEY: &str = "sk-ant-api03-SECRET_1-a";

    /// Acts like `security` with a file for a keychain.
    const FAKE: &str = r#"#!/bin/sh
item=$(dirname "$0")/item
echo "$*" >> "$(dirname "$0")/arguments"
case $1 in
-i)
    read -r command rest
    [ "$command" = add-generic-password ] || exit 2
    case $rest in *"-U -s com.github.haygrouve.dictum.test -a anthropic-api-key "*) ;; *) exit 2 ;; esac
    printf '%s\n' "${rest##*-w }" > "$item" ;;
find-generic-password) [ "$*" = "$1 -s com.github.haygrouve.dictum.test -a anthropic-api-key -w" ] || exit 2
    [ -f "$item" ] || exit 44
    cat "$item" ;;
delete-generic-password) [ -f "$item" ] || exit 44
    rm "$item" ;;
esac
"#;

    /// Starting a program copies open files into the new process for a moment, and a script that
    /// anybody has open for writing can't be run: one test at a time.
    static ONE: Mutex<()> = Mutex::new(());

    fn fake(name: &str, script: &str) -> (Keychain, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("dictum-keychain-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join("security");
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        (Keychain { program, patience: Duration::from_secs(10), ..Keychain::new() }, dir)
    }

    #[test]
    fn the_key_goes_in_and_out_unseen() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let (keychain, dir) = fake("round", FAKE);
        assert_eq!(keychain.read().unwrap(), None);
        keychain.delete().unwrap();
        for key in ["sk-ant-first", KEY] {
            crate::api_key::keep(&keychain, key).unwrap();
            assert_eq!(keychain.read().unwrap().as_deref(), Some(key));
        }
        let seen = std::fs::read_to_string(dir.join("arguments")).unwrap();
        assert!(seen.contains("-i") && !seen.contains("sk-ant"), "{seen}");
        // Words, quotes and lines of its own would be commands.
        for key in ["", "a b", "a\"b", "a\ndelete-generic-password", "ключ", "a\\b"] {
            assert!(keychain.write(key).is_err(), "{key:?}");
        }
        assert_eq!(keychain.read().unwrap().as_deref(), Some(KEY));
        keychain.delete().unwrap();
        assert_eq!(keychain.read().unwrap(), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_keychain_that_fails_is_not_an_empty_one() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        for (name, script) in [
            ("refuses", "#!/bin/sh\necho sk-ant-SECRET\necho sk-ant-SECRET >&2\nexit 36\n"),
            ("hangs", "#!/bin/sh\nexec sleep 60\n"),
        ] {
            let (mut keychain, dir) = fake(name, script);
            keychain.patience = Duration::from_millis(300);
            for error in [
                keychain.read().unwrap_err(),
                keychain.write(KEY).unwrap_err(),
                keychain.delete().unwrap_err(),
            ] {
                assert!(!format!("{error:?}").contains("SECRET"), "{error:?}");
            }
            std::fs::remove_dir_all(dir).unwrap();
        }
        // Neither one call nor a series of them keeps anybody waiting, and the next try is a new one.
        assert!(Keychain::new().patience <= Duration::from_secs(3));
        let (mut keychain, dir) = fake("waits", "#!/bin/sh\nexec sleep 60\n");
        keychain.patience = Duration::from_millis(500);
        let started = Instant::now();
        for _ in 0..20 {
            assert!(crate::api_key::keep(&keychain, KEY).is_err() && keychain.read().is_err());
        }
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
        std::fs::write(&keychain.program, FAKE).unwrap();
        assert!(keychain.read().is_err());
        keychain.stalled.set(Instant::now().checked_sub(STALL));
        crate::api_key::keep(&keychain, KEY).unwrap();
        std::fs::remove_dir_all(dir).unwrap();

        let mut keychain = Keychain::new();
        keychain.program = "/nonexistent/security".into();
        assert!(keychain.read().is_err());
    }

    /// The real one, in an entry of its own.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_real_keychain_keeps_a_key() {
        let keychain = Keychain::new();
        keychain.delete().unwrap();
        assert_eq!(keychain.read().unwrap(), None);
        for key in ["sk-ant-first", KEY] {
            crate::api_key::keep(&keychain, key).unwrap();
        }
        keychain.delete().unwrap();
        assert_eq!(keychain.read().unwrap(), None);
    }
}
