//! Turns one recording into transcription-ready segments.
//!
//! While the user talks, 16 kHz audio is scored by the VAD window by window:
//! - Once a segment is long enough, the next natural pause becomes a cut point and the finished
//!   part is handed off ([`SegmentEvent::Segment`]), so long dictations are transcribed while the
//!   user keeps talking.
//! - Whenever the speaker pauses, a [`SegmentEvent::Pause`] snapshot shows what the final segment
//!   would be if they stopped now. Transcribing it speculatively means that, in the common case
//!   of "speak, pause, release", the text is ready the moment the hotkey is released: the final
//!   segment carries the same [`SegmentKey`] and its transcript can be reused.
//! - If they say more after a pause of a second or more and then stop, the [`Ending`] can be cut
//!   at that pause, so only what was said after it needs transcribing.
//!
//! Every segment is its speech plus fixed padding, identified by that sample range
//! ([`SegmentKey`]), so its key does not depend on how soon after the last word the recording
//! stops. Its audio can: padding past the end of the recorded audio is zeros where a later stop
//! would have recorded room noise. A transcript is reused by key, treating the two as the same
//! speech. A recording with no speech yields nothing.

use std::ops::Range;

use anyhow::Result;

use crate::vad::{VAD_WINDOW, Vad};

#[derive(Debug, Clone)]
pub struct SegmenterConfig {
    /// VAD probability at which speech starts.
    pub threshold: f32,
    /// VAD probability below which speech ends (hysteresis).
    pub neg_threshold: f32,
    /// Audio kept before the first / after the last speech window of a segment.
    pub pad_before_ms: u32,
    pub pad_after_ms: u32,
    /// Silence after which a pause is reported ([`SegmentEvent::Pause`]). Silero's speech
    /// probability stays up for 50–140 ms after the last word, so this fires about 150–250 ms
    /// after it, before most people let go of the hotkey.
    pub pause_ms: u32,
    /// ...once the speech in the current segment (from its first word) has grown by at least
    /// this many percent since the last pause reported in it. Every pause means transcribing the
    /// whole segment again; this keeps the total a small multiple of the segment's length (5× at
    /// 25%) however often the speaker pauses. Long pauses are always reported.
    pub pause_growth_pct: u32,
    /// Silence after which a pause counts as long ([`SegmentEvent::LongPause`]).
    pub long_pause_ms: u32,
    /// Silence after which the end of the recording can be cut at the pause
    /// ([`SegmentEvent::CutPause`], [`Ending::cut`]). Shorter pauses often fall inside a
    /// sentence, where the cut costs the model too much context.
    pub cut_pause_ms: u32,
    /// Segments are only split once they are at least this long...
    pub min_segment_ms: u32,
    /// ...and only at a pause at least this long.
    pub split_silence_ms: u32,
    /// Hard cap: split at the quietest point if nobody pauses for this long.
    pub max_segment_ms: u32,
    /// Fewer speech windows than this in a segment counts as no speech (coughs, clicks).
    pub min_speech_windows: usize,
}

impl Default for SegmenterConfig {
    fn default() -> Self {
        Self {
            threshold: 0.4,
            neg_threshold: 0.25,
            pad_before_ms: 300,
            pad_after_ms: 400,
            pause_ms: 96,
            pause_growth_pct: 25,
            long_pause_ms: 448,
            cut_pause_ms: 1_000,
            min_segment_ms: 10_000,
            split_silence_ms: 600,
            max_segment_ms: 40_000,
            min_speech_windows: 3,
        }
    }
}

/// Identifies a segment within a recording: the absolute sample range of its speech plus
/// padding. Two segments with the same key hold the same speech.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SegmentKey {
    pub start: usize,
    pub end: usize,
}

#[derive(Debug)]
pub enum SegmentEvent {
    /// A finished part of the recording.
    Segment(FinalSegment),
    /// The speaker paused; this is the final segment if the recording ends now.
    Pause(FinalSegment),
    /// The pause reported with this key has gone on for `long_pause_ms` with nothing said since.
    LongPause(SegmentKey),
    /// ...and now for `cut_pause_ms`: if more is said, the ending can be cut at this pause.
    CutPause(SegmentKey),
}

#[derive(Debug, Clone)]
pub struct FinalSegment {
    pub key: SegmentKey,
    pub audio: Vec<f32>,
}

