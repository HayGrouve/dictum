//! The live caption above the pill: what has been recognised so far, in a bubble of the pill's
//! material, its last [`LINES`] lines. Text that is new (or changed) since the last update fades
//! in, and the bubble fades in when it first appears.
//!
//! Messages use the same bubble with a coloured dot in front, which tells them from dictated words,
//! and show their first [`MESSAGE_LINES`] lines instead: what a message is about comes first.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use fontdue::{Font, FontSettings, Metrics};

use super::{
    DOT_RADIUS, FILL_BOTTOM, FILL_TOP, RIM_BOTTOM, RIM_TOP, SHADOW, SHADOW_REACH, WHITE, mix, over, rgb,
    rounded_rect, shadow,
};

use crate::notice::Tone;
use crate::ui::{AMBER, BLUE};

/// Inter Medium (SIL Open Font License; see THIRD_PARTY_NOTICES.md): Latin, Greek and Cyrillic,
/// so every language the speech model knows.
const FONT: &[u8] = include_bytes!("../../assets/Inter-Medium.ttf");

/// The bubble at its widest, in logical pixels (96 DPI), padding included.
pub const MAX_WIDTH: f32 = 520.0;
/// The bubble at its tallest.
pub const MAX_HEIGHT: f32 = 2.0 * PAD_Y + LINES as f32 * LINE_HEIGHT;
/// Between the bubble and the pill.
pub const GAP: f32 = 8.0;
pub const LINES: usize = 2;
/// These fit in the frame where the pill is gone; above the pill there is room for [`LINES`].
const MESSAGE_LINES: usize = 3;
/// From the bubble's padding to a message's text: the dot and a gap.
const DOT_INDENT: f32 = 2.0 * DOT_RADIUS + 9.0;
const PAD_X: f32 = 14.0;
const PAD_Y: f32 = 8.0;
const FONT_SIZE: f32 = 14.0;
const LINE_HEIGHT: f32 = 20.0;
const RADIUS: f32 = 12.0;
/// The top line when earlier lines are hidden: dimmed, so it reads as the middle of something.
const CUT_LINE_ALPHA: f32 = 0.5;
const FADE_IN: Duration = Duration::from_millis(200);
const APPEAR: Duration = Duration::from_millis(150);

/// What the caption says, shared between whoever updates it and the indicator that draws it.
#[derive(Debug, Default, Clone)]
pub struct Caption {
    text: String,
    /// It is a message of this tone, not what was dictated.
    tone: Option<Tone>,
    /// Bytes at the start of `text` that were already shown before its last change.
    kept: usize,
    changed: Option<Instant>,
    /// When the caption last went from empty to showing something.
    appeared: Option<Instant>,
}

impl Caption {
    /// Shows `text` (nothing if empty) from `now` on: the dictation so far, or a message of the
    /// given tone.
    pub fn set(&mut self, text: &str, tone: Option<Tone>, now: Instant) {
        self.tone = tone;
        if text == self.text {
            return;
        }
        if self.text.is_empty() {
            self.appeared = Some(now);
            self.kept = 0;
        } else {
            self.kept = common_prefix(&self.text, text);
        }
        self.text = text.to_owned();
        self.changed = Some(now);
    }

    /// How far the bubble has faded in (0–1).
    fn appear(&self, now: Instant) -> f32 {
        progress(self.appeared, APPEAR, now)
    }

    /// How far the new text has faded in (0–1).
    fn fade(&self, now: Instant) -> f32 {
        progress(self.changed, FADE_IN, now)
    }
}

/// Bytes the two strings share at their start, ending on a character boundary.
fn common_prefix(a: &str, b: &str) -> usize {
    a.char_indices().zip(b.chars()).find(|((_, x), y)| x != y).map_or(a.len().min(b.len()), |((i, _), _)| i)
}

/// Eased 0–1 progress of a transition that started at `since` and takes `takes`.
fn progress(since: Option<Instant>, takes: Duration, now: Instant) -> f32 {
    let Some(since) = since else { return 1.0 };
    let t = (now.saturating_duration_since(since).as_secs_f32() / takes.as_secs_f32()).clamp(0.0, 1.0);
    1.0 - (1.0 - t) * (1.0 - t)
}

/// A character placed on a line: its pen position (physical px from the line's start) and where
/// it is in the text.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Placed {
    ch: char,
    x: f32,
    byte: usize,
}

