//! Which microphone is open, when to open another, and what to fall back to.
//!
//! The input stream is opened once and then only paused/resumed, so starting a dictation costs a
//! few milliseconds instead of a device open. While paused, the OS does not consider the
//! microphone in use.
//!
//! A device that goes away is replaced by the default one, and taken back once it returns
//! ([`Mic::recover`]). A stream that works is only ever given up for one that has been opened.
//!
//! Independent of the audio backend ([`System`]; the real one is in `audio.rs`), so this is
//! tested everywhere.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use crossbeam_channel::{Receiver, Sender};

/// When to try a microphone again that is there but doesn't open. Doubles each time, up to
/// [`MAX_RETRY`], as opening one can interrupt other apps' audio.
const RETRY_OPEN: Duration = Duration::from_secs(10);
/// The same for one that opened but sent nothing: finding out costs a dictation.
const RETRY_STALLED: Duration = Duration::from_secs(60);
const MAX_RETRY: Duration = Duration::from_secs(300);
/// A recording this long without a single chunk of audio, not even silence, is enough to give up
/// on a microphone. (A headset may need a second to switch its microphone on; if it needs more,
/// what was said meanwhile is lost anyway, and it gets another chance.)
const NOTHING: Duration = Duration::from_secs(1);
/// Two in a row are enough from this length on: a tap is over before any microphone delivers.
const NOTHING_TWICE: Duration = Duration::from_millis(250);

/// The system's microphones.
pub trait System {
    type Device;
    type Id: PartialEq;
    type Stream;

    fn inputs(&self) -> Result<Vec<Self::Device>>;
    fn default_input(&self) -> Option<Self::Device>;
    fn name(&self, device: &Self::Device) -> String;
    fn id(&self, device: &Self::Device) -> Option<Self::Id>;
    /// Opens a paused stream; returns it with its sample rate. It sends mono chunks to `tx`, and
    /// sets `failed` when the device is gone.
    fn open(
        &self,
        device: &Self::Device,
        tx: Sender<Vec<f32>>,
        failed: Arc<AtomicBool>,
    ) -> Result<(Self::Stream, u32)>;
    fn play(&self, stream: &Self::Stream) -> Result<()>;
    fn pause(&self, stream: &Self::Stream) -> Result<()>;
}

struct Live<S: System> {
    stream: S::Stream,
    rate: u32,
    device_id: Option<S::Id>,
    name: String,
    /// This one only stands in for the preferred microphone.
    fallback: bool,
    /// The last recording was too short to tell why it had no audio.
    suspect: bool,
    /// The device is gone. Each stream has its own, so a late error of the previous one can't
    /// condemn the stream that replaced it.
    failed: Arc<AtomicBool>,
}

pub struct Mic<S: System> {
    system: S,
    preferred: String,
    live: Option<Live<S>>,
    /// Microphones that are there but don't work, by name: when to try each again, and how long
    /// that wait is.
    retry: HashMap<String, (Instant, Duration)>,
    /// When the current (or last) recording started.
    started: Instant,
    tx: Sender<Vec<f32>>,
    rx: Receiver<Vec<f32>>,
}

impl<S: System> Mic<S> {
    /// `preferred`: empty for the system default device, otherwise part of a device name.
    pub fn with_system(system: S, preferred: &str) -> Self {
        let (tx, rx) = crossbeam_channel::unbounded();
        Self {
            system,
            preferred: preferred.trim().to_lowercase(),
            live: None,
            retry: HashMap::new(),
            started: Instant::now(),
            tx,
            rx,
        }
    }

    /// Mono chunks at the rate returned by [`Self::start`].
    pub fn chunks(&self) -> &Receiver<Vec<f32>> {
        &self.rx
    }

    /// Opens the device ahead of the first dictation.
    pub fn warm_up(&mut self) {
        if let Err(e) = self.open(Instant::now(), false) {
            log::warn!("microphone not available yet: {e:#}");
        }
    }

    /// Starts capturing; returns the sample rate of the chunks that will follow.
    pub fn start(&mut self, now: Instant) -> Result<u32> {
        if !self.has_failed() {
            self.follow_default(now);
        }
        while self.rx.try_recv().is_ok() {}
        self.started = now;
        // The device may have gone away while paused: then a fresh stream, then another device.
        for attempt in 0..3 {
            if self.has_failed() {
                self.live = None;
                self.open(now, true)?;
            }
            let live = self.live.as_ref().context("no microphone")?;
            let Err(e) = self.system.play(&live.stream) else { return Ok(live.rate) };
            log::warn!("failed to resume microphone ({e:#})");
            if attempt == 0 { self.mark_failed() } else { self.stalled(now) }
        }
        bail!("failed to start the microphone")
    }

