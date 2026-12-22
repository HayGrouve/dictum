//! Which stopped dictations the cancel key can still stop: those whose text is not in yet.
//!
//! The keyboard hook has to decide on the spot whether an Esc is ours (hide it) or the app's, and
//! it must not wait for anybody, so this is two numbers instead of a lock. It works because
//! sessions count up and their texts are inserted in that order.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::pipeline::SessionId;

#[derive(Debug, Default)]
pub struct Flight {
    /// The latest dictation that was stopped.
    newest: AtomicU64,
    /// Every dictation up to this one is decided: cancelled, or its text is being inserted.
    decided: AtomicU64,
}

impl Flight {
    /// `session` was stopped; its text is on the way. Call before the worker hears of the stop.
    pub fn takes_off(&self, session: SessionId) {
        self.newest.fetch_max(session, Ordering::SeqCst);
    }

    /// Cancels everything on its way; returns whether there was anything.
    pub fn cancel(&self) -> bool {
        let newest = self.newest.load(Ordering::SeqCst);
        self.decided.fetch_max(newest, Ordering::SeqCst) < newest
    }

    /// Before `session` is landed: whether it was cancelled.
    pub fn is_cancelled(&self, session: SessionId) -> bool {
        self.decided.load(Ordering::SeqCst) >= session
    }

    /// The text of `session` (the next in order) is about to be inserted, or there is none:
    /// from now on it can't be cancelled. Returns `false` if it already was.
    pub fn land(&self, session: SessionId) -> bool {
        self.decided.fetch_max(session, Ordering::SeqCst) < session
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancels_only_what_is_on_its_way() {
        let flight = Flight::default();
        assert!(!flight.cancel());
        flight.takes_off(1);
        flight.takes_off(3); // 2 was discarded while recording
        assert!(flight.land(1));
        assert!(!flight.is_cancelled(3));
        assert!(flight.cancel(), "3 is still on its way");
        assert!(flight.is_cancelled(3) && !flight.land(3));
        assert!(!flight.cancel(), "nothing left");
        flight.takes_off(4);
        assert!(!flight.is_cancelled(4), "a later dictation is not affected");
        assert!(flight.land(4));
        assert!(!flight.cancel(), "too late: it is being inserted");
    }

    #[test]
    fn cancel_and_land_never_both_win() {
        for _ in 0..500 {
            let flight = Flight::default();
            flight.takes_off(1);
            let (cancelled, landed) = std::thread::scope(|s| {
                let cancel = s.spawn(|| flight.cancel());
                let land = s.spawn(|| flight.land(1));
                (cancel.join().unwrap(), land.join().unwrap())
            });
            assert!(cancelled != landed);
        }
    }
}
