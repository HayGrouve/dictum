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

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use crossbeam_channel::{Receiver, Sender};

/// After the preferred microphone was there but could not be opened: when to try it again. Doubles
/// each time, up to [`MAX_RETRY`], as opening one can interrupt other apps' audio.
const FIRST_RETRY: Duration = Duration::from_secs(10);
const MAX_RETRY: Duration = Duration::from_secs(300);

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
    /// The device is gone. Each stream has its own, so a late error of the previous one can't
    /// condemn the stream that replaced it.
    failed: Arc<AtomicBool>,
}

pub struct Mic<S: System> {
    system: S,
    preferred: String,
    live: Option<Live<S>>,
    /// The preferred microphone is there but didn't open: not before then, and the wait after
    /// that.
    retry: Option<(Instant, Duration)>,
    tx: Sender<Vec<f32>>,
    rx: Receiver<Vec<f32>>,
}

impl<S: System> Mic<S> {
    /// `preferred`: empty for the system default device, otherwise part of a device name.
    pub fn with_system(system: S, preferred: &str) -> Self {
        let (tx, rx) = crossbeam_channel::unbounded();
        Self { system, preferred: preferred.trim().to_lowercase(), live: None, retry: None, tx, rx }
    }

    /// Mono chunks at the rate returned by [`Self::start`].
    pub fn chunks(&self) -> &Receiver<Vec<f32>> {
        &self.rx
    }

    /// Opens the device ahead of the first dictation.
    pub fn warm_up(&mut self) {
        if let Err(e) = self.open(Instant::now()) {
            log::warn!("microphone not available yet: {e:#}");
        }
    }

    /// Starts capturing; returns the sample rate of the chunks that will follow.
    pub fn start(&mut self) -> Result<u32> {
        if self.has_failed() {
            self.live = None;
            self.open(Instant::now())?;
        } else if self.default_changed() {
            log::info!("default microphone changed");
            if let Err(e) = self.open(Instant::now()) {
                log::warn!("staying with the previous microphone: {e:#}");
            }
        }
        while self.rx.try_recv().is_ok() {}
        let live = self.live.as_ref().context("no microphone")?;
        if let Err(e) = self.system.play(&live.stream) {
            // The device may have gone away while paused; retry once with a fresh stream.
            log::warn!("failed to resume microphone ({e:#}); reopening");
            self.live = None;
            self.open(Instant::now())?;
            let live = self.live.as_ref().context("no microphone")?;
            self.system.play(&live.stream).context("failed to start the microphone")?;
        }
        Ok(self.live.as_ref().map_or(16_000, |l| l.rate))
    }

    pub fn stop(&mut self) {
        if let Some(live) = &self.live
            && let Err(e) = self.system.pause(&live.stream)
        {
            log::warn!("failed to pause microphone: {e:#}");
        }
    }

    /// The device is gone (or there is none): nothing more will come from it.
    pub fn has_failed(&self) -> bool {
        self.live.as_ref().is_none_or(|live| live.failed.load(Ordering::SeqCst))
    }

    /// The device stopped sending without an error: replace it at the next chance.
    pub fn mark_failed(&self) {
        if let Some(live) = &self.live {
            live.failed.store(true, Ordering::SeqCst);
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
            return match self.open(now) {
                Ok(()) => true,
                Err(e) => {
                    log::debug!("still no microphone: {e:#}");
                    false
                }
            };
        }
        self.live.as_ref().is_some_and(|live| live.fallback) && self.open_preferred(now)
    }

    /// Whether the system default is another device now (e.g. a headset that was just plugged in),
    /// if that is the one to follow.
    fn default_changed(&self) -> bool {
        let Some(live) = &self.live else { return false };
        let current = || self.system.default_input().and_then(|d| self.system.id(&d));
        self.preferred.is_empty() && current().is_some_and(|id| Some(id) != live.device_id)
    }

    /// Opens the preferred microphone, else the default one. The one in use stays if that fails.
    fn open(&mut self, now: Instant) -> Result<()> {
        if self.open_preferred(now) {
            return Ok(());
        }
        let device = self.system.default_input().ok_or_else(|| anyhow!("no microphone found"))?;
        let fallback = !self.preferred.is_empty();
        if fallback {
            log::warn!("`{}` is not available; using the default microphone", self.preferred);
        }
        self.switch_to(&device, fallback)
    }

    /// Whether the preferred microphone (if one is set) was there and is in use now.
    fn open_preferred(&mut self, now: Instant) -> bool {
        if self.preferred.is_empty() {
            return false;
        }
        let device = match self.system.inputs() {
            Ok(devices) => devices
                .into_iter()
                .find(|device| self.system.name(device).to_lowercase().contains(&self.preferred)),
            Err(e) => {
                log::debug!("failed to list microphones: {e:#}");
                return false;
            }
        };
        let Some(device) = device else {
            // Unplugged: once it is back, it gets a fresh chance.
            self.retry = None;
            return false;
        };
        if self.retry.is_some_and(|(at, _)| now < at) {
            return false;
        }
        match self.switch_to(&device, false) {
            Ok(()) => {
                self.retry = None;
                true
            }
            Err(e) => {
                let wait = self.retry.map_or(FIRST_RETRY, |(_, wait)| wait);
                log::warn!("{} doesn't open: {e:#}", self.system.name(&device));
                self.retry = Some((now + wait, (wait * 2).min(MAX_RETRY)));
                false
            }
        }
    }

    /// Opens `device` and, only if that worked, lets go of the one in use.
    fn switch_to(&mut self, device: &S::Device, fallback: bool) -> Result<()> {
        let failed = Arc::new(AtomicBool::new(false));
        let (stream, rate) = self.system.open(device, self.tx.clone(), failed.clone())?;
        let (name, device_id) = (self.system.name(device), self.system.id(device));
        log::info!("microphone: {name} ({rate} Hz)");
        self.live = Some(Live { stream, rate, device_id, name, fallback, failed });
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
            let there = self.0.borrow().plugged.contains(&stream.0);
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
        assert_eq!(mic.start().unwrap(), 48_000);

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

        // Unplugged without an error: noticed when starting.
        system.0.borrow_mut().plugged.remove(0);
        system.0.borrow_mut().broken.clear();
        mic.retry = None;
        mic.start().unwrap();
        assert_eq!(mic.device_name(), Some("Blue Yeti"));

        system.0.borrow_mut().plugged.clear();
        assert!(mic.start().is_err());
        assert!(mic.has_failed() && !mic.recover(now));
    }

    #[test]
    fn follows_the_default_microphone_but_not_into_a_broken_one() {
        let (mut mic, system) = mic("", &["Built-in"]);
        system.0.borrow_mut().plugged.insert(0, "Headset");
        system.0.borrow_mut().broken.push("Headset");
        mic.start().unwrap();
        assert_eq!(mic.device_name(), Some("Built-in"));
        system.0.borrow_mut().broken.clear();
        mic.start().unwrap();
        assert_eq!(mic.device_name(), Some("Headset"));
        assert_eq!(system.0.borrow().open, ["Headset"]);
    }
}
