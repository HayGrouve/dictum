//! Release → text-ready latency for typical dictations, simulated against real speech.
//!
//! The app transcribes on one worker thread while audio keeps arriving in real time. This test
//! replays that on a virtual clock: audio is fed 10 ms at a time through the real [`Segmenter`]
//! and [`Speculator`] (what `pipeline.rs` runs), and the worker's queue (speculations skipped
//! when superseded while queued, interrupted at a cost when superseded while running) is replayed:
//! each job the worker gets to is transcribed for real (once per segment) to measure how long it
//! takes. The result is how long after the key-up the text would be ready.
//!
//! Each dictation also runs with the baseline config, which speculates only after a long pause
//! and never cuts the ending. Per scenario the median latency and the word errors must not get
//! worse than the baseline's (with margins for timing noise and for the cut's lost context), and
//! when the key is released soon after the last word the median must be clearly lower and the
//! speculation started at the pause must often be all the final text needs.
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

/// When the key is released 250–400 ms after the last word, the median must be at least this
/// much lower than the baseline's. The gain is a head start, the pause being reported ~150–250
/// ms after the last word, so it is about the same in ms on any machine: 80–110 ms at 250 ms
/// and 210–260 ms at 400 ms, here and on the Windows runner. (At
/// 150 ms the pause mostly comes after the release, so there is little to gain.) And...
const SPEEDUP_SECS: f64 = 0.05;

/// ...at least this many of the 13 dictations must need no transcription after the release, the
/// final text reusing the speculation started at the pause (9 now; none if speculation waits for
/// a long pause).
const REUSED_AT_RELEASE: usize = 5;

/// How many more word errors than the baseline a scenario may have (of 325 words; the int8
/// model's output differs a little between machines). Cutting at 0.7 s pauses inside sentences
/// cost 4–6 words on the Windows runner, which this rejects.
const EXTRA_ERRORS: usize = 3;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Config {
    /// Before the speed pass: speculate after a pause of `long_pause_ms`, never cut the ending.
    Baseline,
    /// What the app runs.
    Current,
}

/// Why a speculation must not be skipped or interrupted (`pipeline.rs`'s `Kept`).
#[derive(Clone, Copy, PartialEq, Debug)]
enum Kept {
    No,
    /// The part before the latest pause the ending can be cut at.
    Cut,
    /// An early segment with its key.
    Segment,
}

/// What the controller sends the worker.
enum Job {
    Speculate { segment: FinalSegment, superseded_at: Option<f64>, kept: Kept },
    Segment(FinalSegment),
    Finish(Vec<FinalSegment>),
}

struct Part {
    text: String,
    secs: f64,
}

/// Transcriptions shared by every dictation and both configs. A segment is transcribed the first
/// time the replayed worker runs it; its text belongs to exactly that audio. Its duration is
/// shared by segments with the same key whose audio differs only in the trailing padding (zeros
/// past the audio recorded so far in a snapshot, room noise in the final segment): the same
/// speech costs the same in every dictation and config, so their difference in latency is the
/// controller's alone.
struct Transcripts<'a> {
    engine: &'a mut Parakeet,
    texts: HashMap<(SegmentKey, usize, u64), String>,
    secs: HashMap<(SegmentKey, usize, u64), f64>,
}

