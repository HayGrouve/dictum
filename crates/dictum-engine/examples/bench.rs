//! Comprehensive profiling, accuracy, and streaming benchmark harness for dictum-engine.
//!
//! Modes:
//!   bench inspect <model-dir>
//!   bench profile <model-dir>
//!   bench sweep <model-dir>
//!   bench verify-mel <parakeet-dir>
//!   bench engine <parakeet-dir> [--threads N] [--skip-bg]
//!   bench suites <parakeet-dir> [--threads N] [--fp32-decoder] [--precise-qmm] [--no-mem-pattern]
//!   bench stream <streaming-model-dir> [--threads N] [--lang-id N] [--chunk-frames N] [--skip-bg]

#[path = "../tests/common/mod.rs"]
mod common;

use std::f64::consts::PI;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use ort::environment::Environment;
use ort::session::Session;
use ort::session::builder::{AutoDevicePolicy, GraphOptimizationLevel};
use ort::value::{TensorElementType, TensorRef};

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 2 {
        eprintln!("usage: bench <inspect|profile|sweep|verify-mel|suites|stream> <model-dir> [flags...]");
        std::process::exit(2);
    }
    let mode = args[0].as_str();
    let dir = PathBuf::from(&args[1]);
    let flags = &args[2..];
    match mode {
        "inspect" => run_inspect(&dir),
        "profile" => run_profile(&dir),
        "sweep" => run_sweep(&dir),
        "ab" => run_ab(&dir),
        "verify-mel" => run_verify_mel(&dir),
        "engine" => run_engine_suites(&dir, flags),
        "suites" => run_suites_parakeet(&dir, flags),
        "stream" => run_stream(&dir, flags),
        other => bail!("unknown mode `{other}`"),
    }
}

fn flag_usize(flags: &[String], name: &str, default: usize) -> usize {
    flags.windows(2).find(|w| w[0] == name).and_then(|w| w[1].parse().ok()).unwrap_or(default)
}

fn flag_i64(flags: &[String], name: &str, default: i64) -> i64 {
    flags.windows(2).find(|w| w[0] == name).and_then(|w| w[1].parse().ok()).unwrap_or(default)
}

fn has_flag(flags: &[String], name: &str) -> bool {
    flags.iter().any(|f| f == name)
}

fn build_session(
    env: &Environment,
    path: &Path,
    configure: impl FnOnce(
        ort::session::builder::SessionBuilder,
    ) -> ort::Result<ort::session::builder::SessionBuilder>,
) -> Result<Session> {
    let sess: ort::Result<Session> = (|| {
        let b = Session::builder(env)?
            .with_auto_device(AutoDevicePolicy::PreferCPU)?
            .with_optimization_level(GraphOptimizationLevel::Level3)?
            .with_inter_threads(1)?;
        configure(b)?.commit_from_file(path)
    })();
    sess.with_context(|| format!("failed to load {}", path.display()))
}

// ============================================================================
// Multi-suite dataset loader
// ============================================================================

struct Utterance {
    id: String,
    reference: String,
    audio: Vec<f32>,
}

struct Suite {
    name: String,
    utterances: Vec<Utterance>,
}

fn bench_data_root() -> PathBuf {
    if let Some(p) = std::env::var_os("DICTUM_BENCH_DIR") {
        PathBuf::from(p)
    } else if let Some(home) = std::env::var_os("HOME") {
        PathBuf::from(home).join(".cache/dictum/bench-data")
    } else {
        PathBuf::from(".cache/dictum/bench-data")
    }
}

fn load_all_suites(skip_bg: bool) -> Vec<Suite> {
    let mut suites = Vec::new();
    // 1. Built-in repo fixtures
    let fixtures: Vec<Utterance> = common::references()
        .into_iter()
        .map(|(id, reference)| {
            let audio = common::load_audio(&common::audio_path(&id));
            Utterance { id, reference, audio }
        })
        .collect();
    suites.push(Suite { name: "fixtures".into(), utterances: fixtures });

    // 2. External multi-domain suites from ~/.cache/dictum/bench-data
    let root = bench_data_root();
    for name in ["librispeech-test-clean", "librispeech-test-other", "earnings22", "bulgarian"] {
        if skip_bg && name == "bulgarian" {
            continue;
        }
        let dir = root.join(name);
        let tsv = dir.join("transcripts.tsv");
        let Ok(text) = std::fs::read_to_string(&tsv) else { continue };
        let mut utterances = Vec::new();
        for line in text.lines() {
            let mut cols = line.splitn(3, '\t');
            let (Some(id), Some(fname), Some(reference)) = (cols.next(), cols.next(), cols.next()) else {
                continue;
            };
            let path = dir.join(fname);
            if path.is_file() {
                utterances.push(Utterance {
                    id: id.to_string(),
                    reference: reference.to_string(),
                    audio: common::load_audio(&path),
                });
            }
        }
        if !utterances.is_empty() {
            suites.push(Suite { name: name.into(), utterances });
        }
    }
    suites
}

/// Normalizer that works for both Latin and Cyrillic text.
fn normalize_unicode(text: &str) -> Vec<String> {
    text.to_lowercase()
        .replace(['-', '—', '–', '/'], " ")
        .chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace() || *c == '\'')
        .collect::<String>()
        .split_whitespace()
        .map(|w| match w {
            "mr" => "mister".to_string(),
            "mrs" => "missus".to_string(),
            w => w.replace("ising", "izing").replace("ise", "ize"),
        })
        .collect()
}

// ============================================================================
// Pure-Rust NeMo-compatible 128-bin Log-Mel Spectrogram (Slaney mel, 512 FFT)
// ============================================================================

struct MelExtractor {
    n_fft: usize,
    win_len: usize,
    hop_len: usize,
    n_mels: usize,
    preemph: f32,
    log_eps: f32,
    window: Vec<f32>,
    /// [n_mels][n_fft/2 + 1] sparse-friendly flat matrix
    mel_fb: Vec<Vec<(usize, f32)>>,
}

impl MelExtractor {
    fn nemo128(log_eps: f32) -> Self {
        let sample_rate = 16_000.0f64;
        let n_fft = 512usize;
        let win_len = 400usize;
        let hop_len = 160usize;
        let n_mels = 128usize;
        // PyTorch hann_window(400, periodic=False)
        let window: Vec<f32> = (0..win_len)
            .map(|i| (0.5 - 0.5 * (2.0 * PI * i as f64 / (win_len - 1) as f64).cos()) as f32)
            .collect();
        let mel_fb = build_slaney_mel_filterbank(sample_rate, n_fft, n_mels, 0.0, 8000.0);
        Self { n_fft, win_len, hop_len, n_mels, preemph: 0.97, log_eps, window, mel_fb }
    }

    /// Computes unnormalized log-mel spectrogram [n_mels, T] (row-major by mel bin) matching NeMo
    /// (`center=True, pad_mode=constant(0), preemph=0.97, power=2.0, normalize="NA"`).
    fn compute(&self, audio: &[f32]) -> (Vec<f32>, usize) {
        if audio.is_empty() {
            return (Vec::new(), 0);
        }
        // Pre-emphasis: y[0] = x[0], y[n] = x[n] - 0.97 * x[n-1]
        let mut pre = Vec::with_capacity(audio.len());
        pre.push(audio[0]);
        for i in 1..audio.len() {
            pre.push(audio[i] - self.preemph * audio[i - 1]);
        }
        // Center zero-padding by n_fft / 2 on both sides (matches torch.stft(..., center=True, pad_mode='constant'))
        let pad = self.n_fft / 2;
        let mut padded = vec![0.0f32; pre.len() + 2 * pad];
        padded[pad..pad + pre.len()].copy_from_slice(&pre);

        // Number of frames in torch.stft: 1 + (padded.len() - n_fft) / hop_len = 1 + audio.len() / hop_len
        let n_frames =
            if padded.len() >= self.n_fft { (padded.len() - self.n_fft) / self.hop_len + 1 } else { 0 };
        let win_offset = (self.n_fft - self.win_len) / 2;
        let n_bins = self.n_fft / 2 + 1;

        let mut out = vec![0.0f32; self.n_mels * n_frames];
        let mut re = vec![0.0f32; self.n_fft];
        let mut im = vec![0.0f32; self.n_fft];
        let mut power = vec![0.0f32; n_bins];

        for t in 0..n_frames {
            let start = t * self.hop_len;
            re.fill(0.0);
            im.fill(0.0);
            for i in 0..self.win_len {
                re[win_offset + i] = padded[start + win_offset + i] * self.window[i];
            }
            fft_512(&mut re, &mut im);
            for k in 0..n_bins {
                power[k] = re[k] * re[k] + im[k] * im[k];
            }
            for (m, weights) in self.mel_fb.iter().enumerate() {
                let mut sum = 0.0f32;
                for &(k, w) in weights {
                    sum += power[k] * w;
                }
                out[m * n_frames + t] = (sum + self.log_eps).ln();
            }
        }
        (out, n_frames)
    }

    /// Computes per-feature mean/std normalized features (matching `nemo128.onnx` for verification).
    fn compute_normalized(&self, audio: &[f32]) -> (Vec<f32>, usize) {
        let (mut feats, n_frames) = self.compute(audio);
        if n_frames == 0 {
            return (feats, 0);
        }
        let valid = n_frames;
        for m in 0..self.n_mels {
            let row = &mut feats[m * n_frames..(m + 1) * n_frames];
            let mean: f64 = row[..valid].iter().map(|&x| x as f64).sum::<f64>() / valid.max(1) as f64;
            let var: f64 = row[..valid].iter().map(|&x| (x as f64 - mean).powi(2)).sum::<f64>()
                / (valid.saturating_sub(1)).max(1) as f64;
            let inv_std = 1.0 / (var.sqrt() + 1e-5);
            for v in row.iter_mut() {
                *v = ((*v as f64 - mean) * inv_std) as f32;
            }
        }
        (feats, n_frames)
    }
}

