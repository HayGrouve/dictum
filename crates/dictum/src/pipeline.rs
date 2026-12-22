//! The dictation pipeline, independent of any OS:
//!
//! ```text
//! mic chunks ──► Dictation (controller thread) ──jobs──► Worker (engine thread) ──► Done{text}
//!                resample → VAD → segmenter               transcribe / reuse speculation
//! ```
//!
//! While recording, finished segments are transcribed immediately and every pause (from ~200 ms
//! after the last word) triggers a speculative transcription of "everything so far". When the
//! hotkey is released the final segment usually matches the last speculation, so its text is
//! already there; if more was said after a long enough pause, the final segment is cut there and
//! only the rest is transcribed. Superseded speculations are skipped, or interrupted
//! mid-inference if they are already running.
//!
//! The text so far (earlier segments plus the latest speculation) goes to the [`Preview`] each
//! time it changes, for the indicator's live caption.
//!
//! Dictations started with the polish hotkey also send the full text to the [`Polisher`] once a
//! pause gets long (`LongPause`, 256 ms); if nothing more is said, that rewrite is the one the
//! output waits for.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use crossbeam_channel::{Receiver, Sender};
use dictum_engine::text::{self, TextOptions};
use dictum_engine::{
    FinalSegment, Interrupt, Parakeet, Resampler, SegmentKey, Segmenter, SegmenterConfig, Speculator, Step,
    Vad,
};

use crate::flight::Flight;
use crate::hotkey::{SETTLED, Style};
use crate::polish::{Pending, Polisher};

pub type SessionId = u64;

/// Takes a dictation's text so far, processed as it would be inserted, whenever it changes.
pub type Preview = Box<dyn Fn(SessionId, &str) + Send>;

/// Speech recognition as the worker needs it.
pub trait Transcriber: Send {
    /// `Ok(None)` means the interrupt fired before the result was ready.
    fn transcribe(&mut self, audio: &[f32], interrupt: Option<&Interrupt>) -> Result<Option<String>>;
}

impl Transcriber for Parakeet {
    fn transcribe(&mut self, audio: &[f32], interrupt: Option<&Interrupt>) -> Result<Option<String>> {
        let started = Instant::now();
        let result = match interrupt {
            Some(interrupt) => self.transcribe_interruptible(audio, interrupt)?,
            None => Some(Parakeet::transcribe(self, audio)?),
        };
        if let Some(t) = &result {
            log::debug!(
                "transcribed {:.1}s of audio in {:.0?} (features {:.0?}, encoder {:.0?}, decoder {:.0?})",
                audio.len() as f64 / dictum_engine::SAMPLE_RATE as f64,
                started.elapsed(),
                t.timings.features,
                t.timings.encoder,
                t.timings.decoder
            );
        }
        Ok(result.map(|t| t.text))
    }
}

#[derive(Debug)]
pub enum Job {
    /// Sets what happens to the session's text (sent at the start, and on a switch).
    Style {
        session: SessionId,
        style: Style,
    },
    Speculate {
        session: SessionId,
        generation: u64,
        segment: FinalSegment,
    },
    /// The pause speculated on with this key got long: time to start polishing its text.
    PolishAhead {
        session: SessionId,
        key: SegmentKey,
    },
    Segment {
        session: SessionId,
        segment: FinalSegment,
    },
    Finish {
        session: SessionId,
        segments: Vec<FinalSegment>,
        /// When the hotkey was released.
        released: Instant,
    },
    Abort {
        session: SessionId,
    },
}

#[derive(Debug)]
pub struct Done {
    pub session: SessionId,
    /// Final text to insert; `None` if nothing was said.
    pub text: Option<String>,
    /// The rewrite of `text` to insert instead, once it arrives (polish hotkey only).
    pub polish: Option<Pending>,
    /// Time from the hotkey's release to the text being ready.
    pub latency: Duration,
    pub speculation: Speculation,
}

/// Whether the final text came from a speculative transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Speculation {
    /// A final segment's text was transcribed before the release.
    Hit,
    /// A speculative transcript was ready, but what was said differs from it.
    Miss,
    /// No speculative transcript was ready (no pause before the release, or it was superseded).
    None,
}

impl fmt::Display for Speculation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Hit => "speculation hit",
            Self::Miss => "speculation miss",
            Self::None => "no speculation",
        })
    }
}

/// Coordinates speculative jobs between the controller and the worker, and holds their
/// transcripts.
pub struct SpecControl {
    state: Mutex<SpecState>,
    interrupt: Interrupt,
}

/// A speculation, queued or running, that something is sure to reuse.
#[derive(Debug, Clone, Copy)]
struct Kept {
    session: SessionId,
    generation: u64,
    /// The key of the part before a pause the ending can be cut at: replaced by the session's
    /// next cut point, released when the ending isn't cut there. `None`: an early segment or
    /// `Finish` reuses it.
    cut: Option<SegmentKey>,
}

#[derive(Default)]
struct SpecState {
    generation: u64,
    /// The latest generation the worker has taken up (run or skipped): jobs arrive in order.
    taken: u64,
    /// Generation of the speculation being transcribed.
    running: Option<u64>,
    /// Never skipped or interrupted. An entry goes once the worker is done with it.
    kept: Vec<Kept>,
    /// Speculative transcripts (never empty) since the session's last early segment.
    transcripts: HashMap<(SessionId, SegmentKey), String>,
    /// Sessions that became plain, until the worker has got their [`Job::Style`].
    plain: HashSet<SessionId>,
}

impl SpecState {
    fn is_kept(&self, generation: u64) -> bool {
        self.kept.iter().any(|k| k.generation == generation)
    }

    fn drop_cut(&mut self, session: SessionId) {
        self.kept.retain(|k| k.session != session || k.cut.is_none());
    }
}

impl SpecControl {
    pub fn new() -> Result<Arc<Self>> {
        Ok(Arc::new(Self { state: Mutex::default(), interrupt: Interrupt::new()? }))
    }

    /// Invalidates every queued or running speculation (except kept ones); returns the new
    /// generation.
    fn supersede(&self) -> u64 {
        let mut state = self.state.lock().unwrap();
        state.generation += 1;
        self.interrupt_if_useless(&state);
        state.generation
    }

    /// Interrupts the running speculation if it is neither the latest nor kept.
    fn interrupt_if_useless(&self, state: &SpecState) {
        if state.running.is_some_and(|g| g != state.generation && !state.is_kept(g)) {
            self.interrupt.trigger();
        }
    }

