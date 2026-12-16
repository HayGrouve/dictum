//! NVIDIA Parakeet TDT (Token-and-Duration Transducer) inference on ONNX Runtime.
//!
//! Model export: <https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx>
//! - Pure-Rust 128-bin log-mel feature extractor ([`crate::mel::MelExtractor`])
//! - `encoder-model[.int8].onnx`: FastConformer encoder, 8x subsampling (80 ms per frame)
//! - `decoder_joint-model[.int8].onnx`: LSTM prediction network + joint network; the output holds
//!   token logits followed by duration logits (how many frames to skip). Full-precision FP32
//!   weights are preferred when present for noticeably lower WER on spontaneous and accented speech.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use ort::session::{RunOptions, Session};
use ort::value::TensorElementType;
use ort::value::TensorRef;

use crate::boost::{self, Booster, Partial};
use crate::mel::{self, MelExtractor};
use crate::session::{self, Source};
use crate::vocab::Vocab;
use crate::{Device, EngineOptions};

/// Upper bound on tokens emitted for a single encoder frame (guards against loops).
const MAX_TOKENS_PER_STEP: usize = 10;
/// Shorter inputs cannot contain a word; skip inference entirely.
const MIN_SAMPLES: usize = crate::SAMPLE_RATE as usize / 10;

pub struct Parakeet {
    mel: MelExtractor,
    encoder: Session,
    decoder_joint: Session,
    vocab: Vocab,
    booster: Option<Booster>,
    state1_shape: [usize; 3],
    state2_shape: [usize; 3],
    targets_are_i64: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Timings {
    pub features: Duration,
    pub encoder: Duration,
    pub decoder: Duration,
}

impl Timings {
    pub fn total(&self) -> Duration {
        self.features + self.encoder + self.decoder
    }
}

#[derive(Debug, Clone, Default)]
pub struct Transcript {
    pub text: String,
    pub timings: Timings,
}

/// Stops an in-flight [`Parakeet::transcribe_interruptible`] call from another thread.
pub struct Interrupt {
    triggered: AtomicBool,
    run_options: RunOptions,
}

impl Interrupt {
    pub fn new() -> Result<Self> {
        crate::session::init_runtime();
        Ok(Self { triggered: AtomicBool::new(false), run_options: RunOptions::new()? })
    }

    pub fn trigger(&self) {
        self.triggered.store(true, Ordering::SeqCst);
        let _ = self.run_options.terminate();
    }

    /// Re-arms the interrupt for the next transcription.
    pub fn reset(&self) {
        self.triggered.store(false, Ordering::SeqCst);
        let _ = self.run_options.unterminate();
    }

    pub fn is_triggered(&self) -> bool {
        self.triggered.load(Ordering::SeqCst)
    }
}

impl Parakeet {
    /// Loads the model from `dir`.
    ///
    /// Uses int8 weights for the acoustic encoder on CPU (fp32 on GPU) and prefers fp32 weights
    /// for `decoder_joint` (higher accuracy with negligible runtime overhead), falling back to
    /// int8 when only quantised files are present.
    pub fn load(dir: &Path, options: &EngineOptions) -> Result<Self> {
        let pick = |stem: &str, prefer_fp32: bool| -> Result<PathBuf> {
            let order = if prefer_fp32 {
                [format!("{stem}.onnx"), format!("{stem}.int8.onnx")]
            } else {
                [format!("{stem}.int8.onnx"), format!("{stem}.onnx")]
            };
            order
                .iter()
                .map(|name| dir.join(name))
                .find(|p| p.is_file())
                .with_context(|| format!("{stem} model not found in {}", dir.display()))
        };
        let vocab_path = dir.join("vocab.txt");
        let vocab = Vocab::parse(
            &std::fs::read_to_string(&vocab_path)
                .with_context(|| format!("failed to read {}", vocab_path.display()))?,
        )?;

        let encoder_path = pick("encoder-model", options.device == Device::Gpu)?;
        let decoder_path = pick("decoder_joint-model", true)?;
        let decoder_is_fp32 =
            decoder_path.file_name().and_then(|n| n.to_str()).is_some_and(|n| !n.ends_with(".int8.onnx"));
        // The int8 decoder runs on tiny tensors where 1 thread is fastest; the wider fp32
        // decoder benefits from 2–3 threads (~23% faster) without hitting contention.
        let decoder_threads = if decoder_is_fp32 {
            let cap = if options.threads > 0 {
                options.threads
            } else {
                std::thread::available_parallelism().map_or(1, |n| n.get())
            };
            cap.clamp(1, 3)
        } else {
            1
        };

        // The encoder takes seconds to load; load the decoder alongside it.
        // The decoder's 5 input shapes are fixed on every step (single frame + LSTM states), so
        // ORT's memory-pattern planner can reuse intermediate buffers across steps.
        let (encoder, decoder_joint) = std::thread::scope(|scope| {
            let decoder = scope
                .spawn(|| session::build(Source::File(&decoder_path), decoder_threads, Device::Cpu, false));
            let encoder = session::build(Source::File(&encoder_path), options.threads, options.device, true);
            let decoder = decoder.join().unwrap_or_else(|_| Err(anyhow::anyhow!("model loading panicked")));
            (encoder, decoder)
        });
        let (encoder, decoder_joint) = (encoder?, decoder_joint?);

        let input_shape = |name: &str| -> Result<(Vec<i64>, TensorElementType)> {
            let input = decoder_joint
                .inputs()
                .iter()
                .find(|i| i.name() == name)
                .with_context(|| format!("decoder input `{name}` missing"))?;
            let shape = input.dtype().tensor_shape().context("decoder input is not a tensor")?;
            let ty = input.dtype().tensor_type().context("decoder input is not a tensor")?;
            Ok((shape.iter().copied().collect(), ty))
        };
        // States are [layers, batch, hidden]; batch is dynamic and always 1 for us.
        let state_shape = |name: &str| -> Result<[usize; 3]> {
            let (dims, _) = input_shape(name)?;
            ensure!(dims.len() == 3, "unexpected rank for `{name}`");
            Ok([dims[0].max(1) as usize, 1, dims[2].max(1) as usize])
        };
        let state1_shape = state_shape("input_states_1")?;
        let state2_shape = state_shape("input_states_2")?;
        let targets_are_i64 = match input_shape("targets")?.1 {
            TensorElementType::Int64 => true,
            TensorElementType::Int32 => false,
            other => bail!("unsupported decoder target type {other:?}"),
        };

        let booster = Booster::new(&options.vocabulary, &vocab, boost::BONUS);
        let mut model = Self {
            mel: MelExtractor::new(),
            encoder,
            decoder_joint,
            vocab,
            booster,
            state1_shape,
            state2_shape,
            targets_are_i64,
        };
        model.warm_up()?;
        Ok(model)
    }