fn build_slaney_mel_filterbank(
    sr: f64,
    n_fft: usize,
    n_mels: usize,
    fmin: f64,
    fmax: f64,
) -> Vec<Vec<(usize, f32)>> {
    let f_sp = 200.0 / 3.0;
    let min_log_hz = 1000.0;
    let min_log_mel = (min_log_hz - 0.0) / f_sp;
    let logstep = (6.4f64).ln() / 27.0;

    let hz_to_mel = |hz: f64| -> f64 {
        if hz < min_log_hz { hz / f_sp } else { min_log_mel + (hz / min_log_hz).ln() / logstep }
    };
    let mel_to_hz = |mel: f64| -> f64 {
        if mel < min_log_mel { mel * f_sp } else { min_log_hz * (logstep * (mel - min_log_mel)).exp() }
    };

    let m_min = hz_to_mel(fmin);
    let m_max = hz_to_mel(fmax);
    let mel_pts: Vec<f64> = (0..n_mels + 2)
        .map(|i| mel_to_hz(m_min + (m_max - m_min) * (i as f64) / ((n_mels + 1) as f64)))
        .collect();
    let n_bins = n_fft / 2 + 1;
    let fft_freqs: Vec<f64> = (0..n_bins).map(|k| (sr / 2.0) * (k as f64) / ((n_bins - 1) as f64)).collect();

    let mut fb = Vec::with_capacity(n_mels);
    for m in 0..n_mels {
        let f_left = mel_pts[m];
        let f_center = mel_pts[m + 1];
        let f_right = mel_pts[m + 2];
        let enorm = 2.0 / (f_right - f_left);
        let mut sparse = Vec::new();
        for (k, &f) in fft_freqs.iter().enumerate() {
            let lower = (f - f_left) / (f_center - f_left);
            let upper = (f_right - f) / (f_right - f_center);
            let w = lower.min(upper).max(0.0) * enorm;
            if w > 0.0 {
                sparse.push((k, w as f32));
            }
        }
        fb.push(sparse);
    }
    fb
}

/// In-place radix-2 Cooley-Tukey FFT for power-of-two length (512).
fn fft_512(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    // Bit-reversal permutation
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let ang = -2.0 * PI / (len as f64);
        let (wlen_re, wlen_im) = (ang.cos() as f32, ang.sin() as f32);
        let half = len / 2;
        for i in (0..n).step_by(len) {
            let (mut w_re, mut w_im) = (1.0f32, 0.0f32);
            for k in 0..half {
                let u_re = re[i + k];
                let u_im = im[i + k];
                let v_re = re[i + k + half] * w_re - im[i + k + half] * w_im;
                let v_im = re[i + k + half] * w_im + im[i + k + half] * w_re;
                re[i + k] = u_re + v_re;
                im[i + k] = u_im + v_im;
                re[i + k + half] = u_re - v_re;
                im[i + k + half] = u_im - v_im;
                let next_re = w_re * wlen_re - w_im * wlen_im;
                w_im = w_re * wlen_im + w_im * wlen_re;
                w_re = next_re;
            }
        }
        len <<= 1;
    }
}

