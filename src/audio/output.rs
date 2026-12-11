//! The sample queue the output device drains, and the device callback.

use std::{
    collections::VecDeque,
    sync::{PoisonError, atomic::Ordering},
};

use super::{Shared, engine::Stretch, eq::Equaliser, reverb, stereo::Stereo};

/// State shared with the device callback.
#[derive(Default)]
pub(super) struct Output {
    pub(super) samples: VecDeque<f32>,
    pub(super) rate: u32,
    pub(super) channels: usize,
    /// Position of the first queued sample, in seconds.
    pub(super) base_secs: f64,
    pub(super) frames_played: u64,
    /// Set by the device callback when the queue ran dry.
    pub(super) underrun: bool,
    /// True while a track is loaded, so a prepared silent stream never flags underrun.
    pub(super) loaded: bool,
    /// The frame count at which the queued track's samples start, once its
    /// samples follow the current track's in the queue.
    pub(super) switch_at: Option<u64>,
    /// The queued track's loudness correction, applied as it starts.
    pub(super) next_loudness: f32,
    /// Where the queued track's first queued sample lies, past any leading
    /// silence cut for a crossfade.
    pub(super) next_base_secs: f64,
    /// Set by the device callback once the queued track is audible.
    pub(super) advanced: bool,
    pub(super) eq: Equaliser,
    pub(super) stereo: Stereo,
    pub(super) reverb: reverb::Stage,
    /// The gain the last callback ended on, which the next ramps from, so a
    /// pause, resume, volume change or fresh start never steps and clicks.
    pub(super) gain: f32,
    /// How far the limiter has the gain down from 1, at 0 while idle.
    pub(super) limiting: f32,
    /// Current track's stretched frames, keeping reported position in song time.
    pub(super) warp: Option<Warp>,
    /// Incoming track's stretch curve, installed when playback crosses `switch_at`.
    pub(super) next_warp: Option<Warp>,
    /// Song seconds a second of the queue holds, the speed it was stretched to.
    pub(super) speed: f64,
}

/// The current track's frames `from..until` played along `curve`.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Warp {
    pub(super) from: u64,
    pub(super) until: u64,
    pub(super) curve: Stretch,
}

impl Warp {
    pub(super) fn song_frames(&self, played: u64) -> f64 {
        // Never panics, unlike a clamp, as this runs in the device callback.
        let warped = played.min(self.until).saturating_sub(self.from);
        (played - warped) as f64 + self.curve.song_frames(warped as f64)
    }
}

/// How long the limiter takes to let go of a full reduction, in seconds;
/// smaller ones go in proportion, so a 3 dB dip comes back in about 0.3 s.
const RELEASE_SECS: f32 = 1.0;

/// Keeps peaks within full scale: each frame's gain drops at once to what
/// keeps its loudest channel at 1, then rises back linearly, so it lands
/// exactly on idle and leaves samples already within full scale untouched.
fn limit(samples: &mut [f32], limiting: &mut f32, rate: u32, channels: usize) {
    // Idle and within full scale: nothing to change.
    if *limiting == 0.0 && !samples.iter().any(|s| s.abs() > 1.0) {
        return;
    }
    let step = 1.0 / (RELEASE_SECS * rate.max(1) as f32);
    for frame in samples.chunks_exact_mut(channels) {
        let peak = frame.iter().fold(0f32, |m, s| m.max(s.abs()));
        *limiting = (*limiting - step).max(0.0);
        if peak * (1.0 - *limiting) > 1.0 {
            *limiting = 1.0 - 1.0 / peak;
        }
        if *limiting > 0.0 {
            for sample in frame {
                // Clamped too, as `1 - (1 - 1 / peak)` can round past it.
                *sample = (*sample * (1.0 - *limiting)).clamp(-1.0, 1.0);
            }
        }
    }
}

impl Output {
    pub(super) fn position(&self) -> f64 {
        self.position_at(self.frames_played)
    }

    pub(super) fn position_at(&self, played: u64) -> f64 {
        if self.rate == 0 {
            return self.base_secs;
        }
        let song = self
            .warp
            .as_ref()
            .map_or(played as f64, |w| w.song_frames(played));
        self.base_secs + self.speed * song / self.rate as f64
    }

