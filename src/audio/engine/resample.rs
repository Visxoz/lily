//! Zero-delay polyphase Kaiser-windowed sinc resampler for cross-rate playback.

#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::*;
use std::f64::consts::PI;

const PHASES: usize = 256;
const BETA: f64 = 9.0;
/// Spent input frames kept before draining from the front so shifts stay rare.
const SPENT: usize = 8_192;

/// Kaiser-windowed sinc taps, DC-normalised, at `phases + 1` offsets for linear
/// phase interpolation; shared by playback and the beat model's resampler.
pub(super) struct Kernel {
    phases: usize,
    pub(super) half_width: usize,
    pub(super) taps: usize,
    /// `(phases + 1) * taps`, one row per phase.
    table: Vec<f32>,
    use_avx2: bool,
}

impl Kernel {
    pub(super) fn new(phases: usize, beta: f64, half_width: usize, cutoff: f64) -> Self {
        let taps = 2 * half_width;
        let inv_i0 = 1.0 / bessel_i0(beta);
        let half = half_width as f64;
        let mut table = Vec::with_capacity((phases + 1) * taps);
        let mut row = vec![0.0f64; taps];
        for p in 0..=phases {
            let frac = p as f64 / phases as f64;
            let mut sum = 0.0;
            for (j, slot) in row.iter_mut().enumerate() {
                let d = (j as f64 + 1.0 - half) - frac;
                let u = d / half;
                let w = if u.abs() >= 1.0 {
                    0.0
                } else {
                    bessel_i0(beta * (1.0 - u * u).max(0.0).sqrt()) * inv_i0
                };
                let val = cutoff * sinc(cutoff * d) * w;
                *slot = val;
                sum += val;
            }
            let norm = if sum > 0.0 { 1.0 / sum } else { 1.0 };
            for &val in &row {
                table.push((val * norm) as f32);
            }
        }
        Self {
            phases,
            half_width,
            taps,
            table,
            use_avx2: has_avx2_fma(),
        }
    }

    /// Rows, blend and buffer start for the output `frac` past `first + half_width - 1`,
    /// clipped to `buffered` frames held from `base`; `None` if none overlap.
    fn taps_at(
        &self,
        frac: f64,
        first: isize,
        base: usize,
        buffered: usize,
    ) -> Option<(&[f32], &[f32], f32, usize)> {
        let phase = frac * self.phases as f64;
        let row = (phase as usize).min(self.phases - 1);
        let alpha = ((phase - row as f64) as f32).clamp(0.0, 1.0);
        let base = base as isize;
        let end = base + buffered as isize;
        let lo = (base - first).clamp(0, self.taps as isize) as usize;
        let hi = (end - first).clamp(lo as isize, self.taps as isize) as usize;
        if hi == lo {
            return None;
        }
        let start = (first + lo as isize - base) as usize;
        let (row0, row1) = (row * self.taps, (row + 1) * self.taps);
        let k0 = &self.table[row0 + lo..row0 + hi];
        let k1 = &self.table[row1 + lo..row1 + hi];
        Some((k0, k1, alpha, start))
    }

    /// One output from `buf`, which holds input frames from `base` on.
    pub(super) fn mono(&self, frac: f64, first: isize, base: usize, buf: &[f32]) -> f32 {
        self.taps_at(frac, first, base, buf.len())
            .map_or(0.0, |(k0, k1, alpha, start)| {
                dot_mono(k0, k1, alpha, &buf[start..start + k0.len()], self.use_avx2)
            })
    }

    fn stereo(&self, frac: f64, first: isize, base: usize, l: &[f32], r: &[f32]) -> (f32, f32) {
        self.taps_at(frac, first, base, l.len())
            .map_or((0.0, 0.0), |(k0, k1, alpha, start)| {
                let (l, r) = (&l[start..start + k0.len()], &r[start..start + k0.len()]);
                dot_stereo(k0, k1, alpha, l, r, self.use_avx2)
            })
    }
}

/// Zero-delay mono or stereo polyphase resampler for cross-rate transitions.
pub(super) struct PlaybackResampler {
    pub(super) source: u32,
    pub(super) target: u32,
    channels: usize,
    inv_target: f64,
    step_whole: usize,
    step_rem: u32,
    kernel: Kernel,
    buf_l: Vec<f32>,
    buf_r: Vec<f32>,
    base: usize,
    pos_whole: usize,
    pos_rem: u32,
    ended: bool,
}