#[derive(Debug, Default, Clone, PartialEq)]
struct Line {
    glyphs: Vec<Placed>,
    width: f32,
}

impl Line {
    /// Marks the line as cut short, making room for the `ellipsis` (that wide) if need be.
    fn end_with_ellipsis(&mut self, max_width: f32, ellipsis: f32) {
        while self.width + ellipsis > max_width
            && let Some(last) = self.glyphs.pop()
        {
            self.width = last.x;
        }
        let byte = self.glyphs.last().map_or(0, |g| g.byte);
        self.glyphs.push(Placed { ch: '…', x: self.width, byte });
        self.width += ellipsis;
    }
}

/// Breaks `text` into lines at most `max_width` wide: at spaces, at line breaks, and inside a word
/// too long for a line of its own. `advance` is how far a character moves the pen, `kern` the
/// adjustment between two neighbours.
fn wrap(
    text: &str,
    max_width: f32,
    advance: &mut impl FnMut(char) -> f32,
    kern: &mut impl FnMut(char, char) -> f32,
) -> Vec<Line> {
    let space = advance(' ');
    let mut lines = Vec::new();
    let mut line = Line::default();
    let mut word: Vec<(char, usize)> = Vec::new();

    // Puts the word on the line, or on the next one if it doesn't fit.
    let mut place_word = |word: &mut Vec<(char, usize)>, line: &mut Line, lines: &mut Vec<Line>| {
        if word.is_empty() {
            return;
        }
        let mut glyphs = Vec::with_capacity(word.len());
        let mut x = 0.0;
        let mut prev = None;
        for &(ch, byte) in word.iter() {
            if let Some(prev) = prev {
                x += kern(prev, ch);
            }
            glyphs.push(Placed { ch, x, byte });
            x += advance(ch);
            prev = Some(ch);
        }
        word.clear();
        if !line.glyphs.is_empty() && line.width + space + x > max_width {
            lines.push(std::mem::take(line));
        }
        // Added to the word's own positions to put it on the line.
        let mut offset = if line.glyphs.is_empty() { 0.0 } else { line.width + space };
        for (i, glyph) in glyphs.iter().enumerate() {
            let right = glyphs.get(i + 1).map_or(x, |next| next.x);
            // A word longer than a line goes on over as many lines as it takes.
            if offset + right > max_width && !line.glyphs.is_empty() {
                lines.push(std::mem::take(line));
                offset = -glyph.x;
            }
            line.glyphs.push(Placed { x: glyph.x + offset, ..*glyph });
            line.width = offset + right;
        }
    };

    for (byte, ch) in text.char_indices() {
        match ch {
            '\n' => {
                place_word(&mut word, &mut line, &mut lines);
                lines.push(std::mem::take(&mut line));
            }
            ch if ch.is_whitespace() => place_word(&mut word, &mut line, &mut lines),
            ch => word.push((ch, byte)),
        }
    }
    place_word(&mut word, &mut line, &mut lines);
    if !line.glyphs.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}

struct Glyph {
    metrics: Metrics,
    coverage: Vec<u8>,
}

/// The caption drawn once for its text and scale: the bubble (premultiplied, colour 0–255 and
/// alpha 0–1) and the text's coverage, split into what was shown before and what is new, over
/// the rectangle `(x, y, width, height)` of the frame (physical pixels).
struct Layer {
    key: Key,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    bubble: Vec<[f32; 4]>,
    old: Vec<u8>,
    new: Vec<u8>,
    /// The layer as drawn once everything has faded in (BGRA), the same every frame after that.
    settled: Option<Vec<u8>>,
}

/// Draws captions; keeps the font, its glyphs and the last caption drawn.
pub struct Captions {
    font: Option<Font>,
    /// Glyphs at `px`.
    glyphs: HashMap<char, Glyph>,
    px: f32,
    layer: Option<Layer>,
}

impl Default for Captions {
    fn default() -> Self {
        let font = Font::from_bytes(FONT, FontSettings::default())
            .map_err(|e| log::error!("cannot load the caption font: {e}"))
            .ok();
        Self { font, glyphs: HashMap::new(), px: 0.0, layer: None }
    }
}

/// What a [`Layer`] depends on: the text, how much of it is not new, its tone, the scale (as
/// bits) and where it goes.
type Key = (String, usize, Option<Tone>, u32, u32);