    /// Invalidates every queued or running speculation of `session`, kept or not (and those of
    /// other sessions that are not kept).
    fn abandon(&self, session: SessionId) {
        self.state.lock().unwrap().kept.retain(|k| k.session != session);
        self.supersede();
    }

    /// Keeps the latest speculation, of `session`, whatever comes next: an early segment or
    /// `Finish` will reuse it.
    fn keep(&self, session: SessionId) {
        let mut state = self.state.lock().unwrap();
        Self::push(&mut state, session, None);
    }

    /// Keeps the latest speculation, of `session` and with `key`, as the part before the pause
    /// the ending can be cut at, instead of the previous cut point's.
    fn keep_for_cut(&self, session: SessionId, key: SegmentKey) {
        let mut state = self.state.lock().unwrap();
        state.drop_cut(session);
        Self::push(&mut state, session, Some(key));
        self.interrupt_if_useless(&state);
    }

    fn push(state: &mut SpecState, session: SessionId, cut: Option<SegmentKey>) {
        let generation = state.generation;
        // Unless the worker is already done with it.
        if generation > state.taken || state.running == Some(generation) {
            state.kept.push(Kept { session, generation, cut });
        }
    }

    /// The ending won't be cut at `session`'s cut point: stops keeping its speculation.
    fn release_cut(&self, session: SessionId) {
        let mut state = self.state.lock().unwrap();
        state.drop_cut(session);
        self.interrupt_if_useless(&state);
    }

    /// Worker side: claims the right to run a speculation of `generation`.
    fn begin(&self, generation: u64) -> bool {
        let mut state = self.state.lock().unwrap();
        state.taken = generation;
        // Kept speculations before this one have been run.
        state.kept.retain(|k| k.generation >= generation);
        if state.generation != generation && !state.is_kept(generation) {
            return false;
        }
        state.running = Some(generation);
        self.interrupt.reset();
        true
    }

    /// Worker side: the running speculation is over, with this transcript if it produced one.
    /// One step, so the controller never sees it neither kept nor ready.
    fn end(&self, transcript: Option<(SessionId, SegmentKey, String)>) {
        let mut state = self.state.lock().unwrap();
        if let Some(generation) = state.running.take() {
            state.kept.retain(|k| k.generation != generation);
        }
        if let Some((session, key, text)) = transcript {
            state.transcripts.insert((session, key), text);
        }
    }

    fn is_ready(&self, session: SessionId, key: SegmentKey) -> bool {
        self.state.lock().unwrap().transcripts.contains_key(&(session, key))
    }

    /// Whether a speculative transcript of `key` is done, or kept for the cut and so sure to be
    /// unless it comes to nothing.
    fn will_be_ready(&self, session: SessionId, key: SegmentKey) -> bool {
        let state = self.state.lock().unwrap();
        state.transcripts.contains_key(&(session, key))
            || state.kept.iter().any(|k| k.session == session && k.cut == Some(key))
    }

    fn transcript(&self, session: SessionId, key: SegmentKey) -> Option<String> {
        self.state.lock().unwrap().transcripts.get(&(session, key)).cloned()
    }

    fn set_plain(&self, session: SessionId, plain: bool) {
        let sessions = &mut self.state.lock().unwrap().plain;
        if plain {
            sessions.insert(session)
        } else {
            sessions.remove(&session)
        };
    }

    fn is_plain(&self, session: SessionId) -> bool {
        self.state.lock().unwrap().plain.contains(&session)
    }

    fn has_transcripts(&self, session: SessionId) -> bool {
        self.state.lock().unwrap().transcripts.keys().any(|&(s, _)| s == session)
    }

    fn forget(&self, session: SessionId) {
        self.state.lock().unwrap().transcripts.retain(|&(s, _), _| s != session);
    }
}

/// [`SETTLED`] in samples: the audio is never ahead of the clock.
const SETTLED_SAMPLES: u64 = SETTLED.as_millis() as u64 * dictum_engine::SAMPLE_RATE as u64 / 1000;

/// Controller-side state of the recording in progress.
struct Recording {
    session: SessionId,
    resampler: Resampler,
    segmenter: Segmenter,
    speculator: Speculator,
    resampled: Vec<f32>,
    samples: u64,
}

pub struct Dictation {
    jobs: Sender<Job>,
    spec: Arc<SpecControl>,
    vad: Option<Vad>,
    segmenter: SegmenterConfig,
    next_session: SessionId,
    current: Option<Recording>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Stopped {
    /// Text will arrive from the worker for this session.
    Pending(SessionId),
    /// Nothing was said; nothing will be inserted.
    NoSpeech,
}

impl Dictation {
    pub fn new(jobs: Sender<Job>, spec: Arc<SpecControl>, vad: Option<Vad>) -> Self {
        Self { jobs, spec, vad, segmenter: SegmenterConfig::default(), next_session: 1, current: None }
    }

    pub fn is_recording(&self) -> bool {
        self.current.is_some()
    }

    /// The current recording's session (the last one's when not recording).
    pub fn session(&self) -> SessionId {
        self.next_session - 1
    }

    /// Seconds of audio in the current recording.
    pub fn recorded(&self) -> Duration {
        self.current.as_ref().map_or(Duration::ZERO, |r| {
            Duration::from_secs_f64(r.samples as f64 / dictum_engine::SAMPLE_RATE as f64)
        })
    }

    pub fn start(&mut self, input_rate: u32, style: Style) {
        if self.current.is_some() {
            self.cancel();
        }
        if let Some(vad) = &mut self.vad {
            vad.reset();
        }
        let session = self.next_session;
        self.next_session += 1;
        if style != Style::Plain {
            send(&self.jobs, Job::Style { session, style });
        }
        self.current = Some(Recording {
            session,
            resampler: Resampler::new(input_rate),
            segmenter: Segmenter::new(self.segmenter.clone()),
            speculator: Speculator::new(),
            resampled: Vec::new(),
            samples: 0,
        });
    }

    /// Changes what happens to the current recording's text.
    pub fn set_style(&mut self, style: Style) {
        if let Some(rec) = &self.current {
            // At once, not only when the worker gets there: it may be about to send the text off.
            self.spec.set_plain(rec.session, style == Style::Plain);
            send(&self.jobs, Job::Style { session: rec.session, style });
        }
    }

