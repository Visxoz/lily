//! Mel spectrogram matching torchaudio for the Beat This! model: 22,050 Hz mono,
//! 1,024-sample periodic Hann STFT hop 441, 128 Slaney mel bands, ln(1 + 1000x).

use std::sync::LazyLock;

use super::{fft::RealFft, periodic_hann, resample};

const RATE: f64 = 22_050.0;
const LENGTH: usize = 1_024;
const HALF: usize = LENGTH / 2;
const HOP: usize = 441;
/// Spent samples buffered before dropping from the front, keeping drops rare.
const SPENT: usize = 8_192;

/// Beat model input built incrementally as frames decode.
pub struct BeatMel {
    mel: Vec<f32>,
    resampler: Option<Resampler>,
    fft: &'static RealFft,
    /// Mono 22,050 Hz samples from `base` on, while a frame still reaches them.
    samples: Vec<f32>,
    base: usize,
    count: usize,
    next: usize,
    frame: [f32; LENGTH],
    real: [f32; HALF],
    imag: [f32; HALF],
    magnitudes: [f32; HALF + 1],
}

impl BeatMel {
    pub const SECONDS: f64 = 30.0;
    pub const FRAMES_PER_SEC: f64 = RATE / HOP as f64;
    pub const WINDOW_FRAMES: usize = (Self::SECONDS * Self::FRAMES_PER_SEC) as usize;
    pub const BANDS: usize = 128;

    /// Sets up a spectrogram for about `seconds` of audio at `rate`.
    pub fn new(rate: f64, seconds: f64) -> Option<Self> {
        if !rate.is_finite() || rate <= 0.0 {
            return None;
        }
        let resampler = if (rate - RATE).abs() < 1e-9 {
            None
        } else {
            Some(Resampler::new(rate, RATE)?)
        };
        let cap_frames = ((seconds.max(0.0) * Self::FRAMES_PER_SEC) as usize) + 2;
        Some(Self {
            mel: Vec::with_capacity(cap_frames * Self::BANDS),
            resampler,
            fft: RealFft::shared(LENGTH),
            samples: Vec::with_capacity(SPENT + LENGTH + SPENT),
            base: 0,
            count: 0,
            next: 0,
            frame: [0.0; LENGTH],
            real: [0.0; HALF],
            imag: [0.0; HALF],
            magnitudes: [0.0; HALF + 1],
        })
    }

    pub fn frames(&self) -> usize {
        self.mel.len() / Self::BANDS
    }

    #[cfg(test)]
    pub(super) fn mel(&self) -> &[f32] {
        &self.mel
    }

    /// Feeds interleaved `samples` with `channels` (1 or 2).
    #[cfg(test)]
    pub fn add(&mut self, samples: &[f32], channels: usize) {
        if samples.is_empty() || channels == 0 {
            return;
        }
        let frames = samples.len() / channels;
        if frames == 0 {
            return;
        }
        if channels == 1 {
            self.add_mono(&samples[..frames]);
            return;
        }
        let mut mono = vec![0.0; frames];
        super::downmix_mono(samples, channels, &mut mono);
        self.add_mono(&mono);
    }

    /// Feeds pre-mixed mono samples at the input rate so callers only downmix once.
    pub fn add_mono(&mut self, mono: &[f32]) {
        if mono.is_empty() {
            return;
        }
        if let Some(mut resampler) = self.resampler.take() {
            resampler.add(mono, |chunk| self.take(chunk));
            self.resampler = Some(resampler);
        } else {
            self.take(mono);
        }
    }

    /// Flushes the resampler and emits final frames reflected past the end.
    pub fn finish(&mut self) {
        if let Some(mut resampler) = self.resampler.take() {
            resampler.finish(|chunk| self.take(chunk));
            self.resampler = Some(resampler);
        }
        if self.count == 0 {
            return;
        }
        while self.next <= self.count / HOP {
            self.transform(self.next);
            self.next += 1;
        }
    }

    /// The model's 1,500 frames from `first`, zero-padded outside the audio.
    pub fn window(&self, first: isize) -> Vec<f32> {
        let bands = Self::BANDS;
        let mut input = vec![0.0f32; Self::WINDOW_FRAMES * bands];
        let from = first.max(0) as usize;
        let to = (first + Self::WINDOW_FRAMES as isize)
            .max(0)
            .min(self.frames() as isize) as usize;
        if from < to {
            let dst = (from as isize - first) as usize * bands;
            let len = (to - from) * bands;
            input[dst..dst + len].copy_from_slice(&self.mel[from * bands..to * bands]);
        }
        input
    }