impl FinalSegment {
    /// The two parts of an [`Ending`] cut at a pause, put back together.
    pub fn rejoin(before: &FinalSegment, after: &FinalSegment) -> FinalSegment {
        let head = (after.key.start - before.key.start).min(before.audio.len());
        let mut audio = before.audio[..head].to_vec();
        audio.extend_from_slice(&after.audio);
        FinalSegment { key: SegmentKey { start: before.key.start, end: after.key.end }, audio }
    }
}

/// What is left of a recording when it ends.
#[derive(Debug)]
pub struct Ending {
    /// All of it as one segment; `None` if it holds no speech.
    pub whole: Option<FinalSegment>,
    /// The same speech cut at the latest pause of at least `cut_pause_ms` that was followed by
    /// more speech (used only if the part after is at most half of the whole). The part before
    /// has the key of that pause's snapshot, so its speculative transcript can be reused and only
    /// the part after needs transcribing. The model loses the
    /// context across the cut, as with any split.
    pub cut: Option<(FinalSegment, FinalSegment)>,
}

impl Ending {
    /// The segments to transcribe: `ready` tells whether a speculative transcript for a key is
    /// done, `pending` is the key of the latest speculation, which may still be queued or running.
    pub fn segments(
        self,
        ready: impl Fn(SegmentKey) -> bool,
        pending: Option<SegmentKey>,
    ) -> Vec<FinalSegment> {
        let Some(whole) = self.whole else { return Vec::new() };
        if ready(whole.key) {
            return vec![whole];
        }
        if let Some((before, after)) = self.cut
            && (ready(before.key) || pending == Some(before.key))
            // Only if that saves at least half the work: the model loses the context across the
            // cut, and a speculation of the whole that is under way is likely to finish before a
            // long part after the pause would.
            && after.audio.len() * 2 <= whole.audio.len()
        {
            return vec![before, after];
        }
        vec![whole]
    }
}

/// A pause in the current segment.
#[derive(Debug, Clone, Copy)]
struct PausePoint {
    key: SegmentKey,
    /// Window index right after the last speech window before the pause.
    speech_end: usize,
}

pub struct Segmenter {
    cfg: SegmenterConfig,
    /// Audio of the current (not yet emitted) segment; always starts on a window boundary.
    audio: Vec<f32>,
    /// Absolute sample index of `audio[0]` within the recording.
    offset: usize,
    /// One VAD probability per complete window of `audio`.
    probs: Vec<f32>,
    in_speech: bool,
    silence_run: usize,
    /// A pause was reported in the current run of silence.
    paused: bool,
    speech_windows: usize,
    any_speech: bool,
    /// Pauses reported for the current segment, oldest first.
    pauses: Vec<PausePoint>,
}

const MS_PER_WINDOW: u32 = (VAD_WINDOW as u32 * 1000) / crate::SAMPLE_RATE;

impl Segmenter {
    pub fn new(cfg: SegmenterConfig) -> Self {
        Self {
            cfg,
            audio: Vec::new(),
            offset: 0,
            probs: Vec::new(),
            in_speech: false,
            silence_run: 0,
            paused: false,
            speech_windows: 0,
            any_speech: false,
            pauses: Vec::new(),
        }
    }

    /// True once any speech has been detected in this recording.
    pub fn heard_speech(&self) -> bool {
        self.any_speech
    }

    /// Feeds 16 kHz audio and reports finished segments and pauses.
    /// Without a VAD nothing is split, trimmed or reported.
    pub fn push(&mut self, samples: &[f32], vad: Option<&mut Vad>) -> Result<Vec<SegmentEvent>> {
        self.audio.extend_from_slice(samples);
        let mut events = Vec::new();
        let Some(vad) = vad else {
            return Ok(events);
        };
        while self.audio.len() >= (self.probs.len() + 1) * VAD_WINDOW {
            let start = self.probs.len() * VAD_WINDOW;
            let p = vad.process(&self.audio[start..start + VAD_WINDOW])?;
            self.step(p, &mut events);
        }
        Ok(events)
    }

