//! Release → text-ready latency for typical dictations, simulated against real speech.
//!
//! The app transcribes on one worker thread while audio keeps arriving in real time. This test
//! replays that on a virtual clock: audio is fed 10 ms at a time through the real [`Segmenter`]
//! and [`Speculator`] (what `pipeline.rs` runs), every job they ask for is transcribed for real to
//! measure how long it takes, and the worker's queue (speculations skipped when superseded while
//! queued, interrupted at a cost when superseded while running) is replayed with those durations.
//! The result is how long after the key-up the text would be ready.
//!
//! Each dictation also runs with the baseline config, which speculates only after a long pause
//! and never cuts the ending; per scenario the median latency and the WER must not get worse
//! than the baseline's (with a margin for timing noise; the cut costs a little accuracy).
//!
//! Needs the model (`DICTUM_MODEL_DIR`); without it the test prints a notice and passes.
//!
//! `cargo test --release -p dictum-engine --test latency -- --nocapture`

mod common;

use std::collections::HashMap;
use std::time::Instant;

use common::*;
use dictum_engine::{
    EngineOptions, FinalSegment, Parakeet, SegmentKey, Segmenter, SegmenterConfig, Speculator, Step, Vad,
    text,
};

const RATE: f64 = 16_000.0;

/// Stopping a running transcription isn't instant (ONNX Runtime stops between operators, the
/// decoder between frames): what each interrupt is charged.
const INTERRUPT_SECS: f64 = 0.03;

/// How much worse than the baseline the median latency may be before the test fails: timing
/// noise between runs of the same transcription.
const LATENCY_MARGIN_SECS: f64 = 0.05;

/// How much worse than the baseline the WER may be (percentage points): a cut at a pause loses
/// the model's context across it.
const WER_MARGIN: f64 = 1.0;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Config {
    /// Before the speed pass: speculate after a pause of `long_pause_ms`, never cut the ending.
    Baseline,
    /// What the app runs.
    Current,
}

/// What the controller sends the worker, with the measured cost of each transcription.
enum Job {
    Speculate {
        part: Part,
        superseded_at: Option<f64>,
        kept: bool,
    },
    Segment(Part),
    /// The final segments, and the whole ending in one piece for when a cut's speculated part
    /// came to nothing.
    Finish {
        parts: Vec<Part>,
        rejoined: Option<Part>,
    },
}

#[derive(Clone)]
struct Part {
    key: SegmentKey,
    text: String,
    secs: f64,
}

/// Transcriptions of one recording, shared by both configs: the same segment costs the same in
/// both, so their difference is the controller's alone.
#[derive(Default)]
struct Transcripts(HashMap<(SegmentKey, usize, u64), (String, f64)>);

impl Transcripts {
    fn part(&mut self, engine: &mut Parakeet, segment: &FinalSegment) -> Part {
        let hash = segment.audio.iter().fold(0u64, |h, x| h.rotate_left(7) ^ u64::from(x.to_bits()));
        let (text, secs) = self
            .0
            .entry((segment.key, segment.audio.len(), hash))
            .or_insert_with(|| {
                let started = Instant::now();
                let text = engine.transcribe(&segment.audio).unwrap().text;
                (text, started.elapsed().as_secs_f64())
            })
            .clone();
        Part { key: segment.key, text, secs }
    }
}

