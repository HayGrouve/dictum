//! Tray icons drawn at runtime: a white glyph on a coloured disc. The disc says what is happening
//! (grey ready, red listening, violet listening for a polished prompt, amber waiting for the text,
//! blue loading, dark red with "!" for an error); the glyph is a microphone, or a sparkle when the
//! text will be polished.

// Also built into the build script (for the app icon), so it uses nothing else of the crate
// but `ui.rs`.

use crate::ui::{AMBER, RED, Status, VIOLET};

pub const SIZE: u32 = 32;

fn color(status: Status) -> [u8; 3] {
    match status {
        Status::Ready => [0x4b, 0x55, 0x63],
        Status::Recording => RED,
        Status::RecordingPolish => VIOLET,
        Status::Transcribing | Status::TranscribingPolish => AMBER,
        Status::Loading => [0x3e, 0x63, 0xdd],
        Status::Error => [0x9b, 0x1c, 0x1c],
    }
}

#[derive(Clone, Copy)]
enum Glyph {
    Mic,
    Sparkle,
    Alert,
}

fn glyph(status: Status) -> Glyph {
    match status {
        Status::RecordingPolish | Status::TranscribingPolish => Glyph::Sparkle,
        Status::Error => Glyph::Alert,
        Status::Ready | Status::Loading | Status::Recording | Status::Transcribing => Glyph::Mic,
    }
}

/// RGBA pixels, `SIZE` x `SIZE`.
pub fn rgba(status: Status) -> Vec<u8> {
    rgba_sized(status, SIZE)
}

/// RGBA pixels at any size. The design is drawn on a 32-unit grid with its straight edges on even
/// units, so it stays crisp at 16 and 32 px.
pub fn rgba_sized(status: Status, size: u32) -> Vec<u8> {
    const SS: u32 = 4; // supersampling per axis
    let scale = 32.0 / size as f32;
    let base = color(status).map(f32::from);
    let glyph = glyph(status);
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let (mut disc, mut rim, mut white) = (0u32, 0u32, 0u32);
            for sy in 0..SS {
                for sx in 0..SS {
                    let px = (x as f32 + (sx as f32 + 0.5) / SS as f32) * scale;
                    let py = (y as f32 + (sy as f32 + 0.5) / SS as f32) * scale;
                    let d = ((px - 16.0).powi(2) + (py - 16.0).powi(2)).sqrt();
                    if d <= 15.5 {
                        disc += 1;
                        // A slightly darker edge (one pixel at any size) keeps light discs apart
                        // from a light taskbar.
                        if d > 15.5 - scale {
                            rim += 1;
                        } else if in_glyph(glyph, px, py) {
                            white += 1;
                        }
                    }
                }
            }
            let alpha = disc as f32 / (SS * SS) as f32;
            let [r, g, b] = if disc == 0 {
                [0.0; 3]
            } else {
                // Lit from above: a touch lighter at the top, darker at the bottom.
                let light = 1.08 - 0.16 * (y as f32 + 0.5) / size as f32;
                let (rim, white) = (rim as f32 / disc as f32, white as f32 / disc as f32);
                base.map(|c| {
                    let c = (c * light).min(255.0);
                    c * (1.0 - rim - white) + c * 0.78 * rim + 255.0 * white
                })
            };
            out.extend_from_slice(&[
                r.round() as u8,
                g.round() as u8,
                b.round() as u8,
                (alpha * 255.0).round() as u8,
            ]);
        }
    }
    out
}

fn in_glyph(glyph: Glyph, x: f32, y: f32) -> bool {
    match glyph {
        Glyph::Mic => in_mic(x, y),
        Glyph::Sparkle => sparkle(x - 16.0, y - 16.0, 10.5) <= 0.4,
        Glyph::Alert => {
            let bar = (14.0..=18.0).contains(&x) && {
                // A capsule from y = 8 to 18.
                let cy = y.clamp(8.0, 18.0);
                (x - 16.0).powi(2) + (y - cy).powi(2) <= 4.0
            };
            let dot = (x - 16.0).powi(2) + (y - 23.0).powi(2) <= 2.4f32.powi(2);
            bar || dot
        }
    }
}