    // Consumes the spectrogram into a 1,500-frame window, reusing `self.mel` when starting at 0.
    pub fn into_window(mut self, first: isize) -> Vec<f32> {
        if first == 0 {
            self.mel.resize(Self::WINDOW_FRAMES * Self::BANDS, 0.0);
            self.mel.shrink_to_fit();
            return self.mel;
        }
        self.window(first)
    }

    fn take(&mut self, run: &[f32]) {
        self.samples.extend_from_slice(run);
        self.count += run.len();
        // Strictly less, as frame 0 reflects sample 512 too.
        while self.next * HOP + HALF < self.count {
            self.transform(self.next);
            self.next += 1;
        }
        let keep_from = (self.next * HOP).saturating_sub(HALF);
        let spent = keep_from.saturating_sub(self.base);
        if spent >= SPENT {
            self.samples.drain(..spent);
            self.base += spent;
        }
    }

    fn transform(&mut self, t: usize) {
        let first = (t * HOP) as isize - HALF as isize;
        let window = &*WINDOW;
        if first >= self.base as isize && (first as usize) + LENGTH <= self.count {
            let start = first as usize - self.base;
            let slice = &self.samples[start..start + LENGTH];
            for ((dst, &s), &w) in self.frame.iter_mut().zip(slice).zip(window) {
                *dst = s * w;
            }
        } else {
            let (base, count) = (self.base, self.count);
            for (j, (dst, &w)) in self.frame.iter_mut().zip(window).enumerate() {
                let idx = reflected(first + j as isize, base, count) - base;
                *dst = self.samples[idx] * w;
            }
        }

        self.fft
            .forward(&self.frame, &mut self.real, &mut self.imag);
        self.magnitudes[0] = self.real[0].abs();
        self.magnitudes[HALF] = self.imag[0].abs();
        for ((dst, &r), &i) in self.magnitudes[1..HALF]
            .iter_mut()
            .zip(&self.real[1..HALF])
            .zip(&self.imag[1..HALF])
        {
            *dst = (r * r + i * i).sqrt();
        }

        let filters = &*FILTERS;
        for band in 0..Self::BANDS {
            let bin = filters.bins[band];
            let count = filters.counts[band];
            let offset = filters.offsets[band];
            let mut sum = 0.0f32;
            for (&mag, &weight) in self.magnitudes[bin..bin + count]
                .iter()
                .zip(&filters.weights[offset..offset + count])
            {
                sum += mag * weight;
            }
            self.mel.push((sum * 1_000.0).ln_1p());
        }
    }
}

/// Sample `i` reflected at both ends without repeating the edge sample.
fn reflected(i: isize, base: usize, count: usize) -> usize {
    let mut i = i.abs();
    let count = count as isize;
    if i >= count {
        i = 2 * (count - 1) - i;
    }
    i.clamp(base as isize, count - 1) as usize
}

/// Periodic Hann window divided by sqrt(1024), matching torchaudio's normalised STFT.
static WINDOW: LazyLock<[f32; LENGTH]> = LazyLock::new(|| {
    let inv_sqrt = 1.0 / (LENGTH as f64).sqrt();
    std::array::from_fn(|n| periodic_hann(n, LENGTH, inv_sqrt))
});

struct FilterBank {
    bins: [usize; BeatMel::BANDS],
    counts: [usize; BeatMel::BANDS],
    offsets: [usize; BeatMel::BANDS],
    weights: Vec<f32>,
}