#[derive(Default)]
struct Replay {
    /// When the worker is done with the last job.
    free: f64,
    /// Speculations that completed with some text, and when.
    speculated: Vec<(SegmentKey, f64)>,
    interrupted: usize,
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
                Some(at) if at <= start => {} // skipped while queued
                Some(at) if at < start + part.secs => {
                    r.free = at + INTERRUPT_SECS;
                    r.interrupted += 1;
                }
                _ => {
                    r.free = start + part.secs;
                    // An empty transcript (the model sometimes gives none for cut-off audio) is
                    // not kept.
                    if !part.text.trim().is_empty() {
                        speculations.insert(part.key, &part.text);
                        r.speculated.push((part.key, r.free));
                    }
                }
            },
            Job::Segment(part) => {
                r.free = start;
                match speculations.get(&part.key) {
                    Some(text) => r.parts.push(text.to_string()),
                    None => {
                        r.free += part.secs;
                        r.parts.push(part.text.clone());
                    }
                }
                speculations.clear();
            }
            Job::Finish { parts, rejoined } => {
                r.free = start;
                let parts = match (&parts[..], rejoined) {
                    ([before, _], Some(rejoined)) if !speculations.contains_key(&before.key) => {
                        std::slice::from_ref(rejoined)
                    }
                    _ => &parts[..],
                };
                for part in parts {
                    match speculations.get(&part.key) {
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
    interrupted: usize,
}

/// One dictation of `audio`, released at its end: `Dictation` (`pipeline.rs`) turning the
/// [`Speculator`]'s steps into jobs, `Worker` running them in order.
fn dictate(
    engine: &mut Parakeet,
    vad: &mut Vad,
    memo: &mut Transcripts,
    audio: &[f32],
    config: Config,
) -> Outcome {
    vad.reset();
    let defaults = SegmenterConfig::default();
    let mut segmenter = Segmenter::new(match config {
        Config::Baseline => SegmenterConfig { pause_ms: defaults.long_pause_ms, ..defaults },
        Config::Current => defaults,
    });
    let mut speculator = Speculator::new();
    let mut jobs: Vec<(f64, Job)> = Vec::new();
    // `SpecControl::supersede`: every speculation not kept is skipped or interrupted.
    let supersede = |jobs: &mut Vec<(f64, Job)>, at: f64| {
        for (_, job) in jobs.iter_mut() {
            if let Job::Speculate { superseded_at: s @ None, kept: false, .. } = job {
                *s = Some(at);
            }
        }
    };
    // `SpecControl::keep`: the latest speculation is never skipped or interrupted.
    let keep = |jobs: &mut Vec<(f64, Job)>| {
        if let Some((_, Job::Speculate { kept, .. })) =
            jobs.iter_mut().rev().find(|(_, j)| matches!(j, Job::Speculate { .. }))
        {
            *kept = true;
        }
    };
    let mut fed = 0usize;
    for chunk in audio.chunks(160) {
        fed += chunk.len();
        let now = fed as f64 / RATE;
        for event in segmenter.push(chunk, Some(vad)).unwrap() {
            match speculator.step(event) {
                Some(Step::Speculate(snapshot)) => {
                    supersede(&mut jobs, now);
                    let part = memo.part(engine, &snapshot);
                    jobs.push((now, Job::Speculate { part, superseded_at: None, kept: false }));
                }
                // The baseline let resumed speech interrupt the speculation at a long pause.
                Some(Step::Keep(_)) if config == Config::Current => keep(&mut jobs),
                Some(Step::Keep(_)) | None => {}
                Some(Step::Segment { segment, reuses }) => {
                    if reuses {
                        keep(&mut jobs);
                    } else {
                        supersede(&mut jobs, now);
                    }
                    jobs.push((now, Job::Segment(memo.part(engine, &segment))));
                }
            }
        }
    }
    let released = fed as f64 / RATE;
    let done_by_release = replay(&jobs).speculated;
    let ready = |key: SegmentKey| done_by_release.iter().any(|&(k, at)| k == key && at <= released);
    let mut ending = segmenter.finish(Some(vad)).unwrap();
    if config == Config::Baseline {
        ending.cut = None;
    }
    let (finals, useless) = speculator.end(ending, ready);
    if useless {
        supersede(&mut jobs, released);
    }
    let speculations = jobs.iter().filter(|(_, j)| matches!(j, Job::Speculate { .. })).count();
    let rejoined = match &finals[..] {
        [before, after] => Some(memo.part(engine, &FinalSegment::rejoin(before, after))),
        _ => None,
    };
    let parts = finals.iter().map(|s| memo.part(engine, s)).collect();
    jobs.push((released, Job::Finish { parts, rejoined }));
    let r = replay(&jobs);
    Outcome {
        text: text::join_segments(r.parts),
        ready_after: r.free - released,
        transcribed: r.transcribed,
        transcribed_secs: r.transcribed_secs,
        speculations,
        interrupted: r.interrupted,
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

/// Sentence ends before the last word.
fn sentence_ends(text: &str) -> usize {
    let words: Vec<&str> = text.split_whitespace().collect();
    words.iter().take(words.len().saturating_sub(1)).filter(|w| w.ends_with(['.', '?', '!'])).count()
}

#[derive(Default)]
struct Stats {
    ready: Vec<f64>,
    nothing_left: usize,
    transcribed_secs: f64,
    speculations: usize,
    interrupted: usize,
    errors: usize,
    words: usize,
    /// Sentence ends (".", "?", "!" before the last word) beyond / short of the reference's.
    stray_ends: usize,
    lost_ends: usize,
}

impl Stats {
    fn add(&mut self, o: &Outcome, reference: &[String], expected: Option<&str>) {
        assert!(!o.text.trim().is_empty(), "no text");
        self.ready.push(o.ready_after);
        self.nothing_left += usize::from(o.transcribed == 0);
        self.transcribed_secs += o.transcribed_secs;
        self.speculations += o.speculations;
        self.interrupted += o.interrupted;
        self.errors += word_errors(reference, &normalize(&o.text));
        self.words += reference.len();
        // Punctuation compared with `expected`, the utterances transcribed on their own.
        if let Some(expected) = expected {
            let (got, want) = (sentence_ends(&o.text), sentence_ends(expected));
            self.stray_ends += got.saturating_sub(want);
            self.lost_ends += want.saturating_sub(got);
        }
    }

    fn median(&self) -> f64 {
        let mut sorted = self.ready.clone();
        sorted.sort_by(f64::total_cmp);
        sorted[sorted.len() / 2]
    }

    fn wer(&self) -> f64 {
        self.errors as f64 / self.words as f64 * 100.0
    }

    fn print(&self, label: &str, config: Config) {
        let n = self.ready.len();
        let max = self.ready.iter().copied().fold(0.0, f64::max);
        eprintln!(
            "{label:<34} {:<8} ready after release: median {:4.0} ms, mean {:4.0} ms, max {:4.0} ms | nothing left {:2}/{n} | {:5.2} s transcribing after release | {:3} speculations, {:2} interrupted | WER {:.2}% | sentence ends: {} stray, {} missing",
            format!("{config:?}"),
            self.median() * 1000.0,
            self.ready.iter().sum::<f64>() / n as f64 * 1000.0,
            max * 1000.0,
            self.nothing_left,
            self.transcribed_secs,
            self.speculations,
            self.interrupted,
            self.wer(),
            self.stray_ends,
            self.lost_ends,
        );
    }
}

/// Both configs on the same dictations.
struct Scenario {
    label: String,
    baseline: Stats,
    current: Stats,
}

impl Scenario {
    fn new(label: String) -> Self {
        Self { label, baseline: Stats::default(), current: Stats::default() }
    }

    fn run(
        &mut self,
        engine: &mut Parakeet,
        vad: &mut Vad,
        audio: &[f32],
        reference: &[String],
        expected: Option<&str>,
    ) {
        let mut memo = Transcripts::default();
        for (config, stats) in [(Config::Baseline, &mut self.baseline), (Config::Current, &mut self.current)]
        {
            let o = dictate(engine, vad, &mut memo, audio, config);
            stats.add(&o, reference, expected);
        }
    }

    /// Prints both, and returns what got worse.
    fn report(&self) -> Option<String> {
        self.baseline.print(&self.label, Config::Baseline);
        self.current.print(&self.label, Config::Current);
        let (base, current) = (self.baseline.median(), self.current.median());
        let mut worse = Vec::new();
        if current > base + LATENCY_MARGIN_SECS {
            worse.push(format!("median {:.0} ms vs. {:.0} ms", current * 1000.0, base * 1000.0));
        }
        if self.current.wer() > self.baseline.wer() + WER_MARGIN {
            worse.push(format!("WER {:.2}% vs. {:.2}%", self.current.wer(), self.baseline.wer()));
        }
        (!worse.is_empty()).then(|| format!("{}: {}", self.label, worse.join(", ")))
    }
}

#[test]
fn text_is_ready_sooner_after_release_than_with_the_baseline() {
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
    // What the model writes for each utterance on its own, punctuation included.
    let alone: Vec<String> =
        utterances.iter().map(|(speech, _)| engine.transcribe(speech).unwrap().text).collect();
    let mut scenarios = Vec::new();

    // Speak, then release the key a moment after the last word.
    for release_ms in [150, 250, 400, 1000] {
        let mut scenario = Scenario::new(format!("speak, release +{release_ms} ms"));
        for (speech, reference) in &utterances {
            let mut audio = noise(200, &mut seed);
            audio.extend_from_slice(speech);
            audio.extend(noise(release_ms, &mut seed));
            scenario.run(&mut engine, &mut vad, &audio, reference, None);
        }
        scenarios.push(scenario);
    }

    // Speak, pause, add a short sentence (one of the three shortest utterances), release.
    let short: Vec<usize> = {
        let mut by_len: Vec<usize> = (0..utterances.len()).collect();
        by_len.sort_by_key(|&i| utterances[i].0.len());
        by_len[..3].to_vec()
    };
    for (gap_ms, release_ms) in [(300, 100), (700, 100), (300, 250), (700, 250)] {
        let mut scenario = Scenario::new(format!("speak, pause {gap_ms}, speak, +{release_ms}"));
        for (i, (first, first_ref)) in utterances.iter().enumerate() {
            let j = short[i % short.len()];
            let j = if j == i { short[(i + 1) % short.len()] } else { j };
            let (second, second_ref) = &utterances[j];
            let mut audio = noise(200, &mut seed);
            audio.extend_from_slice(first);
            audio.extend(noise(gap_ms, &mut seed));
            audio.extend_from_slice(second);
            audio.extend(noise(release_ms, &mut seed));
            let reference: Vec<String> = first_ref.iter().chain(second_ref).cloned().collect();
            let expected = format!("{} {}", alone[i], alone[j]);
            scenario.run(&mut engine, &mut vad, &audio, &reference, Some(&expected));
        }
        scenarios.push(scenario);
    }

    // A pause in the middle of a sentence (at its quietest point), released soon after the end:
    // what cutting at a pause costs in accuracy.
    for (gap_ms, release_ms) in [(500, 100), (700, 100)] {
        let mut scenario = Scenario::new(format!("mid-sentence pause {gap_ms}, +{release_ms}"));
        for ((speech, reference), alone) in utterances.iter().zip(&alone) {
            let frames: Vec<f32> = speech.chunks(800).map(|f| f.iter().map(|x| x * x).sum::<f32>()).collect();
            let third = frames.len() / 3;
            let quietest = (third..2 * third).min_by(|&a, &b| frames[a].total_cmp(&frames[b])).unwrap();
            let at = quietest * 800 + 400;
            let mut audio = noise(200, &mut seed);
            audio.extend_from_slice(&speech[..at]);
            audio.extend(noise(gap_ms, &mut seed));
            audio.extend_from_slice(&speech[at..]);
            audio.extend(noise(release_ms, &mut seed));
            scenario.run(&mut engine, &mut vad, &audio, reference, Some(alone));
        }
        scenarios.push(scenario);
    }

    let worse: Vec<String> = scenarios.iter().filter_map(Scenario::report).collect();
    let total = |f: fn(&Scenario) -> usize| scenarios.iter().map(f).sum::<usize>();
    eprintln!(
        "speculations: baseline {} ({} interrupted), current {} ({} interrupted)",
        total(|s| s.baseline.speculations),
        total(|s| s.baseline.interrupted),
        total(|s| s.current.speculations),
        total(|s| s.current.interrupted),
    );
    assert!(worse.is_empty(), "worse than the baseline: {worse:#?}");
}
