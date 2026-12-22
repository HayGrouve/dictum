//! Preview images of the indicator and the tray icons, for reviewing how they look:
//!
//! ```text
//! DICTUM_PREVIEW_DIR=/tmp/preview cargo test -p dictum write_previews -- --ignored
//! ```
//!
//! writes every indicator phase (plain and polished; listening, hands-free, waiting) at 1x and
//! 2x, every tray icon at 16, 20, 24 and 32 px, and `contact-sheet.png`: all of them on a dark,
//! a mid-grey and a light background, enlarged 3x. In each band the pills are in rows
//! (listening, hands-free, waiting) and columns (plain 1x, polish 1x, plain 2x, polish 2x); below
//! them the tray icons in the order of `Status::ALL`, each at 16, 20, 24 and 32 px.
//! `captions.png` shows whole frames with captions (short, two lines, cut, Cyrillic; while
//! listening and while waiting) on the same backgrounds, at 1x and 2x; `messages@….png` does the
//! same for the messages, among them long ones and Cyrillic device names.
//!
//! `cargo test -p dictum --release render_time -- --ignored --nocapture` times a frame.

use std::hint::black_box;
use std::path::Path;
use std::time::{Duration, Instant};

use super::{
    BARS, Caption, PILL_FRAME_HEIGHT as PILL_HEIGHT, PILL_FRAME_WIDTH as PILL_WIDTH, Phase, PhaseOf,
    Renderer, render_pill as render,
};
use crate::hotkey::Style;
use crate::icons;
use crate::notice::{self, CopyHint, Notice, Tone};
use crate::ui::Status;

/// Bars as they might look mid-sentence (oldest first).
const SPEECH: [f32; BARS] = [0.08, 0.2, 0.45, 0.7, 0.55, 0.3, 0.62, 0.85, 0.74, 0.5, 0.66, 0.9, 0.78];
/// Into the animations: the listening glow half way, the wave under way.
const ELAPSED: Duration = Duration::from_millis(400);
const PHASES: [(PhaseOf, &str); 3] =
    [(Phase::Listening, "listening"), (Phase::HandsFree, "hands-free"), (Phase::Transcribing, "waiting")];
const STYLES: [(Style, &str); 2] = [(Style::Plain, "plain"), (Style::Polish, "polish")];
const SCALES: [f32; 2] = [1.0, 2.0];
const TRAY_SIZES: [u32; 4] = [16, 20, 24, 32];
const BACKGROUNDS: [[u8; 3]; 3] = [[0x1f, 0x1f, 0x1f], [0x80, 0x80, 0x80], [0xf3, 0xf3, 0xf3]];
const ENLARGE: u32 = 3;
/// Captions as they come in: a phrase, two lines' worth, more than fits, another script.
const CAPTIONS: [(&str, &str); 4] = [
    ("short", "And so, my fellow Americans,"),
    (
        "two-lines",
        "And so, my fellow Americans, ask not what your country can do for you, ask what you can do for \
         your country.",
    ),
    (
        "cut",
        "We choose to go to the Moon in this decade and do the other things, not because they are easy, \
         but because they are hard, because that goal will serve to organize and measure the best of our \
         energies and skills.",
    ),
    ("cyrillic", "Здравейте, това е тест на диктовката на български език."),
];

