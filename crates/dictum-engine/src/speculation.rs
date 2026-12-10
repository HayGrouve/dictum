//! Which speculative transcriptions a dictation needs, decided from the [`Segmenter`]'s events.
//!
//! The app runs transcriptions on one worker thread. Every pause asks for a speculative
//! transcription of the final segment as it would be if the recording ended there; anything that
//! makes an earlier speculation useless supersedes it (skipped if queued, interrupted if
//! running), unless something is sure to reuse it: an early segment with the same key, or the
//! part before a pause of `cut_pause_ms`, which the [`Ending`] can be cut at. The app applies
//! these [`Step`]s to its job queue; the latency test replays them on a virtual clock.
//!
//! [`Segmenter`]: crate::Segmenter

use crate::segment::{Ending, FinalSegment, SegmentEvent, SegmentKey};

/// What to do about one segmenter event.
#[derive(Debug)]
pub enum Step {
    /// Supersede the speculations under way (except kept ones), then transcribe this one
    /// speculatively.
    Speculate(FinalSegment),
    /// Start polishing the latest speculation's text (of this key): the pause is long.
    Polish(SegmentKey),
    /// Keep the latest speculation (of this key) whatever comes next, instead of the previous
    /// cut point's: the ending can be cut at this pause.
    KeepForCut(SegmentKey),
    /// Transcribe an early segment; the previous cut point's speculation is of no further use.
    /// If `reuses` the latest speculation, keep that speculation; otherwise supersede the
    /// speculations under way.
    Segment { segment: FinalSegment, reuses: bool },
}

#[derive(Debug, Default)]
pub struct Speculator {
    /// Key of the latest speculation.
    speculated: Option<SegmentKey>,
}

impl Speculator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn step(&mut self, event: SegmentEvent) -> Option<Step> {
        match event {
            SegmentEvent::Pause(snapshot) => {
                self.speculated = Some(snapshot.key);
                Some(Step::Speculate(snapshot))
            }
            SegmentEvent::LongPause(key) => (self.speculated == Some(key)).then_some(Step::Polish(key)),
            SegmentEvent::CutPause(key) => (self.speculated == Some(key)).then_some(Step::KeepForCut(key)),
            SegmentEvent::Segment(segment) => {
                let reuses = self.speculated.take() == Some(segment.key);
                Some(Step::Segment { segment, reuses })
            }
        }
    }

    /// The segments to transcribe at the end, and whether the speculations under way are no use
    /// for them (supersede them). `ready` tells which speculative transcripts are done or sure to
    /// be (kept for the cut).
    pub fn end(&self, ending: Ending, ready: impl Fn(SegmentKey) -> bool) -> (Vec<FinalSegment>, bool) {
        let segments = ending.segments(ready, self.speculated);
        let useless = !segments.iter().any(|s| Some(s.key) == self.speculated);
        (segments, useless)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segment(start: usize, end: usize) -> FinalSegment {
        FinalSegment { key: SegmentKey { start, end }, audio: vec![0.0; end - start] }
    }

    #[test]
    fn long_and_cut_pauses_act_on_the_latest_speculation_only() {
        let mut s = Speculator::new();
        assert!(matches!(s.step(SegmentEvent::Pause(segment(0, 100))), Some(Step::Speculate(_))));
        let older = SegmentKey { start: 0, end: 50 };
        assert!(s.step(SegmentEvent::LongPause(older)).is_none());
        assert!(s.step(SegmentEvent::CutPause(older)).is_none());
        let key = SegmentKey { start: 0, end: 100 };
        assert!(matches!(s.step(SegmentEvent::LongPause(key)), Some(Step::Polish(k)) if k == key));
        assert!(matches!(s.step(SegmentEvent::CutPause(key)), Some(Step::KeepForCut(k)) if k == key));
    }

    #[test]
    fn an_early_segment_reuses_the_speculation_with_its_key() {
        let mut s = Speculator::new();
        s.step(SegmentEvent::Pause(segment(0, 100)));
        let step = s.step(SegmentEvent::Segment(segment(0, 100)));
        assert!(matches!(step, Some(Step::Segment { reuses: true, .. })));
        s.step(SegmentEvent::Pause(segment(100, 200)));
        let step = s.step(SegmentEvent::Segment(segment(100, 250)));
        assert!(matches!(step, Some(Step::Segment { reuses: false, .. })));
    }

    #[test]
    fn the_ending_is_cut_at_a_kept_speculation_even_if_not_yet_done() {
        let mut s = Speculator::new();
        s.step(SegmentEvent::Pause(segment(0, 100)));
        s.step(SegmentEvent::CutPause(SegmentKey { start: 0, end: 100 }));
        s.step(SegmentEvent::Pause(segment(0, 300)));
        let kept = |key: SegmentKey| key.end == 100;
        let ending = Ending { whole: Some(segment(0, 300)), cut: Some((segment(0, 100), segment(150, 300))) };
        let (segments, useless) = s.end(ending, kept);
        let keys: Vec<_> = segments.iter().map(|s| s.key.end).collect();
        assert_eq!(keys, [100, 300], "cut: the part before the pause is being transcribed");
        assert!(useless, "the speculation of the whole is not needed");
        let ending = Ending { whole: Some(segment(0, 300)), cut: None };
        let (segments, useless) = s.end(ending, kept);
        assert_eq!(segments.len(), 1);
        assert!(!useless, "the speculation of the whole is under way: let it finish");
    }
}
