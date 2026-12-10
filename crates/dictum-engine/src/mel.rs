//! Pure-Rust NeMo-compatible 128-bin log-mel spectrogram extractor.
//!
//! Matches `nemo128.onnx` (`AudioToMelSpectrogramPreprocessor` with `n_fft=512`, `win_length=400`,
//! `hop_length=160`, `n_mels=128`, symmetric Hann window, `preemph=0.97`, reflect padding,
//! Slaney mel filterbank, `log(power + 2^-24)`, and per-feature mean/std normalisation) to ~1e-5
//! mean absolute error while running several times faster and avoiding an extra ONNX Runtime
//! session.

use std::f64::consts::PI;

const SAMPLE_RATE: f64 = 16_000.0;
const N_FFT: usize = 512;
const HALF_FFT: usize = N_FFT / 2; // 256
const N_BINS: usize = HALF_FFT + 1; // 257
const WIN_LEN: usize = 400;
const HOP_LEN: usize = 160;
const WIN_OFFSET: usize = (N_FFT - WIN_LEN) / 2; // 56
pub(crate) const N_MELS: usize = 128;
const PREEMPH: f32 = 0.97;
const LOG_ZERO_GUARD: f32 = 5.960_464_5e-8; // 2^-24
const NORM_EPS: f64 = 1e-5;

/// Reusable 128-bin NeMo log-mel extractor with precomputed FFT twiddles and sparse mel filterbank.
pub(crate) struct MelExtractor {
    window: [f32; WIN_LEN],
    /// Bit-reversal permutation for 256-point complex FFT.
    bitrev: [u8; HALF_FFT],
    /// Stage twiddle factors for 256-point complex FFT (stages len = 2, 4, ..., 256).
    twiddle_re: Vec<f32>,
    twiddle_im: Vec<f32>,
    /// Unpack twiddles W_512^k = exp(-i * 2pi * k / 512) for k = 0..256.
    unpack_re: [f32; HALF_FFT],
    unpack_im: [f32; HALF_FFT],
    /// Sparse mel filterbank: for each mel bin, `(start_bin, weights)` over contiguous non-zero FFT bins.
    mel_fb: Vec<(usize, Vec<f32>)>,
}

impl MelExtractor {
    pub(crate) fn new() -> Self {
        let mut window = [0.0f32; WIN_LEN];
        for (i, w) in window.iter_mut().enumerate() {
            *w = (0.5 - 0.5 * (2.0 * PI * i as f64 / (WIN_LEN - 1) as f64).cos()) as f32;
        }

        let mut bitrev = [0u8; HALF_FFT];
        for (i, slot) in bitrev.iter_mut().enumerate() {
            *slot = (i as u8).reverse_bits();
        }

        let mut twiddle_re = Vec::with_capacity(HALF_FFT);
        let mut twiddle_im = Vec::with_capacity(HALF_FFT);
        let mut len = 2;
        while len <= HALF_FFT {
            let half = len / 2;
            for k in 0..half {
                let ang = -2.0 * PI * k as f64 / len as f64;
                twiddle_re.push(ang.cos() as f32);
                twiddle_im.push(ang.sin() as f32);
            }
            len <<= 1;
        }

        let mut unpack_re = [0.0f32; HALF_FFT];
        let mut unpack_im = [0.0f32; HALF_FFT];
        for k in 0..HALF_FFT {
            let ang = -2.0 * PI * k as f64 / N_FFT as f64;
            unpack_re[k] = ang.cos() as f32;
            unpack_im[k] = ang.sin() as f32;
        }

        let mel_fb = build_slaney_mel_filterbank(SAMPLE_RATE, N_FFT, N_MELS, 0.0, SAMPLE_RATE / 2.0);
        Self { window, bitrev, twiddle_re, twiddle_im, unpack_re, unpack_im, mel_fb }
    }