    /// Scores the next window and reports what follows from it.
    fn step(&mut self, p: f32, events: &mut Vec<SegmentEvent>) {
        match self.observe(p) {
            Some(Decision::Cut(windows)) => {
                if let Some(segment) = self.split_off(windows) {
                    events.push(SegmentEvent::Segment(segment));
                }
            }
            Some(Decision::Pause { long }) => {
                self.paused = true;
                let speech_end = self.probs.len() - self.silence_run;
                if let Some(snapshot) = self.snapshot() {
                    self.pauses.push(PausePoint { key: snapshot.key, speech_end });
                    events.push(SegmentEvent::Pause(snapshot));
                    if long {
                        events.push(SegmentEvent::LongPause(self.pauses[self.pauses.len() - 1].key));
                    }
                }
            }
            Some(Decision::LongPause) => {
                if let Some(pause) = self.pauses.last() {
                    events.push(SegmentEvent::LongPause(pause.key));
                }
            }
            Some(Decision::CutPause) => {
                if let Some(pause) = self.pauses.last() {
                    events.push(SegmentEvent::CutPause(pause.key));
                }
            }
            None => {}
        }
    }

    /// Ends the recording and returns what is left of it.
    pub fn finish(&mut self, vad: Option<&mut Vad>) -> Result<Ending> {
        let Some(vad) = vad else {
            let audio = std::mem::take(&mut self.audio);
            let key = SegmentKey { start: self.offset, end: self.offset + audio.len() };
            self.offset = key.end;
            let whole = (!audio.is_empty()).then_some(FinalSegment { key, audio });
            return Ok(Ending { whole, cut: None });
        };
        // Score everything not yet scored, zero-padding the last partial window. Cuts and pauses
        // are not reported here: the remainder becomes the ending.
        while self.audio.len() > self.probs.len() * VAD_WINDOW {
            let start = self.probs.len() * VAD_WINDOW;
            let end = (start + VAD_WINDOW).min(self.audio.len());
            let mut window = self.audio[start..end].to_vec();
            window.resize(VAD_WINDOW, 0.0);
            let p = vad.process(&window)?;
            self.observe(p);
        }
        Ok(self.take_ending())
    }

    /// Consumes the rest of the recording.
    fn take_ending(&mut self) -> Ending {
        let ending = self.ending();
        self.offset += self.audio.len();
        self.audio.clear();
        self.probs.clear();
        self.pauses.clear();
        self.speech_windows = 0;
        self.silence_run = 0;
        ending
    }

    /// The rest of the recording if it ends now.
    fn ending(&self) -> Ending {
        let mut end = self.probs.len();
        // Speech after the last pause too short to count, such as the hotkey's click, is left out
        // (with its audio), so the ending keeps that pause's key.
        if let Some(pause) = self.pauses.last()
            && let Some((first, _, count)) = speech_windows(&self.probs[pause.speech_end..], &self.cfg)
            && count < self.cfg.min_speech_windows
        {
            end = pause.speech_end + first;
        }
        let whole = self.segment(0..end, 0, end * VAD_WINDOW);
        // The latest pause long enough to cut at, followed by speech.
        let cut = self.pauses.iter().rev().find_map(|pause| {
            let (first, _, _) = speech_windows(&self.probs[pause.speech_end..end], &self.cfg)?;
            if first < to_windows(self.cfg.cut_pause_ms) {
                return None;
            }
            let resumed = pause.speech_end + first;
            let after = self.segment(resumed..end, pause.speech_end * VAD_WINDOW, end * VAD_WINDOW)?;
            // The part before has the pause snapshot's key; its padding never includes what came
            // after.
            let before = self.segment(0..resumed, 0, resumed * VAD_WINDOW)?;
            debug_assert_eq!(before.key, pause.key);
            Some((before, after))
        });
        Ending { whole, cut }
    }