    /// Feeds mono samples at the rate given to [`Self::start`].
    pub fn feed(&mut self, samples: &[f32]) -> Result<()> {
        let Some(rec) = &mut self.current else { return Ok(()) };
        rec.resampled.clear();
        rec.resampler.push(samples, &mut rec.resampled);
        rec.samples += rec.resampled.len() as u64;
        let events = rec.segmenter.push(&rec.resampled, self.vad.as_mut())?;
        let session = rec.session;
        for event in events {
            match rec.speculator.step(event) {
                Some(Step::Speculate(segment)) => {
                    let generation = self.spec.supersede();
                    send(&self.jobs, Job::Speculate { session, generation, segment });
                }
                // Until then it may become a plain dictation. The text is polished at the next
                // pause, or at the release.
                Some(Step::Polish(_)) if rec.samples < SETTLED_SAMPLES => {}
                Some(Step::Polish(key)) => send(&self.jobs, Job::PolishAhead { session, key }),
                Some(Step::KeepForCut(key)) => self.spec.keep_for_cut(session, key),
                Some(Step::Segment { segment, reuses }) => {
                    // The ending will start after this segment: no cut before it.
                    self.spec.release_cut(session);
                    if reuses {
                        self.spec.keep(session);
                    } else {
                        self.spec.supersede();
                    }
                    send(&self.jobs, Job::Segment { session, segment });
                }
                None => {}
            }
        }
        Ok(())
    }

    /// Ends the recording (the hotkey was released at `released`) and asks the worker for the
    /// final text.
    pub fn stop(&mut self, released: Instant) -> Result<Stopped> {
        let Some(mut rec) = self.current.take() else { return Ok(Stopped::NoSpeech) };
        rec.resampled.clear();
        rec.resampler.flush(&mut rec.resampled);
        rec.segmenter.push(&rec.resampled, None)?;
        let ending = rec.segmenter.finish(self.vad.as_mut())?;
        let session = rec.session;
        let (segments, useless) = rec.speculator.end(ending, |key| self.spec.will_be_ready(session, key));
        if useless {
            self.spec.supersede();
        } else {
            // The next recording's pauses must not interrupt what `Finish` will reuse.
            self.spec.keep(session);
        }
        if segments.len() < 2 {
            // Not cut: the part before the pause is not needed.
            self.spec.release_cut(session);
        }
        let heard = !segments.is_empty() || rec.segmenter.heard_speech();
        send(&self.jobs, Job::Finish { session: rec.session, segments, released });
        Ok(if heard { Stopped::Pending(rec.session) } else { Stopped::NoSpeech })
    }

    /// Discards the recording and any work queued for it.
    pub fn cancel(&mut self) {
        if let Some(rec) = self.current.take() {
            self.spec.abandon(rec.session);
            send(&self.jobs, Job::Abort { session: rec.session });
        }
    }
}

fn send(jobs: &Sender<Job>, job: Job) {
    if jobs.send(job).is_err() {
        log::error!("transcription worker is gone");
    }
}

struct SessionState {
    style: Style,
    parts: Vec<String>,
    /// Rewrite of the latest speculative text, started before the release.
    polish: Option<Pending>,
}

impl Default for SessionState {
    fn default() -> Self {
        Self { style: Style::Plain, parts: Vec::new(), polish: None }
    }
}

pub struct Worker<T: Transcriber> {
    transcriber: T,
    spec: Arc<SpecControl>,
    text: TextOptions,
    trailing_space: bool,
    polisher: Option<Arc<Polisher>>,
    preview: Option<Preview>,
    flight: Arc<Flight>,
    sessions: HashMap<SessionId, SessionState>,
}

impl<T: Transcriber> Worker<T> {
    pub fn new(transcriber: T, spec: Arc<SpecControl>, text: TextOptions, trailing_space: bool) -> Self {
        Self {
            transcriber,
            spec,
            text,
            trailing_space,
            polisher: None,
            preview: None,
            flight: Arc::default(),
            sessions: HashMap::new(),
        }
    }

    /// Sends each dictation's text so far to `preview` while it is being transcribed.
    pub fn with_preview(mut self, preview: Option<Preview>) -> Self {
        self.preview = preview;
        self
    }

    /// Spares dictations that were cancelled after the release the rest of the work.
    pub fn with_flight(mut self, flight: Arc<Flight>) -> Self {
        self.flight = flight;
        self
    }

    /// Enables the polish hotkey's rewrites; without a polisher its dictations stay plain.
    pub fn with_polisher(mut self, polisher: Option<Arc<Polisher>>) -> Self {
        self.polisher = polisher;
        self
    }

    /// Processes jobs until the channel closes.
    pub fn run(mut self, jobs: Receiver<Job>, done: Sender<Done>) {
        for job in jobs {
            if let Some(result) = self.handle(job) {
                let _ = done.send(result);
            }
        }
    }