/// Unnormalised Slaney mel triangles from 30 Hz to 11 kHz, matching torchaudio.
static FILTERS: LazyLock<FilterBank> = LazyLock::new(|| {
    let log_step = 6.4_f64.ln() / 27.0;
    let to_mel = |hz: f64| {
        if hz < 1_000.0 {
            hz * 3.0 / 200.0
        } else {
            15.0 + (hz / 1_000.0).ln() / log_step
        }
    };
    let to_hz = |m: f64| {
        if m < 15.0 {
            m * 200.0 / 3.0
        } else {
            1_000.0 * (log_step * (m - 15.0)).exp()
        }
    };
    let (low, high) = (to_mel(30.0), to_mel(11_000.0));
    let points: Vec<f64> = (0..=BeatMel::BANDS + 1)
        .map(|i| to_hz(low + (high - low) * i as f64 / (BeatMel::BANDS + 1) as f64))
        .collect();

    let mut bins = [0usize; BeatMel::BANDS];
    let mut counts = [0usize; BeatMel::BANDS];
    let mut offsets = [0usize; BeatMel::BANDS];
    let mut weights = Vec::new();
    for band in 0..BeatMel::BANDS {
        let (left, centre, right) = (points[band], points[band + 1], points[band + 2]);
        let start = weights.len();
        let mut first_bin = None;
        for bin in 0..=HALF {
            let f = (RATE / 2.0) * bin as f64 / HALF as f64;
            let w = ((f - left) / (centre - left))
                .min((right - f) / (right - centre))
                .max(0.0);
            if w > 0.0 {
                if first_bin.is_none() {
                    first_bin = Some(bin);
                }
                weights.push(w as f32);
            }
        }
        bins[band] = first_bin.unwrap_or(0);
        counts[band] = weights.len() - start;
        offsets[band] = start;
    }
    FilterBank {
        bins,
        counts,
        offsets,
        weights,
    }
});

/// Zero-delay mono polyphase Kaiser-windowed sinc resampler.
pub(super) struct Resampler {
    ratio: f64,
    half_width: usize,
    taps: usize,
    /// `(PHASES + 1) * taps` flat table for linear phase interpolation.
    table: Vec<f32>,
    buf: Vec<f32>,
    base: usize,
    out_index: u64,
    ended: bool,
    chunk: Vec<f32>,
    use_avx2: bool,
}

const RESAMPLE_PHASES: usize = 128;
const RESAMPLE_CHUNK: usize = 4_096;

impl Resampler {
    pub(super) fn new(from: f64, to: f64) -> Option<Self> {
        if !from.is_finite() || !to.is_finite() || from <= 0.0 || to <= 0.0 {
            return None;
        }
        let ratio = from / to;
        let cutoff = 0.95 * (to / from).min(1.0);
        let half_width = (16.0 * ratio.max(1.0)).ceil() as usize;
        let taps = 2 * half_width;
        let beta = 7.0;
        let inv_i0 = 1.0 / resample::bessel_i0(beta);
        let half = half_width as f64;

        let mut table = Vec::with_capacity((RESAMPLE_PHASES + 1) * taps);
        let mut row = vec![0.0f64; taps];
        for p in 0..=RESAMPLE_PHASES {
            let frac = p as f64 / RESAMPLE_PHASES as f64;
            let mut sum = 0.0;
            for (j, slot) in row.iter_mut().enumerate() {
                let d = (j as f64 + 1.0 - half) - frac;
                let u = d / half;
                let w = if u.abs() >= 1.0 {
                    0.0
                } else {
                    resample::bessel_i0(beta * (1.0 - u * u).max(0.0).sqrt()) * inv_i0
                };
                let val = cutoff * resample::sinc(cutoff * d) * w;
                *slot = val;
                sum += val;
            }
            let norm = if sum > 0.0 { 1.0 / sum } else { 1.0 };
            for &val in &row {
                table.push((val * norm) as f32);
            }
        }

        Some(Self {
            ratio,
            half_width,
            taps,
            table,
            buf: Vec::with_capacity(SPENT + taps),
            base: 0,
            out_index: 0,
            ended: false,
            chunk: Vec::with_capacity(RESAMPLE_CHUNK),
            use_avx2: resample::has_avx2_fma(),
        })
    }

    pub(super) fn add(&mut self, samples: &[f32], mut sink: impl FnMut(&[f32])) {
        if self.ended || samples.is_empty() {
            return;
        }
        self.buf.extend_from_slice(samples);
        let total = (self.base + self.buf.len()) as isize;
        let half = self.half_width as isize;
        let taps = self.taps as isize;

        loop {
            let pos = self.out_index as f64 * self.ratio;
            let whole = pos.floor() as isize;
            let first = whole + 1 - half;
            if first + taps > total {
                break;
            }
            let sample = self.eval(pos - whole as f64, first);
            self.chunk.push(sample);
            self.out_index += 1;
            if self.chunk.len() == RESAMPLE_CHUNK {
                sink(&self.chunk);
                self.chunk.clear();
            }
        }
        if !self.chunk.is_empty() {
            sink(&self.chunk);
            self.chunk.clear();
        }

        let next_pos = self.out_index as f64 * self.ratio;
        let keep_from = (next_pos.floor() as isize + 1 - half).max(0) as usize;
        let spent = keep_from.saturating_sub(self.base).min(self.buf.len());
        if spent >= SPENT {
            self.buf.drain(..spent);
            self.base += spent;
        }
    }

