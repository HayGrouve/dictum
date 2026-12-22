//! Notices a microphone that stops sending, or sends nothing but silence, while recording.
//!
//! Independent of the audio backend: a device can disappear with an error, or just go quiet.

use std::time::{Duration, Instant};

/// Audio arrives every 10–30 ms; a gap this long means the device is gone.
const STALLED: Duration = Duration::from_secs(2);
/// Before the first audio: a Bluetooth headset can take seconds to switch its microphone on.
const NEVER_STARTED: Duration = Duration::from_secs(5);
/// After the system reported an error: not every one ends the stream, so see if audio still comes.
const FAILED: Duration = Duration::from_millis(300);
/// Silence from the start for this long is worth a message.
const SILENT: Duration = Duration::from_secs(3);
/// A recording that was silent throughout is worth one from this length on.
const SILENT_RECORDING: Duration = Duration::from_secs(1);
/// About -70 dBFS: any live microphone's own noise is louder, a muted one's is not.
const SILENCE: f32 = 0.000_3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// No audio arrives any more.
    Stalled,
    /// There has been no sound since the recording started.
    Silent,
    /// Sound arrived after [`Event::Silent`].
    SoundAgain,
}

/// One recording's audio, as far as its health goes.
#[derive(Debug)]
pub struct Watch {
    started: Instant,
    last_audio: Option<Instant>,
    heard: bool,
    reported_silence: bool,
    stalled: bool,
}

impl Watch {
    pub fn new(now: Instant) -> Self {
        Self { started: now, last_audio: None, heard: false, reported_silence: false, stalled: false }
    }

    pub fn audio(&mut self, chunk: &[f32], now: Instant) {
        self.last_audio = Some(now);
        self.heard |= chunk.iter().any(|s| s.abs() > SILENCE);
    }

    /// Whether any audio arrived, silent or not.
    pub fn got_audio(&self) -> bool {
        self.last_audio.is_some()
    }

    /// What changed, each thing once. `failed`: the system reported an error.
    pub fn check(&mut self, now: Instant, failed: bool) -> Option<Event> {
        if self.stalled {
            return None;
        }
        let (since, patience) = match self.last_audio {
            Some(last) => (last, STALLED),
            None => (self.started, NEVER_STARTED),
        };
        let patience = if failed { FAILED } else { patience };
        if now.saturating_duration_since(since) >= patience {
            self.stalled = true;
            return Some(Event::Stalled);
        }
        if self.heard {
            return std::mem::take(&mut self.reported_silence).then_some(Event::SoundAgain);
        }
        let silent = self.last_audio.is_some() && now.saturating_duration_since(self.started) >= SILENT;
        if silent && !self.reported_silence {
            self.reported_silence = true;
            return Some(Event::Silent);
        }
        None
    }

    /// Whether a recording that ends at `now` had no sound in it at all, and is long enough for
    /// that to mean something.
    pub fn was_silent(&self, now: Instant) -> bool {
        !self.heard && now.saturating_duration_since(self.started) >= SILENT_RECORDING
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(start: Instant, ms: u64) -> Instant {
        start + Duration::from_millis(ms)
    }

    #[test]
    fn a_healthy_microphone_is_left_alone() {
        let start = Instant::now();
        let mut watch = Watch::new(start);
        for ms in (0..60_000).step_by(10) {
            // Room noise, then a noise gate that closes: silence after sound is normal.
            watch.audio(&[if ms < 1000 { 0.001 } else { 0.0 }; 480], at(start, ms));
            assert_eq!(watch.check(at(start, ms), false), None, "at {ms} ms");
        }
        assert!(!watch.was_silent(at(start, 60_000)));
    }

    #[test]
    fn silence_from_the_start_is_reported_once_and_taken_back() {
        let start = Instant::now();
        let mut watch = Watch::new(start);
        let mut events = Vec::new();
        for ms in (0..8000).step_by(10) {
            watch.audio(&[if ms < 6000 { 0.0 } else { 0.05 }; 480], at(start, ms));
            events.extend(watch.check(at(start, ms), false).map(|event| (ms, event)));
        }
        assert_eq!(events, [(3000, Event::Silent), (6000, Event::SoundAgain)]);

        let mut watch = Watch::new(start);
        watch.audio(&[0.0; 480], at(start, 500));
        assert!(!watch.was_silent(at(start, 900)), "too short to tell");
        assert!(watch.was_silent(at(start, 1500)));
    }

    #[test]
    fn a_device_that_stops_sending_is_noticed_once() {
        let start = Instant::now();
        let mut watch = Watch::new(start);
        watch.audio(&[0.1; 480], at(start, 100));
        assert_eq!(watch.check(at(start, 1900), false), None);
        assert_eq!(watch.check(at(start, 2100), false), Some(Event::Stalled));
        assert_eq!(watch.check(at(start, 9000), true), None);

        // Slow to start is not dead.
        let mut watch = Watch::new(start);
        assert_eq!(watch.check(at(start, 4000), false), None);
        assert_eq!(watch.check(at(start, 5000), false), Some(Event::Stalled));

        // After an error from the system there is little to wait for.
        let mut watch = Watch::new(start);
        watch.audio(&[0.1; 480], at(start, 100));
        assert_eq!(watch.check(at(start, 110), true), None);
        watch.audio(&[0.1; 480], at(start, 300));
        assert_eq!(watch.check(at(start, 500), true), None, "audio still arrives: not fatal");
        assert_eq!(watch.check(at(start, 700), true), Some(Event::Stalled));
        assert!(watch.got_audio());
    }
}
