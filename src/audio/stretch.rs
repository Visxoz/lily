//! Speed that keeps the pitch (WSOLA): splices played as they are, each lined
//! up with and crossfaded from the last, cut short of onsets so hits never
//! double or go.

/// How far either side of where it is due a splice may start to line up
/// with the last: half the period of a 50 Hz bass.
const SEARCH_SECS: f64 = 0.01;
/// The crossfade between splices.
const OVERLAP_SECS: f64 = 0.01;
/// The search's first pass looks every this many frames' worth of 12 kHz,
/// then at every frame about the best.
const COARSE_RATE: u32 = 12_000;
/// Blocks onsets are found in, each measured against the loudest of the
/// `LOOK_BACK` before it.
const BLOCK_SECS: f64 = 0.0025;
const LOOK_BACK: usize = 10;
/// An onset is at least 3 dB over the loudest block of the last 25 ms, and
/// over about -60 dBFS.
const ONSET_RISE: f32 = 2.0;
const ONSET_FLOOR: f32 = 1e-6;

/// Splices are long at slow speeds, as fewer splices sound smoother, and
/// shorter at fast ones, so the jumps between them stay short.
fn sequence_secs(speed: f64) -> f64 {
    (0.125 - 0.05 * (speed - 0.5)).clamp(0.05, 0.125)
}

pub struct Stretch {
    speed: f64,
    channels: usize,
    /// In frames: a splice's usual length, the crossfade, the search either
    /// side, its first pass's step, and an onset block.
    sequence: usize,
    overlap: usize,
    search: usize,
    step: usize,
    block: usize,
    /// How far short of its usual end (slower) or past it (faster) the jump
    /// to the next splice may repeat or skip sound.
    zone: usize,
    /// Interleaved input not yet done with.
    input: Vec<f32>,
    /// Frames put out, and dropped from the front of `input`, since the start.
    emitted: u64,
    dropped: u64,
    /// The last splice's continuation, which the next crossfades out of;
    /// empty before the first.
    tail: Vec<f32>,
    /// `tail` weighted toward its middle, for the search.
    weighted: Vec<f32>,
    /// Where the next splice may start, should an onset limit it.
    next: Option<(usize, usize)>,
}

impl Stretch {
    pub fn new(speed: f64, rate: u32, channels: usize) -> Self {
        let frames = |secs: f64| ((secs * f64::from(rate)).round() as usize).max(1);
        let sequence = frames(sequence_secs(speed));
        let search = frames(SEARCH_SECS);
        Self {
            speed,
            channels,
            sequence,
            overlap: frames(OVERLAP_SECS),
            search,
            step: (rate / COARSE_RATE).max(1) as usize,
            block: frames(BLOCK_SECS),
            zone: (sequence as f64 * (1.0 - speed).abs()) as usize + 2 * search,
            input: Vec::new(),
            emitted: 0,
            dropped: 0,
            tail: Vec::new(),
            weighted: Vec::new(),
            next: None,
        }
    }

    /// Where decoded samples go to be stretched.
    pub fn input(&mut self) -> &mut Vec<f32> {
        &mut self.input
    }

    /// Puts out every splice the input holds enough for.
    pub fn run(&mut self, out: &mut Vec<f32>) {
        // Past the latest start, what a splice, its onsets and the next's due may read.
        self.splices(out, self.sequence + 3 * (self.zone + self.overlap));
        if self.tail.is_empty() {
            return;
        }
        // What lies before where any later splice may start or look for
        // onsets, less what they look back on.
        let lo = self
            .next
            .map_or(usize::MAX, |(lo, _)| lo)
            .min(self.searched().0);
        let held = self.input.len() / self.channels;
        let done = (lo.saturating_sub(LOOK_BACK * self.block)).min(held);
        // Only once half is done, so the rest isn't moved down for every packet.
        if done > 0 && 2 * done >= held {
            self.input.drain(..done * self.channels);
            self.dropped += done as u64;
            self.next = self.next.map(|(lo, hi)| (lo - done, hi - done));
        }
    }

    /// Puts out the rest at the end of the sound: splices while a whole one
    /// is left, without looking past it for onsets, then the last as it is,
    /// ending on the sound's own last frames, as at 1.
    pub fn flush(&mut self, out: &mut Vec<f32>) {
        self.splices(out, self.sequence + 2 * self.overlap);
        let c = self.channels;
        let (start, fade) = if self.tail.is_empty() {
            (0, 0)
        } else {
            let due = self.next.map_or_else(|| self.due(), |(lo, _)| lo);
            // Room for the whole crossfade and a frame after it.
            let latest = (self.input.len() / c).saturating_sub(self.overlap + 1);
            (due.min(latest), self.overlap)
        };
        let rest = &self.input[start * c..];
        let fade = fade.min(rest.len() / c);
        out.extend(crossfade(&self.tail, &rest[..fade * c], c, self.overlap));
        out.extend_from_slice(&rest[fade * c..]);
        self.reset();
    }