impl PlaybackResampler {
    /// Builds a resampler between `8_000..=384_000` Hz for 1 or 2 channels.
    pub(super) fn new(source: u32, target: u32, channels: usize) -> Option<Self> {
        if !(8_000..=384_000).contains(&source)
            || !(8_000..=384_000).contains(&target)
            || !(1..=2).contains(&channels)
        {
            return None;
        }
        let from = f64::from(source);
        let to = f64::from(target);
        let ratio = from / to;
        let cutoff = 0.96 * (to / from).min(1.0);
        let half_width = (24.0 * ratio.max(1.0)).ceil() as usize;
        let kernel = Kernel::new(PHASES, BETA, half_width, cutoff);
        let taps = kernel.taps;

        Some(Self {
            source,
            target,
            channels,
            inv_target: 1.0 / to,
            step_whole: (source / target) as usize,
            step_rem: source % target,
            kernel,
            buf_l: Vec::with_capacity(SPENT + taps),
            buf_r: if channels == 2 {
                Vec::with_capacity(SPENT + taps)
            } else {
                Vec::new()
            },
            base: 0,
            pos_whole: 0,
            pos_rem: 0,
            ended: false,
        })
    }

    /// Resamples interleaved input frames and appends interleaved output frames.
    pub(super) fn process(&mut self, interleaved_in: &[f32], interleaved_out: &mut Vec<f32>) {
        if self.ended || interleaved_in.is_empty() {
            return;
        }
        let frames = interleaved_in.len() / self.channels;
        if frames == 0 {
            return;
        }
        if self.channels == 1 {
            self.buf_l.extend_from_slice(&interleaved_in[..frames]);
        } else {
            self.buf_l.reserve(frames);
            self.buf_r.reserve(frames);
            for pair in interleaved_in.as_chunks::<2>().0 {
                self.buf_l.push(pair[0]);
                self.buf_r.push(pair[1]);
            }
        }

        let approx_out = ((frames as u64).saturating_mul(u64::from(self.target))
            / u64::from(self.source)) as usize
            + 2;
        interleaved_out.reserve(approx_out * self.channels);

        let total = (self.base + self.buf_l.len()) as isize;
        let half = self.kernel.half_width as isize;
        let taps = self.kernel.taps as isize;
        loop {
            let first = self.pos_whole as isize + 1 - half;
            if first + taps > total {
                break;
            }
            let frac = f64::from(self.pos_rem) * self.inv_target;
            self.emit(frac, first, interleaved_out);
            self.advance();
        }

        let keep_from = (self.pos_whole as isize + 1 - half).max(0) as usize;
        let spent = keep_from.saturating_sub(self.base).min(self.buf_l.len());
        if spent >= SPENT {
            self.buf_l.drain(..spent);
            if self.channels == 2 {
                self.buf_r.drain(..spent);
            }
            self.base += spent;
        }
    }

    /// Emits remaining tail frames after decoder EOF and marks the resampler ended.
    pub(super) fn flush(&mut self, interleaved_out: &mut Vec<f32>) {
        if self.ended {
            return;
        }
        let total = self.base + self.buf_l.len();
        let half = self.kernel.half_width as isize;
        while self.pos_whole < total {
            let first = self.pos_whole as isize + 1 - half;
            let frac = f64::from(self.pos_rem) * self.inv_target;
            self.emit(frac, first, interleaved_out);
            self.advance();
        }
        self.ended = true;
    }

    /// Clears buffered samples to resume cleanly after a seek, reusing the kernel table.
    pub(super) fn reset(&mut self) {
        self.buf_l.clear();
        self.buf_r.clear();
        self.base = 0;
        self.pos_whole = 0;
        self.pos_rem = 0;
        self.ended = false;
    }

    #[inline]
    fn advance(&mut self) {
        self.pos_whole += self.step_whole;
        let rem = u64::from(self.pos_rem) + u64::from(self.step_rem);
        let target = u64::from(self.target);
        if rem >= target {
            self.pos_whole += 1;
            self.pos_rem = (rem - target) as u32;
        } else {
            self.pos_rem = rem as u32;
        }
    }

    #[inline]
    fn emit(&self, frac: f64, first: isize, out: &mut Vec<f32>) {
        if self.channels == 1 {
            out.push(self.kernel.mono(frac, first, self.base, &self.buf_l));
        } else {
            let (l, r) = self
                .kernel
                .stereo(frac, first, self.base, &self.buf_l, &self.buf_r);
            out.extend_from_slice(&[l, r]);
        }
    }
}

pub(crate) fn has_avx2_fma() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