impl Transcripts<'_> {
    fn new(engine: &mut Parakeet) -> Transcripts<'_> {
        Transcripts { engine, texts: HashMap::new(), secs: HashMap::new() }
    }

    fn part(&mut self, segment: &FinalSegment) -> Part {
        let hash = |audio: &[f32]| audio.iter().fold(0u64, |h, x| h.rotate_left(7) ^ u64::from(x.to_bits()));
        let padding = (SegmenterConfig::default().pad_after_ms as usize + 32) * 16;
        let head = &segment.audio[..segment.audio.len().saturating_sub(padding)];
        let speech = (segment.key, segment.audio.len(), hash(head));
        let audio = (segment.key, segment.audio.len(), hash(&segment.audio));
        let engine = &mut *self.engine;
        let mut measured = None;
        let text = self
            .texts
            .entry(audio)
            .or_insert_with(|| {
                let started = Instant::now();
                let text = engine.transcribe(&segment.audio).unwrap().text;
                measured = Some(started.elapsed().as_secs_f64());
                text
            })
            .clone();
        let secs = *self.secs.entry(speech).or_insert_with(|| measured.expect("transcribed"));
        Part { text, secs }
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

/// The worker (`pipeline.rs`), on the virtual clock; jobs that would start after `until` are
/// left out.
fn replay(jobs: &[(f64, Job)], until: f64, memo: &mut Transcripts) -> Replay {
    let mut r = Replay::default();
    let mut speculations: HashMap<SegmentKey, String> = HashMap::new();
    for (arrival, job) in jobs {
        let start = r.free.max(*arrival);
        if start > until {
            break;
        }
        match job {
            Job::Speculate { superseded_at: Some(at), .. } if *at <= start => {} // skipped while queued
            Job::Speculate { segment, superseded_at, .. } => {
                let part = memo.part(segment);
                match *superseded_at {
                    Some(at) if at < start + part.secs => {
                        r.free = at + INTERRUPT_SECS;
                        r.interrupted += 1;
                    }
                    _ => {
                        r.free = start + part.secs;
                        // An empty transcript (the model sometimes gives none for cut-off audio)
                        // is not kept.
                        if !part.text.trim().is_empty() {
                            speculations.insert(segment.key, part.text);
                            r.speculated.push((segment.key, r.free));
                        }
                    }
                }
            }
            Job::Segment(segment) => {
                r.free = start;
                match speculations.get(&segment.key) {
                    Some(text) => r.parts.push(text.clone()),
                    None => {
                        let part = memo.part(segment);
                        r.free += part.secs;
                        r.parts.push(part.text);
                    }
                }
                speculations.clear();
            }
            Job::Finish(segments) => {
                r.free = start;
                let rejoined;
                let segments = match &segments[..] {
                    // The cut's speculated part came to nothing: transcribe it all in one go.
                    [before, after] if !speculations.contains_key(&before.key) => {
                        rejoined = [FinalSegment::rejoin(before, after)];
                        &rejoined[..]
                    }
                    _ => &segments[..],
                };
                for segment in segments {
                    match speculations.get(&segment.key) {
                        Some(text) => r.parts.push(text.clone()),
                        None => {
                            let part = memo.part(segment);
                            r.free += part.secs;
                            r.transcribed += 1;
                            r.transcribed_secs += part.secs;
                            r.parts.push(part.text);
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
    /// The final segments (seconds into the recording), and how many were transcribed after
    /// the release.
    finals: String,
}

/// `SpecControl::supersede`: every speculation not kept is skipped or interrupted.
fn supersede(jobs: &mut [(f64, Job)], at: f64) {
    for (_, job) in jobs.iter_mut() {
        if let Job::Speculate { superseded_at: s @ None, kept: Kept::No, .. } = job {
            *s = Some(at);
        }
    }
}

/// `SpecControl::keep`: the latest speculation is not skipped or interrupted. A cut pause's
/// replaces the previous cut pause's.
fn keep(jobs: &mut [(f64, Job)], at: f64, why: Kept) {
    if why == Kept::Cut {
        release(jobs, at, Kept::Cut);
    }
    if let Some((_, Job::Speculate { kept, .. })) =
        jobs.iter_mut().rev().find(|(_, j)| matches!(j, Job::Speculate { .. }))
    {
        *kept = why;
    }
}

/// `SpecControl::release_cut`: speculations kept for `why` are not any more; all but the latest
/// are superseded.
fn release(jobs: &mut [(f64, Job)], at: f64, why: Kept) {
    let latest = jobs.iter().rposition(|(_, j)| matches!(j, Job::Speculate { .. }));
    for (i, (_, job)) in jobs.iter_mut().enumerate() {
        if let Job::Speculate { superseded_at, kept, .. } = job
            && *kept == why
        {
            *kept = Kept::No;
            if Some(i) != latest {
                superseded_at.get_or_insert(at);
            }
        }
    }
}

/// Before the speed pass, speculation waited for a 448 ms pause.
const BASELINE_PAUSE_MS: u32 = 448;

/// One dictation of `audio`, released at its end: `Dictation` (`pipeline.rs`) turning the
/// [`Speculator`]'s steps into jobs, `Worker` running them in order.
fn dictate(vad: &mut Vad, memo: &mut Transcripts, audio: &[f32], config: Config) -> Outcome {
    vad.reset();
    let defaults = SegmenterConfig::default();
    let mut segmenter = Segmenter::new(match config {
        Config::Baseline => {
            SegmenterConfig { pause_ms: BASELINE_PAUSE_MS, long_pause_ms: BASELINE_PAUSE_MS, ..defaults }
        }
        Config::Current => defaults,
    });
    let mut speculator = Speculator::new();
    let mut jobs: Vec<(f64, Job)> = Vec::new();
    let mut fed = 0usize;
    for chunk in audio.chunks(160) {
        fed += chunk.len();
        let now = fed as f64 / RATE;
        for event in segmenter.push(chunk, Some(vad)).unwrap() {
            match speculator.step(event) {
                Some(Step::Speculate(segment)) => {
                    supersede(&mut jobs, now);
                    jobs.push((now, Job::Speculate { segment, superseded_at: None, kept: Kept::No }));
                }
                // The baseline never cuts.
                Some(Step::KeepForCut(_)) if config == Config::Current => keep(&mut jobs, now, Kept::Cut),
                Some(Step::KeepForCut(_) | Step::Polish(_)) | None => {}
                Some(Step::Segment { segment, reuses }) => {
                    release(&mut jobs, now, Kept::Cut);
                    if reuses {
                        keep(&mut jobs, now, Kept::Segment);
                    } else {
                        supersede(&mut jobs, now);
                    }
                    jobs.push((now, Job::Segment(segment)));
                }
            }
        }
    }
    let released = fed as f64 / RATE;
    let done_by_release = replay(&jobs, released, memo).speculated;
    // `SpecControl::will_be_ready`: done, or kept for the cut.
    let ready = |key: SegmentKey| {
        done_by_release.iter().any(|&(k, at)| k == key && at <= released)
            || jobs.iter().any(
                |(_, j)| matches!(j, Job::Speculate { segment, kept: Kept::Cut, .. } if segment.key == key),
            )
    };
    let mut ending = segmenter.finish(Some(vad)).unwrap();
    if config == Config::Baseline {
        ending.cut = None;
    }
    let (finals, useless) = speculator.end(ending, ready);
    if useless {
        supersede(&mut jobs, released);
    }
    if finals.len() < 2 {
        release(&mut jobs, released, Kept::Cut);
    }
    let speculations = jobs.iter().filter(|(_, j)| matches!(j, Job::Speculate { .. })).count();
    let keys: Vec<String> = finals
        .iter()
        .map(|s| format!("{:.2}-{:.2}", s.key.start as f64 / RATE, s.key.end as f64 / RATE))
        .collect();
    jobs.push((released, Job::Finish(finals)));
    let r = replay(&jobs, f64::INFINITY, memo);
    Outcome {
        text: text::join_segments(r.parts),
        ready_after: r.free - released,
        transcribed: r.transcribed,
        transcribed_secs: r.transcribed_secs,
        speculations,
        interrupted: r.interrupted,
        finals: format!("{}, {} transcribed after the release", keys.join(" + "), r.transcribed),
    }
}

/// Room noise at about -65 dBFS.
///
/// The same `seed` gives the same noise, so dictations that start alike (the same utterance
/// followed by noise) are the same audio up to where they differ, and the transcriptions of
/// that part are shared.
fn noise(ms: u32, seed: u32) -> Vec<f32> {
    let mut state = seed;
    (0..ms as usize * 16)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state as f32 / u32::MAX as f32 - 0.5) * 0.002
        })
        .collect()
}

/// A seed for the noise at `place` (0 before, 1 after the first utterance, 2 at the end) of a
/// dictation that starts with utterance `i`.
fn seed(i: usize, place: u32) -> u32 {
    (0x2545_f491 ^ (i as u32).wrapping_mul(0x9e37_79b9) ^ place.wrapping_mul(0x85eb_ca6b)) | 1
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
    /// Each dictation's text and final segments, to show what differs when a scenario fails.
    dictations: Vec<(String, String)>,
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
        self.dictations.push((o.text.clone(), o.finals.clone()));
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
    /// The median must be clearly lower than the baseline's, not just no worse.
    faster: bool,
    /// Dictations that must need no transcription after the release.
    reused_at_release: usize,
    baseline: Stats,
    current: Stats,
}

impl Scenario {
    fn new(label: String) -> Self {
        Self {
            label,
            faster: false,
            reused_at_release: 0,
            baseline: Stats::default(),
            current: Stats::default(),
        }
    }

    fn run(
        &mut self,
        memo: &mut Transcripts,
        vad: &mut Vad,
        audio: &[f32],
        reference: &[String],
        expected: Option<&str>,
    ) {
        for (config, stats) in [(Config::Baseline, &mut self.baseline), (Config::Current, &mut self.current)]
        {
            let o = dictate(vad, memo, audio, config);
            stats.add(&o, reference, expected);
        }
    }

    /// Prints both, and returns what got worse.
    fn report(&self) -> Option<String> {
        self.baseline.print(&self.label, Config::Baseline);
        self.current.print(&self.label, Config::Current);
        let (base, current) = (self.baseline.median(), self.current.median());
        let mut worse = Vec::new();
        if current > base + LATENCY_MARGIN_SECS || (self.faster && current > base - SPEEDUP_SECS) {
            worse.push(format!("median {:.0} ms vs. {:.0} ms", current * 1000.0, base * 1000.0));
        }
        if self.current.nothing_left < self.reused_at_release {
            worse.push(format!("nothing left at release {} times", self.current.nothing_left));
        }
        if self.current.errors > self.baseline.errors + EXTRA_ERRORS {
            worse.push(format!("{} word errors vs. {}", self.current.errors, self.baseline.errors));
            for (base, current) in self.baseline.dictations.iter().zip(&self.current.dictations) {
                if base.0 != current.0 {
                    eprintln!(
                        "  baseline ({}): {}\n  current  ({}): {}",
                        base.1, base.0, current.1, current.0
                    );
                }
            }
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
    // What the model writes for each utterance on its own, punctuation included.
    let alone: Vec<String> =
        utterances.iter().map(|(speech, _)| engine.transcribe(speech).unwrap().text).collect();
    let started = Instant::now();
    let mut memo = Transcripts::new(&mut engine);
    let mut scenarios = Vec::new();

    // Speak, then release the key a moment after the last word.
    for release_ms in [150, 250, 400, 1000] {
        let mut scenario = Scenario::new(format!("speak, release +{release_ms} ms"));
        if (250..1000).contains(&release_ms) {
            scenario.faster = true;
            scenario.reused_at_release = REUSED_AT_RELEASE;
        }
        for (i, (speech, reference)) in utterances.iter().enumerate() {
            let mut audio = noise(200, seed(i, 0));
            audio.extend_from_slice(speech);
            audio.extend(noise(release_ms, seed(i, 1)));
            scenario.run(&mut memo, &mut vad, &audio, reference, None);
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
            let mut audio = noise(200, seed(i, 0));
            audio.extend_from_slice(first);
            audio.extend(noise(gap_ms, seed(i, 1)));
            audio.extend_from_slice(second);
            audio.extend(noise(release_ms, seed(i, 2)));
            let reference: Vec<String> = first_ref.iter().chain(second_ref).cloned().collect();
            let expected = format!("{} {}", alone[i], alone[j]);
            scenario.run(&mut memo, &mut vad, &audio, &reference, Some(&expected));
        }
        scenarios.push(scenario);
    }

    // A pause in the middle of a sentence (at its quietest point), released soon after the end:
    // what cutting at a pause costs in accuracy (only the 1 s pause is long enough to cut at).
    for (gap_ms, release_ms) in [(500, 100), (700, 100), (1000, 100)] {
        let mut scenario = Scenario::new(format!("mid-sentence pause {gap_ms}, +{release_ms}"));
        for (i, ((speech, reference), alone)) in utterances.iter().zip(&alone).enumerate() {
            let frames: Vec<f32> = speech.chunks(800).map(|f| f.iter().map(|x| x * x).sum::<f32>()).collect();
            let third = frames.len() / 3;
            let quietest = (third..2 * third).min_by(|&a, &b| frames[a].total_cmp(&frames[b])).unwrap();
            let at = quietest * 800 + 400;
            let mut audio = noise(200, seed(i, 0));
            audio.extend_from_slice(&speech[..at]);
            audio.extend(noise(gap_ms, seed(i, 1)));
            audio.extend_from_slice(&speech[at..]);
            audio.extend(noise(release_ms, seed(i, 2)));
            scenario.run(&mut memo, &mut vad, &audio, reference, Some(alone));
        }
        scenarios.push(scenario);
    }

    let worse: Vec<String> = scenarios.iter().filter_map(Scenario::report).collect();
    let total = |f: fn(&Scenario) -> usize| scenarios.iter().map(f).sum::<usize>();
    eprintln!(
        "speculations: baseline {} ({} interrupted), current {} ({} interrupted); {} distinct transcriptions in {:.0} s",
        total(|s| s.baseline.speculations),
        total(|s| s.baseline.interrupted),
        total(|s| s.current.speculations),
        total(|s| s.current.interrupted),
        memo.texts.len(),
        started.elapsed().as_secs_f64(),
    );
    assert!(worse.is_empty(), "worse than the baseline: {worse:#?}");
}
