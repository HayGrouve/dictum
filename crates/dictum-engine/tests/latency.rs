//! Release → text-ready latency for typical dictations, simulated against real speech.
//!
//! The app transcribes on one worker thread while audio keeps arriving in real time. This test
//! replays that on a virtual clock: audio is fed 10 ms at a time, every job the controller would
//! send is transcribed for real to measure how long it takes, and the worker's queue (speculations
//! skipped when superseded while queued, interrupted when superseded while running) is replayed
//! with those durations. The result is how long after the key-up the text would be ready.
//!
//! Needs the model (`DICTUM_MODEL_DIR`); without it the test prints a notice and passes.
//!
//! `cargo test --release -p dictum-engine --test latency -- --nocapture`

mod common;

use std::collections::HashMap;
use std::time::Instant;

use common::*;
use dictum_engine::{
    EngineOptions, FinalSegment, Parakeet, SegmentEvent, SegmentKey, Segmenter, SegmenterConfig, Vad, text,
};

const RATE: f64 = 16_000.0;

/// What the controller sends the worker, with the measured cost of each transcription.
enum Job {
    Speculate { part: Part, superseded_at: Option<f64>, kept: bool },
    Segment(Part),
    Finish(Vec<Part>),
}

struct Part {
    key: SegmentKey,
    text: String,
    secs: f64,
}

fn transcribe(engine: &mut Parakeet, segment: &FinalSegment) -> Part {
    let started = Instant::now();
    let text = engine.transcribe(&segment.audio).unwrap().text;
    Part { key: segment.key, text, secs: started.elapsed().as_secs_f64() }
}

/// The final segments at the key-up, given which speculative transcripts are done and which one
/// is still queued or running.
fn final_segments(
    segmenter: &mut Segmenter,
    vad: &mut Vad,
    ready: impl Fn(SegmentKey) -> bool,
    pending: Option<SegmentKey>,
) -> Vec<FinalSegment> {
    segmenter.finish(Some(vad)).unwrap().segments(ready, pending)
}

#[derive(Default)]
struct Replay {
    /// When the worker is done with the last job.
    free: f64,
    /// Speculations that completed, and when.
    speculated: Vec<(SegmentKey, f64)>,
    parts: Vec<String>,
    /// Final segments transcribed after the key-up, and how long that took.
    transcribed: usize,
    transcribed_secs: f64,
}

/// The worker (`pipeline.rs`), on the virtual clock.
fn replay(jobs: &[(f64, Job)]) -> Replay {
    let mut r = Replay::default();
    let mut speculations: HashMap<SegmentKey, &str> = HashMap::new();
    for (arrival, job) in jobs {
        let start = r.free.max(*arrival);
        match job {
            Job::Speculate { part, superseded_at, .. } => match *superseded_at {
                Some(at) if at <= start => {}                      // skipped while queued
                Some(at) if at < start + part.secs => r.free = at, // interrupted
                _ => {
                    r.free = start + part.secs;
                    speculations.insert(part.key, &part.text);
                    r.speculated.push((part.key, r.free));
                }
            },
            Job::Segment(part) => {
                r.free = start;
                match speculations.remove(&part.key) {
                    Some(text) => r.parts.push(text.to_string()),
                    None => {
                        r.free += part.secs;
                        r.parts.push(part.text.clone());
                    }
                }
                speculations.clear();
            }
            Job::Finish(parts) => {
                r.free = start;
                for part in parts {
                    match speculations.remove(&part.key) {
                        Some(text) => r.parts.push(text.to_string()),
                        None => {
                            r.free += part.secs;
                            r.transcribed += 1;
                            r.transcribed_secs += part.secs;
                            r.parts.push(part.text.clone());
                        }
                    }
                }
            }
        }
    }
    r
}

struct Outcome {
    text: String,
    /// From the key-up until the final text is ready.
    ready_after: f64,
    /// Final segments transcribed after the key-up, and how long that took.
    transcribed: usize,
    transcribed_secs: f64,
    speculations: usize,
}