    fn handle(&mut self, job: Job) -> Option<Done> {
        match job {
            Job::Style { session, style } => {
                let state = self.sessions.entry(session).or_default();
                state.style = style;
                if style == Style::Plain {
                    state.polish = None; // abandons the rewrite
                    self.spec.set_plain(session, false); // known here from now on
                }
                None
            }
            Job::Speculate { session, generation, segment } => {
                if !self.spec.begin(generation) {
                    return None; // superseded while queued
                }
                let result = self.transcriber.transcribe(&segment.audio, Some(&self.spec.interrupt));
                let text = match result {
                    // Nothing recognised in speech is the model failing on a truncated sentence
                    // now and then: the final text is better transcribed again.
                    Ok(Some(text)) if text.trim().is_empty() => {
                        log::debug!("empty speculation dropped");
                        None
                    }
                    Ok(Some(text)) => {
                        self.preview(session, Some(&text));
                        Some(text)
                    }
                    Ok(None) => {
                        log::debug!("speculation superseded mid-run");
                        None
                    }
                    Err(e) => {
                        log::warn!("speculative transcription failed: {e:#}");
                        None
                    }
                };
                self.spec.end(text.map(|text| (session, segment.key, text)));
                None
            }
            Job::PolishAhead { session, key } => {
                if let Some(text) = self.spec.transcript(session, key) {
                    self.polish_ahead(session, text);
                }
                None
            }
            Job::Segment { session, segment } => {
                let (text, _) = self.text_for(session, &segment);
                self.sessions.entry(session).or_default().parts.push(text);
                self.preview(session, None);
                // Later segments start after this one: earlier speculations are of no further use.
                self.spec.forget(session);
                None
            }
            Job::Finish { session, released, .. } if self.flight.is_cancelled(session) => {
                Some(self.nothing(session, released))
            }
            Job::Finish { session, mut segments, released } => {
                let mut speculation =
                    if self.spec.has_transcripts(session) { Speculation::Miss } else { Speculation::None };
                if let [before, after] = &segments[..]
                    && !self.spec.is_ready(session, before.key)
                {
                    // Cut for a speculation that came to nothing: transcribe it all in one go.
                    segments = vec![FinalSegment::rejoin(before, after)];
                }
                for segment in &segments {
                    let (text, reused) = self.text_for(session, segment);
                    if reused {
                        speculation = Speculation::Hit;
                    }
                    self.sessions.entry(session).or_default().parts.push(text);
                }
                if self.flight.is_cancelled(session) {
                    // Above all, don't send its text off to be polished.
                    return Some(self.nothing(session, released));
                }
                self.spec.forget(session);
                let state = self.sessions.remove(&session).unwrap_or_default();
                let joined = text::join_segments(state.parts);
                let mut processed = text::process(&joined, &self.text);
                if processed.is_empty() {
                    let latency = released.elapsed();
                    return Some(Done { session, text: None, polish: None, latency, speculation });
                }
                if let Some(preview) = &self.preview {
                    preview(session, &processed);
                }
                let polish = match &self.polisher {
                    Some(polisher) if state.style == Style::Polish => {
                        let pending = match state.polish {
                            Some(pending) if pending.input() == processed => pending,
                            _ => polisher.start(processed.clone()),
                        };
                        Some(pending.until(released + polisher.timeout()))
                    }
                    _ => None,
                };
                if self.trailing_space && !processed.ends_with(char::is_whitespace) {
                    processed.push(' ');
                }
                Some(Done {
                    session,
                    text: Some(processed),
                    polish,
                    latency: released.elapsed(),
                    speculation,
                })
            }
            Job::Abort { session } => {
                self.sessions.remove(&session);
                self.spec.forget(session);
                None
            }
        }
    }

    /// Forgets a cancelled session; the output still hears that it is over.
    fn nothing(&mut self, session: SessionId, released: Instant) -> Done {
        self.sessions.remove(&session);
        self.spec.forget(session);
        let latency = released.elapsed();
        Done { session, text: None, polish: None, latency, speculation: Speculation::None }
    }

    /// Starts rewriting the text the dictation would have if it ended at this (long) pause, where
    /// `last` is the speculative transcript of the final segment.
    fn polish_ahead(&mut self, session: SessionId, last: String) {
        let Some(polisher) = &self.polisher else { return };
        let Some(state) = self.sessions.get_mut(&session) else { return };
        if state.style != Style::Polish || self.spec.is_plain(session) {
            return;
        }
        let joined = text::join_segments(state.parts.iter().cloned().chain([last]));
        let processed = text::process(&joined, &self.text);
        if processed.is_empty() || state.polish.as_ref().is_some_and(|p| p.input() == processed) {
            return;
        }
        state.polish = Some(polisher.start(processed));
    }

    /// Sends the session's text so far, `last` (a speculative transcript of the speech after
    /// its segments) included, to the preview.
    fn preview(&self, session: SessionId, last: Option<&str>) {
        let Some(preview) = &self.preview else { return };
        let parts = self.sessions.get(&session).map_or(&[][..], |s| &s.parts[..]);
        let joined = text::join_segments(parts.iter().cloned().chain(last.map(str::to_owned)));
        let processed = text::process(&joined, &self.text);
        if !processed.is_empty() {
            preview(session, &processed);
        }
    }