    /// Records one window's probability and decides whether to cut or report a pause.
    fn observe(&mut self, p: f32) -> Option<Decision> {
        if self.in_speech {
            self.in_speech = p >= self.cfg.neg_threshold;
        } else {
            self.in_speech = p >= self.cfg.threshold;
        }
        self.probs.push(p);
        if self.in_speech {
            self.silence_run = 0;
            self.paused = false;
            self.speech_windows += 1;
            if self.speech_windows >= self.cfg.min_speech_windows {
                self.any_speech = true;
            }
        } else {
            self.silence_run += 1;
        }

        let windows = self.probs.len();
        let duration_ms = windows as u32 * MS_PER_WINDOW;
        let has_speech = self.speech_windows >= self.cfg.min_speech_windows;
        let silence_ms = self.silence_run as u32 * MS_PER_WINDOW;
        if has_speech && duration_ms >= self.cfg.min_segment_ms && silence_ms >= self.cfg.split_silence_ms {
            // Cut once the trailing padding is captured; the segment has the same key as the
            // pause snapshot taken moments ago, so its speculative transcript can be reused.
            let keep = self.pad_after_windows().min(self.silence_run);
            return Some(Decision::Cut(windows - self.silence_run + keep));
        }
        if has_speech && self.silence_run == to_windows(self.cfg.pause_ms) && self.grown_since_last_pause() {
            return Some(Decision::Pause { long: false });
        }
        if has_speech && self.silence_run == to_windows(self.cfg.long_pause_ms) {
            // In a long segment this is the first the pause is reported.
            return Some(if self.paused { Decision::LongPause } else { Decision::Pause { long: true } });
        }
        if has_speech && self.paused && self.silence_run == to_windows(self.cfg.cut_pause_ms) {
            return Some(Decision::CutPause);
        }
        if duration_ms >= self.cfg.max_segment_ms {
            // Nobody paused: cut at the least speech-like window of the last two seconds.
            let lookback = (2_000 / MS_PER_WINDOW) as usize;
            let from = windows.saturating_sub(lookback);
            let quietest = (from..windows)
                .min_by(|&a, &b| self.probs[a].total_cmp(&self.probs[b]))
                .unwrap_or(windows - 1);
            return Some(Decision::Cut(quietest + 1));
        }
        None
    }

    /// Whether the speech has grown by `pause_growth_pct` since the last pause reported.
    fn grown_since_last_pause(&self) -> bool {
        let Some(last) = self.pauses.last() else { return true };
        // Counted from the first speech window (a pause has been reported, so there is one).
        let first = self.probs.iter().position(|&p| p >= self.cfg.threshold).unwrap_or(0);
        let now = self.probs.len() - self.silence_run - first;
        let then = last.speech_end - first;
        now * 100 >= then * (100 + self.cfg.pause_growth_pct as usize)
    }

    /// Windows that hold the trailing padding.
    fn pad_after_windows(&self) -> usize {
        to_windows(self.cfg.pad_after_ms) + 1
    }

    /// The current segment as it would be if the recording ended now, without consuming it.
    fn snapshot(&self) -> Option<FinalSegment> {
        let scored = (self.probs.len() * VAD_WINDOW).min(self.audio.len());
        self.segment(0..self.probs.len(), 0, scored)
    }

    /// The speech among `windows` of the current segment plus padding. Leading padding starts at
    /// sample `floor` at the earliest; trailing padding is silence from sample `limit` on.
    fn segment(&self, windows: Range<usize>, floor: usize, limit: usize) -> Option<FinalSegment> {
        let (first, last, count) = speech_windows(&self.probs[windows.clone()], &self.cfg)?;
        if count < self.cfg.min_speech_windows {
            return None;
        }
        let (first, last) = (windows.start + first, windows.start + last);
        let ms = |ms: u32| (ms as usize * crate::SAMPLE_RATE as usize) / 1000;
        let start = (first * VAD_WINDOW).saturating_sub(ms(self.cfg.pad_before_ms)).max(floor);
        let end = (last + 1) * VAD_WINDOW + ms(self.cfg.pad_after_ms);
        let available = end.min(limit).min(self.audio.len()).max(start);
        let mut audio = self.audio[start..available].to_vec();
        audio.resize(end - start, 0.0);
        Some(FinalSegment { key: SegmentKey { start: self.offset + start, end: self.offset + end }, audio })
    }

    /// Removes the first `windows` windows from the current segment and returns their speech,
    /// if any.
    fn split_off(&mut self, windows: usize) -> Option<FinalSegment> {
        let windows = windows.min(self.probs.len());
        let samples = (windows * VAD_WINDOW).min(self.audio.len());
        let segment = self.segment(0..windows, 0, samples);
        self.audio.drain(..samples);
        self.probs.drain(..windows);
        self.offset += samples;
        self.pauses.clear();

        // Speech statistics for what remains of the current segment.
        self.speech_windows = 0;
        let mut state = false;
        for &p in &self.probs {
            state = if state { p >= self.cfg.neg_threshold } else { p >= self.cfg.threshold };
            if state {
                self.speech_windows += 1;
            }
        }
        self.silence_run = self.silence_run.min(self.probs.len());
        segment
    }
}

