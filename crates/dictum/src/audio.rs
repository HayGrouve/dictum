//! Microphone capture with cpal (WASAPI on Windows, CoreAudio on macOS).
//!
//! The input stream is opened once and then only paused/resumed, so starting a dictation costs a
//! few milliseconds instead of a device open. While paused, the OS does not consider the
//! microphone in use.
//!
//! A device that goes away is replaced by the default one at the next recording, and taken back
//! once it returns ([`Mic::recover`]).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result, anyhow, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample};
use crossbeam_channel::{Receiver, Sender};

/// Lists the connected microphones in the background and hands the names to `reply`.
///
/// Always on the same long-lived thread: on Windows, cpal's shared device enumerator belongs to
/// the COM apartment of the first thread that uses it, and stops working once that thread exits.
pub fn list_microphones(reply: impl FnOnce(Vec<String>) + Send + 'static) {
    type Reply = Box<dyn FnOnce(Vec<String>) + Send>;
    static REQUESTS: OnceLock<Sender<Reply>> = OnceLock::new();
    let requests = REQUESTS.get_or_init(|| {
        let (tx, rx) = crossbeam_channel::unbounded::<Reply>();
        std::thread::Builder::new()
            .name("devices".into())
            .spawn(move || {
                for reply in rx {
                    let names = match cpal::default_host().input_devices() {
                        Ok(devices) => devices.map(|d| d.to_string()).collect(),
                        Err(e) => {
                            log::warn!("failed to list microphones: {e}");
                            Vec::new()
                        }
                    };
                    reply(names);
                }
            })
            .expect("failed to spawn thread");
        tx
    });
    let _ = requests.send(Box::new(reply));
}

struct Live {
    stream: cpal::Stream,
    rate: u32,
    device_id: Option<cpal::DeviceId>,
    name: String,
    /// The preferred microphone wasn't there; this is the default one.
    fallback: bool,
    /// The device is gone. Each stream has its own, so a late error of the previous one can't
    /// condemn the stream that replaced it.
    failed: Arc<AtomicBool>,
}

pub struct Mic {
    preferred: String,
    live: Option<Live>,
    tx: Sender<Vec<f32>>,
    rx: Receiver<Vec<f32>>,
}

impl Mic {
    /// `preferred`: empty for the system default device, otherwise part of a device name.
    pub fn new(preferred: &str) -> Self {
        let (tx, rx) = crossbeam_channel::unbounded();
        Self { preferred: preferred.trim().to_lowercase(), live: None, tx, rx }
    }

    /// Mono chunks at the rate returned by [`Self::start`].
    pub fn chunks(&self) -> &Receiver<Vec<f32>> {
        &self.rx
    }

    /// Opens the device ahead of the first dictation.
    pub fn warm_up(&mut self) {
        if let Err(e) = self.open() {
            log::warn!("microphone not available yet: {e:#}");
        }
    }

    /// Starts capturing; returns the sample rate of the chunks that will follow.
    pub fn start(&mut self) -> Result<u32> {
        if self.needs_reopen() {
            self.open()?;
        }
        while self.rx.try_recv().is_ok() {}
        let live = self.live.as_ref().context("no microphone")?;
        if let Err(e) = live.stream.play() {
            // The device may have gone away while paused; retry once with a fresh stream.
            log::warn!("failed to resume microphone ({e}); reopening");
            self.open()?;
            let live = self.live.as_ref().context("no microphone")?;
            live.stream.play().context("failed to start the microphone")?;
        }
        Ok(self.live.as_ref().map_or(16_000, |l| l.rate))
    }