/// Mirrors `pipeline.rs`: `Dictation` decides what to send and when to supersede, `Worker` runs
/// the jobs in order.
fn dictate(engine: &mut Parakeet, vad: &mut Vad, audio: &[f32]) -> Outcome {
    vad.reset();
    let mut segmenter = Segmenter::new(SegmenterConfig::default());
    let mut jobs: Vec<(f64, Job)> = Vec::new();
    let mut speculated: Option<SegmentKey> = None;
    let supersede = |jobs: &mut Vec<(f64, Job)>, at: f64| {
        for (_, job) in jobs.iter_mut() {
            if let Job::Speculate { superseded_at: s @ None, kept: false, .. } = job {
                *s = Some(at);
            }
        }
    };
    let mut fed = 0usize;
    for chunk in audio.chunks(160) {
        fed += chunk.len();
        let now = fed as f64 / RATE;
        for event in segmenter.push(chunk, Some(vad)).unwrap() {
            match event {
                SegmentEvent::Pause(snapshot) => {
                    supersede(&mut jobs, now);
                    speculated = Some(snapshot.key);
                    let part = transcribe(engine, &snapshot);
                    jobs.push((now, Job::Speculate { part, superseded_at: None, kept: false }));
                }
                SegmentEvent::Segment(segment) => {
                    if speculated.take() == Some(segment.key) {
                        // The latest speculation is kept: never skipped or interrupted.
                        if let Some((_, Job::Speculate { kept, .. })) =
                            jobs.iter_mut().rev().find(|(_, j)| matches!(j, Job::Speculate { .. }))
                        {
                            *kept = true;
                        }
                    } else {
                        supersede(&mut jobs, now);
                    }
                    jobs.push((now, Job::Segment(transcribe(engine, &segment))));
                }
                SegmentEvent::LongPause(_) => {}
            }
        }
    }
    let released = fed as f64 / RATE;
    let done_by_release = replay(&jobs).speculated;
    let ready = |key: SegmentKey| done_by_release.iter().any(|&(k, at)| k == key && at <= released);
    let finals = final_segments(&mut segmenter, vad, ready, speculated);
    if !finals.iter().any(|s| Some(s.key) == speculated) {
        supersede(&mut jobs, released);
    }
    let speculations = jobs.iter().filter(|(_, j)| matches!(j, Job::Speculate { .. })).count();
    let parts = finals.iter().map(|s| transcribe(engine, s)).collect();
    jobs.push((released, Job::Finish(parts)));
    let r = replay(&jobs);
    Outcome {
        text: text::join_segments(r.parts),
        ready_after: r.free - released,
        transcribed: r.transcribed,
        transcribed_secs: r.transcribed_secs,
        speculations,
    }
}

/// Room noise at about -65 dBFS.
fn noise(ms: u32, seed: &mut u32) -> Vec<f32> {
    (0..ms as usize * 16)
        .map(|_| {
            *seed ^= *seed << 13;
            *seed ^= *seed >> 17;
            *seed ^= *seed << 5;
            (*seed as f32 / u32::MAX as f32 - 0.5) * 0.002
        })
        .collect()
}

/// The utterance without its leading and trailing silence (10 ms frames within 35 dB of the
/// loudest one count as sound).
fn trim(audio: &[f32]) -> &[f32] {
    let rms: Vec<f32> =
        audio.chunks(160).map(|f| (f.iter().map(|x| x * x).sum::<f32>() / f.len() as f32).sqrt()).collect();
    let peak = rms.iter().copied().fold(0.0, f32::max);
    let loud = |r: &f32| *r > peak * 0.018;
    let first = rms.iter().position(loud).unwrap_or(0);
    let last = rms.iter().rposition(loud).unwrap_or(rms.len() - 1);
    &audio[first * 160..((last + 1) * 160).min(audio.len())]
}

struct Stats {
    label: String,
    ready: Vec<f64>,
    nothing_left: usize,
    transcribed_secs: f64,
    speculations: usize,
    errors: usize,
    words: usize,
}

impl Stats {
    fn new(label: String) -> Self {
        Self {
            label,
            ready: Vec::new(),
            nothing_left: 0,
            transcribed_secs: 0.0,
            speculations: 0,
            errors: 0,
            words: 0,
        }
    }

    fn add(&mut self, o: &Outcome, reference: &[String]) {
        self.ready.push(o.ready_after);
        self.nothing_left += usize::from(o.transcribed == 0);
        self.transcribed_secs += o.transcribed_secs;
        self.speculations += o.speculations;
        self.errors += word_errors(reference, &normalize(&o.text));
        self.words += reference.len();
    }

