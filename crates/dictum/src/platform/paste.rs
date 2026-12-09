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

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// How long after a dictation starts the snapshot is taken. By then it can no longer turn out to
/// be another shortcut (300 ms) or an accidental tap (250 ms): those must not find the clipboard
/// open (Ctrl+C would fail) or pay for a copy of it.
pub const SNAPSHOT_DELAY: Duration = Duration::from_millis(350);

/// How long to wait after the target app read the text before restoring: some apps read the
/// clipboard twice.
pub const RESTORE_MARGIN: Duration = Duration::from_millis(30);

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

    #[cfg(all(test, windows))]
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

/// Which dictation a background snapshot is for. A snapshot is only kept while its ticket is
/// valid: a new dictation, a cancel or the paste itself revokes it, so the clipboard's contents
/// are not held longer than needed.
pub struct Tickets(AtomicU64);

impl Tickets {
    pub const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    pub fn issue(&self) -> u64 {
        self.0.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn revoke(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }

    pub fn is_valid(&self, ticket: u64) -> bool {
        self.0.load(Ordering::SeqCst) == ticket
    }
}