    /// Ends a recording. `got_audio`: something arrived, if only silence, so this microphone
    /// works. One that sent nothing at all is given up like one that stalled, see [`NOTHING`].
    pub fn stop(&mut self, got_audio: bool, now: Instant) {
        let failed = self.has_failed();
        let lasted = now.saturating_duration_since(self.started);
        let Some(live) = &mut self.live else { return };
        if let Err(e) = self.system.pause(&live.stream) {
            log::warn!("failed to pause microphone: {e:#}");
        }
        // What came at the very end is still on its way to the caller.
        let got_audio = got_audio || !self.rx.is_empty();
        if failed {
            return;
        }
        if got_audio {
            live.suspect = false;
            self.retry.remove(&live.name);
        } else if lasted >= NOTHING || (lasted >= NOTHING_TWICE && live.suspect) {
            log::warn!(
                "{} sent no audio; the next recording uses another microphone, if there is one",
                live.name
            );
            self.stalled(now);
        } else if lasted >= NOTHING_TWICE {
            live.suspect = true;
        }
    }

    /// The device is gone (or there is none): nothing more will come from it.
    pub fn has_failed(&self) -> bool {
        self.live.as_ref().is_none_or(|live| live.failed.load(Ordering::SeqCst))
    }

    fn mark_failed(&self) {
        if let Some(live) = &self.live {
            live.failed.store(true, Ordering::SeqCst);
        }
    }

    /// The microphone in use sends nothing (any more): the next one opened is another, if there
    /// is one, and this one gets its next chance later.
    pub fn stalled(&mut self, now: Instant) {
        self.mark_failed();
        if let Some(live) = &self.live {
            let name = live.name.clone();
            self.back_off(&name, now, RETRY_STALLED);
        }
    }

    pub fn device_name(&self) -> Option<&str> {
        self.live.as_ref().map(|l| l.name.as_str())
    }

    /// Between recordings, now and then: opens a microphone if there is none that works, and goes
    /// back to the preferred one if it has returned. Returns whether it opened one.
    ///
    /// Costs nothing while the right microphone is open, so the usual start stays instant.
    pub fn recover(&mut self, now: Instant) -> bool {
        if self.has_failed() {
            self.live = None;
            return self.open(now, false).is_ok();
        }
        if !self.live.as_ref().is_some_and(|live| live.fallback) {
            return false;
        }
        let Some(device) = self.preferred_input() else { return false };
        !self.is_waiting(&device, now) && self.switch_to(&device, false, now).is_ok()
    }

    /// Changes to the system default device if that is the one to follow and it is another now
    /// (e.g. a headset that was just plugged in). The one in use stays if that doesn't open.
    fn follow_default(&mut self, now: Instant) {
        if !self.preferred.is_empty() {
            return;
        }
        let Some(device) = self.system.default_input() else { return };
        let id = self.system.id(&device);
        let changed = id.is_some() && self.live.as_ref().is_some_and(|live| live.device_id != id);
        if changed && !self.is_waiting(&device, now) {
            log::info!("default microphone changed");
            let _ = self.switch_to(&device, false, now);
        }
    }

    /// Opens the preferred microphone, else the default one. Those that didn't work lately come
    /// last if the user is waiting for one (`asked`), and not at all otherwise.
    fn open(&mut self, now: Instant, asked: bool) -> Result<()> {
        let mut devices: Vec<(S::Device, bool)> = Vec::new();
        devices.extend(self.preferred_input().map(|device| (device, false)));
        if let Some(device) = self.system.default_input()
            && !devices.iter().any(|(d, _)| self.system.name(d) == self.system.name(&device))
        {
            devices.push((device, !self.preferred.is_empty()));
        }
        let (waiting, mut ready): (Vec<_>, Vec<_>) =
            devices.into_iter().partition(|(device, _)| self.is_waiting(device, now));
        let mut error =
            anyhow!(if waiting.is_empty() { "no microphone found" } else { "no microphone works" });
        if asked {
            ready.extend(waiting);
        }
        for (device, fallback) in ready {
            match self.switch_to(&device, fallback, now) {
                Ok(()) => return Ok(()),
                Err(e) => error = e,
            }
        }
        Err(error)
    }