// `use_avx2` only ever comes from `has_avx2_fma()` in `Kernel::new`.
#[inline]
fn dot_mono(k0: &[f32], k1: &[f32], alpha: f32, l: &[f32], use_avx2: bool) -> f32 {
    #[cfg(target_arch = "x86_64")]
    if use_avx2 {
        // SAFETY: `use_avx2` is set only after `has_avx2_fma()` saw AVX2 and FMA.
        return unsafe { dot_mono_avx2(k0, k1, alpha, l) };
    }
    let _ = use_avx2;
    dot_mono_scalar(k0, k1, alpha, l)
}

#[inline]
fn dot_stereo(
    k0: &[f32],
    k1: &[f32],
    alpha: f32,
    l: &[f32],
    r: &[f32],
    use_avx2: bool,
) -> (f32, f32) {
    #[cfg(target_arch = "x86_64")]
    if use_avx2 {
        // SAFETY: `use_avx2` is set only after `has_avx2_fma()` saw AVX2 and FMA.
        return unsafe { dot_stereo_avx2(k0, k1, alpha, l, r) };
    }
    let _ = use_avx2;
    dot_stereo_scalar(k0, k1, alpha, l, r)
}

fn dot_mono_scalar(k0: &[f32], k1: &[f32], alpha: f32, l: &[f32]) -> f32 {
    let mut acc = 0.0f32;
    for ((&a, &b), &s) in k0.iter().zip(k1).zip(l) {
        acc += (a + alpha * (b - a)) * s;
    }
    acc
}