    fn print(&self) {
        let n = self.ready.len() as f64;
        let mut sorted = self.ready.clone();
        sorted.sort_by(f64::total_cmp);
        eprintln!(
            "{:<40} text ready after release: mean {:4.0} ms, median {:4.0} ms, max {:4.0} ms | nothing to transcribe at release {:2}/{} | {:5.2} s transcribing after release | {:3} speculations | WER {:.2}%",
            self.label,
            self.ready.iter().sum::<f64>() / n * 1000.0,
            sorted[sorted.len() / 2] * 1000.0,
            sorted.last().unwrap() * 1000.0,
            self.nothing_left,
            self.ready.len(),
            self.transcribed_secs,
            self.speculations,
            self.errors as f64 / self.words as f64 * 100.0
        );
    }
}

#[test]
fn text_is_ready_soon_after_release() {
    let Some(dir) = model_dir() else {
        eprintln!("DICTUM_MODEL_DIR not set; skipping model test");
        return;
    };
    let mut engine = Parakeet::load(&dir, &EngineOptions::default()).expect("load model");
    let mut vad = Vad::new().unwrap();
    // Every reference utterance, without the silence around it.
    let utterances: Vec<(Vec<f32>, Vec<String>)> = references()
        .into_iter()
        .map(|(id, text)| (trim(&load_audio(&audio_path(&id))).to_vec(), normalize(&text)))
        .collect();
    let mut seed = 0x2545_f491u32;

    // Speak, then release the key a moment after the last word.
    for release_ms in [150, 250, 400, 1000] {
        let mut stats = Stats::new(format!("speak, release +{release_ms} ms"));
        for (speech, reference) in &utterances {
            let mut audio = noise(200, &mut seed);
            audio.extend_from_slice(speech);
            audio.extend(noise(release_ms, &mut seed));
            let o = dictate(&mut engine, &mut vad, &audio);
            assert!(!o.text.is_empty());
            stats.add(&o, reference);
        }
        stats.print();
    }

    // Speak, pause, add a short sentence (one of the three shortest utterances), release.
    let short: Vec<usize> = {
        let mut by_len: Vec<usize> = (0..utterances.len()).collect();
        by_len.sort_by_key(|&i| utterances[i].0.len());
        by_len[..3].to_vec()
    };
    for (gap_ms, release_ms) in [(300, 100), (700, 100), (300, 250), (700, 250)] {
        let mut stats = Stats::new(format!("speak, pause {gap_ms}, speak, release +{release_ms}"));
        for (i, (first, first_ref)) in utterances.iter().enumerate() {
            let j = short[i % short.len()];
            let j = if j == i { short[(i + 1) % short.len()] } else { j };
            let (second, second_ref) = &utterances[j];
            let mut audio = noise(200, &mut seed);
            audio.extend_from_slice(first);
            audio.extend(noise(gap_ms, &mut seed));
            audio.extend_from_slice(second);
            audio.extend(noise(release_ms, &mut seed));
            let o = dictate(&mut engine, &mut vad, &audio);
            let reference: Vec<String> = first_ref.iter().chain(second_ref).cloned().collect();
            stats.add(&o, &reference);
        }
        stats.print();
    }

    // A pause in the middle of a sentence (at its quietest point), released soon after the end:
    // what cutting at a pause costs in accuracy.
    for (gap_ms, release_ms) in [(500, 100), (700, 100)] {
        let mut stats = Stats::new(format!("mid-sentence pause {gap_ms}, release +{release_ms}"));
        for (speech, reference) in &utterances {
            let frames: Vec<f32> = speech.chunks(800).map(|f| f.iter().map(|x| x * x).sum::<f32>()).collect();
            let third = frames.len() / 3;
            let quietest = (third..2 * third).min_by(|&a, &b| frames[a].total_cmp(&frames[b])).unwrap();
            let at = quietest * 800 + 400;
            let mut audio = noise(200, &mut seed);
            audio.extend_from_slice(&speech[..at]);
            audio.extend(noise(gap_ms, &mut seed));
            audio.extend_from_slice(&speech[at..]);
            audio.extend(noise(release_ms, &mut seed));
            let o = dictate(&mut engine, &mut vad, &audio);
            stats.add(&o, reference);
        }
        stats.print();
    }
}
