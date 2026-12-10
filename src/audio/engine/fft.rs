//! Pure-Rust radix-2 real FFT shared by BeatMel, ToneMeter, and Stretch.

use std::{f64::consts::TAU, sync::OnceLock};

/// Real-to-complex and complex-to-real FFT of a power-of-two length `len >= 4`.
/// Packed spectrum: `real[0]` is DC, `imag[0]` is Nyquist, `1..len/2` are bins.
pub(super) struct RealFft {
    len: usize,
    bit_rev: Vec<u32>,
    twiddle_re: Vec<f32>,
    twiddle_im: Vec<f32>,
    unpack_cos: Vec<f32>,
    unpack_sin: Vec<f32>,
}

impl RealFft {
    /// Shared immutable FFT plan for engine sizes (`512..=131_072`), built lazily once.
    pub(super) fn shared(len: usize) -> &'static Self {
        static CACHE: [OnceLock<RealFft>; 9] = [const { OnceLock::new() }; 9];
        assert!(
            len.is_power_of_two() && (512..=131_072).contains(&len),
            "unsupported shared FFT size {len}"
        );
        CACHE[len.trailing_zeros() as usize - 9].get_or_init(|| Self::new(len))
    }

    /// Builds twiddle and bit-reversal tables for `len` (power of two, `>= 4`).
    pub(super) fn new(len: usize) -> Self {
        assert!(len >= 4 && len.is_power_of_two(), "invalid FFT size {len}");
        let half = len / 2;
        let bits = half.trailing_zeros();
        let bit_rev = (0..half)
            .map(|i| (i as u32).reverse_bits().wrapping_shr(32 - bits))
            .collect();

        // Stage twiddles for the half-size complex FFT, contiguous per stage.
        let mut twiddle_re = Vec::with_capacity(half - 1);
        let mut twiddle_im = Vec::with_capacity(half - 1);
        let mut step = 1;
        while step < half {
            let angle_step = -TAU / (2 * step) as f64;
            for j in 0..step {
                let (sin, cos) = (angle_step * j as f64).sin_cos();
                twiddle_re.push(cos as f32);
                twiddle_im.push(sin as f32);
            }
            step <<= 1;
        }

        let quarter = half / 2;
        let mut unpack_cos = Vec::with_capacity(quarter + 1);
        let mut unpack_sin = Vec::with_capacity(quarter + 1);
        for k in 0..=quarter {
            let (sin, cos) = (TAU * k as f64 / len as f64).sin_cos();
            unpack_cos.push(cos as f32);
            unpack_sin.push(sin as f32);
        }

        Self {
            len,
            bit_rev,
            twiddle_re,
            twiddle_im,
            unpack_cos,
            unpack_sin,
        }
    }

    /// Unscaled forward DFT of `input` into packed `(real, imag)` of length `len / 2`.
    pub(super) fn forward(&self, input: &[f32], real: &mut [f32], imag: &mut [f32]) {
        let half = self.len / 2;
        debug_assert_eq!(input.len(), self.len);
        debug_assert_eq!(real.len(), half);
        debug_assert_eq!(imag.len(), half);

        for (i, &rev) in self.bit_rev.iter().enumerate() {
            let j = rev as usize;
            real[j] = input[2 * i];
            imag[j] = input[2 * i + 1];
        }
        self.complex_forward(real, imag);

        let dc = real[0] + imag[0];
        let nyq = real[0] - imag[0];
        real[0] = dc;
        imag[0] = nyq;

        let quarter = half / 2;
        imag[quarter] = -imag[quarter];
        for k in 1..quarter {
            let mk = half - k;
            let (ar, ai) = (real[k], imag[k]);
            let (br, bi) = (real[mk], -imag[mk]);
            let (er, ei) = (0.5 * (ar + br), 0.5 * (ai + bi));
            let (or, oi) = (0.5 * (ai - bi), 0.5 * (br - ar));
            let (c, s) = (self.unpack_cos[k], self.unpack_sin[k]);
            let (wr, wi) = (c * or + s * oi, c * oi - s * or);
            real[k] = er + wr;
            imag[k] = ei + wi;
            real[mk] = er - wr;
            imag[mk] = wi - ei;
        }
    }

    /// Normalised inverse DFT from packed `(real, imag)` into `output`, using `scratch`.
    pub(super) fn inverse(
        &self,
        real: &[f32],
        imag: &[f32],
        output: &mut [f32],
        buf_re: &mut [f32],
        buf_im: &mut [f32],
    ) {
        let half = self.len / 2;
        debug_assert_eq!(real.len(), half);
        debug_assert_eq!(imag.len(), half);
        debug_assert_eq!(output.len(), self.len);
        debug_assert_eq!(buf_re.len(), half);
        debug_assert_eq!(buf_im.len(), half);

        // Conjugate while packing in bit-reversed order so `complex_forward` runs the IDFT.
        buf_re[0] = 0.5 * (real[0] + imag[0]);
        buf_im[0] = -0.5 * (real[0] - imag[0]);

        let quarter = half / 2;
        let q_rev = self.bit_rev[quarter] as usize;
        buf_re[q_rev] = real[quarter];
        buf_im[q_rev] = imag[quarter];

        for k in 1..quarter {
            let mk = half - k;
            let (xr, xi) = (real[k], imag[k]);
            let (yr, yi) = (real[mk], -imag[mk]);
            let (er, ei) = (0.5 * (xr + yr), 0.5 * (xi + yi));
            let (dr, di) = (0.5 * (xr - yr), 0.5 * (xi - yi));
            let (c, s) = (self.unpack_cos[k], self.unpack_sin[k]);
            let (or, oi) = (c * dr - s * di, c * di + s * dr);
            let jk = self.bit_rev[k] as usize;
            let jmk = self.bit_rev[mk] as usize;
            buf_re[jk] = er - oi;
            buf_im[jk] = -(ei + or);
            buf_re[jmk] = er + oi;
            buf_im[jmk] = -(or - ei);
        }

        self.complex_forward(buf_re, buf_im);

        let scale = 1.0 / half as f32;
        for m in 0..half {
            output[2 * m] = buf_re[m] * scale;
            output[2 * m + 1] = -buf_im[m] * scale;
        }
    }

    /// In-place radix-2 DIT complex forward FFT on already bit-reversed `(re, im)`.
    fn complex_forward(&self, re: &mut [f32], im: &mut [f32]) {
        let n = re.len();
        // Stage 1: stride 2, twiddle is (1, 0).
        for base in (0..n).step_by(2) {
            let (ar, ai) = (re[base], im[base]);
            let (br, bi) = (re[base + 1], im[base + 1]);
            re[base] = ar + br;
            im[base] = ai + bi;
            re[base + 1] = ar - br;
            im[base + 1] = ai - bi;
        }
        if n == 2 {
            return;
        }
        // Stage 2: stride 4, twiddles are (1, 0) and (0, -1).
        for base in (0..n).step_by(4) {
            let (ar, ai) = (re[base], im[base]);
            let (br, bi) = (re[base + 2], im[base + 2]);
            re[base] = ar + br;
            im[base] = ai + bi;
            re[base + 2] = ar - br;
            im[base + 2] = ai - bi;

            let (cr, ci) = (re[base + 1], im[base + 1]);
            let (dr, di) = (im[base + 3], -re[base + 3]);
            re[base + 1] = cr + dr;
            im[base + 1] = ci + di;
            re[base + 3] = cr - dr;
            im[base + 3] = ci - di;
        }

        let mut half = 4;
        let mut tw_offset = 3; // Skips stages 1 (1) and 2 (2).
        while half < n {
            let step = half << 1;
            let tw_re = &self.twiddle_re[tw_offset..tw_offset + half];
            let tw_im = &self.twiddle_im[tw_offset..tw_offset + half];
            for base in (0..n).step_by(step) {
                let (re_lo, re_hi) = re[base..base + step].split_at_mut(half);
                let (im_lo, im_hi) = im[base..base + step].split_at_mut(half);
                for j in 0..half {
                    let (wr, wi) = (tw_re[j], tw_im[j]);
                    let (br, bi) = (re_hi[j], im_hi[j]);
                    let tr = wr * br - wi * bi;
                    let ti = wr * bi + wi * br;
                    let (ar, ai) = (re_lo[j], im_lo[j]);
                    re_lo[j] = ar + tr;
                    im_lo[j] = ai + ti;
                    re_hi[j] = ar - tr;
                    im_hi[j] = ai - ti;
                }
            }
            tw_offset += half;
            half = step;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signal(len: usize) -> Vec<f32> {
        let mut seed = 1u32;
        (0..len)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 8) as f32 / (1 << 24) as f32 - 0.5
            })
            .collect()
    }

    #[test]
    fn matches_naive_dft_across_sizes() {
        for n in [4, 8, 16, 64, 512] {
            let x = signal(n);
            let fft = RealFft::new(n);
            let mut real = vec![0.0; n / 2];
            let mut imag = vec![0.0; n / 2];
            fft.forward(&x, &mut real, &mut imag);

            for k in 0..=n / 2 {
                let (mut dr, mut di) = (0.0f64, 0.0f64);
                for (i, &s) in x.iter().enumerate() {
                    let (sin, cos) = (-TAU * (k * i) as f64 / n as f64).sin_cos();
                    dr += f64::from(s) * cos;
                    di += f64::from(s) * sin;
                }
                let (fr, fi) = if k == 0 {
                    (real[0], 0.0)
                } else if k == n / 2 {
                    (imag[0], 0.0)
                } else {
                    (real[k], imag[k])
                };
                assert!(
                    (f64::from(fr) - dr).abs() < 1e-4 && (f64::from(fi) - di).abs() < 1e-4,
                    "n={n} k={k}: got ({fr}, {fi}) want ({dr}, {di})"
                );
            }
        }
    }

    #[test]
    fn round_trips_forward_and_inverse_for_all_used_sizes() {
        for n in [512, 1_024, 2_048, 16_384, 32_768, 65_536, 131_072] {
            let x = signal(n);
            let fft = RealFft::shared(n);
            assert!(std::ptr::eq(fft, RealFft::shared(n)));
            let mut real = vec![0.0; n / 2];
            let mut imag = vec![0.0; n / 2];
            let mut out = vec![0.0; n];
            let mut buf_re = vec![0.0; n / 2];
            let mut buf_im = vec![0.0; n / 2];

            fft.forward(&x, &mut real, &mut imag);
            fft.inverse(&real, &imag, &mut out, &mut buf_re, &mut buf_im);

            let worst = x
                .iter()
                .zip(&out)
                .fold(0f32, |m, (a, b)| m.max((a - b).abs()));
            assert!(worst < 1e-5, "n={n}: max round-trip error {worst}");
        }
    }

    #[test]
    fn places_a_pure_cosine_and_nyquist_exactly() {
        let n = 1_024;
        let fft = RealFft::new(n);
        let mut real = vec![0.0; n / 2];
        let mut imag = vec![0.0; n / 2];

        // DC + bin 17 cosine + Nyquist alternating sign.
        let x: Vec<f32> = (0..n)
            .map(|i| {
                0.25 + (TAU * 17.0 * i as f64 / n as f64).cos() as f32
                    + if i.is_multiple_of(2) { 0.5 } else { -0.5 }
            })
            .collect();
        fft.forward(&x, &mut real, &mut imag);
        assert!((real[0] - 0.25 * n as f32).abs() < 1e-3, "DC: {}", real[0]);
        assert!(
            (imag[0] - 0.5 * n as f32).abs() < 1e-3,
            "Nyquist: {}",
            imag[0]
        );
        assert!(
            (real[17] - 0.5 * n as f32).abs() < 1e-3 && imag[17].abs() < 1e-3,
            "bin 17: ({}, {})",
            real[17],
            imag[17]
        );
    }
}