/// Signed distance to a four-point sparkle (✦) centred on the origin with its tips on the axes,
/// `radius` from the centre: a square with a circle cut away at each corner, so its sides curve
/// in. Negative inside.
pub fn sparkle(x: f32, y: f32, radius: f32) -> f32 {
    let (x, y) = (x.abs(), y.abs());
    // The corner circle's centre sits a little outside the square and passes through the tips,
    // which keeps some body in the middle.
    let c = 1.12 * radius;
    let cut = ((c - radius).powi(2) + c * c).sqrt();
    let square = (x - radius).max(y - radius);
    let outside_cut = cut - ((x - c).powi(2) + (y - c).powi(2)).sqrt();
    square.max(outside_cut)
}

fn in_mic(x: f32, y: f32) -> bool {
    // Capsule body, 8 wide.
    let body = {
        let (cx, top, bottom, r) = (16.0, 10.0, 14.0, 4.0);
        let cy = y.clamp(top, bottom);
        (x - cx).powi(2) + (y - cy).powi(2) <= r * r
    };
    // U-shaped holder: the lower half of a ring, 2 thick.
    let holder = {
        let (cx, cy) = (16.0, 14.0);
        let d = ((x - cx).powi(2) + (y - cy).powi(2)).sqrt();
        y >= cy && (6.0..=8.0).contains(&d)
    };
    let stem = (15.0..=17.0).contains(&x) && (21.0..=24.0).contains(&y);
    let base = (12.0..=20.0).contains(&x) && (24.0..=26.0).contains(&y);
    body || holder || stem || base
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(px: &[u8], size: u32, x: u32, y: u32) -> [u8; 4] {
        let at = ((y * size + x) * 4) as usize;
        px[at..at + 4].try_into().unwrap()
    }

    #[test]
    fn icons_have_expected_shape() {
        for status in Status::ALL {
            let px = rgba(status);
            assert_eq!(px.len(), (SIZE * SIZE * 4) as usize);
            assert_eq!(px[3], 0, "corners are transparent");
            assert_eq!(pixel(&px, SIZE, 16, 13), [255, 255, 255, 255], "{status:?}: glyph is white");
            assert_eq!(pixel(&px, SIZE, 6, 16)[3], 255, "{status:?}: disc is opaque");
        }
    }

    #[test]
    fn every_status_has_its_own_icon() {
        for size in [16, 20, 24, 32] {
            for (i, a) in Status::ALL.iter().enumerate() {
                for b in &Status::ALL[i + 1..] {
                    assert_ne!(rgba_sized(*a, size), rgba_sized(*b, size), "{a:?} vs {b:?} at {size} px");
                }
            }
        }
    }

    #[test]
    fn polish_shows_a_sparkle() {
        // Between the sparkle's points the disc shows; the microphone's body fills that spot.
        let at = |status| pixel(&rgba(status), SIZE, 19, 10);
        assert_eq!(at(Status::Recording), [255, 255, 255, 255]);
        assert_ne!(at(Status::RecordingPolish), [255, 255, 255, 255]);
        let [r, g, b, _] = pixel(&rgba(Status::RecordingPolish), SIZE, 6, 16);
        assert!(b > r && r > g, "violet disc: {r} {g} {b}");
    }

    #[test]
    fn sparkle_has_four_points() {
        assert!(sparkle(0.0, 0.0, 7.0) < -2.0, "solid middle");
        for (x, y) in [(6.0, 0.0), (-6.0, 0.0), (0.0, 6.0), (0.0, -6.0)] {
            assert!(sparkle(x, y, 7.0) < 0.0, "tip at ({x}, {y})");
        }
        assert!(sparkle(4.0, 4.0, 7.0) > 0.0, "the sides curve in");
        assert!(sparkle(8.0, 0.0, 7.0) > 0.0, "nothing past the tips");
    }

    #[test]
    fn scales() {
        let big = rgba_sized(Status::Ready, 256);
        assert_eq!(big.len(), 256 * 256 * 4);
        assert_eq!(pixel(&big, 256, 128, 96), [255, 255, 255, 255]);
    }
}
