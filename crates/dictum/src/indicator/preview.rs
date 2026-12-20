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
//!
//! `cargo test -p dictum --release render_time -- --ignored --nocapture` times a frame.

use std::path::Path;
use std::time::{Duration, Instant};

use super::{BARS, HEIGHT, Phase, PhaseOf, WIDTH, render};
use crate::hotkey::Style;
use crate::icons;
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

    let sheet = contact_sheet();
    let enlarged = sheet.enlarged(ENLARGE);
    write_png(&dir.join("contact-sheet.png"), enlarged.width, enlarged.height, &enlarged.pixels);
}

#[test]
#[ignore = "timing; run with --release --nocapture"]
fn render_time() {
    for scale in [1.0, 1.5, 2.0] {
        for phase in [Phase::Listening(Style::Plain), Phase::Transcribing(Style::Polish)] {
            let runs = 2000;
            let started = Instant::now();
            let mut sink = 0u64;
            for frame in 0..runs {
                let (_, _, pixels) = render(phase, &SPEECH, Duration::from_millis(frame * 33), scale);
                sink += u64::from(pixels[pixels.len() / 2]);
            }
            let micros = started.elapsed().as_secs_f64() * 1e6 / runs as f64;
            println!("{phase:?} at {scale}x: {micros:.0} µs per frame ({sink})");
        }
    }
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
    let h1 = HEIGHT as u32;
    let columns = [(Style::Plain, 1.0), (Style::Polish, 1.0), (Style::Plain, 2.0), (Style::Polish, 2.0)];
    let column_width = |scale: f32| (WIDTH * scale).round() as u32;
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
    chunk(&mut png, b"IDAT", &zlib(&raw, width as usize * 4 + 1));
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

/// A zlib stream: one deflate block with the fixed Huffman codes, and matches only against the
/// previous pixel and the row above (plenty for flat backgrounds and enlarged pixels).
fn zlib(data: &[u8], stride: usize) -> Vec<u8> {
    let mut bits = Bits::default();
    bits.push(1, 1); // final block
    bits.push(1, 2); // fixed Huffman codes
    let mut i = 0;
    while i < data.len() {
        let matching = |distance: usize| {
            if distance > i || distance > 32768 {
                return 0;
            }
            (0..258.min(data.len() - i)).take_while(|&k| data[i + k] == data[i + k - distance]).count()
        };
        let (length, distance) =
            [4, stride].into_iter().map(|d| (matching(d), d)).max_by_key(|&(length, _)| length).unwrap();
        if length >= 3 {
            bits.length(length);
            bits.distance(distance);
            i += length;
        } else {
            bits.literal(u16::from(data[i]));
            i += 1;
        }
    }
    bits.literal(256); // end of block
    let mut out = vec![0x78, 0x01];
    out.extend_from_slice(&bits.finish());
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

#[derive(Default)]
struct Bits {
    bytes: Vec<u8>,
    current: u32,
    count: u32,
}

impl Bits {
    /// `n` bits of `value`, least significant first.
    fn push(&mut self, value: u32, n: u32) {
        for k in 0..n {
            self.current |= ((value >> k) & 1) << self.count;
            self.count += 1;
            if self.count == 8 {
                self.bytes.push(self.current as u8);
                (self.current, self.count) = (0, 0);
            }
        }
    }

    /// A Huffman code, most significant bit first.
    fn code(&mut self, code: u32, n: u32) {
        for k in (0..n).rev() {
            self.push((code >> k) & 1, 1);
        }
    }

    fn literal(&mut self, value: u16) {
        let value = u32::from(value);
        match value {
            0..=143 => self.code(0x30 + value, 8),
            144..=255 => self.code(0x190 + value - 144, 9),
            256..=279 => self.code(value - 256, 7),
            _ => self.code(0xc0 + value - 280, 8),
        }
    }

    fn length(&mut self, length: usize) {
        const BASE: [usize; 29] = [
            3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
            163, 195, 227, 258,
        ];
        const EXTRA: [u32; 29] =
            [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
        let code = BASE.iter().rposition(|&b| b <= length).unwrap();
        self.literal(257 + code as u16);
        self.push((length - BASE[code]) as u32, EXTRA[code]);
    }

    fn distance(&mut self, distance: usize) {
        const BASE: [usize; 30] = [
            1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049,
            3073, 4097, 6145, 8193, 12289, 16385, 24577,
        ];
        let code = BASE.iter().rposition(|&b| b <= distance).unwrap();
        self.code(code as u32, 5);
        self.push((distance - BASE[code]) as u32, (code as u32 / 2).saturating_sub(1));
    }

    fn finish(mut self) -> Vec<u8> {
        if self.count > 0 {
            self.bytes.push(self.current as u8);
        }
        self.bytes
    }
}

#[test]
fn png_data_is_valid_zlib() {
    // Known answers: CRC-32 and Adler-32 of "123456789".
    assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    assert_eq!(adler32(b"123456789"), 0x091e_01de);
    // Header check: a multiple of 31.
    let stream = zlib(&[7; 1000], 10);
    assert_eq!((u32::from(stream[0]) << 8 | u32::from(stream[1])) % 31, 0);
    assert!(stream.len() < 100, "runs compress");
}