    /// Puts out splices while `reach` frames past the latest start are in.
    fn splices(&mut self, out: &mut Vec<f32>, reach: usize) {
        loop {
            let (lo, hi) = self.next.unwrap_or_else(|| self.searched());
            if hi + reach > self.input.len() / self.channels {
                return;
            }
            self.next = None;
            let start = if self.tail.is_empty() {
                // The sound's very start, whatever the speed.
                0
            } else if lo == hi {
                lo
            } else {
                self.best(lo, hi)
            };
            let end = self.cut(start);
            self.splice(start, end, out);
        }
    }

    /// Forgets everything, as for a seek.
    pub fn reset(&mut self) {
        self.input.clear();
        self.tail.clear();
        self.weighted.clear();
        (self.emitted, self.dropped, self.next) = (0, 0, None);
    }

    /// Where the next splice is due, in frames into `input`: one of the usual
    /// length's middle at the speed, as a splice plays at 1 throughout.
    fn due(&self) -> usize {
        self.due_after(self.emitted)
    }

    fn due_after(&self, emitted: u64) -> usize {
        let half = self.sequence as f64 / 2.0;
        let due = ((emitted as f64 + half) * self.speed - half)
            .round()
            .max(0.0) as u64;
        due.saturating_sub(self.dropped) as usize
    }

    /// Where the next splice is due after the one from `start` to `end`.
    fn due_past(&self, start: usize, end: usize) -> usize {
        self.due_after(self.emitted + (end - start) as u64)
    }

    /// Where the next splice is searched for, about where it is due.
    fn searched(&self) -> (usize, usize) {
        let due = self.due();
        (due.saturating_sub(self.search), due + self.search)
    }

    /// The start in `lo..=hi` whose sound best continues the last splice:
    /// every `step` frames, then each frame about the best.
    fn best(&self, lo: usize, hi: usize) -> usize {
        let c = self.channels;
        let score = |at: usize| {
            let candidate = &self.input[at * c..(at + self.overlap) * c];
            let (dot, energy) = (self.weighted.iter().zip(candidate))
                .fold((0f32, 0f32), |(d, e), (w, s)| (d + w * s, e + s * s));
            dot / (energy + 1e-9).sqrt()
        };
        let pick = |range: &mut dyn Iterator<Item = usize>| {
            range
                .map(|at| (score(at), at))
                .reduce(|a, b| if b.0 > a.0 { b } else { a })
                .map_or(lo, |(_, at)| at)
        };
        let coarse = pick(&mut (lo..=hi).step_by(self.step));
        let near = coarse.saturating_sub(self.step - 1).max(lo)..=(coarse + self.step - 1).min(hi);
        pick(&mut near.into_iter())
    }

    /// Where the splice from `start` ends, and where the next may start, so
    /// no onset is repeated or skipped at the jump and the next plays on
    /// time, keeping beats even.
    fn cut(&mut self, start: usize) -> usize {
        let usual = start + self.sequence;
        let (search, overlap) = (self.search, self.overlap);
        let near = |stretch: &Self, next: usize, end: usize| {
            next.abs_diff(stretch.due_past(start, end)) <= stretch.zone + overlap
        };
        let from = if self.speed < 1.0 {
            self.due_past(start, usual).saturating_sub(search)
        } else {
            usual
        };
        let end = (self
            .onsets(from.max(start + 3 * overlap), usual + overlap)
            .next())
        .map_or(usual, |at| at - overlap);
        let due = self.due_past(start, end);
        // After any onset it would repeat, and with its crossfade over
        // before the next, so neither plays twice or goes.
        let floor = (self
            .onsets(due.saturating_sub(search), end + overlap)
            .last())
        .map_or(0, |at| at + overlap);
        // From this end on, where the next would skip sound.
        let from = due.saturating_sub(search).min(end + overlap).max(floor);
        let onset = self.onsets(from, due + self.sequence).next();
        let latest = onset.map_or(usize::MAX, |at| at.saturating_sub(overlap));
        if let Some(onset) = onset {
            // Played from frame `emitted` on, the onset is heard when due.
            let heard = (onset + self.dropped as usize) as f64 / self.speed - self.emitted as f64;
            let mut heard_in = (heard - (end - start) as f64).round() as i64;
            // Due within the crossfade: this one ends sooner, so it isn't.
            let short = overlap as i64 - heard_in;
            let end = if short > 0 && end - start >= 2 * overlap + short as usize {
                heard_in = overlap as i64;
                end - short as usize
            } else {
                end
            };
            let at = (onset as i64 - heard_in).max(0) as usize;
            // Repeating no onset, should it start before this end.
            let clean = |at| self.onsets(at, end + overlap).next().is_none();
            if at <= latest && near(self, at, end) && clean(at) {
                self.next = Some((at, (at + self.block / 2).min(latest)));
                return end;
            }
        }
        // Else as near where it is due as the onsets allow, unless that
        // strays too far, as joins add up.
        let (lo, hi) = (
            due.saturating_sub(search).max(floor),
            (due + search).min(latest),
        );
        self.next = if lo <= hi {
            Some((lo, hi))
        } else {
            let at = if floor <= latest {
                due.clamp(floor, latest)
            } else {
                end
            };
            near(self, at, end).then_some((at, at))
        };
        end
    }