    /// Text of a segment, reusing a speculative transcript of the same speech; the flag says
    /// whether it did.
    fn text_for(&mut self, session: SessionId, segment: &FinalSegment) -> (String, bool) {
        if let Some(text) = self.spec.transcript(session, segment.key) {
            return (text, true);
        }
        let text = match self.transcriber.transcribe(&segment.audio, None) {
            Ok(text) => text.unwrap_or_default(),
            Err(e) => {
                log::error!("transcription failed: {e:#}");
                String::new()
            }
        };
        (text, false)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[derive(Default)]
    struct Calls {
        speculative: AtomicUsize,
        direct: AtomicUsize,
        /// Samples of each transcription after the release.
        direct_samples: Mutex<Vec<usize>>,
    }

    /// Returns "w<number of samples>"; can block the first speculation until it is interrupted,
    /// make every speculation take a while (and stop early if interrupted), or return nothing
    /// for speculations.
    struct Fake {
        calls: Arc<Calls>,
        block_first_speculation: bool,
        speculation_takes: Duration,
        empty_speculations: bool,
    }

    impl Transcriber for Fake {
        fn transcribe(&mut self, audio: &[f32], interrupt: Option<&Interrupt>) -> Result<Option<String>> {
            match interrupt {
                Some(interrupt) => {
                    let first = self.calls.speculative.fetch_add(1, Ordering::SeqCst) == 0;
                    if first && self.block_first_speculation {
                        let deadline = Instant::now() + Duration::from_secs(5);
                        while !interrupt.is_triggered() {
                            assert!(Instant::now() < deadline, "speculation was never interrupted");
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        return Ok(None);
                    }
                    let done = Instant::now() + self.speculation_takes;
                    while Instant::now() < done {
                        if interrupt.is_triggered() {
                            return Ok(None);
                        }
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    if self.empty_speculations {
                        return Ok(Some(String::new()));
                    }
                }
                None => {
                    self.calls.direct.fetch_add(1, Ordering::SeqCst);
                    self.calls.direct_samples.lock().unwrap().push(audio.len());
                }
            }
            Ok(Some(format!("w{}", audio.len())))
        }
    }

    fn jfk() -> Vec<f32> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../dictum-engine/tests/fixtures/jfk.wav");
        let mut reader = hound::WavReader::open(path).unwrap();
        reader.samples::<i16>().map(|s| s.unwrap() as f32 / 32768.0).collect()
    }

    struct Rig {
        dictation: Dictation,
        done: Receiver<Done>,
        calls: Arc<Calls>,
        worker: std::thread::JoinHandle<()>,
    }

    fn rig(block_first_speculation: bool) -> Rig {
        rig_with(block_first_speculation, None)
    }

    fn rig_with(block_first_speculation: bool, polisher: Option<Arc<Polisher>>) -> Rig {
        rig_full(block_first_speculation, Duration::ZERO, polisher)
    }

    fn rig_full(
        block_first_speculation: bool,
        speculation_takes: Duration,
        polisher: Option<Arc<Polisher>>,
    ) -> Rig {
        let calls = Arc::new(Calls::default());
        let fake = Fake { calls, block_first_speculation, speculation_takes, empty_speculations: false };
        rig_from(fake, polisher)
    }

    fn rig_from(fake: Fake, polisher: Option<Arc<Polisher>>) -> Rig {
        rig_previewing(fake, polisher, None)
    }

    fn rig_previewing(fake: Fake, polisher: Option<Arc<Polisher>>, preview: Option<Preview>) -> Rig {
        let (jobs_tx, jobs_rx) = crossbeam_channel::unbounded();
        let (done_tx, done_rx) = crossbeam_channel::unbounded();
        let spec = SpecControl::new().unwrap();
        let calls = fake.calls.clone();
        let worker = Worker::new(fake, spec.clone(), TextOptions::default(), true)
            .with_polisher(polisher)
            .with_preview(preview);
        let worker = std::thread::spawn(move || worker.run(jobs_rx, done_tx));
        let dictation = Dictation::new(jobs_tx, spec, Some(Vad::new().unwrap()));
        Rig { dictation, done: done_rx, calls, worker }
    }

    fn feed(d: &mut Dictation, audio: &[f32]) {
        for chunk in audio.chunks(480) {
            d.feed(chunk).unwrap();
        }
    }

    /// Stops the worker; returns (speculative, direct) transcription counts.
    fn finish(rig: Rig) -> (usize, usize) {
        drop(rig.dictation);
        rig.worker.join().unwrap();
        (rig.calls.speculative.load(Ordering::SeqCst), rig.calls.direct.load(Ordering::SeqCst))
    }

    #[test]
    fn pause_then_release_reuses_speculation() {
        let mut rig = rig(false);
        rig.dictation.start(16_000, Style::Plain);
        let mut audio = jfk()[..16_000 * 7].to_vec(); // stay under the split threshold
        audio.extend(vec![0.0; 16_000]);
        feed(&mut rig.dictation, &audio);
        let Stopped::Pending(session) = rig.dictation.stop(Instant::now()).unwrap() else {
            panic!("speech expected")
        };
        let done = rig.done.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(done.session, session);
        assert!(done.text.as_deref().unwrap().starts_with('w'));
        assert!(done.text.unwrap().ends_with(' '), "trailing space added");
        let (speculative, direct) = finish(rig);
        assert!(speculative >= 1);
        assert_eq!(direct, 0, "the final segment must reuse the speculative transcript");
    }

    /// JFK from `from` to `until` seconds into the clip: "And so, my fellow Americans" (0.33 s to
    /// 2.12 s), "ask not" (3.29 s to 4.31 s), "what your country can do for you" (5.41 s to
    /// 7.60 s), "ask what you can do for your country" (8.19 s to 10.4 s), silence in between.
    fn jfk_between(from: f64, until: f64) -> Vec<f32> {
        jfk()[(from * 16_000.0) as usize..(until * 16_000.0) as usize].to_vec()
    }

    fn jfk_until(secs: f64) -> Vec<f32> {
        jfk_between(0.0, secs)
    }

    /// "...what your country can do for you", a pause of over a second (long enough to cut at),
    /// "ask what you can do for your country", release.
    fn jfk_with_a_cut_pause() -> Vec<f32> {
        let mut audio = jfk_until(7.6 + 0.3);
        audio.extend(vec![0.0; 16_000 * 8 / 10]);
        audio.extend(jfk_between(8.19, 10.4));
        audio
    }

    #[test]
    fn the_text_so_far_is_previewed_while_speaking() {
        let seen = Arc::new(Mutex::new(Vec::<(SessionId, String)>::new()));
        let sink = seen.clone();
        let preview: Preview =
            Box::new(move |session, text| sink.lock().unwrap().push((session, text.into())));
        let calls = Arc::new(Calls::default());
        let fake = Fake {
            calls,
            block_first_speculation: false,
            speculation_takes: Duration::ZERO,
            empty_speculations: false,
        };
        let mut rig = rig_previewing(fake, None, Some(preview));
        rig.dictation.start(16_000, Style::Plain);
        // "And so, my fellow Americans", a pause, "ask not", still talking.
        feed(&mut rig.dictation, &jfk_until(4.31 + 0.3));
        let deadline = Instant::now() + Duration::from_secs(5);
        while seen.lock().unwrap().is_empty() {
            assert!(Instant::now() < deadline, "no preview before the release");
            std::thread::sleep(Duration::from_millis(5));
        }
        let Stopped::Pending(session) = rig.dictation.stop(Instant::now()).unwrap() else {
            panic!("speech expected")
        };
        let done = rig.done.recv_timeout(Duration::from_secs(5)).unwrap();
        finish(rig);
        let seen = seen.lock().unwrap();
        assert!(seen.iter().all(|(s, text)| *s == session && !text.is_empty()), "{seen:?}");
        assert_eq!(seen.last().unwrap().1, done.text.unwrap().trim_end(), "ends on the text inserted");
    }

    #[test]
    fn release_soon_after_the_last_word_reuses_speculation() {
        let mut rig = rig(false);
        rig.dictation.start(16_000, Style::Plain);
        feed(&mut rig.dictation, &jfk_between(5.0, 7.6 + 0.25)); // released 250 ms after "for you"
        rig.dictation.stop(Instant::now()).unwrap();
        let done = rig.done.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(done.speculation, Speculation::Hit);
        let (speculative, direct) = finish(rig);
        assert!(speculative >= 1);
        assert_eq!(direct, 0, "nothing may be transcribed after the release");
    }

    #[test]
    fn a_speculation_reused_by_an_early_segment_is_not_interrupted() {
        // Speculations take a while, so the one an early segment reuses is still running when
        // the next pause comes.
        let mut rig = rig_full(false, Duration::from_millis(300), None);
        rig.dictation.start(16_000, Style::Plain);
        let mut audio = jfk(); // 11 s: split off at the next long pause
        audio.extend(vec![0.0; 16_000]);
        audio.extend(jfk_between(0.0, 2.12 + 0.3)); // more speech, a pause, release
        feed(&mut rig.dictation, &audio);
        rig.dictation.stop(Instant::now()).unwrap();
        rig.done.recv_timeout(Duration::from_secs(10)).unwrap();
        let calls = rig.calls.clone();
        finish(rig);
        let direct = calls.direct_samples.lock().unwrap().clone();
        assert!(direct.iter().all(|&n| n < 16_000 * 5), "the 11 s segment was transcribed again: {direct:?}");
    }

    #[test]
    fn the_part_before_a_cut_pause_is_not_interrupted_by_a_later_pause() {
        // Speculations take a while (a slow machine), so the one for the long pause is still
        // running when the pause after more speech supersedes it.
        let mut rig = rig_full(false, Duration::from_millis(300), None);
        rig.dictation.start(16_000, Style::Plain);
        let mut audio = jfk_until(2.12 + 0.3); // "And so, my fellow Americans", a long pause
        audio.extend(vec![0.0; 16_000]);
        audio.extend(jfk_between(3.29, 4.31 + 0.3)); // "ask not", a pause, release
        feed(&mut rig.dictation, &audio);
        rig.dictation.stop(Instant::now()).unwrap();
        let done = rig.done.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(done.speculation, Speculation::Hit);
        let calls = rig.calls.clone();
        finish(rig);
        let direct = calls.direct_samples.lock().unwrap().clone();
        let [samples] = direct[..] else { panic!("one transcription after the release: {direct:?}") };
        let secs = samples as f64 / 16_000.0;
        assert!(secs < 2.5, "only what came after the long pause, not {secs:.1}s");
    }

    #[test]
    fn speech_after_a_pause_transcribes_only_the_rest() {
        // Speculations take a while, so the one for the pause is still running at the release.
        let mut rig = rig_full(false, Duration::from_millis(200), None);
        rig.dictation.start(16_000, Style::Plain);
        feed(&mut rig.dictation, &jfk_with_a_cut_pause());
        rig.dictation.stop(Instant::now()).unwrap();
        let done = rig.done.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(done.speculation, Speculation::Hit, "the part before the pause is reused");
        let text = done.text.unwrap();
        assert_eq!(text.split_whitespace().count(), 2, "{text}");
        let calls = rig.calls.clone();
        finish(rig);
        let direct = calls.direct_samples.lock().unwrap().clone();
        let [samples] = direct[..] else { panic!("one transcription after the release: {direct:?}") };
        let secs = samples as f64 / 16_000.0;
        assert!(secs < 3.5, "only the last sentence (2.2 s + padding), not {secs:.1}s");
    }

    #[test]
    fn a_cut_whose_speculation_came_to_nothing_is_transcribed_in_one_piece() {
        let calls = Arc::new(Calls::default());
        let fake = Fake {
            calls,
            block_first_speculation: false,
            speculation_takes: Duration::ZERO,
            empty_speculations: true,
        };
        let mut rig = rig_from(fake, None);
        rig.dictation.start(16_000, Style::Plain);
        feed(&mut rig.dictation, &jfk_with_a_cut_pause());
        rig.dictation.stop(Instant::now()).unwrap();
        let done = rig.done.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(done.speculation, Speculation::None, "empty speculations are not kept");
        let text = done.text.unwrap();
        assert_eq!(text.split_whitespace().count(), 1, "one piece: {text}");
        let calls = rig.calls.clone();
        finish(rig);
        let direct = calls.direct_samples.lock().unwrap().clone();
        let [samples] = direct[..] else { panic!("one transcription after the release: {direct:?}") };
        let secs = samples as f64 / 16_000.0;
        assert!(secs > 9.5, "both parts of the cut, not {secs:.1}s");
    }

    /// Speaks, pauses briefly and releases while the (slow) speculation is still running, then
    /// does `next` with the dictation; the first recording's text must reuse that speculation.
    fn finish_reuses_speculation_despite(next: impl FnOnce(&mut Dictation)) {
        let mut rig = rig_full(false, Duration::from_millis(300), None);
        rig.dictation.start(16_000, Style::Plain);
        feed(&mut rig.dictation, &jfk_until(2.12 + 0.3)); // "And so, my fellow Americans"
        rig.dictation.stop(Instant::now()).unwrap();
        next(&mut rig.dictation);
        let done = rig.done.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(done.speculation, Speculation::Hit);
        rig.dictation.cancel();
        finish(rig);
    }

    #[test]
    fn the_next_recording_does_not_interrupt_what_finish_will_reuse() {
        finish_reuses_speculation_despite(|d| {
            d.start(16_000, Style::Plain);
            feed(d, &jfk_between(3.29, 4.31 + 0.3)); // "ask not", a pause
        });
    }

    #[test]
    fn cancelling_the_next_recording_does_not_interrupt_what_finish_will_reuse() {
        finish_reuses_speculation_despite(|d| {
            d.start(16_000, Style::Plain);
            d.cancel();
        });
    }

    fn key(end: usize) -> SegmentKey {
        SegmentKey { start: 0, end }
    }

    #[test]
    fn a_cut_point_replaces_the_previous_one() {
        let spec = SpecControl::new().unwrap();
        let first = spec.supersede();
        spec.keep_for_cut(1, key(1));
        let other = spec.supersede();
        spec.keep_for_cut(2, key(2)); // another session's
        let second = spec.supersede();
        spec.keep_for_cut(1, key(3));
        assert!(!spec.will_be_ready(1, key(1)));
        assert!(spec.will_be_ready(1, key(3)) && spec.will_be_ready(2, key(2)));
        assert!(!spec.begin(first), "the ending can't be cut at the first pause any more");
        assert!(spec.begin(other));
        spec.end(None);
        assert!(spec.begin(second));
        spec.end(None);
    }

    #[test]
    fn a_cut_point_the_ending_is_not_cut_at_is_released() {
        let spec = SpecControl::new().unwrap();
        let cut = spec.supersede();
        spec.keep_for_cut(1, key(1));
        let whole = spec.supersede();
        spec.keep(1); // Finish reuses the speculation of the whole instead
        spec.release_cut(1);
        assert!(!spec.will_be_ready(1, key(1)));
        assert!(!spec.begin(cut));
        assert!(spec.begin(whole));
    }

    #[test]
    fn a_kept_speculation_is_ready_as_soon_as_it_is_no_longer_kept() {
        let spec = SpecControl::new().unwrap();
        let cut = spec.supersede();
        spec.keep_for_cut(1, key(1));
        assert!(spec.begin(cut));
        spec.end(Some((1, key(1), "text".into())));
        assert!(spec.will_be_ready(1, key(1)) && spec.is_ready(1, key(1)));
        assert!(spec.state.lock().unwrap().kept.is_empty());
    }

    #[test]
    fn abandoning_a_session_releases_only_its_speculations() {
        let spec = SpecControl::new().unwrap();
        let stopped = spec.supersede();
        spec.keep(1);
        let cancelled = spec.supersede();
        spec.keep_for_cut(2, key(1));
        spec.abandon(2);
        assert!(spec.begin(stopped), "the stopped session's Finish still reuses it");
        spec.end(None);
        assert!(!spec.begin(cancelled));
    }

    #[test]
    fn a_speculation_is_kept_only_until_the_worker_is_done_with_it() {
        let spec = SpecControl::new().unwrap();
        let first = spec.supersede();
        spec.keep(1);
        assert!(spec.begin(first));
        spec.end(None);
        spec.keep(1); // too late: already done
        assert!(spec.state.lock().unwrap().kept.is_empty());
        spec.supersede(); // a generation that never gets a job (superseded at the release)
        spec.keep(1);
        let next = spec.supersede();
        assert!(spec.begin(next));
        assert!(spec.state.lock().unwrap().kept.is_empty(), "passed over by the worker");
    }

    /// How often the polish hotkey's rewrite started before speculation fired at short pauses:
    /// once per pause of `long_pause_ms`, plus once at the release unless the text was unchanged.
    fn rewrites_before(audio: &[f32]) -> usize {
        let cfg = SegmenterConfig::default();
        let mut segmenter = Segmenter::new(SegmenterConfig { pause_ms: cfg.long_pause_ms, ..cfg });
        let mut vad = Vad::new().unwrap();
        let mut pauses = Vec::new();
        for chunk in audio.chunks(480) {
            for event in segmenter.push(chunk, Some(&mut vad)).unwrap() {
                if let dictum_engine::SegmentEvent::Pause(snapshot) = event {
                    pauses.push(snapshot.key);
                }
            }
        }
        // Back then the final segment was always the whole rest of the recording.
        let last = segmenter.finish(Some(&mut vad)).unwrap().whole.map(|s| s.key);
        pauses.len() + usize::from(last.is_some() && pauses.last() != last.as_ref())
    }

    #[test]
    fn polish_is_not_started_more_often_than_before() {
        let mut long_pause = jfk_until(10.4);
        long_pause.extend(vec![0.0; 16_000]);
        for (name, audio) in [
            ("release 250 ms after the last word", jfk_until(7.6 + 0.25)),
            ("speech after a pause", jfk_until(10.4)),
            ("long pause before the release", long_pause),
        ] {
            let shout = Arc::new(Shout::default());
            let mut rig = rig_with(false, Some(Polisher::new(shout.clone(), Duration::from_secs(5))));
            rig.dictation.start(16_000, Style::Polish);
            feed(&mut rig.dictation, &audio);
            rig.dictation.stop(Instant::now()).unwrap();
            let done = rig.done.recv_timeout(Duration::from_secs(5)).unwrap();
            done.polish.unwrap().wait().unwrap();
            finish(rig);
            std::thread::sleep(Duration::from_millis(100)); // let earlier rewrites run
            let (now, before) = (shout.0.load(Ordering::SeqCst), rewrites_before(&audio));
            assert!(now >= 1 && now <= before, "{name}: {now} rewrites, {before} before");
        }
    }

    /// Upper-cases the text and counts how often it was asked to.
    #[derive(Default)]
    struct Shout(AtomicUsize);

    impl crate::polish::Rewrite for Shout {
        fn rewrite(&self, text: &str) -> Result<String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(text.to_uppercase())
        }
    }

    #[test]
    fn polish_starts_at_the_pause_and_is_reused_at_release() {
        let shout = Arc::new(Shout::default());
        let mut rig = rig_with(false, Some(Polisher::new(shout.clone(), Duration::from_secs(5))));
        rig.dictation.start(16_000, Style::Polish);
        let mut audio = jfk()[..16_000 * 7].to_vec();
        audio.extend(vec![0.0; 16_000]);
        feed(&mut rig.dictation, &audio);
        rig.dictation.stop(Instant::now()).unwrap();
        let done = rig.done.recv_timeout(Duration::from_secs(5)).unwrap();
        let text = done.text.unwrap();
        assert_eq!(done.polish.unwrap().wait().unwrap(), text.trim().to_uppercase());
        let (_, direct) = finish(rig);
        assert_eq!(direct, 0);
        // One rewrite per long pause, none at the release: the last pause's rewrite is the result.
        assert_eq!(shout.0.load(Ordering::SeqCst), rewrites_before(&audio));
    }

    #[test]
    fn a_dictation_cancelled_after_the_release_is_not_polished() {
        // Transcribing blocks until the test has cancelled.
        struct Slow(Receiver<()>);
        impl Transcriber for Slow {
            fn transcribe(&mut self, _: &[f32], interrupt: Option<&Interrupt>) -> Result<Option<String>> {
                if interrupt.is_some() {
                    return Ok(None);
                }
                self.0.recv().unwrap();
                Ok(Some("text".into()))
            }
        }
        let shout = Arc::new(Shout::default());
        let flight = Arc::new(Flight::default());
        let (go, wait) = crossbeam_channel::unbounded();
        let leftover = wait.clone();
        let (jobs, jobs_rx) = crossbeam_channel::unbounded();
        let (done_tx, done) = crossbeam_channel::unbounded();
        let spec = SpecControl::new().unwrap();
        let worker = Worker::new(Slow(wait), spec.clone(), TextOptions::default(), true)
            .with_polisher(Some(Polisher::new(shout.clone(), Duration::from_secs(5))))
            .with_flight(flight.clone());
        let worker = std::thread::spawn(move || worker.run(jobs_rx, done_tx));
        let mut dictation = Dictation::new(jobs, spec, Some(Vad::new().unwrap()));
        for cancel in [true, false] {
            dictation.start(16_000, Style::Polish);
            feed(&mut dictation, &jfk_until(2.4));
            flight.takes_off(dictation.session());
            dictation.stop(Instant::now()).unwrap();
            assert_eq!(cancel && flight.cancel(), cancel);
            go.send(()).unwrap();
            let done = done.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(done.session, dictation.session(), "the output still hears of it");
            assert_eq!((done.text.is_none(), done.polish.is_none()), (cancel, cancel));
            if let Some(pending) = done.polish {
                pending.wait().unwrap();
            } else {
                // Not used if the cancel came before the transcription.
                while leftover.try_recv().is_ok() {}
            }
        }
        drop(dictation);
        worker.join().unwrap();
        assert_eq!(shout.0.load(Ordering::SeqCst), 1, "only the one that wasn't cancelled");
    }

    #[test]
    fn plain_dictations_are_not_polished() {
        let shout = Arc::new(Shout::default());
        let mut rig = rig_with(false, Some(Polisher::new(shout.clone(), Duration::from_secs(5))));
        rig.dictation.start(16_000, Style::Plain);
        let mut audio = jfk()[..16_000 * 7].to_vec();
        audio.extend(vec![0.0; 16_000]);
        feed(&mut rig.dictation, &audio);
        rig.dictation.stop(Instant::now()).unwrap();
        let done = rig.done.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(done.text.is_some() && done.polish.is_none());
        finish(rig);
        assert_eq!(shout.0.load(Ordering::SeqCst), 0);
    }

    /// The polish hotkey was only the first part of the plain one.
    #[test]
    fn what_becomes_a_plain_dictation_is_not_sent() {
        let mut audio = jfk()[..16_000 * 7].to_vec();
        audio.extend(vec![0.0; 16_000]);
        let shout = Arc::new(Shout::default());
        let polisher = || Some(Polisher::new(shout.clone(), Duration::from_secs(5)));

        // Before there was anything to send.
        let mut rig = rig_with(false, polisher());
        rig.dictation.start(16_000, Style::Polish);
        feed(&mut rig.dictation, &audio[..16_000 / 2]);
        rig.dictation.set_style(Style::Plain);
        feed(&mut rig.dictation, &audio[16_000 / 2..]);
        rig.dictation.stop(Instant::now()).unwrap();
        let done = rig.done.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(done.text.is_some() && done.polish.is_none());
        finish(rig);
        assert_eq!(shout.0.load(Ordering::SeqCst), 0);

        // While the worker is still busy with what was said, so the rewrite is only queued.
        struct Unused;
        impl Transcriber for Unused {
            fn transcribe(&mut self, _: &[f32], _: Option<&Interrupt>) -> Result<Option<String>> {
                unreachable!()
            }
        }
        let spec = SpecControl::new().unwrap();
        let mut worker =
            Worker::new(Unused, spec.clone(), TextOptions::default(), false).with_polisher(polisher());
        let key = SegmentKey { start: 0, end: 16_000 };
        spec.end(Some((1, key, "some text".into())));
        worker.handle(Job::Style { session: 1, style: Style::Polish });
        spec.set_plain(1, true);
        worker.handle(Job::PolishAhead { session: 1, key });
        assert!(worker.sessions[&1].polish.is_none());
        assert_eq!(shout.0.load(Ordering::SeqCst), 0);

        // After a pause: the rewrite is dropped, and the text stays as it was said.
        spec.set_plain(1, false);
        worker.handle(Job::PolishAhead { session: 1, key });
        assert!(worker.sessions[&1].polish.is_some());
        worker.handle(Job::Style { session: 1, style: Style::Plain });
        assert!(worker.sessions[&1].polish.is_none());
    }

    #[test]
    fn switching_to_polish_mid_recording_polishes() {
        let shout = Arc::new(Shout::default());
        let mut rig = rig_with(false, Some(Polisher::new(shout.clone(), Duration::from_secs(5))));
        rig.dictation.start(16_000, Style::Plain);
        rig.dictation.set_style(Style::Polish);
        feed(&mut rig.dictation, &jfk()[..16_000 * 4]);
        rig.dictation.stop(Instant::now()).unwrap();
        let done = rig.done.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(done.polish.is_some());
        finish(rig);
    }

    #[test]
    fn speech_until_release_transcribes_tail() {
        let mut rig = rig(false);
        rig.dictation.start(16_000, Style::Plain);
        feed(&mut rig.dictation, &jfk_until(3.5)); // released in the middle of "ask"
        assert!(matches!(rig.dictation.stop(Instant::now()).unwrap(), Stopped::Pending(_)));
        let done = rig.done.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(done.text.is_some());
        assert_eq!(finish(rig).1, 1, "the tail is transcribed once");
    }

    #[test]
    fn silence_produces_nothing() {
        let mut rig = rig(false);
        rig.dictation.start(48_000, Style::Plain);
        feed(&mut rig.dictation, &vec![0.0; 48_000 * 2]);
        assert_eq!(rig.dictation.stop(Instant::now()).unwrap(), Stopped::NoSpeech);
        let done = rig.done.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(done.text, None);
        assert_eq!(finish(rig), (0, 0));
    }

    #[test]
    fn resumed_speech_interrupts_running_speculation() {
        let mut rig = rig(true);
        rig.dictation.start(16_000, Style::Plain);
        let speech = jfk();
        // A short pause after "Americans" → speculation starts and blocks.
        feed(&mut rig.dictation, &jfk_until(2.4));
        let deadline = Instant::now() + Duration::from_secs(5);
        while rig.calls.speculative.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "the speculation never started");
            std::thread::sleep(Duration::from_millis(1));
        }
        feed(&mut rig.dictation, &speech[16_000 * 3..16_000 * 5]); // keeps talking, releases
        rig.dictation.stop(Instant::now()).unwrap();
        // The blocked speculation must be interrupted so the final text still arrives.
        let done = rig.done.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(done.text.is_some());
        let (speculative, _) = finish(rig);
        assert!(speculative >= 1);
    }

    #[test]
    fn cancel_discards_everything() {
        let mut rig = rig(false);
        rig.dictation.start(16_000, Style::Plain);
        feed(&mut rig.dictation, &jfk());
        rig.dictation.cancel();
        assert!(!rig.dictation.is_recording());
        assert!(rig.done.recv_timeout(Duration::from_millis(300)).is_err(), "no output after cancel");
        finish(rig);
    }

    #[test]
    fn device_rate_is_resampled() {
        let mut rig = rig(false);
        rig.dictation.start(48_000, Style::Plain);
        feed(&mut rig.dictation, &vec![0.0; 48_000]);
        let recorded = rig.dictation.recorded();
        assert!((recorded.as_secs_f64() - 1.0).abs() < 0.01, "{recorded:?}");
        rig.dictation.cancel();
        finish(rig);
    }
}
