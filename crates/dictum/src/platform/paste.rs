//! What both platforms share around a paste that restores the clipboard.
//!
//! Saving the clipboard can take hundreds of milliseconds (a screenshot is tens of MB; Office and
//! browsers render their formats only when asked), so it is done in the background while the user
//! is still talking, and the paste reuses that snapshot if the clipboard hasn't changed since.
//! Restoring happens in the background too, after the text is in place.
//!
//! Everything that reads or writes the clipboard for a paste goes through one [`Gate`]: the
//! snapshot, the paste and the restore after it. A snapshot must never read the clipboard while
//! our text is offered on it (reading it would look like the paste being consumed), and the next
//! paste must not start before the previous restore finished.
//!
//! Platform independent, so it is compiled (and tested) on every OS.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// How long after a dictation starts the snapshot is taken. By then it can no longer turn out to
/// be another shortcut (300 ms) or an accidental tap (250 ms): those must not find the clipboard
/// open (Ctrl+C would fail) or pay for a copy of it.
pub const SNAPSHOT_DELAY: Duration = Duration::from_millis(350);

/// How long to wait after the target app read the text before restoring: restore runs off the
/// caller's clock, and Electron/Chromium apps or clipboard listeners can read early or twice across
/// IPC before the paste completes.
pub const RESTORE_MARGIN: Duration = Duration::from_millis(250);

/// The text didn't get into the app (as far as Dictum can tell).
#[derive(Debug)]
pub struct NotInserted {
    pub reason: anyhow::Error,
    /// The text was left on the clipboard, so the user can paste it.
    pub on_clipboard: bool,
}

impl NotInserted {
    /// `result` of a paste while the text stays on the clipboard whatever happens.
    #[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
    pub fn left_on_clipboard(result: anyhow::Result<()>) -> Result<(), Self> {
        result.map_err(|reason| Self { reason, on_clipboard: true })
    }
}

impl From<anyhow::Error> for NotInserted {
    fn from(reason: anyhow::Error) -> Self {
        Self { reason, on_clipboard: false }
    }
}

impl fmt::Display for NotInserted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#}", self.reason)?;
        if self.on_clipboard { f.write_str(" (left on the clipboard)") } else { Ok(()) }
    }
}

/// One holder at a time, across threads; the [`Pass`] can be moved to another thread.
pub struct Gate {
    busy: Mutex<bool>,
    free: Condvar,
}

impl Gate {
    pub const fn new() -> Self {
        Self { busy: Mutex::new(false), free: Condvar::new() }
    }

    /// Waits until nobody else holds the gate.
    pub fn enter(&'static self) -> Pass {
        let mut busy = self.busy.lock().unwrap();
        while *busy {
            busy = self.free.wait(busy).unwrap();
        }
        *busy = true;
        Pass(self)
    }

    #[cfg(test)]
    pub fn is_busy(&self) -> bool {
        *self.busy.lock().unwrap()
    }
}

/// Holding the [`Gate`]; dropping it lets the next one in.
pub struct Pass(&'static Gate);

impl Drop for Pass {
    fn drop(&mut self) {
        *self.0.busy.lock().unwrap() = false;
        self.0.free.notify_one();
    }
}

/// Identifies the dictation a clipboard snapshot was taken for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotTicket(u64);

/// Which dictation the background snapshot is for. A snapshot is only kept while its ticket is
/// valid: a new dictation, a cancel or the paste itself revokes it, so the clipboard's contents
/// are not held longer than needed.
pub struct Tickets(AtomicU64);

impl Tickets {
    pub const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    /// A ticket for a new snapshot; every earlier one is no longer valid.
    pub fn issue(&self) -> SnapshotTicket {
        SnapshotTicket(self.0.fetch_add(1, Ordering::SeqCst) + 1)
    }

    /// Invalidates whichever ticket is current.
    pub fn revoke(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }

    /// Invalidates `ticket` if it is still the current one; returns whether it was. A later
    /// dictation's snapshot is left alone.
    pub fn revoke_if(&self, ticket: SnapshotTicket) -> bool {
        self.0.compare_exchange(ticket.0, ticket.0 + 1, Ordering::SeqCst, Ordering::SeqCst).is_ok()
    }

    pub fn is_valid(&self, ticket: SnapshotTicket) -> bool {
        self.0.load(Ordering::SeqCst) == ticket.0
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::time::Instant;

    use super::*;

    #[test]
    fn gate_admits_one_holder_and_the_pass_can_change_threads() {
        static GATE: Gate = Gate::new();
        static SECOND_IN: AtomicBool = AtomicBool::new(false);
        let pass = GATE.enter();
        assert!(GATE.is_busy());
        let second = std::thread::spawn(|| {
            let _pass = GATE.enter();
            SECOND_IN.store(true, Ordering::SeqCst);
        });
        std::thread::sleep(Duration::from_millis(50));
        assert!(!SECOND_IN.load(Ordering::SeqCst), "kept out while the first pass is held");

        // Like a paste handing its pass to the restore thread.
        let restore = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            drop(pass);
        });
        let started = Instant::now();
        restore.join().unwrap();
        second.join().unwrap();
        assert!(SECOND_IN.load(Ordering::SeqCst));
        assert!(started.elapsed() >= Duration::from_millis(20));
        assert!(!GATE.is_busy());
    }

    #[test]
    fn tickets_only_the_newest_is_valid() {
        let tickets = Tickets::new();
        let a = tickets.issue();
        assert!(tickets.is_valid(a));
        let b = tickets.issue();
        assert!(!tickets.is_valid(a) && tickets.is_valid(b));

        assert!(!tickets.revoke_if(a), "an older dictation can't revoke a newer one's ticket");
        assert!(tickets.is_valid(b));
        assert!(tickets.revoke_if(b));
        assert!(!tickets.is_valid(b));
        assert!(!tickets.revoke_if(b), "only once");

        let c = tickets.issue();
        tickets.revoke();
        assert!(!tickets.is_valid(c));
        assert_ne!(tickets.issue(), c, "tickets are never reused");
    }
}