    /// The blocks in `from..to` a sound starts with, on one grid from the
    /// sound's start, so every look finds an onset in the same block. Each
    /// block's energy is summed once, kept for the `LOOK_BACK` after it.
    fn onsets(&self, from: usize, to: usize) -> impl Iterator<Item = usize> + '_ {
        let (c, block) = (self.channels, self.block);
        let energy = move |at: usize| {
            let samples = &self.input[at * c..(at + block) * c];
            samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32
        };
        let dropped = self.dropped as usize;
        let first = (from + dropped).next_multiple_of(block) - dropped;
        let last = to.min((self.input.len() / c + 1).saturating_sub(block));
        // The blocks before, oldest first from `oldest`; none before the input's start.
        let mut before = [0f32; LOOK_BACK];
        for (k, slot) in before.iter_mut().rev().enumerate() {
            *slot = (first.checked_sub((k + 1) * block))
                .filter(|&at| at < last)
                .map_or(0.0, energy);
        }
        let mut oldest = 0;
        (first..last).step_by(block).filter(move |&at| {
            let now = energy(at);
            let loudest = before.iter().copied().fold(0f32, f32::max);
            (before[oldest], oldest) = (now, (oldest + 1) % LOOK_BACK);
            now > ONSET_FLOOR && now > ONSET_RISE * loudest
        })
    }

    /// Puts out `start..end`, faded in from the last splice's continuation,
    /// and keeps its own.
    fn splice(&mut self, start: usize, end: usize, out: &mut Vec<f32>) {
        let (c, overlap) = (self.channels, self.overlap);
        let from = &self.input[start * c..];
        let fade = if self.tail.is_empty() { 0 } else { overlap };
        out.extend(crossfade(&self.tail, &from[..fade * c], c, overlap));
        out.extend_from_slice(&from[fade * c..(end - start) * c]);
        self.tail.clear();
        let next = (end - start) * c;
        self.tail.extend_from_slice(&from[next..next + overlap * c]);
        self.weighted.clear();
        let weight = |i: usize| ((i / c) * (overlap - i / c)) as f32;
        (self.weighted).extend(self.tail.iter().enumerate().map(|(i, s)| s * weight(i)));
        self.emitted += (end - start) as u64;
    }
}

/// `into` faded in over `from`, linearly, as the two are lined up to sum as
/// one sound, over `of` frames.
fn crossfade<'a>(
    from: &'a [f32],
    into: &'a [f32],
    channels: usize,
    of: usize,
) -> impl Iterator<Item = f32> + 'a {
    (from.iter().zip(into).enumerate()).map(move |(i, (a, b))| {
        let t = (i / channels) as f32 / of as f32;
        a + (b - a) * t
    })
}