    /// The preferred microphone, if one is set and there.
    fn preferred_input(&mut self) -> Option<S::Device> {
        if self.preferred.is_empty() && self.retry.is_empty() {
            return None;
        }
        let devices = match self.system.inputs() {
            Ok(devices) => devices,
            Err(e) => {
                log::debug!("failed to list microphones: {e:#}");
                return None;
            }
        };
        // One that was unplugged gets a fresh chance once it is back.
        let names: Vec<String> = devices.iter().map(|device| self.system.name(device)).collect();
        self.retry.retain(|name, _| names.contains(name));
        let preferred =
            |name: &String| !self.preferred.is_empty() && name.to_lowercase().contains(&self.preferred);
        let index = names.iter().position(preferred)?;
        devices.into_iter().nth(index)
    }

    fn is_waiting(&self, device: &S::Device, now: Instant) -> bool {
        self.retry.get(&self.system.name(device)).is_some_and(|(at, _)| now < *at)
    }

    /// `name` doesn't work: leaves it alone for a while, the longer the more often that happens.
    fn back_off(&mut self, name: &str, now: Instant, first: Duration) {
        let wait = self.retry.get(name).map_or(first, |(_, wait)| (*wait * 2).min(MAX_RETRY));
        self.retry.insert(name.to_string(), (now + wait, wait));
    }