    /// Computes normalised 128-bin log-mel features laid out as `[1, 128, n_frames]` (row-major by
    /// mel bin), returning `(features, n_frames)`.
    pub(crate) fn extract(&self, samples: &[f32]) -> (Vec<f32>, usize) {
        if samples.is_empty() {
            return (Vec::new(), 0);
        }

        // 1. Pre-emphasis + reflect centre padding (`pad = N_FFT / 2 = 256` on each side).
        let n = samples.len();
        let pad = HALF_FFT;
        let mut padded = vec![0.0f32; n + 2 * pad];
        padded[pad] = samples[0];
        for i in 1..n {
            padded[pad + i] = samples[i] - PREEMPH * samples[i - 1];
        }
        // Reflect padding (matches PyTorch `torch.stft(..., center=True, pad_mode="reflect")`).
        if n > 1 {
            for i in 0..pad {
                let left_src = reflect_index(i + 1, n);
                let right_src = reflect_index(n + i, n);
                padded[pad - 1 - i] = padded[pad + left_src];
                padded[pad + n + i] = padded[pad + right_src];
            }
        }

        let n_frames = (padded.len() - N_FFT) / HOP_LEN + 1;
        let mut out = vec![0.0f32; N_MELS * n_frames];
        let mut re = [0.0f32; HALF_FFT];
        let mut im = [0.0f32; HALF_FFT];
        let mut power = [0.0f32; N_BINS];

        // 2. Windowed 512-pt real FFT -> power spectrum -> log-mel filterbank.
        for t in 0..n_frames {
            let frame = &padded[t * HOP_LEN..t * HOP_LEN + N_FFT];
            self.frame_power(frame, &mut re, &mut im, &mut power);
            for (m, (start_bin, weights)) in self.mel_fb.iter().enumerate() {
                let mut sum = 0.0f32;
                let p = &power[*start_bin..*start_bin + weights.len()];
                for (&pv, &w) in p.iter().zip(weights) {
                    sum += pv * w;
                }
                out[m * n_frames + t] = (sum + LOG_ZERO_GUARD).ln();
            }
        }

        // 3. Per-feature mean/std normalisation across all `n_frames`.
        let inv_n = 1.0 / (n_frames.max(1) as f64);
        let inv_n_minus_1 = 1.0 / (n_frames.saturating_sub(1).max(1) as f64);
        for m in 0..N_MELS {
            let row = &mut out[m * n_frames..(m + 1) * n_frames];
            let mean = row.iter().map(|&x| x as f64).sum::<f64>() * inv_n;
            let var = row.iter().map(|&x| (x as f64 - mean).powi(2)).sum::<f64>() * inv_n_minus_1;
            let inv_std = (1.0 / (var.sqrt() + NORM_EPS)) as f32;
            let mean_f32 = mean as f32;
            for v in row.iter_mut() {
                *v = (*v - mean_f32) * inv_std;
            }
        }

        (out, n_frames)
    }

    /// Computes the 257-bin power spectrum of a 512-sample frame (with the 400-sample Hann window
    /// centred at `WIN_OFFSET..WIN_OFFSET+WIN_LEN`) using a 256-point complex FFT.
    #[inline]
    fn frame_power(
        &self,
        frame: &[f32],
        re: &mut [f32; HALF_FFT],
        im: &mut [f32; HALF_FFT],
        power: &mut [f32; N_BINS],
    ) {
        // Pack even/odd real samples directly in bit-reversed order for the 256-pt complex FFT.
        // Outside `WIN_OFFSET..WIN_OFFSET+WIN_LEN` the centred window is zero.
        let win_half_start = WIN_OFFSET / 2; // 28
        let win_half_end = (WIN_OFFSET + WIN_LEN) / 2; // 228
        re.fill(0.0);
        im.fill(0.0);
        for k in win_half_start..win_half_end {
            let idx = 2 * k;
            let wi = idx - WIN_OFFSET;
            let rev = self.bitrev[k] as usize;
            re[rev] = frame[idx] * self.window[wi];
            im[rev] = frame[idx + 1] * self.window[wi + 1];
        }

        // In-place radix-2 256-pt complex FFT with precomputed twiddles.
        let mut tw_base = 0usize;
        let mut len = 2usize;
        while len <= HALF_FFT {
            let half = len >> 1;
            let tw_re = &self.twiddle_re[tw_base..tw_base + half];
            let tw_im = &self.twiddle_im[tw_base..tw_base + half];
            let mut i = 0;
            while i < HALF_FFT {
                for k in 0..half {
                    let wr = tw_re[k];
                    let wi = tw_im[k];
                    let a = i + k;
                    let b = a + half;
                    let vr = re[b] * wr - im[b] * wi;
                    let vi = re[b] * wi + im[b] * wr;
                    let ur = re[a];
                    let ui = im[a];
                    re[a] = ur + vr;
                    im[a] = ui + vi;
                    re[b] = ur - vr;
                    im[b] = ui - vi;
                }
                i += len;
            }
            tw_base += half;
            len <<= 1;
        }

        // Unpack 512-pt real FFT power spectrum from 256-pt complex FFT output.
        let dc = re[0] + im[0];
        let nyq = re[0] - im[0];
        power[0] = dc * dc;
        power[HALF_FFT] = nyq * nyq;

        for k in 1..HALF_FFT / 2 {
            let nk = HALF_FFT - k;
            let ar = re[k];
            let ai = im[k];
            let br = re[nk];
            let bi = -im[nk];

            let er = 0.5 * (ar + br);
            let ei = 0.5 * (ai + bi);
            let or = 0.5 * (ai - bi);
            let oi = 0.5 * (br - ar);

            let wr = self.unpack_re[k];
            let wi = self.unpack_im[k];
            let tr = wr * or - wi * oi;
            let ti = wr * oi + wi * or;

            let xk_r = er + tr;
            let xk_i = ei + ti;
            power[k] = xk_r * xk_r + xk_i * xk_i;

            // By symmetry: E[N/2-k] = conj(E[k]), O[N/2-k] = conj(O[k]), W[N/2-k] = -conj(W[k]),
            // so W[N/2-k] * O[N/2-k] = -conj(W[k] * O[k]) = (-tr, +ti).
            let xnk_r = er - tr;
            let xnk_i = -ei + ti;
            power[nk] = xnk_r * xnk_r + xnk_i * xnk_i;
        }

        // k = 128 (quarter Nyquist): W_512^128 = -i
        let k = HALF_FFT / 2;
        let xr = re[k];
        let xi = im[k];
        // At k = 128, nk = 128, so E = (xr, 0), O = (xi, 0), W = (0, -1) => X[128] = (xr, -xi)
        power[k] = xr * xr + xi * xi;
    }
}