    pub fn stop(&mut self) {
        if let Some(live) = &self.live
            && let Err(e) = live.stream.pause()
        {
            log::warn!("failed to pause microphone: {e}");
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

    /// Between recordings, now and then: opens a microphone if there is none that works, and goes
    /// back to the preferred one if it has returned. Returns whether it opened one.
    ///
    /// Costs nothing while the right microphone is open, so the usual start stays instant.
    pub fn recover(&mut self) -> bool {
        let returned = || {
            let devices = cpal::default_host().input_devices().ok()?;
            devices.into_iter().find(|device| self.is_preferred(device))
        };
        let fallback = self.live.as_ref().is_some_and(|live| live.fallback);
        if !self.has_failed() && !(fallback && returned().is_some()) {
            return false;
        }
        match self.open() {
            Ok(()) => true,
            Err(e) => {
                log::debug!("still no microphone: {e:#}");
                false
            }
        }
    }

    fn is_preferred(&self, device: &cpal::Device) -> bool {
        !self.preferred.is_empty() && device.to_string().to_lowercase().contains(&self.preferred)
    }

    fn needs_reopen(&self) -> bool {
        let Some(live) = &self.live else { return true };
        if self.has_failed() {
            return true;
        }
        if self.preferred.is_empty() {
            // Follow the system default (e.g. a headset that was just plugged in).
            let current = cpal::default_host().default_input_device().and_then(|d| d.id().ok());
            if current.is_some() && current != live.device_id {
                log::info!("default microphone changed");
                return true;
            }
        }
        false
    }

    fn open(&mut self) -> Result<()> {
        self.live = None;
        let failed = Arc::new(AtomicBool::new(false));
        let host = cpal::default_host();
        let (device, fallback) = self.pick_device(&host)?;
        let name = device.to_string();
        let config = device.default_input_config().context("microphone has no input configuration")?;
        let rate = config.sample_rate();
        let channels = usize::from(config.channels());
        let stream_config: cpal::StreamConfig = config.into();

        let stream = match config.sample_format() {
            SampleFormat::F32 => self.build::<f32>(&device, stream_config, channels, failed.clone()),
            SampleFormat::I16 => self.build::<i16>(&device, stream_config, channels, failed.clone()),
            SampleFormat::I32 => self.build::<i32>(&device, stream_config, channels, failed.clone()),
            SampleFormat::U16 => self.build::<u16>(&device, stream_config, channels, failed.clone()),
            SampleFormat::U8 => self.build::<u8>(&device, stream_config, channels, failed.clone()),
            SampleFormat::I8 => self.build::<i8>(&device, stream_config, channels, failed.clone()),
            SampleFormat::F64 => self.build::<f64>(&device, stream_config, channels, failed.clone()),
            other => bail!("unsupported sample format {other}"),
        }?;
        // Some backends start streams on creation; stay idle until a dictation starts.
        let _ = stream.pause();
        log::info!("microphone: {name} ({rate} Hz, {channels} ch, {})", config.sample_format());
        self.live = Some(Live { stream, rate, device_id: device.id().ok(), name, fallback, failed });
        Ok(())
    }

    /// The microphone to use, and whether it only stands in for the preferred one.
    fn pick_device(&self, host: &cpal::Host) -> Result<(cpal::Device, bool)> {
        let fallback = !self.preferred.is_empty();
        if fallback {
            let mut devices = host.input_devices().context("failed to list microphones")?;
            if let Some(device) = devices.find(|device| self.is_preferred(device)) {
                return Ok((device, false));
            }
        }
        let device = host.default_input_device().ok_or_else(|| anyhow!("no microphone found"))?;
        if fallback {
            log::warn!("no microphone matches `{}`; using the default", self.preferred);
        }
        Ok((device, fallback))
    }

    fn build<T>(
        &self,
        device: &cpal::Device,
        config: cpal::StreamConfig,
        channels: usize,
        failed: Arc<AtomicBool>,
    ) -> Result<cpal::Stream>
    where
        T: SizedSample,
        f32: FromSample<T>,
    {
        let tx = self.tx.clone();
        let stream = device.build_input_stream(
            config,
            move |data: &[T], _: &cpal::InputCallbackInfo| {
                let mono: Vec<f32> = if channels == 1 {
                    data.iter().map(|&s| f32::from_sample(s)).collect()
                } else {
                    data.chunks_exact(channels)
                        .map(|frame| {
                            frame.iter().map(|&s| f32::from_sample(s)).sum::<f32>() / channels as f32
                        })
                        .collect()
                };
                let _ = tx.send(mono);
            },
            move |err| {
                // On Windows WASAPI, resuming a paused capture stream routinely flags
                // DATA_DISCONTINUITY (reported as Xrun); the stream is healthy and must not be
                // torn down and reopened on the next dictation.
                if matches!(
                    err.kind(),
                    cpal::ErrorKind::Xrun | cpal::ErrorKind::DeviceChanged | cpal::ErrorKind::RealtimeDenied
                ) {
                    log::debug!("microphone notice: {err}");
                } else {
                    log::warn!("microphone error: {err}");
                    failed.store(true, Ordering::SeqCst);
                }
            },
            None,
        )?;
        Ok(stream)
    }

    pub fn device_name(&self) -> Option<&str> {
        self.live.as_ref().map(|l| l.name.as_str())
    }
}