    /// Runs a short dummy inference so the first real request doesn't pay for lazy initialisation.
    fn warm_up(&mut self) -> Result<()> {
        let t =
            (0..crate::SAMPLE_RATE as usize).map(|i| 0.01 * ((i as f32) * 0.07).sin()).collect::<Vec<_>>();
        self.transcribe(&t)?;
        Ok(())
    }

    /// Transcribes mono 16 kHz audio in the range [-1, 1].
    pub fn transcribe(&mut self, samples: &[f32]) -> Result<Transcript> {
        Ok(self.run(samples, None)?.unwrap_or_default())
    }

    /// Like [`Self::transcribe`], but returns `Ok(None)` as soon as possible once `interrupt`
    /// is triggered.
    pub fn transcribe_interruptible(
        &mut self,
        samples: &[f32],
        interrupt: &Interrupt,
    ) -> Result<Option<Transcript>> {
        match self.run(samples, Some(interrupt)) {
            Err(_) if interrupt.is_triggered() => Ok(None),
            result => result,
        }
    }

    fn run(&mut self, samples: &[f32], interrupt: Option<&Interrupt>) -> Result<Option<Transcript>> {
        let mut timings = Timings::default();
        if samples.len() < MIN_SAMPLES {
            return Ok(Some(Transcript { text: String::new(), timings }));
        }

        // 1. Features (pure-Rust 128-bin log-mel spectrogram).
        let started = Instant::now();
        let (features, n_frames) = self.mel.extract(samples);
        let feat_len = [n_frames as i64];
        timings.features = started.elapsed();

        // 2. Encoder.
        let started = Instant::now();
        let inputs = ort::inputs![
            "audio_signal" => TensorRef::from_array_view(([1usize, mel::N_MELS, n_frames], features.as_slice()))?,
            "length" => TensorRef::from_array_view(([1usize], &feat_len[..]))?,
        ];
        let enc = match interrupt {
            Some(interrupt) => self.encoder.run_with_options(inputs, &interrupt.run_options)?,
            None => self.encoder.run(inputs)?,
        };
        drop(features);
        let (enc_shape, encoded) = enc["outputs"].try_extract_tensor::<f32>()?;
        ensure!(enc_shape.len() == 3, "unexpected encoder output rank");
        let (dim, stride) = (enc_shape[1] as usize, enc_shape[2] as usize);
        let (_, enc_lens) = enc["encoded_lengths"].try_extract_tensor::<i64>()?;
        let valid_frames = (enc_lens[0].max(0) as usize).min(stride);
        timings.encoder = started.elapsed();

        // 3. Greedy TDT decoding (extracting only frames visited after duration skips).
        let started = Instant::now();
        let Some(tokens) = decode_tdt(
            &mut self.decoder_joint,
            &self.vocab,
            self.booster.as_ref(),
            self.state1_shape,
            self.state2_shape,
            self.targets_are_i64,
            encoded,
            dim,
            stride,
            valid_frames,
            interrupt,
        )?
        else {
            return Ok(None);
        };
        drop(enc);
        let text = self.vocab.decode(&tokens);
        timings.decoder = started.elapsed();

        Ok(Some(Transcript { text, timings }))
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_tdt(
    decoder_joint: &mut Session,
    vocab: &Vocab,
    booster: Option<&Booster>,
    state1_shape: [usize; 3],
    state2_shape: [usize; 3],
    targets_are_i64: bool,
    encoded: &[f32],
    dim: usize,
    stride: usize,
    count: usize,
    interrupt: Option<&Interrupt>,
) -> Result<Option<Vec<usize>>> {
    let vocab_size = vocab.len();
    let blank = vocab.blank();
    let target_len_i32 = [1i32];
    let target_len_i64 = [1i64];

    let mut at = Cursor {
        t: 0,
        emitted: 0,
        last: blank,
        tokens: Vec::new(),
        state1: vec![0f32; state1_shape.iter().product()],
        state2: vec![0f32; state2_shape.iter().product()],
        partials: Vec::new(),
    };
    let mut frame = vec![0f32; dim];
    let mut loaded_t: Option<usize> = None;
    // Vocabulary boosting is all-or-nothing per phrase: when a boosted token changes the
    // output, decoding resumes from `checkpoint` (with boosting off for that step) unless a
    // phrase in progress gets completed. No new phrases start until that is settled.
    let mut checkpoint: Option<Cursor> = None;
    let mut completed = false;
    let mut vetoed: Vec<(usize, usize)> = Vec::new();
    loop {
        if !completed
            && (at.partials.is_empty() || at.t >= count)
            && let Some(restored) = checkpoint.take()
        {
            vetoed.push(restored.step());
            at = restored;
            continue;
        }
        if at.partials.is_empty() {
            checkpoint = None;
        }
        if at.t >= count {
            break;
        }
        if interrupt.is_some_and(Interrupt::is_triggered) {
            return Ok(None);
        }
        if loaded_t != Some(at.t) {
            for (d, slot) in frame.iter_mut().enumerate() {
                *slot = encoded[d * stride + at.t];
            }
            loaded_t = Some(at.t);
        }
        let target_i32 = [at.last as i32];
        let target_i64 = [at.last as i64];
        let (targets, target_length) = if targets_are_i64 {
            (
                TensorRef::from_array_view(([1usize, 1], &target_i64[..]))?.into_dyn(),
                TensorRef::from_array_view(([1usize], &target_len_i64[..]))?.into_dyn(),
            )
        } else {
            (
                TensorRef::from_array_view(([1usize, 1], &target_i32[..]))?.into_dyn(),
                TensorRef::from_array_view(([1usize], &target_len_i32[..]))?.into_dyn(),
            )
        };
        let out = decoder_joint.run(ort::inputs![
            "encoder_outputs" => TensorRef::from_array_view(([1usize, dim, 1], frame.as_slice()))?,
            "targets" => targets,
            "target_length" => target_length,
            "input_states_1" => TensorRef::from_array_view((state1_shape, &at.state1[..]))?,
            "input_states_2" => TensorRef::from_array_view((state2_shape, &at.state2[..]))?,
        ])?;
        let (_, logits) = out["outputs"].try_extract_tensor::<f32>()?;
        ensure!(logits.len() > vocab_size, "decoder output too small");
        let plain = argmax(&logits[..vocab_size]);
        let mut token = plain;
        if let Some(booster) = booster
            && !vetoed.contains(&at.step())
        {
            token = booster.pick(&logits[..vocab_size], plain, &at.partials, checkpoint.is_none());
            if token != plain && checkpoint.is_none() {
                checkpoint = Some(at.clone());
                completed = false;
            }
        }
        let skip = argmax(&logits[vocab_size..]);

        if token != blank {
            let (_, s1) = out["output_states_1"].try_extract_tensor::<f32>()?;
            let (_, s2) = out["output_states_2"].try_extract_tensor::<f32>()?;
            at.state1.copy_from_slice(s1);
            at.state2.copy_from_slice(s2);
            at.tokens.push(token);
            if let Some(booster) = booster {
                completed |= booster.advance(&mut at.partials, token, checkpoint.is_none());
            }
            at.last = token;
            at.emitted += 1;
        }
        if skip > 0 {
            at.t += skip;
            at.emitted = 0;
        } else if token == blank || at.emitted >= MAX_TOKENS_PER_STEP {
            at.t += 1;
            at.emitted = 0;
        }
    }
    Ok(Some(at.tokens))
}

/// Greedy decoder position and state.
#[derive(Clone)]
struct Cursor {
    t: usize,
    emitted: usize,
    last: usize,
    tokens: Vec<usize>,
    state1: Vec<f32>,
    state2: Vec<f32>,
    partials: Vec<Partial>,
}

impl Cursor {
    /// Identifies a decoding step on the current path.
    fn step(&self) -> (usize, usize) {
        (self.t, self.tokens.len())
    }
}

fn argmax(values: &[f32]) -> usize {
    let mut best = 0;
    let mut best_value = f32::NEG_INFINITY;
    for (i, &v) in values.iter().enumerate() {
        if v > best_value {
            best = i;
            best_value = v;
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::argmax;

    #[test]
    fn argmax_picks_first_maximum() {
        assert_eq!(argmax(&[0.1, 0.9, 0.9, -1.0]), 1);
        assert_eq!(argmax(&[-3.0]), 0);
    }
}