/// Every kind of message, as the app words them.
fn messages() -> Vec<(&'static str, Tone, String)> {
    let tray = CopyHint::default();
    let hotkey = CopyHint { hotkey: Some("Ctrl+Alt+C".into()) };
    let notice = |name, Notice { text, tone, .. }| (name, tone, text);
    vec![
        ("download", Tone::Info, "Downloading the speech model: 42% of 725 MB".into()),
        ("loading", Tone::Info, "Loading the speech model…".into()),
        notice("ready", notice::ready("Ctrl+Win")),
        notice(
            "model-failed",
            notice::model_failed(
                "could not download the speech model: the server can't be reached; check your internet \
                 connection. Trying again in 15 s",
            ),
        ),
        notice(
            "model-failed-disk",
            notice::model_failed(
                "could not download the speech model: the disk is full. Trying again in 60 s",
            ),
        ),
        notice("no-microphone", notice::no_microphone("no microphone found")),
        ("silent", Tone::Problem, notice::silent("Microphone (Blue Yeti)")),
        ("silent-cyrillic", Tone::Problem, notice::silent("Микрофон (Слушалки Jabra Evolve2 65)")),
        ("no-audio", Tone::Problem, notice::no_audio("Микрофон (Слушалки Jabra Evolve2 65)")),
        notice("had-no-audio", notice::had_no_audio("Микрофон (Слушалки Jabra Evolve2 65)")),
        ("microphone-lost", Tone::Problem, notice::microphone_lost()),
        notice("not-inserted", notice::not_inserted(false, &tray)),
        notice("not-inserted-hotkey", notice::not_inserted(false, &hotkey)),
        notice("on-clipboard", notice::not_inserted(true, &tray)),
        notice("other-window", notice::other_window(&tray)),
        notice("copied", notice::copied()),
        notice(
            "settings",
            notice::settings(
                "Fn can't be the hotkey: the keyboard handles Fn itself, so Windows never sees it. \
                 Using Ctrl+Win instead.",
            ),
        ),
        (
            "too-long",
            Tone::Problem,
            "Много дълго съобщение, каквото никога не бива да се показва, но ако все пак се случи, \
             трябва да се отреже спретнато в края. "
                .repeat(4),
        ),
    ]
}

#[test]
#[ignore = "writes PNG files to $DICTUM_PREVIEW_DIR"]
fn write_previews() {
    let dir = std::env::var_os("DICTUM_PREVIEW_DIR").expect("set DICTUM_PREVIEW_DIR");
    let dir = Path::new(&dir);
    std::fs::create_dir_all(dir).unwrap();

    for (phase, phase_name) in PHASES {
        for (style, style_name) in STYLES {
            for scale in SCALES {
                let (w, h, bgra) = render(phase(style), &SPEECH, ELAPSED, scale);
                let rgba = unpremultiply(&bgra);
                write_png(
                    &dir.join(format!("indicator-{phase_name}-{style_name}@{scale}x.png")),
                    w,
                    h,
                    &rgba,
                );
            }
        }
    }
    for status in Status::ALL {
        for size in TRAY_SIZES {
            let rgba = icons::rgba_sized(status, size);
            write_png(&dir.join(format!("tray-{}-{size}.png", status_name(status))), size, size, &rgba);
        }
    }

    let captions = caption_sheet();
    write_png(&dir.join("captions.png"), captions.width, captions.height, &captions.pixels);
    for (name, text) in CAPTIONS {
        for scale in SCALES {
            let (w, h, bgra) = captioned(Phase::Listening(Style::Plain), text, None, scale);
            write_png(&dir.join(format!("caption-{name}@{scale}x.png")), w, h, &unpremultiply(&bgra));
        }
    }

    let frames = |scale: f32| {
        messages().into_iter().map(move |(_, tone, text)| captioned(Phase::Notice, &text, Some(tone), scale))
    };
    for scale in SCALES {
        let sheet = sheet_of(&frames(scale).collect::<Vec<_>>());
        write_png(&dir.join(format!("messages@{scale}x.png")), sheet.width, sheet.height, &sheet.pixels);
        for ((name, ..), (w, h, bgra)) in messages().into_iter().zip(frames(scale)) {
            write_png(&dir.join(format!("message-{name}@{scale}x.png")), w, h, &unpremultiply(&bgra));
        }
    }
    let warning = notice::silent("Микрофон (Слушалки Jabra Evolve2 65)");
    for scale in SCALES {
        let (w, h, bgra) = captioned(Phase::HandsFree(Style::Plain), &warning, Some(Tone::Problem), scale);
        write_png(&dir.join(format!("recording-silent@{scale}x.png")), w, h, &unpremultiply(&bgra));
    }

    let sheet = contact_sheet();
    let enlarged = sheet.enlarged(ENLARGE);
    write_png(&dir.join("contact-sheet.png"), enlarged.width, enlarged.height, &enlarged.pixels);
}