/// Where the bubble goes in a frame of `frame` physical pixels: centred on `center_x` (physical)
/// with its bottom at `bottom` (logical).
#[derive(Debug, Clone, Copy)]
pub struct Anchor {
    pub frame: (u32, u32),
    pub center_x: f32,
    pub bottom: f32,
    pub scale: f32,
}

fn key(caption: &Caption, anchor: Anchor) -> Key {
    (caption.text.clone(), caption.kept, caption.tone, anchor.scale.to_bits(), anchor.bottom.to_bits())
}

impl Captions {
    /// Draws `caption` into `out` (premultiplied BGRA, `anchor.frame` sized, transparent where
    /// the caption goes) at `now`.
    pub fn draw(&mut self, out: &mut [u8], caption: &Caption, anchor: Anchor, now: Instant) {
        if caption.text.trim().is_empty() {
            return;
        }
        let key = key(caption, anchor);
        if self.layer.as_ref().is_none_or(|layer| layer.key != key) {
            self.layer = self.build(caption, anchor);
        }
        let Some(layer) = &mut self.layer else { return };
        let (appear, fade) = (caption.appear(now), caption.fade(now));
        if appear < 1.0 || fade < 1.0 {
            return copy(out, &layer.pixels(appear, fade), layer, anchor.frame.0);
        }
        if layer.settled.is_none() {
            layer.settled = Some(layer.pixels(1.0, 1.0));
        }
        if let Some(pixels) = &layer.settled {
            copy(out, pixels, layer, anchor.frame.0);
        }
    }