    /// Opens `device` and, only if that worked, lets go of the one in use.
    fn switch_to(&mut self, device: &S::Device, fallback: bool, now: Instant) -> Result<()> {
        let failed = Arc::new(AtomicBool::new(false));
        let (name, device_id) = (self.system.name(device), self.system.id(device));
        let (stream, rate) = self.system.open(device, self.tx.clone(), failed.clone()).inspect_err(|e| {
            // Said once, not at every attempt.
            let level = if self.retry.contains_key(&name) { log::Level::Debug } else { log::Level::Warn };
            log::log!(level, "{name} doesn't open: {e:#}");
            self.back_off(&name, now, RETRY_OPEN);
        })?;
        let instead =
            if fallback { format!(", as `{}` is not available", self.preferred) } else { String::new() };
        log::info!("microphone: {name} ({rate} Hz){instead}");
        self.live = Some(Live { stream, rate, device_id, name, fallback, suspect: false, failed });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;

    #[derive(Default)]
    struct World {
        /// Connected devices, the default one first.
        plugged: Vec<&'static str>,
        /// Those that are listed but can't be opened.
        broken: Vec<&'static str>,
        /// Those that open but can't be started.
        mute: Vec<&'static str>,
        /// Streams that exist now.
        open: Vec<&'static str>,
        /// Every attempt to open one.
        attempts: Vec<&'static str>,
        /// The fewest streams there were after closing one.
        fewest: Option<usize>,
    }

    #[derive(Clone, Default)]
    struct Fake(Rc<RefCell<World>>);

    struct Stream(&'static str, Fake);

    impl Drop for Stream {
        fn drop(&mut self) {
            let mut world = self.1.0.borrow_mut();
            let i = world.open.iter().position(|name| *name == self.0).unwrap();
            world.open.remove(i);
            world.fewest = Some(world.open.len().min(world.fewest.unwrap_or(usize::MAX)));
        }
    }

    impl System for Fake {
        type Device = &'static str;
        type Id = &'static str;
        type Stream = Stream;

        fn inputs(&self) -> Result<Vec<&'static str>> {
            Ok(self.0.borrow().plugged.clone())
        }
        fn default_input(&self) -> Option<&'static str> {
            self.0.borrow().plugged.first().copied()
        }
        fn name(&self, device: &&'static str) -> String {
            device.to_string()
        }
        fn id(&self, device: &&'static str) -> Option<&'static str> {
            Some(device)
        }
        fn open(
            &self,
            device: &&'static str,
            _: Sender<Vec<f32>>,
            _: Arc<AtomicBool>,
        ) -> Result<(Stream, u32)> {
            let mut world = self.0.borrow_mut();
            world.attempts.push(device);
            if world.broken.contains(device) {
                return Err(anyhow!("in use by another app"));
            }
            world.open.push(device);
            Ok((Stream(device, self.clone()), 48_000))
        }
        fn play(&self, stream: &Stream) -> Result<()> {
            let world = self.0.borrow();
            let there = world.plugged.contains(&stream.0) && !world.mute.contains(&stream.0);
            there.then_some(()).ok_or_else(|| anyhow!("device gone"))
        }
        fn pause(&self, _: &Stream) -> Result<()> {
            Ok(())
        }
    }

    fn mic(preferred: &str, plugged: &[&'static str]) -> (Mic<Fake>, Fake) {
        let system = Fake::default();
        system.0.borrow_mut().plugged = plugged.to_vec();
        let mut mic = Mic::with_system(system.clone(), preferred);
        mic.warm_up();
        (mic, system)
    }

    #[test]
    fn goes_back_to_the_preferred_microphone_without_a_gap() {
        let now = Instant::now();
        let (mut mic, system) = mic("yeti", &["Built-in"]);
        assert_eq!(mic.device_name(), Some("Built-in"));
        assert!(!mic.recover(now), "nothing to do while it is away");
        assert_eq!(system.0.borrow().attempts, ["Built-in"]);

        system.0.borrow_mut().plugged.push("Blue Yeti");
        assert!(mic.recover(now));
        assert_eq!(mic.device_name(), Some("Blue Yeti"));
        let world = system.0.borrow();
        assert_eq!(world.open, ["Blue Yeti"], "the other one is closed");
        assert_eq!(world.fewest, Some(1), "but not before this one was open");
    }

    #[test]
    fn a_preferred_microphone_that_does_not_open_costs_nothing() {
        let start = Instant::now();
        let (mut mic, system) = mic("yeti", &["Built-in"]);
        system.0.borrow_mut().plugged.push("Blue Yeti");
        system.0.borrow_mut().broken.push("Blue Yeti");
        let tries = |system: &Fake| system.0.borrow().attempts.iter().filter(|a| **a == "Blue Yeti").count();
        for secs in (0..600).step_by(3) {
            assert!(!mic.recover(start + Duration::from_secs(secs)));
            assert_eq!(mic.device_name(), Some("Built-in"));
            assert!(!mic.has_failed());
        }
        // At 0, 12, 33, 75, 156 and 318 s: ever more rarely, not every 3 s.
        assert_eq!(tries(&system), 6);
        assert_eq!(system.0.borrow().fewest, None, "the working one was never closed");
        assert_eq!(mic.start(start).unwrap(), 48_000);

        // Plugged in again, it is tried at once.
        let later = start + Duration::from_secs(600);
        system.0.borrow_mut().plugged.pop();
        assert!(!mic.recover(later));
        system.0.borrow_mut().plugged.push("Blue Yeti");
        system.0.borrow_mut().broken.clear();
        assert!(mic.recover(later));
        assert_eq!(mic.device_name(), Some("Blue Yeti"));
    }

    #[test]
    fn falls_back_when_the_microphone_in_use_dies() {
        let now = Instant::now();
        let (mut mic, system) = mic("yeti", &["Built-in", "Blue Yeti"]);
        assert_eq!(mic.device_name(), Some("Blue Yeti"));
        // Still listed, but broken.
        system.0.borrow_mut().broken.push("Blue Yeti");
        mic.mark_failed();
        assert!(mic.recover(now));
        assert_eq!(mic.device_name(), Some("Built-in"));

        // Unplugged without an error: noticed when starting. The other one is tried although it
        // didn't open a moment ago: there is nothing else.
        system.0.borrow_mut().plugged.remove(0);
        system.0.borrow_mut().broken.clear();
        mic.start(now).unwrap();
        assert_eq!(mic.device_name(), Some("Blue Yeti"));

        system.0.borrow_mut().plugged.clear();
        assert!(mic.start(now).is_err());
        assert!(mic.has_failed() && !mic.recover(now));
    }

    #[test]
    fn a_microphone_that_opens_but_sends_nothing_gives_way_to_the_default() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let (mut mic, system) = mic("yeti", &["Built-in", "Blue Yeti"]);
        mic.start(start).unwrap();
        mic.stalled(at(5));
        mic.stop(false, at(5));
        assert!(mic.recover(at(6)));
        // The next dictations work, and nothing changes under them for a while.
        for secs in [7, 30, 60] {
            assert!(!mic.recover(at(secs)));
            mic.start(at(secs)).unwrap();
            assert_eq!(mic.device_name(), Some("Built-in"));
            mic.stop(true, at(secs + 1));
        }
        // It gets another chance, and after failing again, one twice as late.
        assert!(mic.recover(at(66)));
        assert_eq!(mic.device_name(), Some("Blue Yeti"));
        mic.start(at(70)).unwrap();
        mic.stalled(at(75));
        mic.stop(false, at(75));
        mic.start(at(76)).unwrap();
        assert_eq!(mic.device_name(), Some("Built-in"), "also without `recover` in between");
        mic.stop(true, at(77));
        assert!(!mic.recover(at(75 + 119)) && mic.recover(at(75 + 120)));
        // Once it has worked, the past is forgotten.
        mic.start(at(200)).unwrap();
        mic.stop(true, at(201));
        assert!(mic.retry.is_empty());
        assert_eq!(system.0.borrow().open, ["Blue Yeti"]);
    }

    #[test]
    fn short_dictations_without_any_audio_fall_back_too() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let record = |mic: &mut Mic<Fake>, from: u64, ms: u64, got_audio: bool| {
            mic.start(at(from)).unwrap();
            let name = mic.device_name().unwrap().to_string();
            mic.stop(got_audio, at(from + ms));
            name
        };
        // One of a second is enough...
        let (mut mic1, _) = mic("yeti", &["Built-in", "Blue Yeti"]);
        assert_eq!(record(&mut mic1, 0, 1500, false), "Blue Yeti");
        assert_eq!(record(&mut mic1, 3000, 1500, true), "Built-in");
        // ...or two shorter ones, but accidental taps say nothing.
        let (mut mic2, _) = mic("yeti", &["Built-in", "Blue Yeti"]);
        for from in [0, 500, 1000] {
            assert_eq!(record(&mut mic2, from, 100, false), "Blue Yeti");
        }
        assert_eq!(record(&mut mic2, 2000, 600, false), "Blue Yeti");
        assert_eq!(record(&mut mic2, 3000, 600, false), "Blue Yeti");
        assert_eq!(record(&mut mic2, 4000, 600, true), "Built-in");
        // Silence is audio, and so is what arrived right at the end; and one empty recording
        // between good ones (a headset waking up) is forgiven.
        let (mut mic3, _) = mic("yeti", &["Built-in", "Blue Yeti"]);
        for from in [0, 10_000, 20_000] {
            assert_eq!(record(&mut mic3, from, 600, false), "Blue Yeti");
            assert_eq!(record(&mut mic3, from + 2000, 5000, true), "Blue Yeti");
        }
        mic3.start(at(40_000)).unwrap();
        mic3.tx.send(vec![0.0; 480]).unwrap();
        mic3.stop(false, at(42_000));
        assert_eq!(record(&mut mic3, 43_000, 600, true), "Blue Yeti");
        // With nothing else there, it is simply opened again.
        let (mut mic4, _) = mic("", &["Built-in"]);
        assert_eq!(record(&mut mic4, 0, 1500, false), "Built-in");
        assert_eq!(record(&mut mic4, 2000, 1500, true), "Built-in");
    }