#[test]
#[ignore = "timing; run with --release --nocapture"]
fn render_time() {
    for scale in [1.0, 1.5, 2.0] {
        for phase in [Phase::Listening(Style::Plain), Phase::Transcribing(Style::Polish)] {
            // A whole frame with a two-line caption, as while dictating.
            let start = Instant::now();
            let mut caption = Caption::default();
            caption.set(CAPTIONS[1].1, None, start);
            let mut renderer = Renderer::default();
            let runs = 1000;
            let started = Instant::now();
            for frame in 0..runs {
                let elapsed = Duration::from_millis(frame * 33);
                let now = start + elapsed;
                let (w, h, pixels) = renderer.render(
                    black_box(phase),
                    black_box(&SPEECH),
                    elapsed,
                    black_box(scale),
                    &caption,
                    now,
                );
                // The middle of the frame, so it can't be skipped.
                black_box(pixels[((h / 2 * w + w / 2) * 4) as usize]);
            }
            let micros = started.elapsed().as_secs_f64() * 1e6 / runs as f64;
            println!("{phase:?} at {scale}x: {micros:.0} µs per frame (captioned)");
        }
    }
}

/// A whole frame with `text` as its caption, faded in.
fn captioned(phase: Phase, text: &str, tone: Option<Tone>, scale: f32) -> (u32, u32, Vec<u8>) {
    let start = Instant::now();
    let mut caption = Caption::default();
    caption.set(text, tone, start);
    Renderer::default().render(phase, &SPEECH, ELAPSED, scale, &caption, start + Duration::from_secs(1))
}

/// Each caption while listening (plain) and while waiting (polish), at 1x then 2x, on each
/// background; not enlarged, so 2x shows what a high-DPI screen does.
fn caption_sheet() -> Canvas {
    let frames: Vec<_> = SCALES
        .into_iter()
        .flat_map(|scale| {
            CAPTIONS.into_iter().flat_map(move |(_, text)| {
                [Phase::Listening(Style::Plain), Phase::Transcribing(Style::Polish)]
                    .map(|phase| captioned(phase, text, None, scale))
            })
        })
        .collect();
    sheet_of(&frames)
}

/// The frames below each other, on each background.
fn sheet_of(frames: &[(u32, u32, Vec<u8>)]) -> Canvas {
    const MARGIN: u32 = 8;
    let width = 2 * MARGIN + frames.iter().map(|f| f.0).max().unwrap();
    let band = MARGIN + frames.iter().map(|f| f.1 + MARGIN).sum::<u32>();
    let mut sheet = Canvas::new(width, band * BACKGROUNDS.len() as u32);
    for (i, background) in BACKGROUNDS.into_iter().enumerate() {
        let mut y = i as u32 * band;
        sheet.fill((0, y), (width, band), background);
        y += MARGIN;
        for (w, h, bgra) in frames {
            let rgba: Vec<u8> = bgra.chunks(4).flat_map(|p| [p[2], p[1], p[0], p[3]]).collect();
            sheet.draw((MARGIN, y), (*w, *h), &rgba, true);
            y += h + MARGIN;
        }
    }
    sheet
}

fn status_name(status: Status) -> String {
    format!("{status:?}").to_lowercase()
}

/// Premultiplied BGRA to straight RGBA.
fn unpremultiply(bgra: &[u8]) -> Vec<u8> {
    bgra.chunks(4)
        .flat_map(|p| {
            let a = p[3];
            let straight =
                |c: u8| if a == 0 { 0 } else { (u32::from(c) * 255 / u32::from(a)).min(255) as u8 };
            [straight(p[2]), straight(p[1]), straight(p[0]), a]
        })
        .collect()
}

/// An opaque RGBA image.
struct Canvas {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

impl Canvas {
    fn new(width: u32, height: u32) -> Self {
        Self { width, height, pixels: vec![255; (width * height * 4) as usize] }
    }

    fn fill(&mut self, (x0, y0): (u32, u32), (w, h): (u32, u32), color: [u8; 3]) {
        for y in y0..y0 + h {
            for x in x0..x0 + w {
                let at = ((y * self.width + x) * 4) as usize;
                self.pixels[at..at + 3].copy_from_slice(&color);
            }
        }
    }

    /// Composites `pixels` (RGBA; premultiplied or straight alpha) with its top-left at `(x0, y0)`.
    fn draw(&mut self, (x0, y0): (u32, u32), (w, h): (u32, u32), pixels: &[u8], premultiplied: bool) {
        for y in 0..h {
            for x in 0..w {
                let src = &pixels[((y * w + x) * 4) as usize..][..4];
                let at = (((y0 + y) * self.width + x0 + x) * 4) as usize;
                let a = f32::from(src[3]) / 255.0;
                for c in 0..3 {
                    let color = if premultiplied { f32::from(src[c]) } else { f32::from(src[c]) * a };
                    let under = f32::from(self.pixels[at + c]);
                    self.pixels[at + c] = (color + under * (1.0 - a)).round() as u8;
                }
            }
        }
    }