    pub(super) fn reset(&mut self, base_secs: f64) {
        self.samples.clear();
        self.base_secs = base_secs;
        self.frames_played = 0;
        self.switch_at = None;
        self.warp = None;
        self.next_warp = None;
        // What follows a seek or load fades in, from no limiting.
        self.gain = 0.0;
        self.limiting = 0.0;
        self.stereo.reset();
        // Whether or not the format change it ramped out for came.
        self.reverb.closing = false;
    }

    // Swaps out the sample queue so callers drop its heap buffer outside the mutex.
    pub(super) fn take_samples(&mut self) -> VecDeque<f32> {
        std::mem::take(&mut self.samples)
    }

    /// Counts `frames` as played. Returns the next track's loudness
    /// correction when they cross into it, which then counts from its start.
    fn played(&mut self, frames: u64) -> Option<f32> {
        self.frames_played += frames;
        self.fold_warp();
        let at = self.switch_at?;
        if self.frames_played < at {
            return None;
        }
        self.frames_played -= at;
        self.base_secs = self.next_base_secs;
        self.switch_at = None;
        self.warp = self.next_warp.take();
        self.fold_warp();
        self.advanced = true;
        Some(self.next_loudness)
    }

    fn fold_warp(&mut self) {
        if self
            .warp
            .as_ref()
            .is_some_and(|w| self.frames_played >= w.until)
        {
            self.base_secs =
                self.position() - self.speed * self.frames_played as f64 / self.rate as f64;
            self.warp = None;
        }
    }
}