    #[test]
    fn a_microphone_that_opens_but_does_not_start_gives_way_too() {
        let now = Instant::now();
        let (mut mic, system) = mic("yeti", &["Built-in", "Blue Yeti"]);
        system.0.borrow_mut().mute.push("Blue Yeti");
        mic.start(now).unwrap();
        assert_eq!(mic.device_name(), Some("Built-in"));
        // Nothing works: an error, and the next start tries again.
        system.0.borrow_mut().mute.push("Built-in");
        assert!(mic.start(now).is_err());
        assert!(mic.has_failed());
        system.0.borrow_mut().mute.clear();
        mic.start(now).unwrap();
    }

    #[test]
    fn when_no_microphone_opens_the_attempts_get_rarer() {
        let start = Instant::now();
        for preferred in ["yeti", ""] {
            let (mut mic, system) = mic(preferred, &[]);
            system.0.borrow_mut().plugged = vec!["Built-in", "Blue Yeti"];
            system.0.borrow_mut().broken = vec!["Built-in", "Blue Yeti"];
            for secs in (0..600).step_by(3) {
                assert!(!mic.recover(start + Duration::from_secs(secs)));
            }
            let tries = |name| system.0.borrow().attempts.iter().filter(|a| **a == name).count();
            assert_eq!(tries("Built-in"), 6);
            assert_eq!(tries("Blue Yeti"), if preferred.is_empty() { 0 } else { 6 });
            // Pressing the hotkey tries at once, though.
            let later = start + Duration::from_secs(600);
            assert!(mic.start(later).is_err());
            assert_eq!(tries("Built-in"), 7);
            system.0.borrow_mut().broken.clear();
            mic.start(later).unwrap();
        }
    }

    #[test]
    fn follows_the_default_microphone_but_not_into_a_broken_one() {
        let (mut mic, system) = mic("", &["Built-in"]);
        system.0.borrow_mut().plugged.insert(0, "Headset");
        system.0.borrow_mut().broken.push("Headset");
        mic.start(Instant::now()).unwrap();
        assert_eq!(mic.device_name(), Some("Built-in"));
        system.0.borrow_mut().broken.clear();
        mic.start(Instant::now() + RETRY_OPEN).unwrap();
        assert_eq!(mic.device_name(), Some("Headset"));
        assert_eq!(system.0.borrow().open, ["Headset"]);
    }
}