fn dot_stereo_scalar(k0: &[f32], k1: &[f32], alpha: f32, l: &[f32], r: &[f32]) -> (f32, f32) {
    let mut acc_l = 0.0f32;
    let mut acc_r = 0.0f32;
    for (((&a, &b), &sl), &sr) in k0.iter().zip(k1).zip(l).zip(r) {
        let w = a + alpha * (b - a);
        acc_l += w * sl;
        acc_r += w * sr;
    }
    (acc_l, acc_r)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn dot_mono_avx2(k0: &[f32], k1: &[f32], alpha: f32, l: &[f32]) -> f32 {
    let len = l.len().min(k0.len()).min(k1.len());
    let mut i = 0;
    // SAFETY: caller verified AVX2+FMA, `i + 8 <= len`, and slices hold at least `len` floats.
    let mut sum = unsafe {
        let mut acc = _mm256_setzero_ps();
        let va = _mm256_set1_ps(alpha);
        let kp0 = k0.as_ptr();
        let kp1 = k1.as_ptr();
        let lp = l.as_ptr();
        while i + 8 <= len {
            let v0 = _mm256_loadu_ps(kp0.add(i));
            let v1 = _mm256_loadu_ps(kp1.add(i));
            let w = _mm256_fmadd_ps(va, _mm256_sub_ps(v1, v0), v0);
            acc = _mm256_fmadd_ps(w, _mm256_loadu_ps(lp.add(i)), acc);
            i += 8;
        }
        hsum_f32x8_avx2(acc)
    };
    while i < len {
        let w = k0[i] + alpha * (k1[i] - k0[i]);
        sum += w * l[i];
        i += 1;
    }
    sum
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn dot_stereo_avx2(k0: &[f32], k1: &[f32], alpha: f32, l: &[f32], r: &[f32]) -> (f32, f32) {
    let len = l.len().min(r.len()).min(k0.len()).min(k1.len());
    let mut i = 0;
    // SAFETY: caller verified AVX2+FMA, `i + 8 <= len`, and all four slices hold at least `len` floats.
    let (mut sum_l, mut sum_r) = unsafe {
        let mut acc_l = _mm256_setzero_ps();
        let mut acc_r = _mm256_setzero_ps();
        let va = _mm256_set1_ps(alpha);
        let kp0 = k0.as_ptr();
        let kp1 = k1.as_ptr();
        let lp = l.as_ptr();
        let rp = r.as_ptr();
        while i + 8 <= len {
            let v0 = _mm256_loadu_ps(kp0.add(i));
            let v1 = _mm256_loadu_ps(kp1.add(i));
            let w = _mm256_fmadd_ps(va, _mm256_sub_ps(v1, v0), v0);
            acc_l = _mm256_fmadd_ps(w, _mm256_loadu_ps(lp.add(i)), acc_l);
            acc_r = _mm256_fmadd_ps(w, _mm256_loadu_ps(rp.add(i)), acc_r);
            i += 8;
        }
        (hsum_f32x8_avx2(acc_l), hsum_f32x8_avx2(acc_r))
    };
    while i < len {
        let w = k0[i] + alpha * (k1[i] - k0[i]);
        sum_l += w * l[i];
        sum_r += w * r[i];
        i += 1;
    }
    (sum_l, sum_r)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
pub(crate) unsafe fn hsum_f32x8_avx2(v: __m256) -> f32 {
    let hi = _mm256_extractf128_ps::<1>(v);
    let lo = _mm256_castps256_ps128(v);
    let s4 = _mm_add_ps(lo, hi);
    let s2 = _mm_add_ps(s4, _mm_movehl_ps(s4, s4));
    let s1 = _mm_add_ss(s2, _mm_shuffle_ps::<1>(s2, s2));
    _mm_cvtss_f32(s1)
}

fn sinc(x: f64) -> f64 {
    if x == 0.0 {
        1.0
    } else {
        let px = PI * x;
        px.sin() / px
    }
}

/// Zeroth-order modified Bessel function of the first kind for Kaiser windows.
fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let half_sq = 0.25 * x * x;
    for k in 1..40 {
        term *= half_sq / (k * k) as f64;
        sum += term;
        if term < sum * 1e-15 {
            break;
        }
    }
    sum
}

#[cfg(test)]
mod tests {
    use std::f64::consts::TAU;

    use super::*;

    #[test]
    fn preserves_dc_gain_across_rates() {
        for (source, target) in [
            (44_100, 48_000),
            (48_000, 44_100),
            (96_000, 48_000),
            (16_000, 48_000),
            (8_000, 44_100),
        ] {
            for channels in [1, 2] {
                let mut r = PlaybackResampler::new(source, target, channels).unwrap();
                let in_frames = source as usize / 4;
                let input = vec![1.0f32; in_frames * channels];
                let mut out = Vec::new();
                for chunk in input.chunks(512 * channels) {
                    r.process(chunk, &mut out);
                }
                r.flush(&mut out);
                let out_frames = out.len() / channels;
                let expected =
                    (in_frames as u64 * u64::from(target)).div_ceil(u64::from(source)) as usize;
                assert!(
                    out_frames.abs_diff(expected) <= 1,
                    "{source}->{target} ch={channels}: got {out_frames}, want ~{expected}"
                );
                let margin = ((r.kernel.half_width + 2) as f64 * f64::from(target)
                    / f64::from(source))
                .ceil() as usize;
                for &s in &out[margin * channels..(out_frames - margin) * channels] {
                    assert!(
                        (s - 1.0).abs() < 1e-5,
                        "{source}->{target} ch={channels}: DC sample {s}"
                    );
                }
            }
        }
    }

    #[test]
    fn resamples_sines_cleanly_between_44100_and_48000() {
        for (source, target) in [(44_100, 48_000), (48_000, 44_100)] {
            let mut r = PlaybackResampler::new(source, target, 2).unwrap();
            let in_frames = source as usize / 4;
            let mut input = Vec::with_capacity(in_frames * 2);
            for n in 0..in_frames {
                let t = n as f64 / f64::from(source);
                input.push((0.8 * (TAU * 1_000.0 * t).sin()) as f32);
                input.push((0.6 * (TAU * 3_500.0 * t).cos()) as f32);
            }
            let mut out = Vec::new();
            for chunk in input.chunks(333 * 2) {
                r.process(chunk, &mut out);
            }
            r.flush(&mut out);

            let out_frames = out.len() / 2;
            let margin = 64;
            let mut worst_l = 0.0f32;
            let mut worst_r = 0.0f32;
            for m in margin..(out_frames - margin) {
                let t = m as f64 / f64::from(target);
                let want_l = (0.8 * (TAU * 1_000.0 * t).sin()) as f32;
                let want_r = (0.6 * (TAU * 3_500.0 * t).cos()) as f32;
                worst_l = worst_l.max((out[m * 2] - want_l).abs());
                worst_r = worst_r.max((out[m * 2 + 1] - want_r).abs());
            }
            assert!(
                worst_l < 1e-3 && worst_r < 1e-3,
                "{source}->{target}: worst_l={worst_l}, worst_r={worst_r}"
            );
        }
    }

    #[test]
    fn resamples_44100_to_48000_and_48000_to_44100_with_zero_delay() {
        for (source, target) in [(44_100, 48_000), (48_000, 44_100)] {
            let mut r = PlaybackResampler::new(source, target, 2).unwrap();
            let in_frames = source as usize;
            let mut input = vec![0.0f32; in_frames * 2];
            let l_clicks = [0.1, 0.4, 0.7];
            let r_clicks = [0.25, 0.55, 0.85];
            for t in l_clicks {
                input[(t * f64::from(source)).round() as usize * 2] = 1.0;
            }
            for t in r_clicks {
                input[(t * f64::from(source)).round() as usize * 2 + 1] = 1.0;
            }
            let mut out = Vec::new();
            for chunk in input.chunks(1_001 * 2) {
                r.process(chunk, &mut out);
            }
            r.flush(&mut out);

            let out_frames = out.len() / 2;
            assert_eq!(out_frames, target as usize);
            for t in l_clicks {
                let at = (t * f64::from(target)).round() as usize;
                let peak = (at - 20..=at + 20)
                    .max_by(|&a, &b| out[a * 2].abs().total_cmp(&out[b * 2].abs()))
                    .unwrap();
                assert!(
                    peak.abs_diff(at) <= 1,
                    "{source}->{target} L click at {t}s peaked at {peak}, not {at}"
                );
                assert!(
                    out[peak * 2 + 1].abs() < 1e-6,
                    "{source}->{target}: L bled into R ({})",
                    out[peak * 2 + 1]
                );
            }
            for t in r_clicks {
                let at = (t * f64::from(target)).round() as usize;
                let peak = (at - 20..=at + 20)
                    .max_by(|&a, &b| out[a * 2 + 1].abs().total_cmp(&out[b * 2 + 1].abs()))
                    .unwrap();
                assert!(
                    peak.abs_diff(at) <= 1,
                    "{source}->{target} R click at {t}s peaked at {peak}, not {at}"
                );
                assert!(
                    out[peak * 2].abs() < 1e-6,
                    "{source}->{target}: R bled into L ({})",
                    out[peak * 2]
                );
            }
        }
    }

    #[test]
    fn resamples_96000_to_48000_and_resets_cleanly() {
        let mut r = PlaybackResampler::new(96_000, 48_000, 2).unwrap();
        let input: Vec<f32> = (0..9_600)
            .flat_map(|n| {
                let t = n as f64 / 96_000.0;
                [
                    (0.5 * (TAU * 440.0 * t).sin()) as f32,
                    (0.5 * (TAU * 880.0 * t).cos()) as f32,
                ]
            })
            .collect();
        let mut first = Vec::new();
        for chunk in input.chunks(1_024 * 2) {
            r.process(chunk, &mut first);
        }
        r.flush(&mut first);
        let len_after_flush = first.len();
        assert_eq!(len_after_flush / 2, 4_800);
        // Extra calls after flush do nothing until reset.
        r.process(&input[..256], &mut first);
        r.flush(&mut first);
        assert_eq!(first.len(), len_after_flush);

        r.reset();
        let mut second = Vec::new();
        for chunk in input.chunks(777 * 2) {
            r.process(chunk, &mut second);
        }
        r.flush(&mut second);
        assert_eq!(first, second);
    }

    #[test]
    fn rejects_invalid_formats() {
        assert!(PlaybackResampler::new(0, 48_000, 2).is_none());
        assert!(PlaybackResampler::new(48_000, 0, 2).is_none());
        assert!(PlaybackResampler::new(7_999, 48_000, 2).is_none());
        assert!(PlaybackResampler::new(48_000, 384_001, 2).is_none());
        assert!(PlaybackResampler::new(44_100, 48_000, 0).is_none());
        assert!(PlaybackResampler::new(44_100, 48_000, 3).is_none());
        assert!(PlaybackResampler::new(8_000, 384_000, 1).is_some());
        assert!(PlaybackResampler::new(384_000, 8_000, 2).is_some());
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn avx2_dot_matches_scalar() {
        if !has_avx2_fma() {
            return;
        }
        let make = |n: usize, seed: u32| -> Vec<f32> {
            let mut s = seed;
            (0..n)
                .map(|_| {
                    s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    ((s >> 8) as f32 / 8_388_608.0) - 1.0
                })
                .collect()
        };
        for len in [0, 1, 7, 8, 9, 15, 16, 48, 54, 96] {
            let k0 = make(len, 1);
            let k1 = make(len, 2);
            let l = make(len, 3);
            let r = make(len, 4);
            let alpha = 0.37f32;

            let sm = dot_mono_scalar(&k0, &k1, alpha, &l);
            // SAFETY: checked `has_avx2_fma()` above.
            let am = unsafe { dot_mono_avx2(&k0, &k1, alpha, &l) };
            assert!((sm - am).abs() < 1e-5, "mono len={len}: {sm} vs {am}");

            let (sl, sr) = dot_stereo_scalar(&k0, &k1, alpha, &l, &r);
            // SAFETY: checked `has_avx2_fma()` above.
            let (al, ar) = unsafe { dot_stereo_avx2(&k0, &k1, alpha, &l, &r) };
            assert!(
                (sl - al).abs() < 1e-5 && (sr - ar).abs() < 1e-5,
                "stereo len={len}: ({sl}, {sr}) vs ({al}, {ar})"
            );
        }
    }
}