enum Decision {
    /// Split the segment after this many windows.
    Cut(usize),
    /// The speaker paused long enough for a meaningful snapshot (`long`: and it is a long
    /// pause already).
    Pause { long: bool },
    /// The pause has gone on for `long_pause_ms`.
    LongPause,
    /// The pause has gone on for `cut_pause_ms`.
    CutPause,
}

fn to_windows(ms: u32) -> usize {
    ms.div_ceil(MS_PER_WINDOW).max(1) as usize
}

/// First and last speech window in `probs` and the number of speech windows, if any.
fn speech_windows(probs: &[f32], cfg: &SegmenterConfig) -> Option<(usize, usize, usize)> {
    let mut state = false;
    let mut first = None;
    let mut last = 0;
    let mut count = 0;
    for (i, &p) in probs.iter().enumerate() {
        state = if state { p >= cfg.neg_threshold } else { p >= cfg.threshold };
        if state {
            first.get_or_insert(i);
            last = i;
            count += 1;
        }
    }
    Some((first?, last, count))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Run {
        /// (first, last) window index of each early segment.
        cuts: Vec<(usize, usize)>,
        cut_keys: Vec<SegmentKey>,
        pauses: Vec<SegmentKey>,
        /// Window index at which each pause was reported.
        pause_at: Vec<usize>,
        long_pauses: Vec<SegmentKey>,
        /// The ending as one segment (none without speech).
        finals: Vec<FinalSegment>,
        cut: Option<(FinalSegment, FinalSegment)>,
        cut_pauses: Vec<SegmentKey>,
    }

    /// Drives the segmenter with synthetic probabilities instead of a real VAD.
    fn run(cfg: SegmenterConfig, probs: &[f32]) -> Run {
        let mut seg = Segmenter::new(cfg);
        let mut r = Run {
            cuts: Vec::new(),
            cut_keys: Vec::new(),
            pauses: Vec::new(),
            pause_at: Vec::new(),
            long_pauses: Vec::new(),
            finals: Vec::new(),
            cut: None,
            cut_pauses: Vec::new(),
        };
        for (i, &p) in probs.iter().enumerate() {
            // Mark each window's audio with its index + 1 so we can see what was kept (padding
            // past the recorded audio is 0).
            seg.audio.extend(std::iter::repeat_n((i + 1) as f32, VAD_WINDOW));
            let mut events = Vec::new();
            seg.step(p, &mut events);
            for event in events {
                match event {
                    SegmentEvent::Segment(s) => {
                        let last = s.audio.iter().rev().find(|&&x| x != 0.0).unwrap();
                        r.cuts.push((window_of(s.audio[0]), window_of(*last)));
                        r.cut_keys.push(s.key);
                    }
                    SegmentEvent::Pause(s) => {
                        r.pauses.push(s.key);
                        r.pause_at.push(i);
                    }
                    SegmentEvent::LongPause(key) => r.long_pauses.push(key),
                    SegmentEvent::CutPause(key) => r.cut_pauses.push(key),
                }
            }
        }
        let ending = seg.take_ending();
        r.finals = ending.whole.into_iter().collect();
        r.cut = ending.cut;
        r
    }

    fn window_of(marker: f32) -> usize {
        marker as usize - 1
    }

    fn keys(segments: &[FinalSegment]) -> Vec<SegmentKey> {
        segments.iter().map(|s| s.key).collect()
    }

    /// Windows of speech followed by windows of silence, part by part.
    fn pattern(parts: &[(usize, usize)]) -> Vec<f32> {
        let mut probs = Vec::new();
        for &(speech, silence) in parts {
            probs.extend(vec![0.9; speech]);
            probs.extend(vec![0.0; silence]);
        }
        probs
    }

    #[test]
    fn silence_only_yields_nothing() {
        let r = run(SegmenterConfig::default(), &vec![0.05; 100]);
        assert!(r.cuts.is_empty() && r.pauses.is_empty());
        assert!(r.finals.is_empty());
    }

    #[test]
    fn a_click_is_not_speech() {
        let mut probs = vec![0.0; 50];
        probs[20] = 0.9;
        assert!(run(SegmenterConfig::default(), &probs).finals.is_empty());
    }

    #[test]
    fn short_dictation_is_trimmed_with_padding() {
        let cfg = SegmenterConfig::default();
        let mut probs = vec![0.0; 60];
        probs.extend(pattern(&[(40, 60)]));
        let r = run(cfg.clone(), &probs);
        assert!(r.cuts.is_empty());
        let pad = |ms: u32| ms as usize * 16;
        let [tail] = &r.finals[..] else { panic!("one final segment expected") };
        assert_eq!(tail.audio.len(), 40 * VAD_WINDOW + pad(cfg.pad_before_ms) + pad(cfg.pad_after_ms));
        assert_eq!(tail.key.start, 60 * VAD_WINDOW - pad(cfg.pad_before_ms));
        assert!(tail.audio.iter().all(|&s| s != 0.0), "all padding is recorded audio");
    }

    #[test]
    fn padding_past_the_recording_is_silence() {
        let cfg = SegmenterConfig::default();
        let r = run(cfg.clone(), &pattern(&[(40, 2)]));
        let [tail] = &r.finals[..] else { panic!("one final segment expected") };
        let pad = |ms: u32| ms as usize * 16;
        assert_eq!(tail.audio.len(), 40 * VAD_WINDOW + pad(cfg.pad_after_ms));
        let recorded = tail.audio.iter().rposition(|&s| s != 0.0).unwrap() + 1;
        assert_eq!(recorded, 42 * VAD_WINDOW, "recorded audio, then silence");
    }

    #[test]
    fn pause_is_reported_soon_after_the_last_word() {
        let cfg = SegmenterConfig::default();
        let r = run(cfg.clone(), &pattern(&[(40, 40)]));
        assert_eq!(r.pause_at, vec![39 + to_windows(cfg.pause_ms)]);
        assert!(to_windows(cfg.pause_ms) * (MS_PER_WINDOW as usize) <= 128);
    }

    #[test]
    fn pause_snapshot_matches_final_segment_whenever_released() {
        let cfg = SegmenterConfig::default();
        for silence in to_windows(cfg.pause_ms)..40 {
            let r = run(cfg.clone(), &pattern(&[(10, 0), (40, silence)]));
            assert_eq!(r.pauses.len(), 1, "released after {silence} windows of silence");
            assert_eq!(keys(&r.finals), r.pauses, "released after {silence} windows of silence");
        }
    }

    #[test]
    fn long_pause_is_reported_once_with_the_pause_key() {
        let cfg = SegmenterConfig::default();
        // A breath, then a long pause.
        let r = run(cfg.clone(), &pattern(&[(30, 6), (30, 30)]));
        assert_eq!(r.pauses.len(), 2);
        assert_eq!(r.long_pauses, vec![r.pauses[1]]);
        assert!(r.cut_pauses.is_empty(), "too short to cut at");
        // Released before the pause got long.
        let r = run(cfg.clone(), &pattern(&[(30, to_windows(cfg.long_pause_ms) - 1)]));
        assert_eq!(r.pauses.len(), 1);
        assert!(r.long_pauses.is_empty());
    }

    #[test]
    fn a_short_pause_is_reported_once_the_speech_has_grown_enough() {
        let cfg = SegmenterConfig::default();
        assert_eq!(cfg.pause_growth_pct, 25);
        let pause = to_windows(cfg.pause_ms);
        // Speech ends after 40 windows, then 48 (+20%: not reported), then 74 (+85% since 40).
        let r = run(cfg.clone(), &pattern(&[(40, 6), (2, 6), (20, 6)]));
        assert_eq!(r.pause_at, vec![40 + pause - 1, 74 + pause - 1]);
        assert!(r.long_pauses.is_empty());
        // A long pause is reported however little was said since the last pause.
        let long = to_windows(cfg.long_pause_ms);
        let r = run(cfg.clone(), &pattern(&[(40, 6), (2, long + 2)]));
        assert_eq!(r.pause_at, vec![40 + pause - 1, 48 + long - 1]);
        assert_eq!(r.long_pauses, vec![r.pauses[1]], "the long pause is reported as both");
        // Growth counts from the first word, not from the start of the recording: after 40
        // windows of silence, speech ending at 80 then 94 has grown by 35%, not 17.5%.
        let mut probs = vec![0.0; 40];
        probs.extend(pattern(&[(40, 6), (8, 6)]));
        let r = run(cfg.clone(), &probs);
        assert_eq!(r.pause_at, vec![80 + pause - 1, 94 + pause - 1]);
    }

    #[test]
    fn a_blip_after_a_pause_is_ignored() {
        // E.g. the hotkey's click right before the release.
        let mut probs = pattern(&[(40, 6)]);
        probs.push(0.9);
        probs.extend([0.0; 2]);
        let r = run(SegmenterConfig::default(), &probs);
        assert_eq!(r.pauses.len(), 1);
        assert_eq!(keys(&r.finals), r.pauses);
        let audio = &r.finals[0].audio;
        assert!(!audio.contains(&47.0), "the blip's audio is not part of the segment");
    }

    #[test]
    fn a_pause_long_enough_to_cut_at_is_reported_once_with_its_key() {
        let cfg = SegmenterConfig::default();
        let cut = to_windows(cfg.cut_pause_ms);
        let r = run(cfg.clone(), &pattern(&[(30, 6), (30, cut + 10)]));
        assert_eq!(r.cut_pauses, vec![r.pauses[1]]);
        assert_eq!(r.long_pauses, vec![r.pauses[1]]);
        let r = run(cfg.clone(), &pattern(&[(30, cut - 1)]));
        assert!(r.cut_pauses.is_empty());
    }

    #[test]
    fn speech_after_a_long_pause_can_be_cut_at_the_pause() {
        let cfg = SegmenterConfig::default();
        let pause = to_windows(cfg.cut_pause_ms) + 2;
        let r = run(cfg.clone(), &pattern(&[(40, pause), (20, 2)]));
        assert_eq!(r.pauses.len(), 1);
        let (before, after) = r.cut.unwrap();
        assert_eq!(before.key, r.pauses[0], "the part before the pause is the speculated snapshot");
        assert!(after.key.start >= 40 * VAD_WINDOW, "only what came after the pause");
        assert!(after.key.start < (40 + pause) * VAD_WINDOW);
        assert_eq!(window_of(after.audio[0]), 40 + pause - to_windows(cfg.pad_before_ms));
        assert_eq!(window_of(r.finals[0].audio[0]), 0, "the whole ending starts at the beginning");
    }

    #[test]
    fn a_rejoined_cut_is_the_whole_ending_minus_the_silence_padding_skips() {
        let cfg = SegmenterConfig::default();
        assert!(cfg.cut_pause_ms > cfg.pad_before_ms + cfg.pad_after_ms, "the parts never overlap");
        let pause = to_windows(cfg.cut_pause_ms) + 2;
        let r = run(cfg.clone(), &pattern(&[(40, pause), (20, 2)]));
        let (before, after) = r.cut.unwrap();
        let rejoined = FinalSegment::rejoin(&before, &after);
        assert_eq!(rejoined.key, SegmentKey { start: before.key.start, end: after.key.end });
        assert_eq!(rejoined.audio, [&before.audio[..], &after.audio[..]].concat());
        assert!(rejoined.audio.len() < r.finals[0].audio.len());
    }

    #[test]
    fn cut_is_at_the_latest_long_pause() {
        let cfg = SegmenterConfig::default();
        let long = to_windows(cfg.cut_pause_ms) + 2;
        // A long pause, more speech, a breath, a little more, release.
        let r = run(cfg.clone(), &pattern(&[(40, long), (20, 6), (10, 2)]));
        assert_eq!(r.pauses.len(), 2);
        let (before, after) = r.cut.unwrap();
        assert_eq!(before.key, r.pauses[0]);
        assert_eq!(window_of(after.audio[0]), 40 + long - to_windows(cfg.pad_before_ms));
        assert!(after.audio.contains(&((40 + long + 20 + 6 + 5) as f32)), "everything after the long pause");
    }

    #[test]
    fn speech_after_a_short_pause_is_not_cut() {
        let cfg = SegmenterConfig::default();
        // Long enough to polish ahead, not to cut at.
        let r = run(cfg.clone(), &pattern(&[(40, to_windows(cfg.cut_pause_ms) - 2), (20, 2)]));
        assert_eq!(r.pauses.len(), 1);
        assert_eq!(r.long_pauses.len(), 1);
        assert!(r.cut.is_none());
        let [whole] = &r.finals[..] else { panic!("one final segment expected") };
        assert_ne!(whole.key, r.pauses[0]);
        assert_eq!(window_of(whole.audio[0]), 0);
    }

    #[test]
    fn ending_cuts_only_when_that_saves_work() {
        let cfg = SegmenterConfig::default();
        let pause = to_windows(cfg.cut_pause_ms) + 2;
        let ending = |after_windows| {
            let mut seg = Segmenter::new(cfg.clone());
            let mut events = Vec::new();
            for (i, p) in pattern(&[(60, pause), (after_windows, 2)]).into_iter().enumerate() {
                seg.audio.extend(std::iter::repeat_n((i + 1) as f32, VAD_WINDOW));
                seg.step(p, &mut events);
            }
            seg.take_ending()
        };
        let probe = ending(30);
        let whole = probe.whole.as_ref().unwrap().key;
        let (before, after) = probe.cut.as_ref().map(|(b, a)| (b.key, a.key)).unwrap();
        let chosen = |ready: &dyn Fn(SegmentKey) -> bool, pending| keys(&ending(30).segments(ready, pending));
        assert_eq!(chosen(&|_| false, None), vec![whole], "nothing to reuse: keep the context");
        assert_eq!(chosen(&|k| k == before, None), vec![before, after], "the part before is done");
        assert_eq!(chosen(&|_| false, Some(before)), vec![before, after], "the part before is under way");
        assert_eq!(chosen(&|k| k == before, Some(whole)), vec![before, after], "the part after is short");
        assert_eq!(chosen(&|k| k == whole || k == before, None), vec![whole], "all of it is done");
        // The part after is longer than the part before: not worth the lost context.
        let long = ending(80);
        let whole = long.whole.as_ref().unwrap().key;
        let before = long.cut.as_ref().unwrap().0.key;
        assert_eq!(keys(&ending(80).segments(|k| k == before, None)), vec![whole]);
    }

    #[test]
    fn long_dictation_splits_at_a_pause() {
        let cfg = SegmenterConfig::default();
        let speech = to_windows(cfg.min_segment_ms) + 10;
        let pause = to_windows(cfg.split_silence_ms) + 2;
        let r = run(cfg, &pattern(&[(speech, pause), (30, 0)]));
        assert_eq!(r.cuts.len(), 1, "one split expected");
        assert_eq!(r.cuts[0].0, 0);
        assert!(r.cuts[0].1 >= speech - 1 && r.cuts[0].1 < speech + pause, "cut inside the pause");
        let [tail] = &r.finals[..] else { panic!("one final segment expected") };
        assert!(tail.key.start >= speech * VAD_WINDOW, "tail keys are absolute positions");
        assert_eq!(r.pauses.len(), 1, "the pause before the split; the tail never pauses");
        assert_eq!(r.pauses[0], r.cut_keys[0]);
    }

    #[test]
    fn split_reuses_the_pause_snapshot_key() {
        let cfg = SegmenterConfig::default();
        let r = run(cfg.clone(), &pattern(&[(to_windows(cfg.min_segment_ms) + 5, 40)]));
        assert_eq!(r.cut_keys.len(), 1);
        assert_eq!(r.pauses.first(), r.cut_keys.first());
        assert_eq!(r.long_pauses.first(), r.cut_keys.first());
        assert!(r.finals.is_empty());
    }

    #[test]
    fn short_pauses_do_not_split() {
        let cfg = SegmenterConfig::default();
        let r = run(cfg, &pattern(&[(20, 5); 40])); // 160 ms breaths
        assert!(r.cuts.is_empty());
        assert!(!r.finals.is_empty());
    }

    #[test]
    fn nonstop_speech_is_force_split() {
        let cfg = SegmenterConfig::default();
        let total = to_windows(cfg.max_segment_ms) * 2 + 10;
        let mut probs = vec![0.9; total];
        probs[to_windows(cfg.max_segment_ms) - 5] = 0.3;
        let r = run(cfg.clone(), &probs);
        assert!(!r.cuts.is_empty());
        // The first forced cut lands right after the quietest window.
        assert_eq!(r.cuts[0].1, to_windows(cfg.max_segment_ms) - 5);
    }
}
