//! Microphone capture with cpal (WASAPI on Windows, CoreAudio on macOS).
//!
//! Which device is used when is up to `mic.rs`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample};
use crossbeam_channel::Sender;

use crate::mic::System;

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

pub type Mic = crate::mic::Mic<Cpal>;

impl Mic {
    /// `preferred`: empty for the system default device, otherwise part of a device name.
    pub fn new(preferred: &str) -> Self {
        Self::with_system(Cpal, preferred)
    }
}

pub struct Cpal;

impl System for Cpal {
    type Device = cpal::Device;
    type Id = cpal::DeviceId;
    type Stream = cpal::Stream;

    fn inputs(&self) -> Result<Vec<cpal::Device>> {
        Ok(cpal::default_host().input_devices()?.collect())
    }

    fn default_input(&self) -> Option<cpal::Device> {
        cpal::default_host().default_input_device()
    }

    fn name(&self, device: &cpal::Device) -> String {
        device.to_string()
    }

    fn id(&self, device: &cpal::Device) -> Option<cpal::DeviceId> {
        device.id().ok()
    }

    fn open(
        &self,
        device: &cpal::Device,
        tx: Sender<Vec<f32>>,
        failed: Arc<AtomicBool>,
    ) -> Result<(cpal::Stream, u32)> {
        let config = device.default_input_config().context("microphone has no input configuration")?;
        let (rate, channels) = (config.sample_rate(), usize::from(config.channels()));
        let format = config.sample_format();
        let config: cpal::StreamConfig = config.into();
        let stream = match format {
            SampleFormat::F32 => build::<f32>(device, config, channels, tx, failed),
            SampleFormat::I16 => build::<i16>(device, config, channels, tx, failed),
            SampleFormat::I32 => build::<i32>(device, config, channels, tx, failed),
            SampleFormat::U16 => build::<u16>(device, config, channels, tx, failed),
            SampleFormat::U8 => build::<u8>(device, config, channels, tx, failed),
            SampleFormat::I8 => build::<i8>(device, config, channels, tx, failed),
            SampleFormat::F64 => build::<f64>(device, config, channels, tx, failed),
            other => bail!("unsupported sample format {other}"),
        }?;
        // Some backends start streams on creation; stay idle until a dictation starts.
        let _ = stream.pause();
        log::debug!("{device}: {channels} ch, {format}");
        Ok((stream, rate))
    }

    fn play(&self, stream: &cpal::Stream) -> Result<()> {
        Ok(stream.play()?)
    }

    fn pause(&self, stream: &cpal::Stream) -> Result<()> {
        Ok(stream.pause()?)
    }
}

fn build<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    channels: usize,
    tx: Sender<Vec<f32>>,
    failed: Arc<AtomicBool>,
) -> Result<cpal::Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let stream = device.build_input_stream(
        config,
        move |data: &[T], _: &cpal::InputCallbackInfo| {
            let mono: Vec<f32> = if channels == 1 {
                data.iter().map(|&s| f32::from_sample(s)).collect()
            } else {
                data.chunks_exact(channels)
                    .map(|frame| frame.iter().map(|&s| f32::from_sample(s)).sum::<f32>() / channels as f32)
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