    fn enlarged(&self, factor: u32) -> Self {
        let mut out = Self::new(self.width * factor, self.height * factor);
        for y in 0..out.height {
            for x in 0..out.width {
                let from = (((y / factor) * self.width + x / factor) * 4) as usize;
                let to = ((y * out.width + x) * 4) as usize;
                out.pixels[to..to + 4].copy_from_slice(&self.pixels[from..from + 4]);
            }
        }
        out
    }
}

fn contact_sheet() -> Canvas {
    const MARGIN: u32 = 8;
    const GAP: u32 = 6;
    let h1 = PILL_HEIGHT as u32;
    let columns = [(Style::Plain, 1.0), (Style::Polish, 1.0), (Style::Plain, 2.0), (Style::Polish, 2.0)];
    let column_width = |scale: f32| (PILL_WIDTH * scale).round() as u32;
    let row_height = h1 * 2;
    let pills_width: u32 = columns.iter().map(|&(_, s)| column_width(s) + GAP).sum::<u32>() - GAP;
    let tray_width = Status::ALL.len() as u32 * (TRAY_SIZES.iter().map(|s| s + 4).sum::<u32>() + 10) - 14;
    let band_width = 2 * MARGIN + pills_width.max(tray_width);
    let band_height = 2 * MARGIN + 3 * row_height + 2 * GAP + 2 * GAP + 32;
    let mut sheet = Canvas::new(band_width, band_height * BACKGROUNDS.len() as u32);

    for (band, background) in BACKGROUNDS.into_iter().enumerate() {
        let top = band as u32 * band_height;
        sheet.fill((0, top), (band_width, band_height), background);
        for (row, (phase, _)) in PHASES.into_iter().enumerate() {
            let mut x = MARGIN;
            let row_top = top + MARGIN + row as u32 * (row_height + GAP);
            for (style, scale) in columns {
                let (w, h, bgra) = render(phase(style), &SPEECH, ELAPSED, scale);
                let rgba: Vec<u8> = bgra.chunks(4).flat_map(|p| [p[2], p[1], p[0], p[3]]).collect();
                let y = row_top + (row_height - h) / 2;
                sheet.draw((x, y), (w, h), &rgba, true);
                x += w + GAP;
            }
        }
        let mut x = MARGIN;
        let baseline = top + band_height - MARGIN;
        for status in Status::ALL {
            for size in TRAY_SIZES {
                sheet.draw((x, baseline - size), (size, size), &icons::rgba_sized(status, size), false);
                x += size + 4;
            }
            x += 10;
        }
    }
    sheet
}

/// Writes an 8-bit RGBA PNG.
fn write_png(path: &Path, width: u32, height: u32, rgba: &[u8]) {
    let mut raw = Vec::with_capacity(rgba.len() + height as usize);
    for row in rgba.chunks(width as usize * 4) {
        raw.push(0); // no filter
        raw.extend_from_slice(row);
    }
    let mut header = Vec::new();
    header.extend_from_slice(&width.to_be_bytes());
    header.extend_from_slice(&height.to_be_bytes());
    header.extend_from_slice(&[8, 6, 0, 0, 0]); // 8 bits, RGBA, deflate, no filter, no interlace
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    chunk(&mut png, b"IHDR", &header);
    chunk(&mut png, b"IDAT", &zlib(&raw));
    chunk(&mut png, b"IEND", &[]);
    std::fs::write(path, png).unwrap();
}

fn chunk(png: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    png.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = png.len();
    png.extend_from_slice(kind);
    png.extend_from_slice(data);
    let crc = crc32(&png[start..]);
    png.extend_from_slice(&crc.to_be_bytes());
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

fn adler32(bytes: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in bytes {
        a = (a + u32::from(byte)) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

/// A zlib stream of stored (uncompressed) deflate blocks.
fn zlib(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    let blocks: Vec<&[u8]> = data.chunks(65535).collect();
    for (i, block) in blocks.iter().enumerate() {
        out.push(u8::from(i + 1 == blocks.len())); // final block?, stored
        let len = block.len() as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(block);
    }
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}