    pub(super) fn finish(&mut self, mut sink: impl FnMut(&[f32])) {
        if self.ended {
            return;
        }
        self.ended = true;
        let total = self.base + self.buf.len();
        let half = self.half_width as isize;
        while (self.out_index as f64 * self.ratio) < total as f64 {
            let pos = self.out_index as f64 * self.ratio;
            let whole = pos.floor() as isize;
            let first = whole + 1 - half;
            let sample = self.eval(pos - whole as f64, first);
            self.chunk.push(sample);
            self.out_index += 1;
            if self.chunk.len() == RESAMPLE_CHUNK {
                sink(&self.chunk);
                self.chunk.clear();
            }
        }
        if !self.chunk.is_empty() {
            sink(&self.chunk);
            self.chunk.clear();
        }
    }

    fn eval(&self, frac: f64, first: isize) -> f32 {
        let phase = frac * RESAMPLE_PHASES as f64;
        let row = (phase as usize).min(RESAMPLE_PHASES - 1);
        let alpha = ((phase - row as f64) as f32).clamp(0.0, 1.0);

        let base = self.base as isize;
        let end = base + self.buf.len() as isize;
        let lo = (base - first).clamp(0, self.taps as isize) as usize;
        let hi = (end - first).clamp(lo as isize, self.taps as isize) as usize;
        let len = hi - lo;
        if len == 0 {
            return 0.0;
        }

        let start = (first + lo as isize - base) as usize;
        let row0 = row * self.taps;
        let row1 = (row + 1) * self.taps;
        let k0 = &self.table[row0 + lo..row0 + hi];
        let k1 = &self.table[row1 + lo..row1 + hi];
        let slice = &self.buf[start..start + len];
        resample::dot_mono(k0, k1, alpha, slice, self.use_avx2)
    }
}

#[cfg(test)]
mod tests {
    use std::f64::consts::TAU;

    use super::*;

    fn mel(samples: &[f32], rate: f64) -> BeatMel {
        let mut m = BeatMel::new(rate, samples.len() as f64 / rate).unwrap();
        // Uneven chunks, as decoders hand them over.
        for chunk in samples.chunks(1_001) {
            m.add(chunk, 1);
        }
        m.finish();
        m
    }

    #[test]
    fn matches_torchaudio() {
        let mut x: Vec<f64> = (0..44_100)
            .map(|n| {
                0.5 * (TAU * 440.0 * n as f64 / 22_050.0).sin()
                    + 0.3 * (TAU * 3_000.0 * n as f64 / 22_050.0 + 0.5).sin()
            })
            .collect();
        for k in 0..4 {
            x[k * 11_025] += 0.8;
        }
        let samples: Vec<f32> = x.into_iter().map(|v| v as f32).collect();
        let found = mel(&samples, 22_050.0);
        assert_eq!(found.frames(), 101);
        // torchaudio reference values from BeatMelTests.swift.
        let want: [(usize, [f32; 6]); 4] = [
            (0, [5.84059, 6.45973, 1.69928, 4.75994, 4.37785, 5.58529]),
            (1, [2.81598, 3.38614, 0.51029, 1.85877, 1.54367, 2.59516]),
            (50, [3.39872, 3.42979, 3.48117, 4.13493, 5.08399, 5.79484]),
            (100, [5.75, 6.40844, 3.54581, 4.11611, 4.46946, 4.19559]),
        ];
        for (frame, values) in want {
            for (band, value) in [0, 10, 40, 64, 100, 127].into_iter().zip(values) {
                let at = found.mel()[frame * BeatMel::BANDS + band];
                assert!(
                    (at - value).abs() < 1e-3,
                    "frame {frame}, band {band}: got {at}, want {value}"
                );
            }
        }
        let sum: f64 = found.mel().iter().map(|&v| f64::from(v)).sum();
        assert!((sum - 13_635.39453125).abs() < 13.6, "sum {sum}");
    }