/// Device callback: drains the queue, fading out into silence while paused.
pub(super) fn fill(shared: &Shared, data: &mut [f32], device_rate: u32) {
    let paused = shared.paused.load(Ordering::Relaxed);
    // Blocks rather than try_lock: other holders take microseconds, and a skipped
    // callback would be an audible gap. A poisoned lock still plays.
    let mut output = shared.output.lock().unwrap_or_else(PoisonError::into_inner);
    // Faded out while paused, nothing is drained, though a reverb rings out.
    let silenced = paused && output.gain == 0.0;
    let channels = output.channels.max(1);
    let n = if silenced {
        0
    } else {
        data.len().min(output.samples.len())
    };
    let n = n - n % channels;
    let rests = output.reverb.rests(paused, n > 0);
    if silenced && rests {
        data.fill(0.0);
        return;
    }
    let target = if paused { 0.0 } else { shared.gain() };
    let frames = n / channels;
    // Frames from the queued track's first take its loudness at once, as a
    // crossfade's tail was scaled for it.
    let split = output.switch_at.map_or(frames, |at| {
        at.saturating_sub(output.frames_played).min(frames as u64) as usize
    });
    let next = shared.correction(output.next_loudness) / shared.loudness();
    let from = output.gain;
    let step = (target - from) / frames.max(1) as f32;
    for (i, (out, sample)) in data.iter_mut().zip(output.samples.drain(..n)).enumerate() {
        let frame = i / channels;
        let gain = from + step * (frame + 1) as f32;
        *out = sample * if frame < split { gain } else { gain * next };
    }
    data[n..].fill(0.0);
    output.eq.process(&mut data[..n], device_rate, channels);
    // Past the music too, so its tail rings on into the silence after.
    let wet = if rests {
        n
    } else {
        let wet = data.len() - data.len() % channels;
        (output.reverb).process(&mut data[..wet], device_rate, channels, paused);
        wet
    };
    // After the reverb, so balance, mono and crossfeed shape its tail too.
    output
        .stereo
        .process(&mut data[..wet], device_rate, channels);
    // Last, after the boost, the equaliser, a crossfade's sum and the reverb.
    limit(
        &mut data[..wet],
        &mut output.limiting,
        device_rate,
        channels,
    );
    let crossed = output.played(frames as u64);
    if let Some(loudness) = crossed {
        shared.set_loudness(loudness);
    }
    output.gain = if n < data.len() {
        // Cut short by the queue running dry, so what comes next fades in.
        0.0
    } else if crossed.is_some() {
        target * next
    } else {
        target
    };
    output.underrun = n < data.len() && output.loaded && output.rate > 0 && !silenced;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output() -> Output {
        Output {
            rate: 48_000,
            channels: 2,
            base_secs: 30.0,
            next_loudness: 0.5,
            speed: 1.0,
            ..Default::default()
        }
    }

    #[test]
    fn counts_frames_without_a_queued_track() {
        let mut out = output();
        assert_eq!(out.played(48_000), None);
        assert_eq!(out.position(), 31.0);
        assert!(!out.advanced);
    }

    #[test]
    fn crosses_into_the_queued_track_at_its_first_frame() {
        let mut out = output();
        out.switch_at = Some(1_000);
        assert_eq!(out.played(600), None, "still the current track");
        assert_eq!(out.played(600), Some(0.5), "crossed, with its loudness");
        assert!(out.advanced);
        assert_eq!(out.switch_at, None);
        assert_eq!(out.frames_played, 200, "the next track's frames so far");
        assert_eq!(out.base_secs, 0.0);
    }

    fn shared(loudness: f32) -> Shared {
        use std::sync::{
            Mutex,
            atomic::{AtomicBool, AtomicU8, AtomicU32},
        };
        Shared {
            output: Mutex::new(Output {
                samples: vec![1.0; 48].into(),
                gain: loudness,
                ..output()
            }),
            paused: AtomicBool::new(false),
            device_lost: AtomicBool::new(false),
            pause_on_unplug: AtomicBool::new(false),
            volume: AtomicU32::new(1f32.to_bits()),
            normalise: AtomicU8::new(crate::audio::Normalise::Normal as u8),
            loudness_gain: AtomicU32::new(loudness.to_bits()),
            download: Mutex::new(None),
            next_download: Mutex::new(None),
            device: Mutex::new(None),
            beat_tracker: Mutex::new(None),
            wake: std::sync::Weak::new(),
        }
    }

    #[test]
    fn the_queued_track_takes_its_loudness_at_its_first_frame() {
        let shared = shared(0.25);
        shared.output.lock().unwrap().switch_at = Some(3);
        let mut data = [0.0; 12];
        fill(&shared, &mut data, 48_000);
        assert_eq!(data[..6], [0.25; 6], "the current track");
        assert_eq!(data[6..], [0.5; 6], "the next, within the same callback");
        assert_eq!(
            f32::from_bits(shared.loudness_gain.load(Ordering::Relaxed)),
            0.5
        );
        fill(&shared, &mut data, 48_000);
        assert_eq!(data, [0.5; 12], "and on from there");
    }

    #[test]
    fn a_boosted_track_crosses_into_a_cut_one() {
        let shared = shared(1.25);
        let mut out = shared.output.lock().unwrap();
        out.samples = vec![0.25; 48].into();
        out.switch_at = Some(3);
        drop(out);
        let mut data = [0.0; 12];
        fill(&shared, &mut data, 48_000);
        assert_eq!(data[..6], [0.3125; 6], "boosted");
        assert_eq!(data[6..], [0.125; 6], "cut, as it starts");

        let loud = self::shared(1.25);
        fill(&loud, &mut data, 48_000);
        assert_eq!(data, [1.0; 12], "full scale boosted, limited to it");
    }

    #[test]
    fn the_limiter_holds_peaks_and_leaves_the_rest() {
        let mut limiting = 0.0;
        let quiet: Vec<f32> = (0..96).map(|i| (i as f32 * 0.3).sin() * 0.9).collect();
        let mut samples = quiet.clone();
        limit(&mut samples, &mut limiting, 48_000, 3);
        assert_eq!(samples, quiet, "within full scale, untouched");

        let mut loud: Vec<f32> = (0..9_600).map(|i| (i as f32 * 0.3).sin() * 4.0).collect();
        limit(&mut loud, &mut limiting, 48_000, 2);
        assert!(loud.iter().all(|s| s.abs() <= 1.0));
        assert!(loud.iter().any(|s| s.abs() > 0.99), "reaching full scale");
        assert!(limiting > 0.7, "holding it down");

        // A second of quiet lets go entirely, back to leaving it alone.
        let mut rest = vec![0.5; 96_000];
        limit(&mut rest, &mut limiting, 48_000, 2);
        assert_eq!(limiting, 0.0);
        assert_eq!(rest[95_998..], [0.5, 0.5]);
    }

    #[test]
    fn the_limiter_rests_only_while_idle_and_within_full_scale() {
        let mut limiting = 0.0;
        let full = [1.0, -1.0, 0.25, -0.5];
        let mut samples = full;
        limit(&mut samples, &mut limiting, 48_000, 2);
        assert_eq!(samples.map(f32::to_bits), full.map(f32::to_bits));
        assert_eq!(limiting, 0.0);

        // One peak in the last frame is still caught.
        let mut samples = [0.5, 0.5, 2.0, -0.5];
        limit(&mut samples, &mut limiting, 48_000, 2);
        assert_eq!(samples, [0.5, 0.5, 1.0, -0.25]);
        assert_eq!(limiting, 0.5);

        // A release under way still lowers samples within full scale.
        let mut samples = [0.5; 4];
        limit(&mut samples, &mut limiting, 48_000, 2);
        assert!(samples.iter().all(|&s| s < 0.5 && s > 0.25));
        assert!(limiting < 0.5 && limiting > 0.0);
    }

    #[test]
    fn pausing_and_starting_ramp_rather_than_step() {
        let shared = shared(1.0);
        shared.paused.store(true, Ordering::Relaxed);
        let mut data = [0.0; 8];
        fill(&shared, &mut data, 48_000);
        assert_eq!(data, [0.75, 0.75, 0.5, 0.5, 0.25, 0.25, 0.0, 0.0]);
        fill(&shared, &mut data, 48_000);
        assert_eq!(data, [0.0; 8], "silent once faded");
        assert_eq!(
            shared.output.lock().unwrap().samples.len(),
            40,
            "not drained"
        );

        shared.output.lock().unwrap().reset(0.0);
        shared.output.lock().unwrap().samples = vec![1.0; 8].into();
        shared.paused.store(false, Ordering::Relaxed);
        fill(&shared, &mut data, 48_000);
        assert_eq!(
            data,
            [0.25, 0.25, 0.5, 0.5, 0.75, 0.75, 1.0, 1.0],
            "fades in"
        );
    }

    #[test]
    fn a_reverb_rings_on_past_the_music_and_out_over_a_pause() {
        let shared = shared(1.0);
        {
            let mut out = shared.output.lock().unwrap();
            out.reverb.prepare(48_000, 2);
            let built = reverb::lines(48_000, 2);
            assert!(out.reverb.set(crate::audio::Reverb::Room, built).is_empty());
            out.samples = vec![0.5; 4_800].into();
        }
        let mut data = vec![0.0; 9_600];
        fill(&shared, &mut data, 48_000);
        assert!(
            data[4_800..].iter().any(|&s| s != 0.0),
            "rings past the music"
        );

        shared.output.lock().unwrap().samples = vec![0.5; 96].into();
        shared.paused.store(true, Ordering::Relaxed);
        fill(&shared, &mut data, 48_000);
        assert!(data[0] != 0.0 && data[9_598..] == [0.0; 2], "ramped out");
        fill(&shared, &mut data, 48_000);
        assert_eq!(data, [0.0; 9_600], "then silent");
        let out = shared.output.lock().unwrap();
        assert_eq!(out.samples.len(), 96, "none of the music drained");
        assert!(out.reverb.rests(true, false));
    }

    #[test]
    fn balance_and_mono_shape_the_reverb_too() {
        let shared = shared(1.0);
        {
            let mut out = shared.output.lock().unwrap();
            out.reverb.prepare(48_000, 2);
            let built = reverb::lines(48_000, 2);
            assert!(out.reverb.set(crate::audio::Reverb::Hall, built).is_empty());
            out.stereo.balance = -1.0;
            out.samples = (0..9_600).map(|i| (i as f32 * 0.3).sin() * 0.5).collect();
        }
        let mut data = vec![0.0; 19_200];
        fill(&shared, &mut data, 48_000);
        // Past the balance's 50 ms ramp.
        let mut right = data[4_801..].iter().step_by(2);
        assert!(right.all(|&s| s == 0.0), "the right silent, tail and all");
        assert!(data[9_600..].iter().any(|&s| s != 0.0), "the left rings on");

        {
            let mut out = shared.output.lock().unwrap();
            (out.stereo.balance, out.stereo.mono) = (0.0, true);
        }
        fill(&shared, &mut data, 48_000);
        // Past the ramp from balance to mono.
        let sides = data[4_800..].as_chunks::<2>().0;
        assert!(sides.iter().any(|[l, _]| *l != 0.0), "still ringing");
        assert!(sides.iter().all(|[l, r]| (l - r).abs() < 1e-6), "one sound");
    }

    #[test]
    fn keeps_song_time_through_a_stretch_ramp_and_after() {
        let mut out = output();
        let curve = Stretch::new(&[(0.0, 1.0), (48_000.0, 1.04)]).unwrap();
        out.warp = Some(Warp {
            from: 48_000,
            until: 96_000,
            curve: curve.clone(),
        });
        out.played(48_000);
        assert_eq!(out.position(), 31.0, "at speed before it");
        out.played(24_000);
        // Half way up the ramp, at 1.01 on average.
        assert!((out.position() - (31.0 + 0.5 * 1.01)).abs() < 1e-9);
        out.played(24_000);
        assert!((out.position() - 32.02).abs() < 1e-9, "a second at 1.02");
        assert_eq!(out.warp, None, "folded in once heard");
        out.played(48_000);
        assert!((out.position() - 33.02).abs() < 1e-9, "at speed after it");
        // Held past the ramp, it runs at the speed reached.
        assert!((curve.song_frames(96_000.0) - 48_000.0 * (1.02 + 1.04)).abs() < 1e-6);
    }

    #[test]
    fn installs_next_warp_on_switch_and_clears_on_reset() {
        let mut out = output();
        let curve = Stretch::new(&[(0.0, 1.05), (48_000.0, 1.0)]).unwrap();
        let warp = Warp {
            from: 0,
            until: 48_000,
            curve: curve.clone(),
        };
        out.warp = Some(warp.clone());
        out.reset(5.0);
        assert_eq!(
            (out.warp.clone(), out.next_warp.clone(), out.position()),
            (None, None, 5.0)
        );

        out.switch_at = Some(1_000);
        out.next_base_secs = 2.0;
        out.next_warp = Some(warp);
        assert_eq!(out.played(1_000 + 24_000), Some(0.5));
        assert_eq!(out.next_warp, None);
        assert!(out.warp.is_some());
        let expected = 2.0 + curve.song_frames(24_000.0) / 48_000.0;
        assert!((out.position() - expected).abs() < 1e-9);
        out.played(24_000);
        assert_eq!(out.warp, None, "folded into base_secs once past blend");
        let after = 2.0 + curve.song_frames(48_000.0) / 48_000.0;
        assert!((out.position() - after).abs() < 1e-9);
    }

    #[test]
    fn counts_the_queued_track_from_past_its_cut_silence() {
        let mut out = output();
        out.switch_at = Some(0);
        out.next_base_secs = 1.5;
        assert_eq!(out.played(24_000), Some(0.5));
        assert_eq!(out.position(), 2.0);
    }

    #[test]
    fn suppresses_underrun_while_no_track_is_loaded() {
        let shared = shared(1.0);
        shared.output.lock().unwrap().samples.clear();
        let mut data = [0.0; 12];
        fill(&shared, &mut data, 48_000);
        assert!(
            !shared.output.lock().unwrap().underrun,
            "idle or prepared stream should not flag underrun"
        );
        shared.output.lock().unwrap().loaded = true;
        fill(&shared, &mut data, 48_000);
        assert!(
            shared.output.lock().unwrap().underrun,
            "loaded track running dry still flags underrun"
        );
    }
}