/// The most frames one decode of up to `frames` can come out as at `speed`,
/// the end's flush of all `run` holds back included.
#[cfg(test)]
pub fn most_out(frames: usize, speed: f64, rate: u32) -> usize {
    if speed == 1.0 {
        return frames;
    }
    let s = Stretch::new(speed, rate, 1);
    // The next start's range about where it is due, the reach past it, and
    // the look back before.
    let held = s.sequence + 5 * (s.zone + s.overlap) + s.block / 2 + LOOK_BACK * s.block;
    ((frames + held) as f64 / speed.min(1.0)) as usize + s.sequence
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 8_000;

    /// `input` stretched at `speed`, fed `chunk` frames at a time.
    fn stretched(input: &[f32], speed: f64, channels: usize, chunk: usize) -> Vec<f32> {
        stretched_at(RATE, input, speed, channels, chunk)
    }

    fn stretched_at(
        rate: u32,
        input: &[f32],
        speed: f64,
        channels: usize,
        chunk: usize,
    ) -> Vec<f32> {
        let mut stretch = Stretch::new(speed, rate, channels);
        let mut out = Vec::new();
        // Within what the engine makes room for, the end's flush too.
        let most = most_out(chunk, speed, rate) * channels;
        for part in input.chunks(chunk * channels) {
            let was = out.len();
            stretch.input().extend_from_slice(part);
            stretch.run(&mut out);
            assert!(out.len() - was <= most, "{speed}: {} over", out.len() - was);
        }
        let was = out.len();
        stretch.flush(&mut out);
        assert!(
            out.len() - was <= most,
            "{speed}: flush {} over",
            out.len() - was
        );
        out
    }

    fn xorshift(mut seed: u32) -> impl FnMut() -> u32 {
        move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        }
    }

    fn sine(hz: f64, secs: f64, rate: u32) -> impl Iterator<Item = f32> {
        let step = std::f64::consts::TAU * hz / f64::from(rate);
        (0..(secs * f64::from(rate)) as usize).map(move |i| (0.5 * (i as f64 * step).sin()) as f32)
    }

    #[test]
    fn keeps_a_sines_pitch_and_its_channels_apart() {
        // At 48 kHz the search's coarse pass skips frames, at 8 kHz it doesn't.
        for rate in [RATE, 48_000] {
            // The left a sine, the right silent.
            let input: Vec<f32> = sine(440.0, 4.0, rate).flat_map(|s| [s, 0.0]).collect();
            let half = rate as usize / 2;
            for speed in [0.5, 0.8, 1.3, 2.0] {
                let out = stretched_at(rate, &input, speed, 2, 960);
                let left: Vec<f32> = out.iter().step_by(2).copied().collect();
                assert!(out.iter().skip(1).step_by(2).all(|&s| s == 0.0), "{speed}");
                // A second from the middle crosses zero 880 times, not 440 × speed.
                let second = &left[left.len() / 2 - half..left.len() / 2 + half];
                let crossings = second.windows(2).filter(|w| (w[0] < 0.0) != (w[1] < 0.0));
                let crossings = crossings.count() as f64;
                assert!(
                    (crossings - 880.0).abs() < 10.0,
                    "{rate} {speed}: {crossings}"
                );
                // And without a step in its level where splices meet.
                let peaks = second
                    .chunks(rate as usize / 100)
                    .map(|c| c.iter().fold(0f32, |m, s| m.max(s.abs())));
                assert!(
                    peaks.clone().all(|p| p > 0.45),
                    "{rate} {speed}: {:?}",
                    peaks.collect::<Vec<_>>()
                );
            }
        }
    }

    #[test]
    fn ends_on_the_sounds_own_last_frames() {
        // So a gapless join is as seamless as at 1, wherever the last splice falls.
        for frames in (0..40).map(|k| 4_000 + 37 * k) {
            let input: Vec<f32> = sine(440.0, 1.0, RATE).take(frames).collect();
            for speed in [0.5, 0.8, 1.3, 2.0] {
                let out = stretched(&input, speed, 1, 160);
                assert_eq!(out.last(), input.last(), "{frames} {speed}");
            }
        }
    }

    #[test]
    fn plays_for_the_input_over_the_speed() {
        for rate in [RATE, 44_100] {
            let mut noise = xorshift(5);
            let input: Vec<f32> = (0..2 * 3 * rate as usize)
                .map(|_| noise() as f32 / u32::MAX as f32 - 0.5)
                .collect();
            for speed in [0.5, 0.8, 0.9, 1.1, 1.3, 2.0] {
                let out = stretched_at(rate, &input, speed, 2, 300).len() / 2;
                let want = 3.0 * f64::from(rate) / speed;
                let slack = Stretch::new(speed, rate, 2);
                let slack = (slack.sequence + slack.zone) as f64;
                assert!(
                    (out as f64 - want).abs() < slack,
                    "{rate} {speed}: {out} for {want}"
                );
            }
        }
    }

    #[test]
    fn takes_any_length_fed_any_way() {
        let mut random = xorshift(3);
        let speeds = [crate::audio::MIN_SPEED, crate::audio::MAX_SPEED, 0.9, 1.3];
        for round in 0..200 {
            let speed = f64::from(speeds[round % speeds.len()]);
            let rate = [RATE, 44_100, 48_000][round % 3];
            // Mostly short: none, a frame, under a crossfade, a splice or two.
            let frames = match round % 4 {
                0 => (random() % 3) as usize,
                1 => (random() % 500) as usize,
                _ => (random() % 30_000) as usize,
            };
            // Bursts 5 ms long, 50 to 400 ms apart, over a quiet floor, so
            // splices meet onsets.
            let mut burst = 0;
            let input: Vec<f32> = (0..frames)
                .flat_map(|i| {
                    if i >= burst {
                        burst = i + (50 + random() as usize % 350) * rate as usize / 1_000;
                    }
                    let loud = burst - i <= rate as usize / 200;
                    let s =
                        (random() as f32 / u32::MAX as f32 - 0.5) * if loud { 1.6 } else { 0.01 };
                    [s, -s]
                })
                .collect();
            let mut stretch = Stretch::new(speed, rate, 2);
            let mut out = Vec::new();
            let mut fed = 0;
            while fed < input.len() {
                let part = (1 + random() as usize % 6_000) * 2;
                let part = &input[fed..(fed + part).min(input.len())];
                fed += part.len();
                stretch.input().extend_from_slice(part);
                stretch.run(&mut out);
                // As a seek does.
                if random().is_multiple_of(8) {
                    stretch.reset();
                }
            }
            stretch.flush(&mut out);
            assert_eq!(out.len() % 2, 0, "{round}: whole frames");
            assert!(out.len() <= most_out(frames, speed, rate) * 2, "{round}");
        }
    }

    #[test]
    fn comes_out_the_same_however_the_input_arrives() {
        let input: Vec<f32> = sine(300.0, 2.0, RATE)
            .zip(sine(77.0, 2.0, RATE))
            .map(|(a, b)| a + b)
            .collect();
        let whole = stretched(&input, 1.2, 1, input.len());
        assert_eq!(stretched(&input, 1.2, 1, 997), whole);
        assert_eq!(stretched(&input, 1.2, 1, 1), whole);
    }

    /// Where each click starts in `out`.
    fn onsets(out: &[f32]) -> Vec<usize> {
        (0..out.len())
            .filter(|&i| out[i] > 0.4 && (i == 0 || out[i - 1] <= 0.4))
            .collect()
    }

    #[test]
    fn never_doubles_hits_spaced_unevenly_and_seldom_drops_one() {
        // Clicks 40 ms to 375 ms apart.
        let mut noise = xorshift(9);
        let mut at = 0;
        let mut input = vec![0.002f32; 150_000];
        let mut hits = 0;
        while at + 40 < input.len() {
            input[at..at + 40].fill(0.8);
            hits += 1;
            at += 300 + (noise() % 2_700) as usize;
        }
        for speed in [0.5, 0.8, 0.9, 1.1, 1.2, 1.3, 2.0] {
            let out = stretched(&input, speed, 1, 160);
            let found = onsets(&out).len();
            assert!(
                found <= hits && found * 20 >= hits * 19,
                "{speed}: {found} of {hits}"
            );
            // Read a sample or a packet at a time, the same, within `most_out`.
            for chunk in [1, 997, 5_760] {
                assert!(stretched(&input, speed, 1, chunk) == out, "{speed} {chunk}");
            }
        }
    }

    #[test]
    fn plays_every_hit_once_and_whole() {
        // Clicks over a quiet floor, at 120 BPM and in sixteenths of it.
        for period in [4_000, 1_000] {
            let input: Vec<f32> = (0..80_000)
                .map(|i| if i % period < 40 { 0.8 } else { 0.002 })
                .collect();
            for speed in [0.5, 0.8, 0.9, 1.1, 1.3, 2.0] {
                let out = stretched(&input, speed, 1, 160);
                let at = onsets(&out);
                assert_eq!(at.len(), 80_000 / period, "{period} {speed}: {at:?}");
                for click in &at {
                    let len = out[*click..].iter().take_while(|&&s| s > 0.4).count();
                    assert!(len >= 38, "{period} {speed}: a click {len} long at {click}");
                }
                // Each on time, within an onset block, so beats stay even.
                let block = Stretch::new(speed, RATE, 1).block as f64;
                for (k, click) in at.iter().enumerate() {
                    let off = *click as f64 - (k * period) as f64 / speed;
                    assert!(off.abs() <= block, "{period} {speed}: click {k} {off} out");
                }
            }
        }
    }
}