fn run_verify_mel(dir: &Path) -> Result<()> {
    let env = ort::init().with_name("dictum-mel-verify").build()?;
    let mut pre = build_session(&env, &dir.join("nemo128.onnx"), |b| Ok(b.with_intra_threads(1)?))?;
    let jfk = common::load_audio(&common::audio_path("jfk"));
    // Also test a clip with digital silence (where log_eps matters!)
    let mut with_silence = vec![0.0f32; 8000];
    with_silence.extend_from_slice(&jfk[..16000]);
    with_silence.extend(std::iter::repeat_n(0.0f32, 8000));

    for (label, audio) in [("jfk", jfk.as_slice()), ("silence+jfk", with_silence.as_slice())] {
        let lens = [audio.len() as i64];
        let t0 = Instant::now();
        let out = pre.run(ort::inputs![
            "waveforms" => TensorRef::from_array_view(([1usize, audio.len()], audio))?,
            "waveforms_lens" => TensorRef::from_array_view(([1usize], &lens[..]))?,
        ])?;
        let ort_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let (shape, ort_feats) = out["features"].try_extract_tensor::<f32>()?;
        let (_, ort_lens) = out["features_lens"].try_extract_tensor::<i64>()?;
        let ort_t = shape[2] as usize;
        let valid = ort_lens[0] as usize;

        println!("=== {label}: nemo128 shape={shape:?} valid={valid} ort_ms={ort_ms:.2}ms ===");
        for periodic in [false, true] {
            for reflect in [false, true] {
                for eps in [2.0f32.powi(-24), 1e-5, 1e-10] {
                    let mut mel = MelExtractor::nemo128(eps);
                    mel.window = (0..mel.win_len)
                        .map(|i| {
                            let denom = if periodic { mel.win_len } else { mel.win_len - 1 };
                            (0.5 - 0.5 * (2.0 * PI * i as f64 / denom as f64).cos()) as f32
                        })
                        .collect();
                    let t1 = Instant::now();
                    let (rust_feats, rust_t) = compute_norm_variant(&mel, audio, reflect, valid);
                    let rust_ms = t1.elapsed().as_secs_f64() * 1000.0;
                    let mut sum_abs = 0.0f64;
                    let mut max_abs = 0.0f64;
                    let mut max_loc = (0, 0);
                    let mut count = 0usize;
                    let check_t = valid.min(rust_t).min(ort_t);
                    for m in 0..128 {
                        for t in 0..check_t {
                            let d = (ort_feats[m * ort_t + t] - rust_feats[m * rust_t + t]).abs() as f64;
                            sum_abs += d;
                            if d > max_abs {
                                max_abs = d;
                                max_loc = (m, t);
                            }
                            count += 1;
                        }
                    }
                    if max_abs < 0.05 || (!periodic && !reflect && eps == 2.0f32.powi(-24)) {
                        println!(
                            "  periodic={periodic:<5} reflect={reflect:<5} eps={eps:<9.2e} | mean={:.6} max={:.6} at {max_loc:?} | rust={rust_ms:.2}ms",
                            sum_abs / count as f64,
                            max_abs
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

fn compute_norm_variant(mel: &MelExtractor, audio: &[f32], reflect: bool, valid: usize) -> (Vec<f32>, usize) {
    let mut pre = Vec::with_capacity(audio.len());
    pre.push(audio[0]);
    for i in 1..audio.len() {
        pre.push(audio[i] - mel.preemph * audio[i - 1]);
    }
    let pad = mel.n_fft / 2;
    let mut padded = vec![0.0f32; pre.len() + 2 * pad];
    padded[pad..pad + pre.len()].copy_from_slice(&pre);
    if reflect && pre.len() > pad {
        for i in 0..pad {
            padded[pad - 1 - i] = pre[i + 1];
            padded[pad + pre.len() + i] = pre[pre.len() - 2 - i];
        }
    }
    let n_frames = (padded.len() - mel.n_fft) / mel.hop_len + 1;
    let win_offset = (mel.n_fft - mel.win_len) / 2;
    let n_bins = mel.n_fft / 2 + 1;
    let mut out = vec![0.0f32; mel.n_mels * n_frames];
    let mut re = vec![0.0f32; mel.n_fft];
    let mut im = vec![0.0f32; mel.n_fft];
    let mut power = vec![0.0f32; n_bins];
    for t in 0..n_frames {
        let start = t * mel.hop_len;
        re.fill(0.0);
        im.fill(0.0);
        for i in 0..mel.win_len {
            re[win_offset + i] = padded[start + win_offset + i] * mel.window[i];
        }
        fft_512(&mut re, &mut im);
        for k in 0..n_bins {
            power[k] = re[k] * re[k] + im[k] * im[k];
        }
        for (m, weights) in mel.mel_fb.iter().enumerate() {
            let mut sum = 0.0f32;
            for &(k, w) in weights {
                sum += power[k] * w;
            }
            out[m * n_frames + t] = (sum + mel.log_eps).ln();
        }
    }
    let v = valid.min(n_frames);
    for m in 0..mel.n_mels {
        let row = &mut out[m * n_frames..(m + 1) * n_frames];
        let mean: f64 = row[..v].iter().map(|&x| x as f64).sum::<f64>() / v.max(1) as f64;
        let var: f64 = row[..v].iter().map(|&x| (x as f64 - mean).powi(2)).sum::<f64>()
            / (v.saturating_sub(1)).max(1) as f64;
        let inv_std = 1.0 / (var.sqrt() + 1e-5);
        for x in row[..v].iter_mut() {
            *x = ((*x as f64 - mean) * inv_std) as f32;
        }
    }
    (out, n_frames)
}

// ============================================================================
// Parakeet TDT multi-suite benchmark (with optional FP32 decoder / precise_qmm)
// ============================================================================

fn parse_vocab(path: &Path) -> Result<(Vec<String>, usize)> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    if path.extension().and_then(|e| e.to_str()) == Some("json") {
        // Simple parser for {"0": "<unk>", "1": "<bg-BG>", ...}
        let mut entries: Vec<(usize, String)> = Vec::new();
        for line in text.lines() {
            let line = line.trim().trim_end_matches(',');
            if !line.starts_with('"') {
                continue;
            }
            if let Some((k, v)) = line.split_once("\": \"") {
                let id: usize = k.trim_start_matches('"').parse()?;
                let raw = v.trim_end_matches('"');
                let tok = unescape_json_str(raw);
                entries.push((id, tok));
            }
        }
        let size = entries.iter().map(|(id, _)| id + 1).max().unwrap_or(0);
        let mut tokens = vec![String::new(); size + 1];
        for (id, tok) in entries {
            tokens[id] = tok;
        }
        tokens[size] = "<blank>".into();
        return Ok((tokens, size));
    }
    let lines: Vec<&str> = text.lines().map(|l| l.trim_end_matches('\r')).filter(|l| !l.is_empty()).collect();
    // Detect `<token> <id>` vs one-token-per-line
    let has_ids = lines
        .first()
        .and_then(|l| l.rsplit_once(' '))
        .is_some_and(|(_, id)| id.parse::<usize>().is_ok())
        && lines.last().and_then(|l| l.rsplit_once(' ')).is_some_and(|(_, id)| id.parse::<usize>().is_ok());
    if has_ids {
        let mut entries = Vec::new();
        for line in lines {
            let (tok, id) = line.rsplit_once(' ').context("bad vocab line")?;
            entries.push((id.parse::<usize>()?, tok.to_string()));
        }
        let size = entries.iter().map(|(id, _)| id + 1).max().unwrap_or(0);
        let mut tokens = vec![String::new(); size];
        for (id, tok) in entries {
            tokens[id] = tok;
        }
        let blank = tokens.iter().position(|t| t == "<blk>" || t == "<blank>").unwrap_or(size - 1);
        Ok((tokens, blank))
    } else {
        let mut tokens: Vec<String> = lines.into_iter().map(str::to_string).collect();
        let blank = match tokens.iter().position(|t| t == "<blk>" || t == "<blank>") {
            Some(pos) => pos,
            None => {
                let id = tokens.len();
                tokens.push("<blank>".into());
                id
            }
        };
        Ok((tokens, blank))
    }
}

fn unescape_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('u') => {
                    let hex: String = chars.by_ref().take(4).collect();
                    if let Ok(cp) = u32::from_str_radix(&hex, 16)
                        && let Some(ch) = char::from_u32(cp)
                    {
                        out.push(ch);
                    }
                }
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(other) => out.push(other),
                None => break,
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn decode_sp_tokens(tokens: &[String], ids: &[usize]) -> String {
    let mut raw = String::new();
    for &id in ids {
        let Some(tok) = tokens.get(id) else { continue };
        // Skip special tokens like <unk>, <blk>, <blank>, <EOU>, <EOB>, <|en|>, <en-US>, <bg-BG>, etc.
        if tok.starts_with('<') && tok.ends_with('>') && tok.len() >= 3 {
            continue;
        }
        raw.extend(tok.chars().map(|c| if c == '\u{2581}' { ' ' } else { c }));
    }
    let mut out = String::with_capacity(raw.len());
    let mut pending_space = false;
    for c in raw.chars() {
        if c.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if pending_space && !matches!(c, ',' | '.' | '!' | '?' | ';' | ':' | ')' | ']' | '}' | '%') {
            out.push(' ');
        }
        pending_space = false;
        out.push(c);
    }
    out
}

fn argmax(values: &[f32]) -> usize {
    let mut best = 0;
    let mut best_v = f32::NEG_INFINITY;
    for (i, &v) in values.iter().enumerate() {
        if v > best_v {
            best = i;
            best_v = v;
        }
    }
    best
}

fn run_engine_suites(dir: &Path, flags: &[String]) -> Result<()> {
    let threads = flag_usize(flags, "--threads", 0);
    let skip_bg = has_flag(flags, "--skip-bg");
    let t_load = Instant::now();
    let mut engine =
        dictum_engine::Parakeet::load(dir, &dictum_engine::EngineOptions { threads, ..Default::default() })?;
    println!(
        "Production Parakeet::load({}) | threads={threads} | loaded + warmed up in {:.2?}",
        dir.file_name().unwrap_or_default().to_string_lossy(),
        t_load.elapsed()
    );
    println!(
        "{:<24} {:>5} {:>7} {:>8} {:>9} {:>7} {:>7} {:>7} {:>7} {:>7}",
        "Suite", "Utts", "Audio", "WER", "Errs", "RTFx", "Feat%", "Enc%", "Dec%", "p50ms"
    );
    let suites = load_all_suites(skip_bg);
    let (mut en_errs, mut en_words, mut all_audio, mut all_comp) = (0usize, 0usize, 0.0f64, 0.0f64);
    for suite in &suites {
        let (mut errs, mut words, mut audio_s, mut comp_s) = (0usize, 0usize, 0.0f64, 0.0f64);
        let (mut f_s, mut e_s, mut d_s) = (0.0f64, 0.0f64, 0.0f64);
        let mut lats = Vec::new();
        for u in &suite.utterances {
            let t0 = Instant::now();
            let tr = engine.transcribe(&u.audio)?;
            let dt = t0.elapsed().as_secs_f64();
            let r = normalize_unicode(&u.reference);
            let h = normalize_unicode(&tr.text);
            errs += common::word_errors(&r, &h);
            words += r.len();
            audio_s += u.audio.len() as f64 / 16_000.0;
            comp_s += dt;
            f_s += tr.timings.features.as_secs_f64();
            e_s += tr.timings.encoder.as_secs_f64();
            d_s += tr.timings.decoder.as_secs_f64();
            lats.push(dt * 1000.0);
        }
        lats.sort_by(f64::total_cmp);
        let p50 = lats[lats.len() / 2];
        println!(
            "{:<24} {:>5} {:6.1}s {:7.2}% {:>4}/{:<4} {:6.1}x {:6.1}% {:6.1}% {:6.1}% {:6.0}ms",
            suite.name,
            suite.utterances.len(),
            audio_s,
            errs as f64 / words.max(1) as f64 * 100.0,
            errs,
            words,
            audio_s / comp_s,
            f_s / comp_s * 100.0,
            e_s / comp_s * 100.0,
            d_s / comp_s * 100.0,
            p50,
        );
        if suite.name != "bulgarian" {
            en_errs += errs;
            en_words += words;
        }
        all_audio += audio_s;
        all_comp += comp_s;
    }
    println!("---");
    println!(
        "ENGLISH TOTAL: WER={:.2}% ({en_errs}/{en_words}) | ALL AUDIO: {all_audio:.1}s in {all_comp:.2}s ({:.1}x RT)",
        en_errs as f64 / en_words.max(1) as f64 * 100.0,
        all_audio / all_comp
    );
    Ok(())
}

fn run_suites_parakeet(dir: &Path, flags: &[String]) -> Result<()> {
    let threads = flag_usize(flags, "--threads", 6);
    let dec_threads = flag_usize(flags, "--dec-threads", 1);
    let fp32_dec = has_flag(flags, "--fp32-decoder");
    let precise_qmm = has_flag(flags, "--precise-qmm");
    let no_mem_pattern = has_flag(flags, "--no-mem-pattern");
    let rust_mel = has_flag(flags, "--rust-mel");
    let skip_bg = has_flag(flags, "--skip-bg");

    let env = ort::init().with_name("dictum-suites").build()?;
    let (vocab, blank) = parse_vocab(&dir.join("vocab.txt"))?;
    let vocab_size = vocab.len();
    let mel = MelExtractor::nemo128(2.0f32.powi(-24));

    let dec_name = if fp32_dec { "decoder_joint-model.onnx" } else { "decoder_joint-model.int8.onnx" };
    let t_load = Instant::now();
    let mut pre = build_session(&env, &dir.join("nemo128.onnx"), |b| Ok(b.with_intra_threads(1)?))?;
    let mut enc = build_session(&env, &dir.join("encoder-model.int8.onnx"), |mut b| {
        if threads > 0 {
            b = b.with_intra_threads(threads)?;
        }
        if precise_qmm {
            b = b.with_precise_qmm()?;
        }
        if no_mem_pattern {
            b = b.with_memory_pattern(false)?;
        }
        Ok(b)
    })?;
    let mut dec = build_session(&env, &dir.join(dec_name), |mut b| {
        if dec_threads > 0 {
            b = b.with_intra_threads(dec_threads)?;
        }
        if no_mem_pattern {
            b = b.with_memory_pattern(false)?;
        }
        Ok(b)
    })?;

    let state_shape = |name: &str| -> Result<Vec<usize>> {
        let inp = dec.inputs().iter().find(|i| i.name() == name).context("missing state")?;
        let dims = inp.dtype().tensor_shape().context("not tensor")?;
        Ok(vec![dims[0].max(1) as usize, 1, dims[2].max(1) as usize])
    };
    let s1_shape = state_shape("input_states_1")?;
    let s2_shape = state_shape("input_states_2")?;
    let targets_i64 =
        dec.inputs().iter().find(|i| i.name() == "targets").and_then(|i| i.dtype().tensor_type())
            == Some(TensorElementType::Int64);

    let transcribe = |audio: &[f32],
                      pre: &mut Session,
                      enc: &mut Session,
                      dec: &mut Session|
     -> Result<(String, Duration, Duration, Duration)> {
        let t0 = Instant::now();
        let (fshape, feats_owned, fl) = if rust_mel {
            let (feats, n_frames) = mel.compute_normalized(audio);
            (vec![1usize, 128, n_frames], feats, [n_frames as i64])
        } else {
            let lens = [audio.len() as i64];
            let pre_out = pre.run(ort::inputs![
                "waveforms" => TensorRef::from_array_view(([1usize, audio.len()], audio))?,
                "waveforms_lens" => TensorRef::from_array_view(([1usize], &lens[..]))?,
            ])?;
            let (fshape, feats) = pre_out["features"].try_extract_tensor::<f32>()?;
            let fshape: Vec<usize> = fshape.iter().map(|&d| d as usize).collect();
            let (_, flens) = pre_out["features_lens"].try_extract_tensor::<i64>()?;
            (fshape, feats.to_vec(), [flens[0]])
        };
        let d_feat = t0.elapsed();

        let t1 = Instant::now();
        let enc_out = enc.run(ort::inputs![
            "audio_signal" => TensorRef::from_array_view((fshape, feats_owned.as_slice()))?,
            "length" => TensorRef::from_array_view(([1usize], &fl[..]))?,
        ])?;
        let (eshape, encoded) = enc_out["outputs"].try_extract_tensor::<f32>()?;
        let (dim, frames) = (eshape[1] as usize, eshape[2] as usize);
        let (_, elens) = enc_out["encoded_lengths"].try_extract_tensor::<i64>()?;
        let valid = (elens[0].max(0) as usize).min(frames);
        let mut by_frame = vec![0f32; valid * dim];
        for d in 0..dim {
            let row = &encoded[d * frames..d * frames + valid];
            for (t, &v) in row.iter().enumerate() {
                by_frame[t * dim + d] = v;
            }
        }
        let d_enc = t1.elapsed();

        let t2 = Instant::now();
        let mut state1 = vec![0f32; s1_shape.iter().product()];
        let mut state2 = vec![0f32; s2_shape.iter().product()];
        let mut t = 0usize;
        let mut emitted = 0usize;
        let mut last = blank;
        let mut tokens = Vec::new();
        while t < valid {
            let frame = &by_frame[t * dim..(t + 1) * dim];
            let ti32 = [last as i32];
            let ti64 = [last as i64];
            let li32 = [1i32];
            let li64 = [1i64];
            let (targets, tlen) = if targets_i64 {
                (
                    TensorRef::from_array_view(([1usize, 1], &ti64[..]))?.into_dyn(),
                    TensorRef::from_array_view(([1usize], &li64[..]))?.into_dyn(),
                )
            } else {
                (
                    TensorRef::from_array_view(([1usize, 1], &ti32[..]))?.into_dyn(),
                    TensorRef::from_array_view(([1usize], &li32[..]))?.into_dyn(),
                )
            };
            let out = dec.run(ort::inputs![
                "encoder_outputs" => TensorRef::from_array_view(([1usize, dim, 1], frame))?,
                "targets" => targets,
                "target_length" => tlen,
                "input_states_1" => TensorRef::from_array_view((s1_shape.clone(), &state1[..]))?,
                "input_states_2" => TensorRef::from_array_view((s2_shape.clone(), &state2[..]))?,
            ])?;
            let (_, logits) = out["outputs"].try_extract_tensor::<f32>()?;
            let token = argmax(&logits[..vocab_size]);
            let skip = argmax(&logits[vocab_size..]);
            if token != blank {
                let (_, s1) = out["output_states_1"].try_extract_tensor::<f32>()?;
                let (_, s2) = out["output_states_2"].try_extract_tensor::<f32>()?;
                state1.copy_from_slice(s1);
                state2.copy_from_slice(s2);
                tokens.push(token);
                last = token;
                emitted += 1;
            }
            if skip > 0 {
                t += skip;
                emitted = 0;
            } else if token == blank || emitted >= 10 {
                t += 1;
                emitted = 0;
            }
        }
        let text = decode_sp_tokens(&vocab, &tokens);
        let d_dec = t2.elapsed();
        Ok((text, d_feat, d_enc, d_dec))
    };

    // Warmup
    let warmup = vec![0.0f32; 16_000];
    let _ = transcribe(&warmup, &mut pre, &mut enc, &mut dec)?;
    println!(
        "Model: {} | dec={} (t={dec_threads}) | threads={threads} rust_mel={rust_mel} precise_qmm={precise_qmm} no_mem_pattern={no_mem_pattern} | loaded in {:.2?}",
        dir.file_name().unwrap_or_default().to_string_lossy(),
        dec_name,
        t_load.elapsed()
    );
    println!(
        "{:<24} {:>5} {:>7} {:>8} {:>7} {:>7} {:>7} {:>7} {:>7}",
        "Suite", "Utts", "Audio", "WER", "Errs", "RTFx", "p50ms", "p95ms", "maxms"
    );

    let suites = load_all_suites(skip_bg);
    let (mut en_errs, mut en_words, mut all_audio, mut all_comp) = (0usize, 0usize, 0.0f64, 0.0f64);
    for suite in &suites {
        let (mut errs, mut words, mut audio_s, mut comp_s) = (0usize, 0usize, 0.0f64, 0.0f64);
        let mut lats = Vec::new();
        for u in &suite.utterances {
            let t0 = Instant::now();
            let (text, _, _, _) = transcribe(&u.audio, &mut pre, &mut enc, &mut dec)?;
            let dt = t0.elapsed().as_secs_f64();
            let r = normalize_unicode(&u.reference);
            let h = normalize_unicode(&text);
            errs += common::word_errors(&r, &h);
            words += r.len();
            audio_s += u.audio.len() as f64 / 16_000.0;
            comp_s += dt;
            lats.push(dt * 1000.0);
        }
        lats.sort_by(f64::total_cmp);
        let p50 = lats[lats.len() / 2];
        let p95 = lats[((lats.len() as f64 * 0.95) as usize).min(lats.len() - 1)];
        let max = *lats.last().unwrap_or(&0.0);
        println!(
            "{:<24} {:>5} {:6.1}s {:7.2}% {:>4}/{:<4} {:6.1}x {:6.0}ms {:6.0}ms {:6.0}ms",
            suite.name,
            suite.utterances.len(),
            audio_s,
            errs as f64 / words.max(1) as f64 * 100.0,
            errs,
            words,
            audio_s / comp_s,
            p50,
            p95,
            max,
        );
        if suite.name != "bulgarian" {
            en_errs += errs;
            en_words += words;
        }
        all_audio += audio_s;
        all_comp += comp_s;
    }
    println!("---");
    println!(
        "ENGLISH TOTAL: WER={:.2}% ({en_errs}/{en_words}) | ALL AUDIO: {all_audio:.1}s in {all_comp:.2}s ({:.1}x RT)",
        en_errs as f64 / en_words.max(1) as f64 * 100.0,
        all_audio / all_comp
    );
    Ok(())
}

// ============================================================================
// Cache-Aware Streaming Benchmark (Nemotron 3.5 INT8 / INT4 / Sherpa Nemotron / EOU 120M)
// ============================================================================

fn run_stream(dir: &Path, flags: &[String]) -> Result<()> {
    let threads = flag_usize(flags, "--threads", 6);
    let lang_id = flag_i64(flags, "--lang-id", 101);
    let skip_bg = has_flag(flags, "--skip-bg");
    let show_samples = has_flag(flags, "--show-samples");
    let dir_name = dir.file_name().unwrap_or_default().to_string_lossy();

    if dir.join("vocab.json").is_file() {
        run_stream_nemotron35_int8(dir, threads, lang_id, skip_bg, show_samples)
    } else if dir.join("joint.onnx").is_file() {
        run_stream_nemotron35_int4(dir, threads, lang_id, skip_bg, show_samples)
    } else if dir.join("joiner.int8.onnx").is_file() {
        run_stream_sherpa_nemotron(dir, threads, skip_bg, show_samples)
    } else if dir.join("decoder_joint-model.int8.onnx").is_file() {
        run_offline_eou120m(dir, threads, skip_bg, show_samples)
    } else {
        bail!("unrecognized model directory {dir_name}")
    }
}

fn eval_streaming_suites(
    label: &str,
    skip_bg: bool,
    show_samples: bool,
    mut run_utt: impl FnMut(&str, &[f32]) -> Result<(String, Duration, Duration)>,
) -> Result<()> {
    println!("=== {label} ===");
    println!(
        "{:<24} {:>5} {:>7} {:>8} {:>9} {:>7} {:>9} {:>9} {:>9}",
        "Suite", "Utts", "Audio", "WER", "Errs", "RTFx", "Rel_p50", "Rel_p95", "Rel_max"
    );
    let suites = load_all_suites(skip_bg);
    let (mut en_errs, mut en_words, mut all_audio, mut all_comp) = (0usize, 0usize, 0.0f64, 0.0f64);
    let mut all_rel = Vec::new();
    for suite in &suites {
        let (mut errs, mut words, mut audio_s, mut comp_s) = (0usize, 0usize, 0.0f64, 0.0f64);
        let mut rel_lats = Vec::new();
        for (idx, u) in suite.utterances.iter().enumerate() {
            let (text, total_dur, release_dur) = run_utt(&suite.name, &u.audio)?;
            let r = normalize_unicode(&u.reference);
            let h = normalize_unicode(&text);
            let e = common::word_errors(&r, &h);
            errs += e;
            words += r.len();
            audio_s += u.audio.len() as f64 / 16_000.0;
            comp_s += total_dur.as_secs_f64();
            let rel_ms = release_dur.as_secs_f64() * 1000.0;
            rel_lats.push(rel_ms);
            all_rel.push(rel_ms);
            if show_samples && idx < 3 {
                println!("  [{}] REF: {}", u.id, u.reference);
                println!("  [{}] HYP: {}", u.id, text);
            }
        }
        rel_lats.sort_by(f64::total_cmp);
        let p50 = rel_lats[rel_lats.len() / 2];
        let p95 = rel_lats[((rel_lats.len() as f64 * 0.95) as usize).min(rel_lats.len() - 1)];
        let max = *rel_lats.last().unwrap_or(&0.0);
        println!(
            "{:<24} {:>5} {:6.1}s {:7.2}% {:>4}/{:<4} {:6.1}x {:7.1}ms {:7.1}ms {:7.1}ms",
            suite.name,
            suite.utterances.len(),
            audio_s,
            errs as f64 / words.max(1) as f64 * 100.0,
            errs,
            words,
            audio_s / comp_s,
            p50,
            p95,
            max,
        );
        if suite.name != "bulgarian" {
            en_errs += errs;
            en_words += words;
        }
        all_audio += audio_s;
        all_comp += comp_s;
    }
    all_rel.sort_by(f64::total_cmp);
    let p50 = all_rel[all_rel.len() / 2];
    let p95 = all_rel[((all_rel.len() as f64 * 0.95) as usize).min(all_rel.len() - 1)];
    let max = *all_rel.last().unwrap_or(&0.0);
    println!("---");
    println!(
        "ENGLISH TOTAL: WER={:.2}% ({en_errs}/{en_words}) | ALL AUDIO: {all_audio:.1}s in {all_comp:.2}s ({:.1}x RT) | RELEASE LATENCY: p50={p50:.1}ms p95={p95:.1}ms max={max:.1}ms",
        en_errs as f64 / en_words.max(1) as f64 * 100.0,
        all_audio / all_comp
    );
    Ok(())
}

/// soniqo/Nemotron-3.5-ASR-Streaming-Multilingual-0.6B-ONNX-INT8 (320ms chunks, static shapes)
fn run_stream_nemotron35_int8(
    dir: &Path,
    threads: usize,
    lang_id: i64,
    skip_bg: bool,
    show_samples: bool,
) -> Result<()> {
    let env = ort::init().with_name("dictum-nem35-int8").build()?;
    let t_load = Instant::now();
    let (vocab, blank) = parse_vocab(&dir.join("vocab.json"))?;
    let mut enc = build_session(&env, &dir.join("encoder.onnx"), |b| Ok(b.with_intra_threads(threads)?))?;
    let mut dec = build_session(&env, &dir.join("decoder.onnx"), |b| Ok(b.with_intra_threads(1)?))?;
    let mut joint = build_session(&env, &dir.join("joint.onnx"), |b| Ok(b.with_intra_threads(1)?))?;
    let mel = MelExtractor::nemo128(5.960_464_5e-8);
    let load_dur = t_load.elapsed();

    let mut run_one = |suite: &str, audio: &[f32]| -> Result<(String, Duration, Duration)> {
        // Tail padding (320ms = 5120 samples) so final word flushes through right-context lookahead
        let mut padded = audio.to_vec();
        padded.extend(std::iter::repeat_n(0.0f32, 5120));
        let t_all = Instant::now();
        let (all_mel, total_frames) = mel.compute(&padded);
        let mel_per_frame = t_all.elapsed().as_secs_f64() / total_frames.max(1) as f64;

        let mut pre_cache = vec![0.0f32; 128 * 9];
        let mut cache_ch = vec![0.0f32; 24 * 56 * 1024];
        let mut cache_tm = vec![0.0f32; 24 * 1024 * 8];
        let mut cache_len = [0i32];

        // language_mask: [1, 128] one-hot (101=auto, 0=en-US, 30=bg-BG)
        let mut lang_mask = vec![0.0f32; 128];
        let lid = if lang_id >= 0 {
            lang_id as usize
        } else if suite == "bulgarian" {
            30
        } else {
            0
        };
        lang_mask[lid.min(127)] = 1.0;

        let mut h = vec![0.0f32; 2 * 640];
        let mut c = vec![0.0f32; 2 * 640];
        let mut dec_out = vec![0.0f32; 640];
        {
            let tok = [blank as i64];
            let out = dec.run(ort::inputs![
                "token" => TensorRef::from_array_view(([1usize, 1], &tok[..]))?,
                "h" => TensorRef::from_array_view(([2usize, 1, 640], h.as_slice()))?,
                "c" => TensorRef::from_array_view(([2usize, 1, 640], c.as_slice()))?,
            ])?;
            dec_out.copy_from_slice(out["decoder_output"].try_extract_tensor::<f32>()?.1);
            h.copy_from_slice(out["h_out"].try_extract_tensor::<f32>()?.1);
            c.copy_from_slice(out["c_out"].try_extract_tensor::<f32>()?.1);
        }

        let mut tokens = Vec::new();
        let mut chunk_buf = vec![0.0f32; 128 * 32];
        let mut pos = 0usize;
        let mut last_chunk_dur = Duration::ZERO;
        while pos < total_frames {
            let t_c = Instant::now();
            let take = (total_frames - pos).min(32);
            chunk_buf.fill(0.0);
            for m in 0..128 {
                chunk_buf[m * 32..m * 32 + take]
                    .copy_from_slice(&all_mel[m * total_frames + pos..m * total_frames + pos + take]);
            }
            let alen = [take as i32];
            let enc_out = enc.run(ort::inputs![
                "audio_signal" => TensorRef::from_array_view(([1usize, 128, 32], chunk_buf.as_slice()))?,
                "audio_length" => TensorRef::from_array_view(([1usize], &alen[..]))?,
                "language_mask" => TensorRef::from_array_view(([1usize, 128], lang_mask.as_slice()))?,
                "pre_cache" => TensorRef::from_array_view(([1usize, 128, 9], pre_cache.as_slice()))?,
                "cache_last_channel" => TensorRef::from_array_view(([24usize, 1, 56, 1024], cache_ch.as_slice()))?,
                "cache_last_time" => TensorRef::from_array_view(([24usize, 1, 1024, 8], cache_tm.as_slice()))?,
                "cache_last_channel_len" => TensorRef::from_array_view(([1usize], &cache_len[..]))?,
            ])?;
            let (_, encoded) = enc_out["encoded_output"].try_extract_tensor::<f32>()?;
            let (_, elen) = enc_out["encoded_length"].try_extract_tensor::<i32>()?;
            pre_cache.copy_from_slice(enc_out["new_pre_cache"].try_extract_tensor::<f32>()?.1);
            cache_ch.copy_from_slice(enc_out["new_cache_last_channel"].try_extract_tensor::<f32>()?.1);
            cache_tm.copy_from_slice(enc_out["new_cache_last_time"].try_extract_tensor::<f32>()?.1);
            cache_len[0] = enc_out["new_cache_last_channel_len"].try_extract_tensor::<i32>()?.1[0];

            // encoded_output is [1, 4, 1024]
            let valid = (elen[0].max(0) as usize).min(4);
            for f in 0..valid {
                let frame = &encoded[f * 1024..(f + 1) * 1024];
                for _ in 0..10 {
                    let j_out = joint.run(ort::inputs![
                        "encoder_output" => TensorRef::from_array_view(([1usize, 1, 1024], frame))?,
                        "decoder_output" => TensorRef::from_array_view(([1usize, 1, 640], dec_out.as_slice()))?,
                    ])?;
                    let (_, logits) = j_out["logits"].try_extract_tensor::<f32>()?;
                    let tok = argmax(logits);
                    if tok == blank {
                        break;
                    }
                    tokens.push(tok);
                    let ti = [tok as i64];
                    let dout = dec.run(ort::inputs![
                        "token" => TensorRef::from_array_view(([1usize, 1], &ti[..]))?,
                        "h" => TensorRef::from_array_view(([2usize, 1, 640], h.as_slice()))?,
                        "c" => TensorRef::from_array_view(([2usize, 1, 640], c.as_slice()))?,
                    ])?;
                    dec_out.copy_from_slice(dout["decoder_output"].try_extract_tensor::<f32>()?.1);
                    h.copy_from_slice(dout["h_out"].try_extract_tensor::<f32>()?.1);
                    c.copy_from_slice(dout["c_out"].try_extract_tensor::<f32>()?.1);
                }
            }
            last_chunk_dur = t_c.elapsed() + Duration::from_secs_f64(mel_per_frame * take as f64);
            pos += take;
        }
        Ok((decode_sp_tokens(&vocab, &tokens), t_all.elapsed(), last_chunk_dur))
    };

    // Warmup
    let _ = run_one("fixtures", &vec![0.0f32; 16_000])?;
    let label = format!(
        "Nemotron-3.5-Streaming-0.6B INT8 (320ms chunk, lang_id={lang_id}, threads={threads}, loaded {load_dur:.2?})"
    );
    eval_streaming_suites(&label, skip_bg, show_samples, run_one)
}

/// onnx-community/nemotron-3.5-asr-streaming-0.6b-onnx-int4 (560ms chunks, static shapes)
fn run_stream_nemotron35_int4(
    dir: &Path,
    threads: usize,
    lang_id: i64,
    skip_bg: bool,
    show_samples: bool,
) -> Result<()> {
    let env = ort::init().with_name("dictum-nem35-int4").build()?;
    let t_load = Instant::now();
    let (vocab, blank) = parse_vocab(&dir.join("vocab.txt"))?;
    let mut enc = build_session(&env, &dir.join("encoder.onnx"), |b| Ok(b.with_intra_threads(threads)?))?;
    let mut dec = build_session(&env, &dir.join("decoder.onnx"), |b| Ok(b.with_intra_threads(1)?))?;
    let mut joint = build_session(&env, &dir.join("joint.onnx"), |b| Ok(b.with_intra_threads(1)?))?;
    let mel = MelExtractor::nemo128(5.960_464_5e-8);
    let load_dur = t_load.elapsed();

    let mut run_one = |suite: &str, audio: &[f32]| -> Result<(String, Duration, Duration)> {
        let mut padded = audio.to_vec();
        padded.extend(std::iter::repeat_n(0.0f32, 6400));
        let t_all = Instant::now();
        let (all_mel, total_frames) = mel.compute(&padded);
        let mel_per_frame = t_all.elapsed().as_secs_f64() / total_frames.max(1) as f64;

        let mut pre_cache = vec![0.0f32; 9 * 128]; // [9, 128]
        let mut cache_ch = vec![0.0f32; 24 * 56 * 1024];
        let mut cache_tm = vec![0.0f32; 24 * 1024 * 8];
        let mut cache_len = [0i64];
        let lid = if lang_id >= 0 {
            lang_id
        } else if suite == "bulgarian" {
            30
        } else {
            0
        };
        let lang_arr = [lid];

        let mut h = vec![0.0f32; 2 * 640];
        let mut c = vec![0.0f32; 2 * 640];
        let mut dec_out = vec![0.0f32; 640];
        {
            let tok = [blank as i64];
            let out = dec.run(ort::inputs![
                "targets" => TensorRef::from_array_view(([1usize, 1], &tok[..]))?,
                "h_in" => TensorRef::from_array_view(([2usize, 1, 640], h.as_slice()))?,
                "c_in" => TensorRef::from_array_view(([2usize, 1, 640], c.as_slice()))?,
            ])?;
            dec_out.copy_from_slice(out["decoder_output"].try_extract_tensor::<f32>()?.1);
            h.copy_from_slice(out["h_out"].try_extract_tensor::<f32>()?.1);
            c.copy_from_slice(out["c_out"].try_extract_tensor::<f32>()?.1);
        }

        let mut tokens = Vec::new();
        let mut chunk_buf = vec![0.0f32; 65 * 128]; // [1, 65, 128]
        let mut pos = 0usize;
        let mut last_chunk_dur = Duration::ZERO;
        while pos < total_frames {
            let t_c = Instant::now();
            let take = (total_frames - pos).min(56);
            chunk_buf.fill(0.0);
            chunk_buf[..9 * 128].copy_from_slice(&pre_cache);
            for t in 0..take {
                for m in 0..128 {
                    chunk_buf[(9 + t) * 128 + m] = all_mel[m * total_frames + pos + t];
                }
            }
            // Update pre_cache with last 9 frames of [9 + take]
            let end_in_buf = 9 + take;
            pre_cache.copy_from_slice(&chunk_buf[(end_in_buf - 9) * 128..end_in_buf * 128]);

            let slen = [(9 + take) as i64];
            let enc_out = enc.run(ort::inputs![
                "audio_signal" => TensorRef::from_array_view(([1usize, 65, 128], chunk_buf.as_slice()))?,
                "length" => TensorRef::from_array_view(([1usize], &slen[..]))?,
                "cache_last_channel" => TensorRef::from_array_view(([1usize, 24, 56, 1024], cache_ch.as_slice()))?,
                "cache_last_time" => TensorRef::from_array_view(([1usize, 24, 1024, 8], cache_tm.as_slice()))?,
                "cache_last_channel_len" => TensorRef::from_array_view(([1usize], &cache_len[..]))?,
                "lang_id" => TensorRef::from_array_view(([1usize], &lang_arr[..]))?,
            ])?;
            let (_, encoded) = enc_out["outputs"].try_extract_tensor::<f32>()?;
            let (_, elen) = enc_out["encoded_lengths"].try_extract_tensor::<i64>()?;
            cache_ch.copy_from_slice(enc_out["cache_last_channel_next"].try_extract_tensor::<f32>()?.1);
            cache_tm.copy_from_slice(enc_out["cache_last_time_next"].try_extract_tensor::<f32>()?.1);
            cache_len[0] = enc_out["cache_last_channel_len_next"].try_extract_tensor::<i64>()?.1[0];

            // outputs is [1, 7, 1024]
            let valid = (elen[0].max(0) as usize).min(7);
            for f in 0..valid {
                let frame = &encoded[f * 1024..(f + 1) * 1024];
                for _ in 0..10 {
                    let j_out = joint.run(ort::inputs![
                        "encoder_output" => TensorRef::from_array_view(([1usize, 1, 1024], frame))?,
                        "decoder_output" => TensorRef::from_array_view(([1usize, 1, 640], dec_out.as_slice()))?,
                    ])?;
                    let (_, logits) = j_out["joint_output"].try_extract_tensor::<f32>()?;
                    let tok = argmax(logits);
                    if tok == blank {
                        break;
                    }
                    tokens.push(tok);
                    let ti = [tok as i64];
                    let dout = dec.run(ort::inputs![
                        "targets" => TensorRef::from_array_view(([1usize, 1], &ti[..]))?,
                        "h_in" => TensorRef::from_array_view(([2usize, 1, 640], h.as_slice()))?,
                        "c_in" => TensorRef::from_array_view(([2usize, 1, 640], c.as_slice()))?,
                    ])?;
                    dec_out.copy_from_slice(dout["decoder_output"].try_extract_tensor::<f32>()?.1);
                    h.copy_from_slice(dout["h_out"].try_extract_tensor::<f32>()?.1);
                    c.copy_from_slice(dout["c_out"].try_extract_tensor::<f32>()?.1);
                }
            }
            last_chunk_dur = t_c.elapsed() + Duration::from_secs_f64(mel_per_frame * take as f64);
            pos += take;
        }
        Ok((decode_sp_tokens(&vocab, &tokens), t_all.elapsed(), last_chunk_dur))
    };

    let _ = run_one("fixtures", &vec![0.0f32; 16_000])?;
    let label = format!(
        "Nemotron-3.5-Streaming-0.6B INT4 (560ms chunk, lang_id={lang_id}, threads={threads}, loaded {load_dur:.2?})"
    );
    eval_streaming_suites(&label, skip_bg, show_samples, run_one)
}

/// csukuangfj2/sherpa-onnx-nemotron-speech-streaming-en-0.6b-560ms-int8 (560ms chunks)
fn run_stream_sherpa_nemotron(dir: &Path, threads: usize, skip_bg: bool, show_samples: bool) -> Result<()> {
    let env = ort::init().with_name("dictum-sherpa-nem").build()?;
    let t_load = Instant::now();
    let (vocab, blank) = parse_vocab(&dir.join("tokens.txt"))?;
    let mut enc =
        build_session(&env, &dir.join("encoder.int8.onnx"), |b| Ok(b.with_intra_threads(threads)?))?;
    let mut dec = build_session(&env, &dir.join("decoder.int8.onnx"), |b| Ok(b.with_intra_threads(1)?))?;
    let mut joiner = build_session(&env, &dir.join("joiner.int8.onnx"), |b| Ok(b.with_intra_threads(1)?))?;
    let (window_size, chunk_shift, cache_ch_dim, cache_tm_dim) = {
        let meta = enc.metadata()?;
        let meta_usize = |k: &str, default: usize| -> usize {
            meta.custom(k).and_then(|v| v.parse().ok()).unwrap_or(default)
        };
        (
            meta_usize("window_size", 65),
            meta_usize("chunk_shift", 56),
            meta_usize("cache_last_channel_dim2", 70),
            meta_usize("cache_last_time_dim3", 8),
        )
    };
    println!(
        "sherpa metadata: window_size={window_size} chunk_shift={chunk_shift} cache_ch_dim={cache_ch_dim} cache_tm_dim={cache_tm_dim}"
    );
    let pre_cache_len = window_size.saturating_sub(chunk_shift);
    let mel = MelExtractor::nemo128(2.0f32.powi(-24));
    let load_dur = t_load.elapsed();

    let mut run_one = |_suite: &str, audio: &[f32]| -> Result<(String, Duration, Duration)> {
        let mut padded = audio.to_vec();
        padded.extend(std::iter::repeat_n(0.0f32, 6400));
        let t_all = Instant::now();
        let (all_mel, total_frames) = mel.compute(&padded);
        let mel_per_frame = t_all.elapsed().as_secs_f64() / total_frames.max(1) as f64;

        let mut pre_cache = vec![0.0f32; 128 * pre_cache_len];
        let mut cache_ch = vec![0.0f32; 24 * cache_ch_dim * 1024];
        let mut cache_tm = vec![0.0f32; 24 * 1024 * cache_tm_dim];
        let mut cache_len = [0i64];

        let mut h = vec![0.0f32; 2 * 640];
        let mut c = vec![0.0f32; 2 * 640];
        let mut dec_out = vec![0.0f32; 640];
        let tlen_1 = [1i32];
        {
            let tok = [blank as i32];
            let out = dec.run(ort::inputs![
                "targets" => TensorRef::from_array_view(([1usize, 1], &tok[..]))?,
                "target_length" => TensorRef::from_array_view(([1usize], &tlen_1[..]))?,
                "states.1" => TensorRef::from_array_view(([2usize, 1, 640], h.as_slice()))?,
                "onnx::Slice_3" => TensorRef::from_array_view(([2usize, 1, 640], c.as_slice()))?,
            ])?;
            dec_out.copy_from_slice(out["outputs"].try_extract_tensor::<f32>()?.1);
            h.copy_from_slice(out["states"].try_extract_tensor::<f32>()?.1);
            c.copy_from_slice(out["162"].try_extract_tensor::<f32>()?.1);
        }

        let mut tokens = Vec::new();
        let mut chunk_buf = vec![0.0f32; 128 * window_size];
        let mut frame = vec![0.0f32; 1024];
        let mut pos = 0usize;
        let mut last_chunk_dur = Duration::ZERO;
        while pos < total_frames {
            let t_c = Instant::now();
            let take = (total_frames - pos).min(chunk_shift);
            chunk_buf.fill(0.0);
            for m in 0..128 {
                chunk_buf[m * window_size..m * window_size + pre_cache_len]
                    .copy_from_slice(&pre_cache[m * pre_cache_len..(m + 1) * pre_cache_len]);
                chunk_buf[m * window_size + pre_cache_len..m * window_size + pre_cache_len + take]
                    .copy_from_slice(&all_mel[m * total_frames + pos..m * total_frames + pos + take]);
                if pre_cache_len > 0 {
                    let end = pre_cache_len + take;
                    pre_cache[m * pre_cache_len..(m + 1) * pre_cache_len].copy_from_slice(
                        &chunk_buf[m * window_size + end - pre_cache_len..m * window_size + end],
                    );
                }
            }
            let slen = [window_size as i64];
            let enc_out = enc.run(ort::inputs![
                "audio_signal" => TensorRef::from_array_view(([1usize, 128, window_size], chunk_buf.as_slice()))?,
                "length" => TensorRef::from_array_view(([1usize], &slen[..]))?,
                "cache_last_channel" => TensorRef::from_array_view(([1usize, 24, cache_ch_dim, 1024], cache_ch.as_slice()))?,
                "cache_last_time" => TensorRef::from_array_view(([1usize, 24, 1024, cache_tm_dim], cache_tm.as_slice()))?,
                "cache_last_channel_len" => TensorRef::from_array_view(([1usize], &cache_len[..]))?,
            ])?;
            let (eshape, encoded) = enc_out["outputs"].try_extract_tensor::<f32>()?;
            let (_, elen) = enc_out["encoded_lengths"].try_extract_tensor::<i64>()?;
            let (_, nch) = enc_out["cache_last_channel_next"].try_extract_tensor::<f32>()?;
            let (_, ntm) = enc_out["cache_last_time_next"].try_extract_tensor::<f32>()?;
            cache_ch.copy_from_slice(nch);
            cache_tm.copy_from_slice(ntm);
            cache_len[0] = enc_out["cache_last_channel_next_len"].try_extract_tensor::<i64>()?.1[0];

            // outputs is [1, 1024, T]
            let frames = eshape[2] as usize;
            let valid = (elen[0].max(0) as usize).min(frames);
            for f in 0..valid {
                for d in 0..1024 {
                    frame[d] = encoded[d * frames + f];
                }
                for _ in 0..10 {
                    let j_out = joiner.run(ort::inputs![
                        "encoder_outputs" => TensorRef::from_array_view(([1usize, 1024, 1], frame.as_slice()))?,
                        "decoder_outputs" => TensorRef::from_array_view(([1usize, 640, 1], dec_out.as_slice()))?,
                    ])?;
                    let (_, logits) = j_out["outputs"].try_extract_tensor::<f32>()?;
                    let tok = argmax(logits);
                    if tok == blank {
                        break;
                    }
                    tokens.push(tok);
                    let ti = [tok as i32];
                    let dout = dec.run(ort::inputs![
                        "targets" => TensorRef::from_array_view(([1usize, 1], &ti[..]))?,
                        "target_length" => TensorRef::from_array_view(([1usize], &tlen_1[..]))?,
                        "states.1" => TensorRef::from_array_view(([2usize, 1, 640], h.as_slice()))?,
                        "onnx::Slice_3" => TensorRef::from_array_view(([2usize, 1, 640], c.as_slice()))?,
                    ])?;
                    dec_out.copy_from_slice(dout["outputs"].try_extract_tensor::<f32>()?.1);
                    h.copy_from_slice(dout["states"].try_extract_tensor::<f32>()?.1);
                    c.copy_from_slice(dout["162"].try_extract_tensor::<f32>()?.1);
                }
            }
            last_chunk_dur = t_c.elapsed() + Duration::from_secs_f64(mel_per_frame * take as f64);
            pos += take;
        }
        Ok((decode_sp_tokens(&vocab, &tokens), t_all.elapsed(), last_chunk_dur))
    };

    let _ = run_one("fixtures", &vec![0.0f32; 16_000])?;
    let label = format!(
        "Nemotron-Speech-Streaming-EN-0.6B INT8 (560ms chunk, threads={threads}, loaded {load_dur:.2?})"
    );
    eval_streaming_suites(&label, skip_bg, show_samples, run_one)
}

/// ysdede/parakeet-realtime-eou-120m-v1-onnx (120M INT8)
fn run_offline_eou120m(dir: &Path, threads: usize, skip_bg: bool, show_samples: bool) -> Result<()> {
    let env = ort::init().with_name("dictum-eou120m").build()?;
    let t_load = Instant::now();
    let (vocab, blank) = parse_vocab(&dir.join("vocab.txt"))?;
    let mut enc =
        build_session(&env, &dir.join("encoder-model.int8.onnx"), |b| Ok(b.with_intra_threads(threads)?))?;
    let mut dec =
        build_session(&env, &dir.join("decoder_joint-model.int8.onnx"), |b| Ok(b.with_intra_threads(1)?))?;
    let mel = MelExtractor::nemo128(2.0f32.powi(-24));
    let load_dur = t_load.elapsed();

    let mut run_one = |_suite: &str, audio: &[f32]| -> Result<(String, Duration, Duration)> {
        let t_all = Instant::now();
        let (feats, n_frames) = mel.compute(audio);
        let fl = [n_frames as i64];
        let enc_out = enc.run(ort::inputs![
            "audio_signal" => TensorRef::from_array_view(([1usize, 128, n_frames], feats.as_slice()))?,
            "length" => TensorRef::from_array_view(([1usize], &fl[..]))?,
        ])?;
        let (eshape, encoded) = enc_out["outputs"].try_extract_tensor::<f32>()?;
        let (dim, frames) = (eshape[1] as usize, eshape[2] as usize);

        let mut s1 = vec![0.0f32; 640];
        let mut s2 = vec![0.0f32; 640];
        let mut last = blank;
        let mut tokens = Vec::new();
        let mut frame = vec![0.0f32; dim];
        for f in 0..frames {
            for d in 0..dim {
                frame[d] = encoded[d * frames + f];
            }
            for _ in 0..10 {
                let ti = [last as i32];
                let out = dec.run(ort::inputs![
                    "encoder_outputs" => TensorRef::from_array_view(([1usize, dim, 1], frame.as_slice()))?,
                    "targets" => TensorRef::from_array_view(([1usize, 1], &ti[..]))?,
                    "input_states_1" => TensorRef::from_array_view(([1usize, 1, 640], s1.as_slice()))?,
                    "input_states_2" => TensorRef::from_array_view(([1usize, 1, 640], s2.as_slice()))?,
                ])?;
                let (_, logits) = out["outputs"].try_extract_tensor::<f32>()?;
                let vlen = vocab.len();
                let step_logits = &logits[logits.len().saturating_sub(vlen)..];
                let tok = argmax(step_logits);
                if tok == blank {
                    break;
                }
                s1.copy_from_slice(out["output_states_1"].try_extract_tensor::<f32>()?.1);
                s2.copy_from_slice(out["output_states_2"].try_extract_tensor::<f32>()?.1);
                tokens.push(tok);
                last = tok;
            }
        }
        let d = t_all.elapsed();
        Ok((decode_sp_tokens(&vocab, &tokens), d, d))
    };

    let _ = run_one("fixtures", &vec![0.0f32; 16_000])?;
    let label = format!("Parakeet-Realtime-EOU-120M INT8 (threads={threads}, loaded {load_dur:.2?})");
    eval_streaming_suites(&label, skip_bg, show_samples, run_one)
}

// ============================================================================
// Inspect / Profile / Sweep (existing tools)
// ============================================================================

fn run_inspect(dir: &Path) -> Result<()> {
    let env = ort::init().with_name("dictum-inspect").build()?;
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) != Some("onnx") {
            continue;
        }
        println!("=== {} ===", path.file_name().unwrap().to_string_lossy());
        let sess = build_session(&env, &path, |b| Ok(b.with_intra_threads(1)?))?;
        println!("  Inputs:");
        for i in sess.inputs() {
            println!("    {:<25} {:?}", i.name(), i.dtype());
        }
        println!("  Metadata:");
        if let Ok(meta) = sess.metadata()
            && let Ok(keys) = meta.custom_keys()
        {
            for k in keys {
                println!("    {k:<25} {:?}", meta.custom(&k));
            }
        }
    }
    Ok(())
}

fn run_profile(dir: &Path) -> Result<()> {
    let env = ort::init().with_name("dictum-profile").build()?;
    let jfk = common::load_audio(&common::audio_path("jfk"));
    let long = common::load_audio(&common::audio_path("1272-128104-0004"));

    let mut pre = build_session(&env, &dir.join("nemo128.onnx"), |b| Ok(b.with_intra_threads(1)?))?;
    let prof_prefix = std::env::temp_dir().join("dictum_enc_profile");
    let mut enc =
        build_session(&env, &dir.join("encoder-model.int8.onnx"), |b| Ok(b.with_profiling(&prof_prefix)?))?;

    for (label, audio) in [("warmup", &jfk), ("jfk", &jfk), ("long", &long)] {
        let lens = [audio.len() as i64];
        let pre_out = pre.run(ort::inputs![
            "waveforms" => TensorRef::from_array_view(([1usize, audio.len()], audio.as_slice()))?,
            "waveforms_lens" => TensorRef::from_array_view(([1usize], &lens[..]))?,
        ])?;
        let (feat_shape, features) = pre_out["features"].try_extract_tensor::<f32>()?;
        let feat_shape: Vec<usize> = feat_shape.iter().map(|&d| d as usize).collect();
        let (_, feat_lens) = pre_out["features_lens"].try_extract_tensor::<i64>()?;
        let feat_len = [feat_lens[0]];

        let t0 = Instant::now();
        let _enc_out = enc.run(ort::inputs![
            "audio_signal" => TensorRef::from_array_view((feat_shape, features))?,
            "length" => TensorRef::from_array_view(([1usize], &feat_len[..]))?,
        ])?;
        println!("{label}: encoder took {:.1} ms", t0.elapsed().as_secs_f64() * 1000.0);
    }

    let prof_file = enc.end_profiling()?;
    println!("PROFILE_JSON={prof_file}");
    Ok(())
}

fn run_ab(dir: &Path) -> Result<()> {
    let env = ort::init().with_name("dictum-ab").build()?;
    let dataset: Vec<(String, String, Vec<f32>)> = common::references()
        .into_iter()
        .map(|(id, text)| (id.clone(), text, common::load_audio(&common::audio_path(&id))))
        .collect();
    let mut pre = build_session(&env, &dir.join("nemo128.onnx"), |b| Ok(b.with_intra_threads(1)?))?;
    let mut feat_cache = Vec::with_capacity(dataset.len());
    for (_, _, audio) in &dataset {
        let lens = [audio.len() as i64];
        let pre_out = pre.run(ort::inputs![
            "waveforms" => TensorRef::from_array_view(([1usize, audio.len()], audio.as_slice()))?,
            "waveforms_lens" => TensorRef::from_array_view(([1usize], &lens[..]))?,
        ])?;
        let (feat_shape, features) = pre_out["features"].try_extract_tensor::<f32>()?;
        let feat_shape: Vec<usize> = feat_shape.iter().map(|&d| d as usize).collect();
        let (_, feat_lens) = pre_out["features_lens"].try_extract_tensor::<i64>()?;
        feat_cache.push((feat_shape, features.to_vec(), feat_lens[0]));
    }
    let total_audio_s: f64 = dataset.iter().map(|(_, _, a)| a.len() as f64 / 16_000.0).sum();

    // 1. Interleaved encoder A/B (4 rounds each)
    let mut enc_base = build_session(&env, &dir.join("encoder-model.int8.onnx"), Ok)?;
    let mut enc_opt = build_session(&env, &dir.join("encoder-model.int8.onnx"), |b| {
        Ok(b.with_intra_threads(6)?.with_memory_pattern(false)?.with_precise_qmm()?)
    })?;
    let mut enc_t0_nomem = build_session(&env, &dir.join("encoder-model.int8.onnx"), |b| {
        Ok(b.with_memory_pattern(false)?.with_precise_qmm()?)
    })?;

    let run_enc = |enc: &mut Session| -> Result<f64> {
        let t0 = Instant::now();
        for (shape, feats, len) in &feat_cache {
            let _ = enc.run(ort::inputs![
                "audio_signal" => TensorRef::from_array_view((shape.clone(), feats.as_slice()))?,
                "length" => TensorRef::from_array_view(([1usize], &[*len][..]))?,
            ])?;
        }
        Ok(t0.elapsed().as_secs_f64() * 1000.0)
    };
    // Warmup all 3
    let _ = run_enc(&mut enc_base)?;
    let _ = run_enc(&mut enc_opt)?;
    let _ = run_enc(&mut enc_t0_nomem)?;

    let (mut t_base, mut t_opt, mut t_t0) = (Vec::new(), Vec::new(), Vec::new());
    for _ in 0..3 {
        t_base.push(run_enc(&mut enc_base)?);
        t_opt.push(run_enc(&mut enc_opt)?);
        t_t0.push(run_enc(&mut enc_t0_nomem)?);
    }
    let med = |v: &mut Vec<f64>| {
        v.sort_by(f64::total_cmp);
        v[v.len() / 2]
    };
    let mb = med(&mut t_base);
    let mo = med(&mut t_opt);
    let mt0 = med(&mut t_t0);
    println!("=== Interleaved Encoder A/B (141.5s audio, 3 rounds) ===");
    println!(
        "  baseline (t=0, mem_pat=on)     : med={mb:6.0}ms ({:5.1}x RT) runs={t_base:.0?}",
        total_audio_s / (mb / 1000.0)
    );
    println!(
        "  opt      (t=6, nomem, precise) : med={mo:6.0}ms ({:5.1}x RT) runs={t_opt:.0?} ({:+.1}%)",
        total_audio_s / (mo / 1000.0),
        (mb - mo) / mb * 100.0
    );
    println!(
        "  t0_nomem (t=0, nomem, precise) : med={mt0:6.0}ms ({:5.1}x RT) runs={t_t0:.0?} ({:+.1}%)",
        total_audio_s / (mt0 / 1000.0),
        (mb - mt0) / mb * 100.0
    );

    // 2. Decoder thread sweep (INT8 vs FP32) on pre-encoded fixtures!
    let mut enc_frames = Vec::new();
    for (shape, feats, len) in &feat_cache {
        let out = enc_opt.run(ort::inputs![
            "audio_signal" => TensorRef::from_array_view((shape.clone(), feats.as_slice()))?,
            "length" => TensorRef::from_array_view(([1usize], &[*len][..]))?,
        ])?;
        let (eshape, encoded) = out["outputs"].try_extract_tensor::<f32>()?;
        let (dim, frames) = (eshape[1] as usize, eshape[2] as usize);
        let (_, elens) = out["encoded_lengths"].try_extract_tensor::<i64>()?;
        let valid = (elens[0].max(0) as usize).min(frames);
        let mut by_frame = vec![0f32; valid * dim];
        for d in 0..dim {
            let row = &encoded[d * frames..d * frames + valid];
            for (t, &v) in row.iter().enumerate() {
                by_frame[t * dim + d] = v;
            }
        }
        enc_frames.push((dim, valid, by_frame));
    }
    let (vocab, blank) = parse_vocab(&dir.join("vocab.txt"))?;
    let vocab_size = vocab.len();
    println!("\n=== Decoder thread sweep (141.5s audio, decoder only) ===");
    for (name, threads_list) in [
        ("decoder_joint-model.int8.onnx", vec![1usize, 2, 4]),
        ("decoder_joint-model.onnx", vec![1usize, 2, 3, 4, 6]),
    ] {
        let p = dir.join(name);
        if !p.is_file() {
            continue;
        }
        for dt in threads_list {
            let mut dec =
                build_session(&env, &p, |b| Ok(b.with_intra_threads(dt)?.with_memory_pattern(false)?))?;
            let mut steps = 0usize;
            let mut blanks = 0usize;
            let t0 = Instant::now();
            for (dim, valid, by_frame) in &enc_frames {
                let mut s1 = vec![0f32; 2 * 640];
                let mut s2 = vec![0f32; 2 * 640];
                let mut t = 0usize;
                let mut emitted = 0usize;
                let mut last = blank;
                while t < *valid {
                    steps += 1;
                    let frame = &by_frame[t * *dim..(t + 1) * *dim];
                    let ti = [last as i32];
                    let tl = [1i32];
                    let out = dec.run(ort::inputs![
                        "encoder_outputs" => TensorRef::from_array_view(([1usize, *dim, 1], frame))?,
                        "targets" => TensorRef::from_array_view(([1usize, 1], &ti[..]))?,
                        "target_length" => TensorRef::from_array_view(([1usize], &tl[..]))?,
                        "input_states_1" => TensorRef::from_array_view(([2usize, 1, 640], s1.as_slice()))?,
                        "input_states_2" => TensorRef::from_array_view(([2usize, 1, 640], s2.as_slice()))?,
                    ])?;
                    let (_, logits) = out["outputs"].try_extract_tensor::<f32>()?;
                    let tok = argmax(&logits[..vocab_size]);
                    let skip = argmax(&logits[vocab_size..]);
                    if tok != blank {
                        s1.copy_from_slice(out["output_states_1"].try_extract_tensor::<f32>()?.1);
                        s2.copy_from_slice(out["output_states_2"].try_extract_tensor::<f32>()?.1);
                        last = tok;
                        emitted += 1;
                    } else {
                        blanks += 1;
                    }
                    if skip > 0 {
                        t += skip;
                        emitted = 0;
                    } else if tok == blank || emitted >= 10 {
                        t += 1;
                        emitted = 0;
                    }
                }
            }
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            println!(
                "  {name:<32} t={dt}  total={ms:6.1}ms  per_utt={:5.1}ms  steps={steps} (blanks={blanks}, {:.0}%)",
                ms / enc_frames.len() as f64,
                blanks as f64 / steps as f64 * 100.0
            );
        }
    }
    Ok(())
}

fn run_sweep(dir: &Path) -> Result<()> {
    let env = ort::init().with_name("dictum-sweep").build()?;
    let dataset: Vec<(String, String, Vec<f32>)> = common::references()
        .into_iter()
        .map(|(id, text)| (id.clone(), text, common::load_audio(&common::audio_path(&id))))
        .collect();
    let mut pre = build_session(&env, &dir.join("nemo128.onnx"), |b| Ok(b.with_intra_threads(1)?))?;
    let mut feat_cache = Vec::with_capacity(dataset.len());
    for (_, _, audio) in &dataset {
        let lens = [audio.len() as i64];
        let pre_out = pre.run(ort::inputs![
            "waveforms" => TensorRef::from_array_view(([1usize, audio.len()], audio.as_slice()))?,
            "waveforms_lens" => TensorRef::from_array_view(([1usize], &lens[..]))?,
        ])?;
        let (feat_shape, features) = pre_out["features"].try_extract_tensor::<f32>()?;
        let feat_shape: Vec<usize> = feat_shape.iter().map(|&d| d as usize).collect();
        let (_, feat_lens) = pre_out["features_lens"].try_extract_tensor::<i64>()?;
        feat_cache.push((feat_shape, features.to_vec(), feat_lens[0]));
    }
    let total_audio_s: f64 = dataset.iter().map(|(_, _, a)| a.len() as f64 / 16_000.0).sum();
    for threads in [0, 1, 2, 4, 6, 8, 12] {
        let t_load = Instant::now();
        let mut enc = build_session(&env, &dir.join("encoder-model.int8.onnx"), |b| {
            if threads > 0 { Ok(b.with_intra_threads(threads)?) } else { Ok(b) }
        })?;
        let load_ms = t_load.elapsed().as_secs_f64() * 1000.0;
        let (s0, f0, l0) = &feat_cache[0];
        let _ = enc.run(ort::inputs![
            "audio_signal" => TensorRef::from_array_view((s0.clone(), f0.as_slice()))?,
            "length" => TensorRef::from_array_view(([1usize], &[*l0][..]))?,
        ])?;
        let t0 = Instant::now();
        for (shape, feats, len) in &feat_cache {
            let _ = enc.run(ort::inputs![
                "audio_signal" => TensorRef::from_array_view((shape.clone(), feats.as_slice()))?,
                "length" => TensorRef::from_array_view(([1usize], &[*len][..]))?,
            ])?;
        }
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        println!(
            "threads={threads:<2} load={load_ms:6.0}ms enc={ms:6.0}ms RTFx={:5.1}x",
            total_audio_s / (ms / 1000.0)
        );
    }
    Ok(())
}
