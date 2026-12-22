//! The on-screen dictation indicator: a small pill with live level bars while listening, drawn
//! in software (anti-aliased with signed distance fields) so every platform shows the same thing.
//!
//! Plain dictation is red (a dot; a stop square hands-free) with white bars, and waits for its
//! text in amber. A polished prompt is violet throughout, with a sparkle for the dot. Above the
//! pill, a [`Caption`] shows what has been recognised so far. Messages (see `notice.rs`) are a
//! bubble like the caption's, with a coloured dot, in the pill's place.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::hotkey::Style;
use crate::icons::sparkle;
use crate::ui::{AMBER, RED, VIOLET};

mod caption;

pub use self::caption::Caption;
use self::caption::{Anchor, Captions};

/// What the indicator shows; the style says whether the text will be polished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Hidden,
    /// Hotkey held: a pulsing dot (a sparkle when polishing) and live level bars.
    Listening(Style),
    /// Locked hands-free: a stop square (press the hotkey to finish) and live level bars.
    HandsFree(Style),
    /// Waiting for the text (and its rewrite): a travelling wave.
    Transcribing(Style),
    /// No dictation: the caption stands alone, as a message.
    Notice,
}

impl Phase {
    pub fn is_shown(self) -> bool {
        self != Self::Hidden
    }

    fn is_transcribing(self) -> bool {
        matches!(self, Self::Transcribing(_))
    }

    /// A dictation is on screen (rather than nothing, or a message).
    pub fn is_dictating(self) -> bool {
        !matches!(self, Self::Hidden | Self::Notice)
    }

    /// A small number standing for the phase (Windows sends it as a message parameter).
    pub fn code(self) -> usize {
        let (kind, style) = match self {
            Self::Hidden => return 0,
            Self::Listening(style) => (1, style),
            Self::HandsFree(style) => (2, style),
            Self::Transcribing(style) => (3, style),
            Self::Notice => return 8,
        };
        kind | if style == Style::Polish { 4 } else { 0 }
    }

    /// The phase [`Self::code`] stands for; `Hidden` for anything else.
    pub fn from_code(code: usize) -> Self {
        let style = if code & 4 != 0 { Style::Polish } else { Style::Plain };
        match code {
            1 | 5 => Self::Listening(style),
            2 | 6 => Self::HandsFree(style),
            3 | 7 => Self::Transcribing(style),
            8 => Self::Notice,
            _ => Self::Hidden,
        }
    }
}

/// The pill in logical pixels (96 DPI); multiply by the display scale.
const PILL_WIDTH: f32 = 108.0;
const PILL_HEIGHT: f32 = 34.0;
/// Room around the pill for its shadow.
const PAD_X: f32 = 8.0;
const PAD_TOP: f32 = 6.0;
/// Shadow below the pill: platforms lower the frame by this much so the pill keeps its margin.
pub const PAD_BOTTOM: f32 = 12.0;
/// The pill and its shadow in logical pixels.
const PILL_FRAME_WIDTH: f32 = PILL_WIDTH + 2.0 * PAD_X;
const PILL_FRAME_HEIGHT: f32 = PAD_TOP + PILL_HEIGHT + PAD_BOTTOM;
/// Size of a frame in logical pixels: the pill at the bottom centre, room for the caption above.
/// Mostly transparent; the window is click-through.
pub const WIDTH: f32 = caption::MAX_WIDTH + 2.0 * PAD_X;
pub const HEIGHT: f32 = PAD_TOP + caption::MAX_HEIGHT + caption::GAP + PILL_FRAME_HEIGHT;
/// Frames per second while visible.
pub const FPS: u32 = 30;
/// Transcription that finishes sooner than this never shows the waiting state (no flicker).
pub const TRANSCRIBING_DELAY: Duration = Duration::from_millis(150);

const BARS: usize = 13;
/// Bar centres are this far apart, from the first one's (pill coordinates), rounded to whole
/// physical pixels as are the bars' widths.
const BAR_PITCH: f32 = 5.0;
const FIRST_BAR: f32 = 35.5;
const BAR_HALF_WIDTH: f32 = 1.5;
const BAR_MIN: f32 = 3.0;
/// The mark: a dot, a stop square (half its side) or a sparkle (centre to tip).
const DOT_RADIUS: f32 = 5.5;
const SQUARE_HALF: f32 = 5.0;
const SPARKLE_RADIUS: f32 = 7.5;
const BAR_MAX: f32 = 20.0;

const WHITE: [u8; 3] = [0xf4, 0xf4, 0xf5];
/// Polished prompts' bars: lighter than the mark's violet so they read on the pill even faded.
const LIGHT_VIOLET: [u8; 3] = [0xa7, 0x8b, 0xfa];
const SHADOW: [f32; 3] = [0.0; 3];
/// The shadow is gone this far from the pill.
const SHADOW_REACH: f32 = 10.0;
/// The pill's fill and 1-pixel rim, lit from above: lighter at the top, darker at the bottom.
const FILL_TOP: [u8; 3] = [0x27, 0x27, 0x2b];
const FILL_BOTTOM: [u8; 3] = [0x18, 0x18, 0x1b];
const RIM_TOP: [u8; 3] = [0x5e, 0x5e, 0x68];
const RIM_BOTTOM: [u8; 3] = [0x33, 0x33, 0x39];