    #[test]
    fn pads_a_window_from_before_its_first_frame() {
        let samples: Vec<f32> = (0..22_050)
            .map(|n| (TAU * 440.0 * n as f64 / 22_050.0).sin() as f32)
            .collect();
        let found = mel(&samples, 22_050.0);
        assert!(found.frames() > 0);
        let input = found.window(-3);
        let lead = 3 * BeatMel::BANDS;
        let end = lead + found.mel().len();
        assert_eq!(input.len(), BeatMel::WINDOW_FRAMES * BeatMel::BANDS);
        assert!(input[..lead].iter().all(|&v| v == 0.0));
        assert_eq!(&input[lead..end], found.mel());
        assert!(input[end..].iter().all(|&v| v == 0.0));

        let expected_zero = found.window(0);
        let expected_neg = found.window(-3);
        assert_eq!(mel(&samples, 22_050.0).into_window(0), expected_zero);
        assert_eq!(mel(&samples, 22_050.0).into_window(-3), expected_neg);
    }

    #[test]
    fn resamples_with_no_delay() {
        let clicks = [0.1, 0.35, 0.6, 0.85];
        for rate in [44_100.0, 48_000.0] {
            let mut resampler = Resampler::new(rate, 22_050.0).unwrap();
            let mut input = vec![0.0f32; rate as usize];
            for t in clicks {
                input[(t * rate).round() as usize] = 1.0;
            }
            let mut output = Vec::new();
            for chunk in input.chunks(1_001) {
                resampler.add(chunk, |run| output.extend_from_slice(run));
            }
            resampler.finish(|run| output.extend_from_slice(run));
            assert!(
                output.len() > 22_050 * 9 / 10,
                "{rate} Hz: {} out",
                output.len()
            );
            for t in clicks {
                let at = (t * 22_050.0).round() as usize;
                let peak = (at - 20..=at + 20)
                    .max_by(|&a, &b| output[a].abs().total_cmp(&output[b].abs()))
                    .unwrap();
                assert!(
                    peak.abs_diff(at) <= 1,
                    "{rate} Hz: click at {t} s peaks at {peak}, not {at}"
                );
            }
        }
    }

    #[test]
    fn puts_a_click_in_its_frame_after_resampling() {
        let rate = 44_100.0;
        let mut samples = vec![0.0f32; (2.0 * rate) as usize];
        for t in [0.5, 1.02] {
            samples[(t * rate) as usize] = 1.0;
        }
        let found = mel(&samples, rate);
        let loudness: Vec<f32> = (0..found.frames())
            .map(|f| {
                found.mel()[f * BeatMel::BANDS..(f + 1) * BeatMel::BANDS]
                    .iter()
                    .sum()
            })
            .collect();
        let mut indices: Vec<usize> = (0..loudness.len()).collect();
        indices.sort_by(|&a, &b| loudness[b].total_cmp(&loudness[a]));
        let mut loudest: Vec<usize> = indices.into_iter().take(2).collect();
        loudest.sort_unstable();
        assert_eq!(loudest, [25, 51]);
    }

    #[test]
    fn resamples_large_chunks_from_low_rates_without_dropping_frames() {
        // 8,192-frame chunks at 16 kHz expand well past the 4,096-frame internal output chunk.
        let rate = 16_000.0;
        let mut resampler = Resampler::new(rate, 22_050.0).unwrap();
        let mut input = vec![0.0f32; 16_384];
        input[12_000] = 1.0;
        let mut output = Vec::new();
        for chunk in input.chunks(8_192) {
            resampler.add(chunk, |run| output.extend_from_slice(run));
        }
        resampler.finish(|run| output.extend_from_slice(run));
        let len_after_finish = output.len();
        // Extra calls after finish are ignored cleanly.
        resampler.finish(|run| output.extend_from_slice(run));
        resampler.add(&[1.0; 64], |run| output.extend_from_slice(run));
        assert_eq!(output.len(), len_after_finish);

        let expected = (input.len() as f64 * 22_050.0 / rate).round() as usize;
        assert!(
            output.len().abs_diff(expected) <= 64,
            "got {} frames, expected {expected}",
            output.len()
        );
        let at = (12_000.0 * 22_050.0 / rate).round() as usize;
        let peak = (at - 20..=at + 20)
            .max_by(|&a, &b| output[a].abs().total_cmp(&output[b].abs()))
            .unwrap();
        assert!(peak.abs_diff(at) <= 2, "click peaked at {peak}, not {at}");
    }
}