    fn build(&mut self, caption: &Caption, anchor: Anchor) -> Option<Layer> {
        let Caption { text, kept, tone, .. } = caption;
        let dot = tone.map(|tone| if tone == Tone::Problem { AMBER } else { BLUE });
        let scale = anchor.scale;
        let px = FONT_SIZE * scale;
        let font = self.font.as_ref()?;
        if self.px != px {
            self.glyphs.clear();
            self.px = px;
        }
        let indent = if dot.is_some() { DOT_INDENT } else { 0.0 };
        let max_width = ((MAX_WIDTH - 2.0 * PAD_X - indent) * scale).floor();
        let mut lines = wrap(text, max_width, &mut |ch| font.metrics(ch, px).advance_width, &mut |a, b| {
            font.horizontal_kern(a, b, px).unwrap_or(0.0)
        });
        let room = ((anchor.bottom - SHADOW_REACH / 2.0 - 2.0 * PAD_Y) / LINE_HEIGHT) as usize;
        let max_lines = if dot.is_some() { room.clamp(1, MESSAGE_LINES) } else { LINES };
        let cut = lines.len() > max_lines;
        if dot.is_none() {
            lines.drain(..lines.len().saturating_sub(max_lines));
        } else if cut {
            lines.truncate(max_lines);
            if let Some(line) = lines.last_mut() {
                line.end_with_ellipsis(max_width, font.metrics('…', px).advance_width);
            }
        }
        let dims_first_line = cut && dot.is_none();
        let text_width = lines.iter().map(|l| l.width).fold(0.0, f32::max).ceil();

        // The bubble, on whole physical pixels.
        let (frame_w, frame_h) = anchor.frame;
        let bubble_w = (text_width + (2.0 * PAD_X + indent) * scale).round();
        let bubble_h = ((2.0 * PAD_Y + lines.len() as f32 * LINE_HEIGHT) * scale).round();
        let bottom = (anchor.bottom * scale).round();
        let (left, top) = ((anchor.center_x - bubble_w / 2.0).round(), bottom - bubble_h);
        // In logical pixels, as the pill is drawn.
        let center = ((left + bubble_w / 2.0) / scale, (top + bubble_h / 2.0) / scale);
        let half = (bubble_w / 2.0 / scale, bubble_h / 2.0 / scale);

        // The layer: the bubble and its shadow, inside the frame.
        let reach = (SHADOW_REACH * scale).ceil();
        let x0 = (left - reach).max(0.0) as u32;
        let y0 = (top - reach).max(0.0) as u32;
        let x1 = ((left + bubble_w + reach) as u32).min(frame_w);
        let y1 = ((bottom + reach + 3.0 * scale) as u32).min(frame_h);
        let (width, height) = (x1.saturating_sub(x0), y1.saturating_sub(y0));
        let mut bubble = vec![[0.0f32; 4]; (width * height) as usize];
        let cover = |distance: f32| (0.5 - distance * scale).clamp(0.0, 1.0);
        // Beside the first line.
        let dot_at = (left / scale + PAD_X + DOT_RADIUS, top / scale + PAD_Y + LINE_HEIGHT / 2.0);
        for row in 0..height {
            let y = ((y0 + row) as f32 + 0.5) / scale;
            let shade = ((y * scale - top) / bubble_h).clamp(0.0, 1.0);
            let (fill, rim) =
                (mix(rgb(FILL_TOP), rgb(FILL_BOTTOM), shade), mix(rgb(RIM_TOP), rgb(RIM_BOTTOM), shade));
            for col in 0..width {
                let x = ((x0 + col) as f32 + 0.5) / scale;
                let shape = |dy: f32| rounded_rect(x, y - dy, center, half, RADIUS);
                let d = shape(0.0);
                if d >= SHADOW_REACH {
                    continue;
                }
                let pixel = &mut bubble[(row * width + col) as usize];
                if d > -1.0 {
                    over(pixel, SHADOW, shadow(shape(3.0), shape(1.0)));
                }
                if d < 0.5 {
                    let inside = cover(d + 1.0);
                    if inside >= 1.0 {
                        *pixel = [fill[0], fill[1], fill[2], 1.0];
                    } else {
                        over(pixel, rim, cover(d));
                        over(pixel, fill, inside);
                    }
                    if let Some(color) = dot {
                        let from_dot = ((x - dot_at.0).powi(2) + (y - dot_at.1).powi(2)).sqrt();
                        over(pixel, rgb(color), cover(from_dot - DOT_RADIUS));
                    }
                }
            }
        }

        // The text, left-aligned, each line's baseline centred in its line height.
        let metrics = font.horizontal_line_metrics(px)?;
        let line_height = LINE_HEIGHT * scale;
        let text_left = left + ((PAD_X + indent) * scale).round();
        let mut old = vec![0u8; bubble.len()];
        let mut new = vec![0u8; bubble.len()];
        for (n, line) in lines.iter().enumerate() {
            let line_top = top + PAD_Y * scale + n as f32 * line_height;
            let baseline =
                (line_top + (line_height - (metrics.ascent - metrics.descent)) / 2.0 + metrics.ascent)
                    .round();
            let alpha = if dims_first_line && n == 0 { CUT_LINE_ALPHA } else { 1.0 };
            for placed in &line.glyphs {
                let glyph = self.glyphs.entry(placed.ch).or_insert_with(|| {
                    let (metrics, coverage) = font.rasterize(placed.ch, px);
                    Glyph { metrics, coverage }
                });
                let m = glyph.metrics;
                let gx = (text_left + placed.x).round() as i64 + i64::from(m.xmin);
                let gy = baseline as i64 - i64::from(m.ymin) - m.height as i64;
                let target = if placed.byte < *kept { &mut old } else { &mut new };
                for r in 0..m.height {
                    for c in 0..m.width {
                        let (fx, fy) = (gx + c as i64 - i64::from(x0), gy + r as i64 - i64::from(y0));
                        if fx < 0 || fy < 0 || fx >= i64::from(width) || fy >= i64::from(height) {
                            continue;
                        }
                        let coverage = (f32::from(glyph.coverage[r * m.width + c]) * alpha).round() as u8;
                        let at = (fy as u32 * width + fx as u32) as usize;
                        target[at] = target[at].saturating_add(coverage);
                    }
                }
            }
        }
        let key = key(caption, anchor);
        Some(Layer { key, x: x0, y: y0, width, height, bubble, old, new, settled: None })
    }
}

impl Layer {
    /// The layer as premultiplied BGRA: the bubble `appear`ed, the new text `fade`d in.
    fn pixels(&self, appear: f32, fade: f32) -> Vec<u8> {
        let white = rgb(WHITE);
        let mut out = vec![0; self.bubble.len() * 4];
        for (i, &bubble) in self.bubble.iter().enumerate() {
            let mut pixel = bubble;
            if pixel[3] <= 0.0 {
                continue;
            }
            over(&mut pixel, white, f32::from(self.old[i]) / 255.0);
            over(&mut pixel, white, fade * f32::from(self.new[i]) / 255.0);
            let [r, g, b, a] = pixel.map(|c| c * appear);
            out[i * 4..i * 4 + 4].copy_from_slice(&[
                b.round() as u8,
                g.round() as u8,
                r.round() as u8,
                (a * 255.0).round() as u8,
            ]);
        }
        out
    }
}