fn reflect_index(idx: usize, len: usize) -> usize {
    if len <= 1 {
        return 0;
    }
    let period = 2 * (len - 1);
    let m = idx % period;
    if m < len { m } else { period - m }
}

fn build_slaney_mel_filterbank(
    sr: f64,
    n_fft: usize,
    n_mels: usize,
    fmin: f64,
    fmax: f64,
) -> Vec<(usize, Vec<f32>)> {
    let f_sp = 200.0 / 3.0;
    let min_log_hz = 1000.0;
    let min_log_mel = min_log_hz / f_sp;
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
        let mut start = None;
        let mut weights = Vec::new();
        for (k, &f) in fft_freqs.iter().enumerate() {
            let lower = (f - f_left) / (f_center - f_left);
            let upper = (f_right - f) / (f_right - f_center);
            let w = lower.min(upper).max(0.0) * enorm;
            if w > 0.0 {
                start.get_or_insert(k);
                weights.push(w as f32);
            }
        }
        fb.push((start.unwrap_or(0), weights));
    }
    fb
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_fft_matches_dft_on_arbitrary_signal() {
        let mel = MelExtractor::new();
        let mut frame = [0.0f32; N_FFT];
        for (i, x) in frame.iter_mut().enumerate() {
            *x = ((i as f32) * 0.13).sin() + 0.5 * ((i as f32) * 0.47).cos();
        }
        let mut re = [0.0f32; HALF_FFT];
        let mut im = [0.0f32; HALF_FFT];
        let mut power = [0.0f32; N_BINS];
        mel.frame_power(&frame, &mut re, &mut im, &mut power);

        // Compare against direct O(N^2) DFT on several bins.
        for k in [0, 1, 7, 64, 127, 128, 129, 200, 255, 256] {
            let (mut dr, mut di) = (0.0f64, 0.0f64);
            for (i, &w) in mel.window.iter().enumerate() {
                let n = WIN_OFFSET + i;
                let x = frame[n] as f64 * w as f64;
                let ang = -2.0 * PI * (k * n) as f64 / N_FFT as f64;
                dr += x * ang.cos();
                di += x * ang.sin();
            }
            let expected = (dr * dr + di * di) as f32;
            let err = (power[k] - expected).abs();
            assert!(err < 1e-2 * expected.max(1.0), "bin {k}: got {}, expected {expected}", power[k]);
        }
    }

    #[test]
    fn extract_produces_expected_shape_and_normalised_stats() {
        let mel = MelExtractor::new();
        let audio: Vec<f32> = (0..16_000).map(|i| 0.1 * (i as f32 * 0.09).sin()).collect();
        let (feats, frames) = mel.extract(&audio);
        assert_eq!(frames, 16_000 / HOP_LEN + 1);
        assert_eq!(feats.len(), N_MELS * frames);
        for m in 0..N_MELS {
            let row = &feats[m * frames..(m + 1) * frames];
            let mean: f32 = row.iter().sum::<f32>() / frames as f32;
            assert!(mean.abs() < 1e-4, "mel bin {m} mean={mean}");
        }
    }

    #[test]
    fn extract_handles_short_inputs_without_panicking() {
        let mel = MelExtractor::new();
        for len in [0, 1, 2, 10, 160, 255, 256] {
            let audio: Vec<f32> = (0..len).map(|i| 0.1 * (i as f32 * 0.1).sin()).collect();
            let (feats, frames) = mel.extract(&audio);
            assert_eq!(feats.len(), N_MELS * frames);
            assert!(feats.iter().all(|v| v.is_finite()), "non-finite output for len={len}");
        }
    }
}