/// Recent loudness for the bars, newest last: an envelope that follows the loudest chunk of
/// each frame quickly up and eases back down, so the bars move smoothly instead of flickering.
/// The newest bar follows it every frame; the bars move along every [`FRAMES_PER_BAR`] frames
/// (15 a second), so they glide rather than strobe.
pub struct Meter {
    peak: f32,
    envelope: f32,
    frame: u32,
    history: VecDeque<f32>,
}

const FRAMES_PER_BAR: u32 = 2;

/// Share of a rise the envelope follows in one frame.
const ATTACK: f32 = 0.8;
/// Share of the level the envelope keeps per frame when it gets quieter (halves in ~2 frames).
const RELEASE: f32 = 0.7;

impl Default for Meter {
    fn default() -> Self {
        Self { peak: 0.0, envelope: 0.0, frame: 0, history: std::iter::repeat_n(0.0, BARS).collect() }
    }
}

impl Meter {
    /// Takes a chunk of microphone samples.
    pub fn feed(&mut self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        let rms = (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt();
        self.peak = self.peak.max(level(rms));
    }

    /// Advances one frame: the envelope moves towards the loudest level since the last frame;
    /// the newest bar is its highest since that bar started.
    pub fn tick(&mut self) {
        self.envelope = if self.peak > self.envelope {
            self.envelope + (self.peak - self.envelope) * ATTACK
        } else {
            self.peak.max(self.envelope * RELEASE)
        };
        if self.frame.is_multiple_of(FRAMES_PER_BAR) {
            self.history.pop_front();
            self.history.push_back(self.envelope);
        } else if let Some(newest) = self.history.back_mut() {
            *newest = newest.max(self.envelope);
        }
        self.frame = self.frame.wrapping_add(1);
        self.peak = 0.0;
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn bars(&self) -> Vec<f32> {
        self.history.iter().copied().collect()
    }
}

/// RMS to 0..1 on a decibel scale: a quiet room stays near 0, normal speech lands around 0.5–0.9.
pub fn level(rms: f32) -> f32 {
    let db = 20.0 * rms.max(1e-6).log10();
    ((db + 55.0) / 40.0).clamp(0.0, 1.0)
}

/// The phase over time, as the platforms show it: when it changed, how long the indicator has
/// been visible, and what to draw (a short fresh wait for the text keeps showing the recording).
pub struct Timeline {
    phase: Phase,
    /// The recording that just ended, drawn while the wait for its text is younger than
    /// [`TRANSCRIBING_DELAY`].
    previous: Option<Phase>,
    since: Instant,
    shown_since: Instant,
}

impl Timeline {
    pub fn new(now: Instant) -> Self {
        Self { phase: Phase::Hidden, previous: None, since: now, shown_since: now }
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// Moves to `phase`; returns the phase it replaced, or `None` if nothing changed. A
    /// `fresh_wait` is for the text of the recording that just ended (rather than of an earlier
    /// dictation, after a recording was cancelled or overlapped it): until
    /// [`TRANSCRIBING_DELAY`] has passed, that recording stays on screen, so a quick result
    /// never flashes the wait.
    pub fn set(&mut self, phase: Phase, fresh_wait: bool, now: Instant) -> Option<Phase> {
        let was = self.phase;
        if phase == was {
            return None;
        }
        if phase.is_transcribing() && !was.is_transcribing() {
            let recorded = matches!(was, Phase::Listening(_) | Phase::HandsFree(_));
            self.previous = (recorded && fresh_wait).then_some(was);
        }
        // The next queued dictation's wait (another style) continues the same wait.
        if !(was.is_transcribing() && phase.is_transcribing()) {
            self.since = now;
        }
        if was.is_dictating() != phase.is_dictating() {
            self.shown_since = now;
        }
        self.phase = phase;
        Some(was)
    }

    /// What to draw at `now`.
    pub fn drawn(&self, now: Instant) -> Phase {
        match self.previous {
            Some(previous)
                if self.phase.is_transcribing()
                    && now.saturating_duration_since(self.since) < TRANSCRIBING_DELAY =>
            {
                previous
            }
            _ => self.phase,
        }
    }

    /// How long the indicator has been visible (drives the animations).
    pub fn shown_for(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.shown_since)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Mark {
    Dot,
    Square,
    Sparkle,
}

/// How a phase is drawn.
struct Look {
    accent: [f32; 3],
    bars: [f32; 3],
    mark: Mark,
    /// The microphone is live: level bars and a breathing glow around the mark.
    live: bool,
}

impl Look {
    fn of(phase: Phase) -> Option<Self> {
        let (style, mark, live) = match phase {
            Phase::Hidden | Phase::Notice => return None,
            Phase::Listening(style) => (style, Mark::Dot, true),
            Phase::HandsFree(style) => (style, Mark::Square, true),
            Phase::Transcribing(style) => (style, Mark::Dot, false),
        };
        Some(match style {
            Style::Plain if live => Self { accent: rgb(RED), bars: rgb(WHITE), mark, live },
            Style::Plain => Self { accent: rgb(AMBER), bars: rgb(AMBER), mark, live },
            Style::Polish => Self {
                accent: rgb(VIOLET),
                bars: rgb(LIGHT_VIOLET),
                mark: if mark == Mark::Dot { Mark::Sparkle } else { mark },
                live,
            },
        })
    }
}

/// Draws frames: the pill and the caption above it.
#[derive(Default)]
pub struct Renderer {
    captions: Captions,
}

impl Renderer {
    /// One frame as premultiplied BGRA, top-down rows (what Windows layered windows take),
    /// [`WIDTH`] x [`HEIGHT`] logical pixels: the pill at the bottom centre, with `caption` above
    /// it while there is one; or, for a message, `caption` in the pill's place. `scale` is the display scale (DPI / 96); `elapsed` (since the
    /// indicator was shown) and `now` drive the animations.
    pub fn render(
        &mut self,
        phase: Phase,
        bars: &[f32],
        elapsed: Duration,
        scale: f32,
        caption: &Caption,
        now: Instant,
    ) -> (u32, u32, Vec<u8>) {
        let width = (WIDTH * scale).round() as u32;
        let height = (HEIGHT * scale).round() as u32;
        let mut out = vec![0; (width * height * 4) as usize];
        if !phase.is_shown() {
            return (width, height, out);
        }
        if phase == Phase::Notice {
            let anchor = Anchor {
                frame: (width, height),
                center_x: width as f32 / 2.0,
                bottom: HEIGHT - PAD_BOTTOM,
                scale,
            };
            self.captions.draw(&mut out, caption, anchor, now);
            return (width, height, out);
        }
        let (pill_width, pill_height, pill) = render_pill(phase, bars, elapsed, scale);
        let (left, top) = ((width - pill_width) / 2, height - pill_height);
        let anchor = Anchor {
            frame: (width, height),
            center_x: left as f32 + pill_width as f32 / 2.0,
            bottom: top as f32 / scale + PAD_TOP - caption::GAP,
            scale,
        };
        self.captions.draw(&mut out, caption, anchor, now);
        // The pill over the caption's shadow: premultiplied "over".
        for row in 0..pill_height {
            let from = (row * pill_width * 4) as usize;
            let to = (((top + row) * width + left) * 4) as usize;
            let src = &pill[from..from + pill_width as usize * 4];
            let dst = &mut out[to..to + pill_width as usize * 4];
            for (s, d) in src.as_chunks::<4>().0.iter().zip(dst.as_chunks_mut::<4>().0) {
                let keep = 255 - u16::from(s[3]);
                for (s, d) in s.iter().zip(d) {
                    *d = s.saturating_add(((u16::from(*d) * keep + 127) / 255) as u8);
                }
            }
        }
        (width, height, out)
    }
}

/// The pill with its shadow, [`PILL_FRAME_WIDTH`] x [`PILL_FRAME_HEIGHT`] logical pixels, as
/// premultiplied BGRA.
fn render_pill(phase: Phase, bars: &[f32], elapsed: Duration, scale: f32) -> (u32, u32, Vec<u8>) {
    let width = (PILL_FRAME_WIDTH * scale).round() as u32;
    let height = (PILL_FRAME_HEIGHT * scale).round() as u32;
    let mut out = vec![0; (width * height * 4) as usize];
    let Some(look) = Look::of(phase) else { return (width, height, out) };
    let t = elapsed.as_secs_f32();

    let radius = PILL_HEIGHT / 2.0;
    let (cx, cy) = (PAD_X + PILL_WIDTH / 2.0, PAD_TOP + radius);
    let half_length = PILL_WIDTH / 2.0 - radius;
    // Distance to the pill (a capsule) moved down by `dy`, from a column's squared horizontal
    // distance to its straight part; negative inside.
    let capsule = |dx2: f32, y: f32, dy: f32| {
        let dy = y - cy - dy;
        (dx2 + dy * dy).sqrt() - radius
    };
    let columns: Vec<f32> = (0..width)
        .map(|px| {
            let x = (px as f32 + 0.5) / scale;
            ((x - cx).abs() - half_length).max(0.0).powi(2)
        })
        .collect();

    // The mark sits in the middle of the pill's left cap, its edges on whole physical pixels.
    let snap = |center: f32, span: f32| {
        let span = (span * scale).round();
        (((center * scale) - span / 2.0).round() + span / 2.0) / scale
    };
    let mark_span = match look.mark {
        Mark::Dot => 2.0 * DOT_RADIUS,
        Mark::Square => 2.0 * SQUARE_HALF,
        Mark::Sparkle => 2.0 * SPARKLE_RADIUS,
    };
    let (mark_x, mark_y) = (snap(PAD_X + radius, mark_span), snap(cy, mark_span));
    let pulse = 0.5 + 0.5 * (t * 4.0).cos();
    // While waiting, the mark twinkles: its size swings between 70 and 100 % at 1.5 Hz.
    let twinkle = if look.live { 1.0 } else { 0.85 + 0.15 * (t * 1.5 * std::f32::consts::TAU).cos() };

    // While waiting, low dim bars with one bright crest running through them (and on, off the
    // ends, before it comes round again): unlike live levels even in a still frame.
    let crest = (t * 14.0) % (BARS as f32 + 6.0) - 3.0;
    let crest_at = |i: usize| (-((i as f32 - crest) / 1.4).powi(2)).exp();
    let heights: [f32; BARS] = std::array::from_fn(|i| {
        let level = if look.live {
            bars.get(i).copied().unwrap_or(0.0)
        } else {
            let swell = 0.5 + 0.5 * (t * 6.5 - i as f32 * 0.6).sin();
            0.12 + 0.23 * (0.35 * swell + 0.65 * crest_at(i))
        };
        BAR_MIN + level.clamp(0.0, 1.0) * (BAR_MAX - BAR_MIN)
    });
    let bar_alpha: [f32; BARS] = std::array::from_fn(|i| {
        if look.live {
            // Live bars fade towards the oldest (left), so the newest reads as the present.
            0.5 + 0.5 * (i + 1) as f32 / BARS as f32
        } else {
            0.55 + 0.45 * crest_at(i)
        }
    });
    // Bars on whole physical pixels at any scale, evenly spaced from the first bar's left edge
    // (the right padding takes the rounding): width, pitch and the first left edge in physical
    // px, then each bar's (centre, half width) in logical px.
    let bar_px = (2.0 * BAR_HALF_WIDTH * scale).round().max(1.0);
    let pitch_px = (BAR_PITCH * scale).round();
    let first_left = ((PAD_X + FIRST_BAR - BAR_HALF_WIDTH) * scale).round();
    let bar_geometry: [(f32, f32); BARS] = std::array::from_fn(|i| {
        ((first_left + i as f32 * pitch_px + bar_px / 2.0) / scale, bar_px / 2.0 / scale)
    });
    // Each bar owns the slot from half a gap before it to half a gap after it.
    let slots_left = first_left - (pitch_px - bar_px) / 2.0;

    for py in 0..height {
        let y = (py as f32 + 0.5) / scale;
        let shade = ((y - PAD_TOP) / PILL_HEIGHT).clamp(0.0, 1.0);
        let (fill, rim) =
            (mix(rgb(FILL_TOP), rgb(FILL_BOTTOM), shade), mix(rgb(RIM_TOP), rgb(RIM_BOTTOM), shade));
        for px in 0..width {
            // Pixel centre in logical units; coverage from the distance in physical pixels.
            let x = (px as f32 + 0.5) / scale;
            let cover = |distance: f32| (0.5 - distance * scale).clamp(0.0, 1.0);
            let mut pixel = [0.0f32; 4];

            let dx2 = columns[px as usize];
            let pill = capsule(dx2, y, 0.0);
            if pill >= SHADOW_REACH {
                continue; // transparent
            }
            if pill > -1.0 {
                over(&mut pixel, SHADOW, shadow(capsule(dx2, y, 3.0), capsule(dx2, y, 1.0)));
            }
            if pill < 0.5 {
                // One pixel in: the fill (the capsule inset by 1 is 1 nearer).
                let inside = cover(pill + 1.0);
                if inside >= 1.0 {
                    pixel = [fill[0], fill[1], fill[2], 1.0];
                } else {
                    over(&mut pixel, rim, cover(pill));
                    over(&mut pixel, fill, inside);
                }
                if inside > 0.0 {
                    draw_mark(&mut pixel, &look, (x - mark_x, y - mark_y), pulse, twinkle, &cover);

                    let slot = ((px as f32 + 0.5 - slots_left) / pitch_px).floor();
                    if slot >= 0.0 && (slot as usize) < BARS && (y - cy).abs() < BAR_MAX / 2.0 + 1.0 {
                        let i = slot as usize;
                        let (bar_x, half_width) = bar_geometry[i];
                        let half = (half_width, heights[i] / 2.0);
                        let bar = rounded_rect(x, y, (bar_x, cy), half, half_width);
                        over(&mut pixel, look.bars, bar_alpha[i] * cover(bar));
                    }
                }
            }

            let [r, g, b, a] = pixel;
            let at = ((py * width + px) * 4) as usize;
            out[at..at + 4].copy_from_slice(&[
                b.round() as u8,
                g.round() as u8,
                r.round() as u8,
                (a * 255.0).round() as u8,
            ]);
        }
    }
    (width, height, out)
}

/// The mark at `(dx, dy)` from its centre, with a breathing glow while the microphone is live.
fn draw_mark(
    pixel: &mut [f32; 4],
    look: &Look,
    (dx, dy): (f32, f32),
    pulse: f32,
    twinkle: f32,
    cover: &impl Fn(f32) -> f32,
) {
    const REACH: f32 = 13.0;
    if dx.abs() > REACH || dy.abs() > REACH {
        return;
    }
    let from_center = (dx * dx + dy * dy).sqrt();
    let distance = match look.mark {
        Mark::Dot => from_center - DOT_RADIUS,
        Mark::Square => rounded_rect(dx, dy, (0.0, 0.0), (SQUARE_HALF, SQUARE_HALF), 2.0),
        Mark::Sparkle => twinkle * sparkle(dx / twinkle, dy / twinkle, SPARKLE_RADIUS) - 0.3,
    };
    if look.live && distance > 0.0 {
        // Round whatever the mark, gone well inside the reach; softer behind the sparkle,
        // whose thin points it would blur.
        let fade = (1.0 - (from_center - 5.0) / 7.0).clamp(0.0, 1.0);
        let strength = if look.mark == Mark::Sparkle { 0.5 } else { 1.0 };
        over(pixel, look.accent, strength * (0.1 + 0.22 * pulse) * fade * fade);
    }
    over(pixel, look.accent, cover(distance));
}

/// How dark the shadow under a shape is, from the distance to the shape moved down by 3 and by 1:
/// a soft shadow below and a tighter one at the edge, so the shape floats.
fn shadow(far: f32, near: f32) -> f32 {
    let soft = |d: f32, blur: f32| {
        let t = ((d + 0.25 * blur) / blur).clamp(0.0, 1.0);
        (1.0 - t) * (1.0 - t)
    };
    (0.32 * soft(far, 9.0) + 0.2 * soft(near, 2.0)).min(1.0)
}

/// Signed distance from (x, y) to a rounded rectangle; negative inside.
fn rounded_rect(x: f32, y: f32, center: (f32, f32), half: (f32, f32), radius: f32) -> f32 {
    let qx = (x - center.0).abs() - (half.0 - radius);
    let qy = (y - center.1).abs() - (half.1 - radius);
    (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - radius
}

/// Composites `color` at `alpha` over a premultiplied pixel (colour 0–255, alpha 0–1).
fn over(pixel: &mut [f32; 4], color: [f32; 3], alpha: f32) {
    if alpha <= 0.0 {
        return;
    }
    for c in 0..3 {
        pixel[c] = color[c] * alpha + pixel[c] * (1.0 - alpha);
    }
    pixel[3] = alpha + pixel[3] * (1.0 - alpha);
}

const fn rgb([r, g, b]: [u8; 3]) -> [f32; 3] {
    [r as f32, g as f32, b as f32]
}

fn mix(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    std::array::from_fn(|c| a[c] + (b[c] - a[c]) * t)
}

/// A phase by style (`Phase::Listening` and the like), for tests and previews.
#[cfg(test)]
type PhaseOf = fn(Style) -> Phase;

#[cfg(test)]
mod preview;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notice::Tone;

    const ALL: [Phase; 8] = [
        Phase::Hidden,
        Phase::Listening(Style::Plain),
        Phase::Listening(Style::Polish),
        Phase::HandsFree(Style::Plain),
        Phase::HandsFree(Style::Polish),
        Phase::Transcribing(Style::Plain),
        Phase::Transcribing(Style::Polish),
        Phase::Notice,
    ];
    const SHOWN: [(PhaseOf, &str); 3] =
        [(Phase::Listening, "listening"), (Phase::HandsFree, "hands-free"), (Phase::Transcribing, "waiting")];

    type Frame = (u32, u32, Vec<u8>);

    fn alpha_at(frame: &Frame, x: u32, y: u32) -> u8 {
        frame.2[((y * frame.0 + x) * 4 + 3) as usize]
    }

    fn frame(phase: Phase) -> Frame {
        render_pill(phase, &[0.3; BARS], Duration::from_millis(500), 1.0)
    }

    #[test]
    fn levels_follow_loudness() {
        assert_eq!(level(0.0), 0.0);
        assert!(level(0.001) < 0.1, "quiet room");
        assert!((0.4..=0.95).contains(&level(0.05)), "speech");
        assert_eq!(level(1.0), 1.0);

        let mut meter = Meter::default();
        meter.feed(&[0.0; 480]);
        meter.tick();
        meter.feed(&[0.001; 480]);
        meter.feed(&vec![0.1; 480]);
        meter.tick();
        let bars = meter.bars();
        assert_eq!(bars.len(), BARS);
        assert_eq!(bars[BARS - 2], 0.0);
        let loud = level(0.1);
        assert!((bars[BARS - 1] - loud * ATTACK).abs() < 1e-4, "follows the loudest chunk of the frame");
        meter.tick(); // a new bar
        let after = *meter.bars().last().unwrap();
        assert!(after > 0.0 && after < loud * ATTACK, "eases down instead of dropping: {after}");
        assert!((meter.bars()[BARS - 2] - loud * ATTACK).abs() < 1e-4, "moved along");
        for _ in 0..30 {
            meter.tick();
        }
        assert!(*meter.bars().last().unwrap() < 0.01, "silent again within a second");
    }

    #[test]
    fn meter_smooths_flicker() {
        // Alternating loud and quiet frames: the bars swing far less than the input.
        let mut meter = Meter::default();
        for frame in 0..40 {
            meter.feed(&[if frame % 2 == 0 { 0.1 } else { 0.0 }; 480]);
            meter.tick();
        }
        let bars = meter.bars();
        let swing = bars.windows(2).map(|w| (w[0] - w[1]).abs()).fold(0.0, f32::max);
        assert!(swing < 0.5 * level(0.1), "swing {swing}");
    }

    #[test]
    fn frames_scale_and_have_rounded_corners() {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let frame = render_pill(Phase::Listening(Style::Plain), &[0.5; BARS], Duration::ZERO, scale);
            let (w, h, pixels) = &frame;
            assert_eq!(
                (*w, *h),
                ((PILL_FRAME_WIDTH * scale).round() as u32, (PILL_FRAME_HEIGHT * scale).round() as u32)
            );
            assert_eq!(pixels.len() as u32, w * h * 4);
            assert_eq!(alpha_at(&frame, 0, 0), 0, "corner is transparent");
            let pill_corner = (((PAD_X + 1.0) * scale) as u32, ((PAD_TOP + 1.0) * scale) as u32);
            assert!(alpha_at(&frame, pill_corner.0, pill_corner.1) < 40, "pill corner is round");
            let center_y = ((PAD_TOP + PILL_HEIGHT / 2.0) * scale) as u32;
            assert!(alpha_at(&frame, w / 2, center_y) > 250, "body is opaque");
            let below = ((PAD_TOP + PILL_HEIGHT + 3.0) * scale) as u32;
            assert!((10..120).contains(&alpha_at(&frame, w / 2, below)), "soft shadow below");
            // Premultiplied: no channel exceeds alpha.
            assert!(pixels.chunks(4).all(|p| p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]));
        }
    }

    #[test]
    fn louder_means_taller_bars() {
        let lit = |level: f32| {
            let (w, h, pixels) =
                render_pill(Phase::Listening(Style::Plain), &[level; BARS], Duration::ZERO, 1.0);
            // Count bright pixels in the bar area.
            let left = (PAD_X + FIRST_BAR - 3.0) as u32;
            (0..h)
                .flat_map(|y| (left..w).map(move |x| (x, y)))
                .filter(|&(x, y)| pixels[((y * w + x) * 4) as usize] > 120)
                .count()
        };
        assert!(lit(0.0) > 0, "silent bars are still visible dots");
        assert!(lit(0.5) > lit(0.0) * 2);
        assert!(lit(1.0) > lit(0.5));
    }

    #[test]
    fn bars_are_evenly_spaced_at_any_scale() {
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            let (w, h, pixels) =
                render_pill(Phase::Listening(Style::Plain), &[1.0; BARS], Duration::ZERO, scale);
            // Along the middle row, from the first bar on: (start, width) of each bright run.
            let y = h / 2;
            let bright = |x: u32| pixels[((y * w + x) * 4) as usize] > 120;
            let from = ((PAD_X + FIRST_BAR - 3.0) * scale) as u32;
            let mut runs: Vec<(u32, u32)> = Vec::new();
            for x in from..w {
                match runs.last_mut() {
                    Some((start, width)) if bright(x) && *start + *width == x => *width += 1,
                    _ if bright(x) => runs.push((x, 1)),
                    _ => {}
                }
            }
            assert_eq!(runs.len(), BARS, "at {scale}x: {runs:?}");
            let pitches: Vec<u32> = runs.windows(2).map(|r| r[1].0 - r[0].0).collect();
            assert!(pitches.iter().all(|&p| p == pitches[0]), "at {scale}x: {pitches:?}");
            assert!(runs.iter().all(|r| r.1 == runs[0].1), "at {scale}x: {runs:?}");
        }
    }

    #[test]
    fn phases_look_different() {
        // A whole frame with a caption, which is all there is to a message.
        let frames = ALL.map(|phase| captioned_in(phase, "Ready", None, 1.0));
        for (i, a) in ALL.iter().enumerate() {
            for (j, b) in ALL.iter().enumerate().skip(i + 1) {
                assert_ne!(frames[i].2, frames[j].2, "{a:?} vs {b:?}");
            }
        }
        assert!(frame(Phase::Hidden).2.iter().all(|&c| c == 0), "hidden draws nothing");
    }

    /// Mean colour of the strongly coloured pixels around the mark.
    fn mark_color(frame: &Frame) -> [f32; 3] {
        let (w, _, pixels) = frame;
        let (mx, my) = ((PAD_X + PILL_HEIGHT / 2.0) as u32, (PAD_TOP + PILL_HEIGHT / 2.0) as u32);
        let mut sum = [0.0; 3];
        let mut n = 0.0;
        for y in my - 8..my + 8 {
            for x in mx - 8..mx + 8 {
                let p = &pixels[((y * w + x) * 4) as usize..][..3];
                let (b, g, r) = (p[0] as f32, p[1] as f32, p[2] as f32);
                if r.max(g).max(b) - r.min(g).min(b) > 60.0 {
                    sum = [sum[0] + r, sum[1] + g, sum[2] + b];
                    n += 1.0;
                }
            }
        }
        assert!(n > 20.0, "the mark is drawn");
        sum.map(|c| c / n)
    }

    #[test]
    fn polish_is_violet_in_every_phase() {
        for (phase, name) in SHOWN {
            let (plain, polish) = (frame(phase(Style::Plain)), frame(phase(Style::Polish)));
            assert_ne!(plain.2, polish.2, "{name}: plain and polish differ");
            let [r, g, b] = mark_color(&polish);
            assert!(b > r && r > g && b > 1.5 * g, "{name}: polish mark is violet: {r} {g} {b}");
            let [r, g, b] = mark_color(&plain);
            assert!(r > b && r > g, "{name}: plain mark is red or amber: {r} {g} {b}");
        }
    }

    /// The frame with `text` as its caption, shown long enough to have faded in.
    fn captioned(text: &str, scale: f32) -> Frame {
        captioned_in(Phase::Listening(Style::Plain), text, None, scale)
    }

    fn captioned_in(phase: Phase, text: &str, tone: Option<Tone>, scale: f32) -> Frame {
        let start = Instant::now();
        let mut caption = Caption::default();
        caption.set(text, tone, start);
        let now = start + Duration::from_secs(1);
        Renderer::default().render(phase, &[0.3; BARS], ELAPSED, scale, &caption, now)
    }

    const ELAPSED: Duration = Duration::from_millis(500);

    /// Rows of the frame (above the pill) with anything drawn in them.
    fn caption_rows(frame: &Frame, scale: f32) -> Vec<u32> {
        let pill_top = frame.1 - (PILL_FRAME_HEIGHT * scale).round() as u32;
        (0..pill_top).filter(|&y| (0..frame.0).any(|x| alpha_at(frame, x, y) > 0)).collect()
    }

    #[test]
    fn the_pill_sits_at_the_bottom_centre_of_the_frame() {
        for scale in [1.0, 1.5, 2.0] {
            let frame = captioned("", scale);
            assert_eq!((frame.0, frame.1), ((WIDTH * scale).round() as u32, (HEIGHT * scale).round() as u32));
            let pill = render_pill(Phase::Listening(Style::Plain), &[0.3; BARS], ELAPSED, scale);
            let (left, top) = ((frame.0 - pill.0) / 2, frame.1 - pill.1);
            for y in 0..pill.1 {
                for x in 0..pill.0 {
                    let from = ((y * pill.0 + x) * 4) as usize;
                    let to = (((top + y) * frame.0 + left + x) * 4) as usize;
                    assert_eq!(pill.2[from..from + 4], frame.2[to..to + 4], "at {scale}x");
                }
            }
            assert!(caption_rows(&frame, scale).is_empty(), "no caption, nothing above the pill");
        }
        let hidden =
            Renderer::default().render(Phase::Hidden, &[], ELAPSED, 1.0, &Caption::default(), Instant::now());
        assert!(hidden.2.iter().all(|&c| c == 0));
    }

    #[test]
    fn the_caption_shows_above_the_pill_and_grows_to_two_lines() {
        for scale in [1.0, 2.0] {
            let short = captioned("And so, my fellow Americans", scale);
            let rows = caption_rows(&short, scale);
            assert!(!rows.is_empty(), "at {scale}x");
            let width = |frame: &Frame| {
                let row = rows[rows.len() / 2];
                (0..frame.0).filter(|&x| alpha_at(frame, x, row) > 250).count() as f32 / scale
            };
            let one_line = width(&short);
            assert!((60.0..caption::MAX_WIDTH / 1.5).contains(&one_line), "fits short text: {one_line}");
            // Opaque bubble with light text on it.
            let row = rows[rows.len() / 2];
            let bright = (0..short.0).filter(|&x| short.2[((row * short.0 + x) * 4) as usize] > 200).count();
            assert!(bright > 0, "text is drawn at {scale}x");

            let long =
                "ask not what your country can do for you, ask what you can do for your country. ".repeat(4);
            let long = captioned(&long, scale);
            let long_rows = caption_rows(&long, scale);
            assert!(width(&long) > caption::MAX_WIDTH * 0.9, "wide as it gets: {}", width(&long));
            assert!(long_rows.len() as f32 > rows.len() as f32 * 1.3, "two lines");
            assert_eq!(
                long_rows.first(),
                caption_rows(&captioned(&"word ".repeat(400), scale), scale).first(),
                "never more than two lines"
            );
            // A frame is a fixed size whatever the caption.
            assert_eq!((long.0, long.1), (short.0, short.1));
        }
    }

    #[test]
    fn a_message_is_a_bubble_in_the_pills_place() {
        let rows = |frame: &Frame| {
            let drawn = |&y: &u32| (0..frame.0).any(|x| alpha_at(frame, x, y) == 255);
            let all: Vec<u32> = (0..frame.1).filter(drawn).collect();
            (all[0], all[all.len() - 1])
        };
        for scale in [1.0, 1.5, 2.0] {
            let message = |text: &str| captioned_in(Phase::Notice, text, Some(Tone::Problem), scale);
            let short = message("Ready. Hold Ctrl+Win and speak.");
            let pill = captioned("", scale);
            assert_eq!((short.0, short.1), (pill.0, pill.1), "the frame has the same size");
            assert!(rows(&short).1.abs_diff(rows(&pill).1) <= 1, "its bottom is where the pill's is");

            // A long one gets more lines, from the first word on, and stays inside the frame.
            let long = message(&"Много дълго съобщение за проблем с микрофона. ".repeat(20));
            assert!(rows(&long).0 > 0 && rows(&long).0 < rows(&short).0, "taller");
            let edge = |frame: &Frame| {
                (0..frame.1).any(|y| alpha_at(frame, 0, y) > 60 || alpha_at(frame, frame.0 - 1, y) > 60)
            };
            assert!(!edge(&long));

            // A warning about the recording is told from its words by the dot.
            let recording = |tone| captioned_in(Phase::Listening(Style::Plain), "No sound", tone, scale).2;
            assert_ne!(recording(None), recording(Some(Tone::Problem)));
            assert_ne!(recording(Some(Tone::Info)), recording(Some(Tone::Problem)));
        }
    }

    #[test]
    fn new_words_and_the_bubble_fade_in() {
        let start = Instant::now();
        let at = |caption: &Caption, ms| {
            let now = start + Duration::from_millis(ms);
            Renderer::default().render(
                Phase::Listening(Style::Plain),
                &[0.3; BARS],
                ELAPSED,
                1.0,
                caption,
                now,
            )
        };
        let opacity = |frame: &Frame| frame.2.chunks(4).map(|p| u64::from(p[3])).sum::<u64>();
        // Light, fully opaque pixels: the text.
        let text = |frame: &Frame| frame.2.chunks(4).filter(|p| p[2] > 200 && p[3] == 255).count();

        let mut caption = Caption::default();
        caption.set("hello", None, start);
        assert!(opacity(&at(&caption, 50)) < opacity(&at(&caption, 1000)), "the bubble fades in");
        let before = text(&at(&caption, 1000));
        caption.set("hello world", None, start + Duration::from_millis(1000));
        let (fresh, settled) = (text(&at(&caption, 1000)), text(&at(&caption, 2000)));
        assert!(fresh < settled, "the new word fades in: {fresh} {settled}");
        assert!(fresh + 5 >= before, "the old one stays: {before} {fresh}");
    }

    #[test]
    fn phase_codes_round_trip() {
        for phase in ALL {
            assert_eq!(Phase::from_code(phase.code()), phase);
        }
        assert_eq!(Phase::from_code(99), Phase::Hidden);
    }

    #[test]
    fn short_fresh_waits_keep_showing_the_recording() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut timeline = Timeline::new(start);
        let mut set = |phase, fresh, ms| timeline.set(phase, fresh, at(ms));
        assert_eq!(set(Phase::Listening(Style::Plain), false, 0), Some(Phase::Hidden));
        assert_eq!(set(Phase::Listening(Style::Plain), false, 10), None);
        // A longer hotkey switched the recording to a polished prompt.
        set(Phase::Listening(Style::Polish), false, 100);
        set(Phase::Transcribing(Style::Polish), true, 1000);
        assert_eq!(timeline.drawn(at(1100)), Phase::Listening(Style::Polish), "no flicker");
        assert_eq!(timeline.drawn(at(1200)), Phase::Transcribing(Style::Polish));
        // The next queued dictation is plain: still the same wait, no step back.
        timeline.set(Phase::Transcribing(Style::Plain), false, at(1300));
        assert_eq!(timeline.drawn(at(1310)), Phase::Transcribing(Style::Plain));
        assert_eq!(timeline.shown_for(at(1300)), Duration::from_millis(1300));
        timeline.set(Phase::Hidden, false, at(1400));
        assert_eq!(timeline.drawn(at(1500)), Phase::Hidden);
        timeline.set(Phase::HandsFree(Style::Plain), false, at(2000));
        assert_eq!(timeline.shown_for(at(2000)), Duration::ZERO, "restarts when shown again");
        timeline.set(Phase::Notice, false, at(2500));
        timeline.set(Phase::Listening(Style::Plain), false, at(3000));
        assert_eq!(timeline.shown_for(at(3000)), Duration::ZERO, "a message isn't a dictation");
    }

    #[test]
    fn an_earlier_dictations_wait_shows_at_once() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut timeline = Timeline::new(start);
        timeline.set(Phase::Listening(Style::Plain), false, at(0));
        timeline.set(Phase::Transcribing(Style::Plain), true, at(1000));
        // Dictation B starts while A's text is awaited and is cancelled: A's wait is no fresh
        // one, and the cancelled recording must not linger.
        timeline.set(Phase::HandsFree(Style::Polish), false, at(2000));
        timeline.set(Phase::Transcribing(Style::Plain), false, at(3000));
        assert_eq!(timeline.drawn(at(3010)), Phase::Transcribing(Style::Plain));
    }
}