/// Puts the layer's `pixels` into the frame `out`, `frame_width` physical pixels wide.
fn copy(out: &mut [u8], pixels: &[u8], layer: &Layer, frame_width: u32) {
    let row_bytes = layer.width as usize * 4;
    for row in 0..layer.height {
        let at = (((layer.y + row) * frame_width + layer.x) * 4) as usize;
        let from = row as usize * row_bytes;
        out[at..at + row_bytes].copy_from_slice(&pixels[from..from + row_bytes]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every character 1 wide, no kerning: positions are character counts.
    fn lines(text: &str, max_width: f32) -> Vec<String> {
        wrap(text, max_width, &mut |_| 1.0, &mut |_, _| 0.0)
            .iter()
            .map(|line| {
                let mut out = String::new();
                for placed in &line.glyphs {
                    while (out.chars().count() as f32) < placed.x {
                        out.push(' ');
                    }
                    out.push(placed.ch);
                }
                out
            })
            .collect()
    }

    #[test]
    fn wraps_at_spaces() {
        assert_eq!(lines("the quick brown fox", 10.0), ["the quick", "brown fox"]);
        assert_eq!(lines("the quick brown fox", 100.0), ["the quick brown fox"]);
        assert_eq!(lines("one  two", 100.0), ["one two"], "runs of spaces count once");
        assert_eq!(lines("", 10.0), [""]);
    }

    #[test]
    fn breaks_lines_and_long_words() {
        assert_eq!(lines("first line\nsecond", 100.0), ["first line", "second"]);
        assert_eq!(lines("para\n\nnext", 100.0), ["para", "", "next"]);
        assert_eq!(lines("go supercalifragilistic now", 8.0), ["go", "supercal", "ifragili", "stic now"]);
    }

    #[test]
    fn a_cut_message_ends_with_an_ellipsis() {
        let line = |max: f32| {
            let mut line = wrap("abcdef", 100.0, &mut |_| 1.0, &mut |_, _| 0.0).remove(0);
            line.end_with_ellipsis(max, 1.0);
            assert!(line.width <= max);
            line.glyphs.iter().map(|g| g.ch).collect::<String>()
        };
        assert_eq!(line(10.0), "abcdef…");
        assert_eq!(line(6.0), "abcde…");
    }

    #[test]
    fn widths_and_byte_positions() {
        let wrapped = wrap("ab cd", 100.0, &mut |_| 2.0, &mut |_, _| -0.5);
        assert_eq!(wrapped.len(), 1);
        let line = &wrapped[0];
        // a at 0, b at 2 - 0.5, space, c at 3.5 + 2, d at 5.5 + 1.5.
        let xs: Vec<f32> = line.glyphs.iter().map(|p| p.x).collect();
        assert_eq!(xs, [0.0, 1.5, 5.5, 7.0]);
        assert_eq!(line.width, 9.0);
        let bytes: Vec<usize> = line.glyphs.iter().map(|p| p.byte).collect();
        assert_eq!(bytes, [0, 1, 3, 4]);
        // Multi-byte characters keep their byte offsets.
        let wrapped = wrap("Здравей свят", 100.0, &mut |_| 1.0, &mut |_, _| 0.0);
        assert_eq!(wrapped[0].glyphs[7].byte, "Здравей ".len());
    }

    #[test]
    fn new_text_is_what_changed() {
        let now = Instant::now();
        let mut caption = Caption::default();
        caption.set("And so my", None, now);
        assert_eq!((caption.kept, caption.appeared), (0, Some(now)), "all new, and the bubble appears");
        let later = now + Duration::from_millis(500);
        caption.set("And so, my fellow", None, later);
        assert_eq!(caption.kept, "And so".len(), "the comma and what follows are new");
        assert_eq!(caption.appeared, Some(now), "the bubble was already there");
        caption.set("Ура, ура", None, later);
        caption.set("Ура, урааа", None, later);
        assert_eq!(caption.kept, "Ура, ура".len());
        caption.set("", None, later);
        caption.set("again", None, later + Duration::from_secs(1));
        assert_eq!(caption.appeared, Some(later + Duration::from_secs(1)));
        assert_eq!(caption.fade(later + Duration::from_secs(1)), 0.0);
        assert_eq!(caption.fade(later + Duration::from_secs(2)), 1.0);
    }
}
