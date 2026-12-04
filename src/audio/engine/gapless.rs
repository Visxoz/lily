//! Gapless and crossfaded moves to the queued track: opening it ahead, holding
//! back the current track's tail, mixing the fade and switching the decoder;
//! and a skip's short fade into the track chosen.

use std::{
    collections::VecDeque,
    sync::{
        Arc,
        mpsc::{self, Receiver},
    },
    thread,
};

use super::{
    BUFFER_AHEAD_SECS, Engine, Skip, Track,
    automix::{self, Analysis, Mixer, Style, Voices, equal_power},
    varispeed,
};
use crate::audio::{
    Opening, PlayerEvent, SILENCE_TRIM_SECS, Sung, Transition,
    decode::{Decoded, Decoder},
    loudness_gain,
    opus::MAX_FRAME,
    output::{Output, Varispeed, Warp},
    source::{Download, StreamReader},
    stretch::most_out,
};

/// Audio the device is always given, out of a crossfade's hold if need be,
/// so a slow download shortens the fade rather than breaking up the sound.
const LOW_WATER_SECS: f64 = 1.0;
/// About -60 dBFS: quieter than this, a frame counts as silence.
const SILENCE: f32 = 0.001;
/// A skip's fade: long enough not to cut, short enough not to drag.
const SKIP_FADE_SECS: f64 = 0.4;

/// The queued track, whose decoder opens on a side thread, as opening reads
/// the first of the download and would block the engine.
pub(super) struct Next {
    download: Arc<Download>,
    loudness: f32,
    opened: Receiver<Result<Opened, String>>,
    pub(super) ready: Option<Opened>,
    /// Samples of the current track held back for the fade and its trailing
    /// silence: none for gapless, or a format that cannot be mixed in.
    hold: usize,
    /// A crossfade's length in samples; Automix plans its own.
    fade: usize,
    sung: Sung,
}

pub(super) struct Opened {
    decoder: Decoder,
    /// The first samples after the leading silence cut for a crossfade, and
    /// for Automix its whole intro.
    lead: Vec<f32>,
    /// The silence cut, in song seconds.
    skipped_secs: f64,
    /// The intro analysed, for Automix only.
    intro: Option<Analysis>,
}

/// The end of the track fading out, mixed under the start of the next.
pub(super) struct Fade {
    tail: Vec<f32>,
    mixed: usize,
    /// The fading track's loudness correction over the next one's, as the
    /// device applies the next one's to the mix.
    old_gain: f32,
    mixer: Mixer,
    /// The tail as decoded from where Automix's varispeed starts, which an
    /// undone switch restores; none without one, or once the switch is heard.
    original: Option<VecDeque<f32>>,
}

impl Fade {
    pub(super) fn remaining(&self) -> usize {
        self.tail.len() - self.mixed
    }

    fn done(&self) -> bool {
        self.remaining() == 0
    }

    /// Mixes the tail under `samples` in place.
    fn mix(&mut self, samples: &mut [f32]) {
        let n = samples.len().min(self.remaining());
        let tail = &self.tail[self.mixed..self.mixed + n];
        self.mixer.mix(&mut samples[..n], tail, self.old_gain);
        self.mixed += n;
    }
}

/// A fade planned: the tail mixed under the next track, and for Automix's
/// varispeed its curve and the tail as decoded from where it starts.
struct Planned {
    tail: Vec<f32>,
    mixer: Mixer,
    warp: Option<(Varispeed, VecDeque<f32>)>,
}

/// Interleaved samples in `secs` of audio, in whole frames.
fn samples_in(secs: f64, rate: u32, channels: usize) -> usize {
    (secs * f64::from(rate)) as usize * channels
}

/// How many `held` samples move on to a device queue of `queued`: those past
/// the `hold`, and enough to reach `low`, never past `ahead`, as a dropped
/// track's whole hold let go at once would grow the queue for good.
fn to_spill(held: usize, hold: usize, queued: usize, low: usize, ahead: usize) -> usize {
    let short = low.saturating_sub(queued);
    let room = ahead.saturating_sub(queued).max(short);
    held.saturating_sub(hold.saturating_sub(short)).min(room)
}

pub(super) fn same_format(decoder: &Decoder, output: &Output) -> bool {
    decoder.rate == output.rate && decoder.channels == output.channels
}

fn is_silent(frame: &[f32]) -> bool {
    frame.iter().all(|s| s.abs() < SILENCE)
}

/// Cuts the trailing silence from `held`, at most `trim` samples of it.
fn trim_silence(held: &mut VecDeque<f32>, channels: usize, trim: usize) {
    let silent = held
        .make_contiguous()
        .rchunks_exact(channels)
        .take(trim / channels)
        .take_while(|f| is_silent(f))
        .count();
    held.truncate(held.len() - silent * channels);
}

/// Opens the queued track off the engine thread, stretched to `speed`, and,
/// unless gapless, decodes up to its first sound, so the blend brings in
/// music rather than silence; Automix decodes on through the intro and
/// analyses it.
fn open_next(
    reader: StreamReader,
    mime: &str,
    transition: Transition,
    speed: f64,
) -> Result<Opened, String> {
    let mut decoder = Decoder::open(reader, mime)?;
    decoder.set_speed(speed);
    let (rate, channels) = (decoder.rate, decoder.channels);
    let wanted = samples_in(automix::INTRO_SECS / speed, rate, channels);
    let mut lead = Vec::new();
    if transition == Transition::Automix {
        // Sized once, as doubling would leave up to half of it unused.
        lead.reserve_exact(wanted + most_out(MAX_FRAME, speed, rate) * channels);
    }
    let mut skipped = 0;
    if transition != Transition::Gapless {
        let limit = samples_in(SILENCE_TRIM_SECS / speed, rate, 1);
        while lead.is_empty() && skipped < limit {
            if let Decoded::EndOfStream = decoder.decode_next(&mut lead)? {
                break;
            }
            let silent = lead
                .chunks_exact(channels)
                .take(limit - skipped)
                .take_while(|f| is_silent(f))
                .count();
            lead.drain(..silent * channels);
            skipped += silent;
        }
    }
    let intro = if transition == Transition::Automix {
        while lead.len() < wanted {
            if let Decoded::EndOfStream = decoder.decode_next(&mut lead)? {
                break;
            }
        }
        Some(automix::analyse(&lead, rate, channels, speed))
    } else {
        None
    };
    Ok(Opened {
        skipped_secs: skipped as f64 * speed / f64::from(rate),
        decoder,
        lead,
        intro,
    })
}

impl Engine {
    pub(super) fn queue(
        &mut self,
        opening: Opening,
        download: Arc<Download>,
        transition: Transition,
        sung: Sung,
    ) {
        self.drop_next();
        let (rate, channels, speed) = {
            let output = self.shared.output.lock().unwrap();
            (output.rate, output.channels, output.speed)
        };
        // Song seconds, as played at the speed.
        let played = |secs: f64| samples_in(secs / speed, rate, channels);
        let hold = played(transition.hold_secs());
        // Sized once, as doubling overshoots by up to half: room for a packet
        // landing before the excess spills, and Automix's intro, held at the switch.
        let (fade, room) = match transition {
            Transition::Gapless => (0, 0),
            Transition::Crossfade(secs) => (
                played(secs),
                hold + most_out(MAX_FRAME, speed, rate) * channels,
            ),
            Transition::Automix => (0, hold + played(automix::INTRO_SECS)),
        };
        let (tx, opened) = mpsc::channel();
        let reader = download.reader();
        let mime = opening.mime;
        let spawned = thread::Builder::new()
            .name("next-track".into())
            .spawn(move || {
                let _ = tx.send(open_next(reader, &mime, transition, speed));
            });
        if let Err(e) = spawned {
            log::warn!("could not open the next track: {e}");
            return;
        }
        self.held
            .reserve_exact(room.saturating_sub(self.held.len()));
        self.next = Some(Next {
            download,
            loudness: loudness_gain(opening.loudness_db),
            opened,
            ready: None,
            hold,
            fade,
            sung,
        });
    }

    /// Drops the queued track, which may already have taken over decoding.
    pub(super) fn drop_next(&mut self) {
        self.undo_switch();
        self.next = None;
    }

    pub(super) fn poll_next(&mut self) {
        let Some(next) = &mut self.next else {
            return;
        };
        if next.ready.is_some() {
            return;
        }
        let error = match next.opened.try_recv() {
            Ok(Ok(opened)) => {
                if !same_format(&opened.decoder, &self.shared.output.lock().unwrap()) {
                    next.hold = 0;
                }
                next.ready = Some(opened);
                return;
            }
            Ok(Err(e)) => e,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => "its opener stopped".to_owned(),
        };
        // The track then loads as usual once the current one ends.
        log::debug!("the next track did not open: {error}");
        let dropped = next.download.dropped();
        self.next = None;
        (self.on_event)(PlayerEvent::NextFailed { dropped });
    }

    /// Moves decoding on to the queued track once the current one is decoded:
    /// of the same format, straight on, mixed over the held tail for a blend;
    /// otherwise the device reopens once the current track has played out.
    pub(super) fn try_switch(&mut self) {
        let finished = self.track.as_ref().is_some_and(|t| t.finished);
        let ready = self.next.as_ref().is_some_and(|n| n.ready.is_some());
        if !finished || !ready || self.previous.is_some() {
            return;
        }
        let (same_format, held_from, speed) = {
            let mut output = self.shared.output.lock().unwrap();
            // An undone switch's varispeed is still to be heard and counted.
            if output.warp.is_some() {
                return;
            }
            let opened = self.next.as_ref().and_then(|n| n.ready.as_ref());
            let same_format = opened.is_some_and(|o| same_format(&o.decoder, &output));
            if !same_format && !(output.samples.is_empty() && self.held.is_empty()) {
                return;
            }
            // Closing the device for the new format would cut a reverb's tail.
            if !same_format && !output.reverb.close() {
                return;
            }
            // Where the held samples start, in song time.
            let queued = output.samples.len() / output.channels.max(1);
            let played = queued as f64 / f64::from(output.rate.max(1));
            (
                same_format,
                output.position() + played * output.speed,
                output.speed,
            )
        };
        let Some(Next {
            download,
            loudness,
            fade,
            sung,
            ready:
                Some(Opened {
                    decoder,
                    mut lead,
                    skipped_secs,
                    intro,
                }),
            ..
        }) = self.next.take()
        else {
            return;
        };
        let (rate, channels) = (decoder.rate, decoder.channels);
        let track = Track {
            decoder,
            download,
            finished: false,
            started: true,
        };
        if same_format {
            // Planned before locking the output, which the device callback
            // waits on. What plays before the fade stays held, to spill.
            let voices = |held_secs: f64| {
                let per_song_sec = f64::from(rate) / speed;
                Voices::new(
                    &sung,
                    held_from + held_secs * speed,
                    skipped_secs,
                    per_song_sec,
                )
            };
            let planned = self.plan_fade(fade, intro.as_ref(), voices, rate, channels, speed);
            let mut output = self.shared.output.lock().unwrap();
            let queued = ((output.samples.len() + self.held.len()) / channels) as u64;
            let switch_at = output.frames_played + queued;
            output.switch_at = Some(switch_at);
            // A next of another format it ramped out for may have been dropped.
            output.reverb.closing = false;
            output.next_loudness = loudness;
            output.next_base_secs = skipped_secs;
            // The ramp, the last of what is held, ends at the switch.
            output.warp = planned
                .as_ref()
                .and_then(|p| p.warp.as_ref())
                .map(|&(curve, _)| Warp {
                    from: switch_at.saturating_sub(curve.ramp as u64),
                    until: switch_at,
                    curve,
                });
            drop(output);
            self.blend = planned
                .as_ref()
                .map_or(0, |p| (p.tail.len() / channels) as u64);
            if let Some(Planned { tail, mixer, warp }) = planned {
                self.fade = Some(Fade {
                    tail,
                    mixed: 0,
                    old_gain: self.shared.loudness() / self.shared.correction(loudness),
                    mixer,
                    original: warp.map(|(_, original)| original),
                });
            }
            self.previous = self.track.replace(track);
        } else {
            self.open_stream_or_wait(rate, channels);
            self.shared.output.lock().unwrap().reset(skipped_secs);
            self.shared.set_loudness(loudness);
            self.blend = 0;
            self.track = Some(track);
            self.became_audible();
        }
        // Behind the hold and through `spill`, as Automix's whole intro
        // pushed at once would grow the device queue for good.
        self.mix_fade(&mut lead);
        // Moved rather than copied where nothing is held, as it is megabytes.
        if self.held.is_empty() {
            self.held = lead.into();
        } else {
            self.held.extend(lead.iter());
        }
        self.spill();
    }

    /// Trims the held tail's trailing silence and splits off the fade, a
    /// crossfade's or Automix's plan, `voices` taking the seconds held.
    /// Varispeed plays its ramp from what stays held.
    fn plan_fade(
        &mut self,
        fade: usize,
        intro: Option<&Analysis>,
        voices: impl FnOnce(f64) -> Voices,
        rate: u32,
        channels: usize,
        speed: f64,
    ) -> Option<Planned> {
        if fade == 0 && intro.is_none() {
            return None;
        }
        let trim = samples_in(SILENCE_TRIM_SECS / speed, rate, channels);
        trim_silence(&mut self.held, channels, trim);
        let held_frames = self.held.len() / channels;
        let (frames, style, warp) = match intro {
            None => (held_frames.min(fade / channels), Style::CROSSFADE, None),
            Some(intro) => {
                let held = self.held.make_contiguous();
                let analysed = automix::analyse(held, rate, channels, speed);
                let held_secs = held_frames as f64 / f64::from(rate);
                let per_song_sec = f64::from(rate) / speed;
                let mix = automix::plan(&analysed, intro, per_song_sec, voices(held_secs));
                (mix.frames, mix.style, mix.warp)
            }
        };
        if frames == 0 {
            return None;
        }
        let mixer = Mixer::new(frames, style, rate, channels);
        let Some((start, curve)) = warp else {
            let tail = self.held.split_off(self.held.len() - frames * channels);
            return Some(Planned {
                tail: tail.into(),
                mixer,
                warp: None,
            });
        };
        // Split off from as far back as the ramp's taps reach, so it is
        // resampled straight into `held` as from the whole tail.
        let from = start.saturating_sub(varispeed::REACH);
        let lead = (start - from) * channels;
        let mut original = self.held.split_off(from * channels);
        let decoded: &[f32] = original.make_contiguous();
        let ramp = curve.ramp as usize;
        let resample = |range| varispeed::resample(decoded, channels, start - from, curve, range);
        self.held.extend(&decoded[..lead]);
        self.held.extend(resample(0..ramp));
        let mut tail = Vec::with_capacity(frames * channels);
        tail.extend(resample(ramp..ramp + frames));
        original.drain(..lead);
        Some(Planned {
            tail,
            mixer,
            warp: Some((curve, original)),
        })
    }

    /// Undoes a switch the listener has not heard yet: the queued track's
    /// samples leave the queue and the previous track plays out, its tail
    /// held back again as it was before any fade.
    pub(super) fn undo_switch(&mut self) -> bool {
        if self.previous.is_none() {
            return false;
        }
        let mut output = self.shared.output.lock().unwrap();
        // Crossed already, which `check_advanced` has yet to see: the
        // switched track is the one heard, so it stays.
        if output.advanced {
            return false;
        }
        let switched = std::mem::replace(&mut self.track, self.previous.take());
        self.blend = 0;
        // The previous track's samples before the switch are queued, then
        // held; its tail goes back after them.
        let channels = output.channels;
        // Song frames of the varispeed already queued, whose originals the
        // rest carries on from.
        let mut resume = 0;
        if let Some(at) = output.switch_at.take() {
            let frames = at.saturating_sub(output.frames_played) as usize;
            let keep = frames * channels;
            self.held
                .truncate(keep.saturating_sub(output.samples.len()));
            output.samples.truncate(keep);
            let queued = output.frames_played + (output.samples.len() / channels) as u64;
            if let Some(warp) = output.warp {
                if queued > warp.from {
                    // Kept rather than cut, which could starve the device;
                    // the pitch steps back to the song's, by up to 6%.
                    self.held.clear();
                    resume = warp.curve.song_frames((queued - warp.from) as f64).round() as usize;
                    output.warp = Some(Warp {
                        until: queued,
                        ..warp
                    });
                } else {
                    self.held.truncate((warp.from - queued) as usize * channels);
                    output.warp = None;
                }
            }
        }
        // Unlocked, as the tail is megabytes to copy and the switched track to free.
        drop(output);
        if let Some(switched) = switched
            // A song queued to play again shares the restored one's download.
            && !self
                .track
                .as_ref()
                .is_some_and(|t| Arc::ptr_eq(&t.download, &switched.download))
        {
            switched.download.cancel();
        }
        if let Some(fade) = self.fade.take() {
            let mut restored = fade.original.unwrap_or_else(|| fade.tail.into());
            restored.drain(..(resume * channels).min(restored.len()));
            if self.held.is_empty() {
                self.held = restored;
            } else {
                self.held.extend(restored);
            }
        }
        true
    }

    pub(super) fn check_advanced(&mut self) {
        let (advanced, played) = {
            let mut output = self.shared.output.lock().unwrap();
            (std::mem::take(&mut output.advanced), output.frames_played)
        };
        if advanced {
            self.previous = None;
            if self.fade.as_ref().is_some_and(Fade::done) {
                self.fade = None;
            } else if let Some(fade) = &mut self.fade {
                // Heard, so never restored.
                fade.original = None;
            }
            self.became_audible();
        }
        // Past the blend, a speed chosen during it applies, tried once.
        if self.blend > 0 && self.previous.is_none() && played >= self.blend {
            self.blend = 0;
            self.set_speed(self.speed);
        }
    }

    pub(super) fn hold(&self) -> usize {
        self.next.as_ref().map_or(0, |n| n.hold)
    }

    /// Passes decoded samples on to the device, mixed under the tail of the
    /// track fading out, and held back while the queued track may fade in.
    pub(super) fn push(&mut self, samples: &mut [f32]) {
        if !samples.is_empty()
            && let Some(Skip::Into(start, loudness)) = self.skip
        {
            self.skip = None;
            self.push_under_skip(samples, start, loudness);
            return;
        }
        self.mix_fade(samples);
        if self.held.is_empty() && self.hold() == 0 {
            let mut output = self.shared.output.lock().unwrap();
            output.samples.extend(samples.iter());
        } else {
            self.held.extend(samples.iter());
            self.spill();
        }
    }

    fn mix_fade(&mut self, samples: &mut [f32]) {
        if let Some(fade) = &mut self.fade {
            fade.mix(samples);
            // Kept until heard, as undoing the switch restores the tail, but
            // a varispeed's restores from its original, so its own is freed.
            if fade.done() {
                if self.previous.is_none() {
                    self.fade = None;
                } else if fade.original.is_some() {
                    fade.tail = Vec::new();
                    fade.mixed = 0;
                }
            }
        }
    }

    /// Moves held samples on to the device beyond what the hold needs, and
    /// whatever the device needs to stay above its low water mark.
    pub(super) fn spill(&mut self) {
        if !self.held.is_empty() {
            // Decoded to its end, the track can't fill the hold, so the device
            // draws on it: a shorter blend rather than a gap.
            let hold = match &self.track {
                Some(t) if t.finished => self.hold().min(self.held.len()),
                _ => self.hold(),
            };
            let mut output = self.shared.output.lock().unwrap();
            let (rate, channels) = (output.rate, output.channels);
            let n = to_spill(
                self.held.len(),
                hold,
                output.samples.len(),
                samples_in(LOW_WATER_SECS, rate, channels),
                samples_in(BUFFER_AHEAD_SECS, rate, channels),
            );
            output.samples.extend(self.held.drain(..n));
        }
        // Freed however it emptied (a seek clears it), as a hold is megabytes,
        // and unlocked, so the device never waits on the free.
        if self.held.is_empty() && self.hold() == 0 {
            self.held = VecDeque::new();
        }
    }

    /// Stops for a skip, fading out the first `SKIP_FADE_SECS` the device has
    /// queued, short of any queued track's start, for the track loaded next
    /// to start under.
    pub(super) fn fade_out(&mut self) {
        let faded = {
            let mut output = self.shared.output.lock().unwrap();
            let channels = output.channels.max(1);
            let before =
                (output.switch_at).map_or(u64::MAX, |at| at.saturating_sub(output.frames_played));
            let frames = (output.samples.len() / channels)
                .min(samples_in(SKIP_FADE_SECS, output.rate, 1))
                .min(before.try_into().unwrap_or(usize::MAX));
            if frames > 0 {
                output.samples.truncate(frames * channels);
                let faded = output.samples.make_contiguous().chunks_exact_mut(channels);
                for (i, frame) in faded.enumerate() {
                    let gain = equal_power(i as f32 / frames as f32).1;
                    frame.iter_mut().for_each(|sample| *sample *= gain);
                }
                // The new track's time from here, though it starts later.
                output.switch_at = None;
                output.warp = None;
                output.base_secs = 0.0;
                output.frames_played = 0;
            }
            frames > 0
        };
        if faded {
            self.drop_tracks();
            self.skip = Some(Skip::Fading);
        } else {
            self.clear();
        }
    }

    /// Starts the track's first samples under what is left of the skip's
    /// fade, which fades under them again, so a slow start never leaves both
    /// loud; in one hold of the lock, so the device doesn't run dry between.
    /// shortcut: the rest of the fade then reaches the device only as the new
    /// track decodes, so a download stalling within it stalls the fade too;
    /// mix in the device queue in place should that be heard.
    fn push_under_skip(&mut self, samples: &mut [f32], start: f64, loudness: f32) {
        // The device's, which the track shares, read before the allocation.
        let (rate, channels) = {
            let output = self.shared.output.lock().unwrap();
            (output.rate, output.channels)
        };
        let mut tail = Vec::with_capacity(samples_in(SKIP_FADE_SECS, rate, channels));
        let mut output = self.shared.output.lock().unwrap();
        let old_gain = self.shared.loudness() / self.shared.correction(loudness);
        self.shared.set_loudness(loudness);
        if output.samples.is_empty() {
            // Played out already, so the track starts as after any stop.
            output.reset(start);
        } else {
            tail.extend(output.samples.drain(..));
            // Counted from the track's start, as after `reset`, but at the
            // levels playing, as the fade carries on through it.
            output.base_secs = start;
            output.frames_played = 0;
            output.gain /= old_gain;
            let frames = tail.len() / channels;
            self.fade
                .insert(Fade {
                    tail,
                    mixed: 0,
                    old_gain,
                    mixer: Mixer::new(frames, Style::CROSSFADE, rate, channels),
                    original: None,
                })
                .mix(samples);
        }
        output.samples.extend(samples.iter());
    }

    /// The current track's download becomes the audible one, for progress.
    fn became_audible(&self) {
        let Some(download) = self.track.as_ref().map(|t| Arc::clone(&t.download)) else {
            return;
        };
        {
            let mut next = self.shared.next_download.lock().unwrap();
            if next.as_ref().is_some_and(|n| Arc::ptr_eq(n, &download)) {
                *next = None;
            }
        }
        *self.shared.download.lock().unwrap() = Some(download);
        (self.on_event)(PlayerEvent::Advanced);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        f32::consts::FRAC_PI_2,
        path::{Path, PathBuf},
        sync::Mutex,
        time::Duration,
    };

    use super::*;
    use crate::audio::{Shared, output::fill};

    /// Seeded mono 8 kHz noise `secs` long, written as a WAV, and the samples
    /// it decodes to.
    fn track(name: &str, seed: u32, secs: f64) -> (PathBuf, Vec<f32>) {
        let mut noise = super::super::automix::tests::white(seed);
        let samples: Vec<f32> = (0..(secs * 8_000.0) as usize).map(|_| noise()).collect();
        written(name, &samples, 1)
    }

    /// Stereo 8 kHz clicks at `bpm`, `secs` long, the right half as loud, as
    /// `track` writes them, over a floor too loud to trim as silence.
    fn clicks(name: &str, bpm: f64, secs: f64) -> (PathBuf, Vec<f32>) {
        let period = 60.0 / bpm * 8_000.0;
        let samples: Vec<f32> = (0..(secs * 8_000.0) as usize)
            .flat_map(|i| {
                let s = if (i as f64 - 1_000.0).rem_euclid(period) < 40.0 {
                    0.8
                } else {
                    0.002
                };
                [s, s / 2.0]
            })
            .collect();
        written(name, &samples, 2)
    }

    fn written(name: &str, samples: &[f32], channels: u16) -> (PathBuf, Vec<f32>) {
        let path = std::env::temp_dir().join(format!("lily-{name}-{}.wav", std::process::id()));
        crate::local::tests::write_wav(&path, samples, 8_000, channels);
        let mut decoder = Decoder::open(Download::open(path.clone()).reader(), "").unwrap();
        let mut decoded = Vec::new();
        while let Ok(Decoded::Samples) = decoder.decode_next(&mut decoded) {}
        (path, decoded)
    }

    /// The engine driven as its thread drives it, with the device drained
    /// 10 ms at a time by its own callback, and everything it heard.
    struct Run {
        engine: Engine,
        shared: Arc<Shared>,
        events: Arc<Mutex<Vec<String>>>,
        heard: Vec<f32>,
    }

    impl Run {
        fn new(first: &Path) -> Self {
            let download = Download::open(first.to_owned());
            let decoder = Decoder::open(download.reader(), "").unwrap();
            let shared = Arc::new(Shared::default());
            {
                let mut output = shared.output.lock().unwrap();
                (output.rate, output.channels, output.gain) = (decoder.rate, decoder.channels, 1.0);
            }
            let events = Arc::new(Mutex::new(Vec::new()));
            let log = Arc::clone(&events);
            let on_event = move |e: PlayerEvent| log.lock().unwrap().push(format!("{e:?}"));
            let (_, rx) = mpsc::channel();
            let mut engine = Engine::new(rx, Arc::clone(&shared), Box::new(on_event));
            *shared.download.lock().unwrap() = Some(Arc::clone(&download));
            engine.track = Some(Track {
                decoder,
                download,
                finished: false,
                started: false,
            });
            Self {
                engine,
                shared,
                events,
                heard: Vec::new(),
            }
        }

        fn queue(&mut self, next: &Path, transition: Transition, loudness_db: Option<f32>) {
            self.start_opening(next, transition, loudness_db);
            self.open();
        }

        fn start_opening(&mut self, next: &Path, transition: Transition, loudness_db: Option<f32>) {
            let opening = Opening {
                mime: String::new(),
                loudness_db,
                start_at: 0.0,
            };
            self.engine.queue(
                opening,
                Download::open(next.to_owned()),
                transition,
                Sung::default(),
            );
        }

        /// Waits for the queued track to open.
        fn open(&mut self) {
            while self.engine.next.as_ref().is_some_and(|n| n.ready.is_none()) {
                self.engine.poll_next();
                thread::sleep(Duration::from_millis(1));
            }
        }

        /// Plays until `stop` holds or nothing is left to play.
        fn play(&mut self, stop: impl Fn(&Engine, usize) -> bool) {
            let (rate, channels) = {
                let output = self.shared.output.lock().unwrap();
                (output.rate, output.channels)
            };
            // 10 ms at a time.
            let mut data = vec![0.0; rate as usize / 100 * channels];
            // A packet of up to half a second, stretched, over what the
            // engine buffers ahead, never a hold.
            let most = samples_in(BUFFER_AHEAD_SECS, rate, channels)
                + most_out(rate as usize / 2, self.engine.speed, rate) * channels;
            for _ in 0..1_000_000 {
                if stop(&self.engine, self.heard.len()) {
                    return;
                }
                self.engine.check_advanced();
                self.engine.try_switch();
                self.engine.spill();
                if self.engine.wants_samples() {
                    self.engine.decode_some();
                    continue;
                }
                self.engine.check_finished();
                let queued = self.shared.output.lock().unwrap().samples.len();
                assert!(queued <= most, "device queue grew to {queued}");
                let n = queued.min(data.len());
                if n < data.len() {
                    let done = self.engine.track.as_ref().is_none_or(|t| t.finished);
                    assert!(done && self.engine.held.is_empty(), "starved");
                }
                if n == 0 && self.engine.track.is_none() {
                    return;
                }
                fill(&self.shared, &mut data, rate);
                self.heard.extend(&data[..n]);
            }
            panic!("never finished");
        }

        fn events(&self) -> Vec<String> {
            self.events.lock().unwrap().clone()
        }
    }

    /// Plays `first` into a `second` 6 dB louder, checking what is heard is
    /// `first` up to the `fade` frames, then `second` turned down, so a switch
    /// the device reached early or late would show.
    fn plays_through(name: &str, transition: Transition, second_secs: f64, fade: usize) {
        let (a, first) = track(&format!("{name}-a"), 1, 30.0);
        let (b, second) = track(&format!("{name}-b"), 2, second_secs);
        let mut run = Run::new(&a);
        run.queue(&b, transition, Some(6.0));
        run.play(|_, _| false);
        let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
        let start = first.len() - fade;
        assert_eq!(run.heard.len(), start + second.len());
        assert!(
            run.heard[..start] == first[..start],
            "the first track, whole up to the fade"
        );
        let gain = run
            .shared
            .correction(crate::audio::loudness_gain(Some(6.0)));
        let rest = run.heard[first.len()..].iter().zip(&second[fade..]);
        assert!(
            rest.into_iter()
                .all(|(heard, s)| (heard - s * gain).abs() < 1e-6),
            "then the second, whole at its loudness"
        );
        assert_eq!(run.events(), ["Started", "Advanced", "Ended"]);
    }

    #[test]
    fn runs_gapless_straight_on() {
        plays_through("gapless", Transition::Gapless, 15.0, 0);
    }

    #[test]
    fn crossfades_over_the_length_set() {
        plays_through("crossfade", Transition::Crossfade(1.0), 15.0, 8_000);
    }

    #[test]
    fn automixes_hard_ends_over_the_shortest_blend() {
        plays_through("automix", Transition::Automix, 15.0, 3 * 8_000);
    }

    #[test]
    fn automixes_into_a_track_shorter_than_its_intro() {
        // Over half the track, under the shortest blend, decoded whole ahead.
        plays_through("automix-short", Transition::Automix, 4.0, 2 * 8_000);
    }

    #[test]
    fn plays_the_hold_on_while_the_next_track_opens() {
        // Decoded to its end, under the hold, with the next yet to open.
        let (a, first) = track("opening-a", 5, 10.0);
        let (b, _) = track("opening-b", 6, 15.0);
        let mut run = Run::new(&a);
        run.start_opening(&b, Transition::Automix, None);
        run.play(|_, heard| heard >= 4 * 8_000);
        assert!(
            run.heard[..] == first[..run.heard.len()],
            "the first track, without a gap"
        );
        run.open();
        run.play(|_, _| false);
        let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
        assert_eq!(run.events(), ["Started", "Advanced", "Ended"]);
    }

    /// Undoes a switch a second on, as a seek would land, or once the device
    /// queue reaches into the blend (`late`), and checks only the first track
    /// is heard.
    fn undoes(name: &str, transition: Transition, late: bool) {
        let (a, first) = track(&format!("{name}-a"), 3, 30.0);
        let (b, _) = track(&format!("{name}-b"), 4, 15.0);
        let mut run = Run::new(&a);
        run.queue(&b, transition, None);
        run.play(|engine, _| engine.previous.is_some());
        let switched = run.heard.len();
        run.play(|engine, heard| {
            if !late {
                return heard >= switched + 8_000;
            }
            // Mono, so samples are frames.
            let o = engine.shared.output.lock().unwrap();
            o.switch_at
                .is_some_and(|at| o.frames_played + o.samples.len() as u64 > at + 800)
        });
        assert!(run.engine.undo_switch(), "{name}: undone");
        run.play(|_, _| false);
        let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
        assert!(
            run.heard == first,
            "{name}: the first track whole, nothing of the second"
        );
        assert_eq!(run.events(), ["Started", "Ended"], "{name}");
    }

    #[test]
    fn undoing_a_crossfade_plays_the_first_track_out() {
        undoes("undo-crossfade", Transition::Crossfade(1.0), false);
    }

    #[test]
    fn undoing_an_automix_switch_plays_the_first_track_out() {
        undoes("undo-automix", Transition::Automix, false);
    }

    #[test]
    fn undoing_a_switch_already_queued_drops_the_blend() {
        undoes("undo-late", Transition::Automix, true);
    }

    /// Where a switch is undone whose tail is sped up to the next track's
    /// tempo: before its ramp reaches the device queue, part way up it, or
    /// once the queue reaches into the blend after it.
    #[derive(Debug, Clone, Copy)]
    enum Undo {
        Before,
        During,
        After,
    }

    /// Checks what is heard is the first track as decoded but for the
    /// varispeed queued before the undo, carrying on from the song time it
    /// reached, and that the position ends at the track's end. In stereo, so
    /// samples and frames differ.
    fn undoes_varispeed(at: Undo) {
        let (a, first) = clicks(&format!("vs-{at:?}-a"), 120.0, 30.0);
        let (b, _) = clicks(&format!("vs-{at:?}-b"), 123.0, 15.0);
        let mut run = Run::new(&a);
        run.queue(&b, Transition::Automix, None);
        run.play(|engine, _| engine.previous.is_some());
        let warp = run.shared.output.lock().unwrap().warp.expect("varispeed");
        run.play(|engine, _| {
            let o = engine.shared.output.lock().unwrap();
            let queued = o.frames_played + (o.samples.len() / 2) as u64;
            match at {
                Undo::Before => true,
                Undo::During => queued > warp.from + 8_000,
                Undo::After => queued > warp.until + 800,
            }
        });
        assert!(run.engine.undo_switch(), "{at:?}: undone");
        let kept = run.shared.output.lock().unwrap().warp;
        run.play(|_, _| false);
        let position = run.shared.output.lock().unwrap().position();
        let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
        let end = first.len() / 2;
        let (from, until, resume) = kept.map_or((end, end, end), |w| {
            let song = w.curve.song_frames((w.until - w.from) as f64).round() as usize;
            (w.from as usize, w.until as usize, w.from as usize + song)
        });
        assert!(
            matches!(at, Undo::Before) == kept.is_none(),
            "{at:?}: {kept:?}"
        );
        assert!(
            run.heard[..from * 2] == first[..from * 2],
            "{at:?}: whole up to it"
        );
        assert!(
            run.heard[until * 2..] == first[resume * 2..],
            "{at:?}: then on from where it left off"
        );
        let secs = end as f64 / 8_000.0;
        assert!(
            (position - secs).abs() < 1e-3,
            "{at:?}: ends at {position} s"
        );
        assert_eq!(run.events(), ["Started", "Ended"], "{at:?}");
    }

    #[test]
    fn undoing_varispeed_restores_the_tail_as_decoded() {
        for at in [Undo::Before, Undo::During, Undo::After] {
            undoes_varispeed(at);
        }
    }

    /// Skips a second into one track to a second 6 dB louder, loaded once
    /// `played` frames of the skip's fade have reached the device, and checks
    /// every sample heard: the first track whole up to the skip, fading out
    /// alone, then under the second, which then plays whole at its loudness.
    fn skips(name: &str, played: usize) {
        let (a, first) = track(&format!("{name}-a"), 7, 10.0);
        let (b, second) = track(&format!("{name}-b"), 8, 5.0);
        let mut run = Run::new(&a);
        run.play(|_, heard| heard >= 8_000);
        let skipped = run.heard.len();
        run.engine.fade_out();
        assert!(
            matches!(run.engine.skip, Some(Skip::Fading)),
            "{name}: fading"
        );
        run.play(|_, heard| heard >= skipped + played);
        let position = || run.shared.output.lock().unwrap().position();
        assert_eq!(
            position(),
            played as f64 / 8_000.0,
            "{name}: the new song's time"
        );
        let download = Download::open(b.clone());
        let decoder = Decoder::open(download.reader(), "").unwrap();
        let loudness = crate::audio::loudness_gain(Some(6.0));
        run.engine.begin(decoder, download, 0.0, loudness);
        run.play(|_, _| false);
        let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
        let position = run.shared.output.lock().unwrap().position();
        assert_eq!(
            position,
            second.len() as f64 / 8_000.0,
            "{name}: ends at its end"
        );

        let fade = samples_in(SKIP_FADE_SECS, 8_000, 1);
        let rest = fade - played;
        let gain = run.shared.correction(loudness);
        let out = |j: usize| first[skipped + j] * equal_power(j as f32 / fade as f32).1;
        let mut expected = first[..skipped].to_vec();
        expected.extend((0..played).map(out));
        expected.extend((0..rest).map(|t| {
            let (fade_in, fade_out) = equal_power(t as f32 * (1.0 / rest as f32));
            gain * second[t] * fade_in + out(played + t) * fade_out
        }));
        expected.extend(second[rest..].iter().map(|s| gain * s));
        assert_eq!(run.heard.len(), expected.len(), "{name}: nothing lost");
        let worst = (run.heard.iter().zip(&expected)).fold(0f32, |m, (h, e)| m.max((h - e).abs()));
        assert!(worst < 1e-5, "{name}: off by {worst}");
        assert_eq!(run.events(), ["Started", "Started", "Ended"], "{name}");
    }

    #[test]
    fn a_skip_fades_into_the_track_chosen() {
        skips("skip-at-once", 0);
        skips("skip-later", 800);
    }

    fn position(run: &Run) -> f64 {
        run.shared.output.lock().unwrap().position()
    }

    /// A stretch's position is off by at most a splice's error, in song seconds.
    const NEAR_SECS: f64 = 0.06;

    #[test]
    fn plays_at_a_speed_keeping_the_pitch_and_song_time() {
        let step = std::f64::consts::TAU * 440.0 / 8_000.0;
        let sine: Vec<f32> = (0..48_000)
            .map(|i| (0.5 * (i as f64 * step).sin()) as f32)
            .collect();
        let (a, _) = written("speed-sine", &sine, 1);
        let mut run = Run::new(&a);
        run.engine.set_speed(1.25);
        run.play(|_, heard| heard >= 16_000);
        let at = position(&run);
        assert!(
            (at - 2.5).abs() < NEAR_SECS,
            "two seconds heard are 2.5 s of song: {at}"
        );
        run.play(|_, _| false);
        let _ = std::fs::remove_file(a);
        let heard = &run.heard;
        assert!(
            heard.len().abs_diff(38_400) < 1_200,
            "{} frames",
            heard.len()
        );
        let second = &heard[12_000..20_000];
        let crossings = second
            .windows(2)
            .filter(|w| (w[0] < 0.0) != (w[1] < 0.0))
            .count();
        assert!(
            crossings.abs_diff(880) < 10,
            "still 440 Hz, not 550: {crossings}"
        );
        assert!(
            (position(&run) - 6.0).abs() < NEAR_SECS,
            "ends at the song's end"
        );
        assert_eq!(run.events(), ["Started", "Ended"]);
    }

    #[test]
    fn moves_on_and_seeks_in_song_time_at_a_speed() {
        for transition in [Transition::Gapless, Transition::Crossfade(1.0)] {
            let (a, _) = track("speed-a", 9, 10.0);
            let (b, _) = track("speed-b", 10, 5.0);
            let mut run = Run::new(&a);
            run.engine.set_speed(0.8);
            // Where a WAV's packet starts, about 4 s in.
            run.engine.seek(4.0);
            let from = position(&run);
            run.play(|_, heard| heard >= 8_000);
            let at = position(&run) - from;
            assert!(
                (at - 0.8).abs() < NEAR_SECS,
                "{transition:?}: a second heard is 0.8 s: {at}"
            );
            run.queue(&b, transition, None);
            run.play(|_, _| false);
            let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
            // The rest of the first and five seconds of the second, less the
            // fade, a song second long.
            let fade = if transition == Transition::Gapless {
                0.0
            } else {
                1.0
            };
            let secs = (15.0 - from - fade) / 0.8 - run.heard.len() as f64 / 8_000.0;
            assert!(secs.abs() < 0.15, "{transition:?}: {secs} s out");
            assert!((position(&run) - 5.0).abs() < NEAR_SECS, "{transition:?}");
            assert_eq!(
                run.events(),
                ["Started", "Advanced", "Ended"],
                "{transition:?}"
            );
        }
    }

    #[test]
    fn automixes_on_the_beat_at_a_speed() {
        let mut at_one = None;
        for speed in [1.0, 0.5, 0.8, 1.3, 2.0] {
            let (a, _) = clicks(&format!("speed-mix-{speed}-a"), 120.0, 30.0);
            let (b, _) = clicks(&format!("speed-mix-{speed}-b"), 126.0, 15.0);
            let mut run = Run::new(&a);
            run.engine.set_speed(speed);
            run.queue(&b, Transition::Automix, None);
            run.play(|engine, _| engine.previous.is_some());
            let warp = run.shared.output.lock().unwrap().warp;
            let blend = run.engine.blend as f64 * speed / 8_000.0;
            run.play(|_, _| false);
            let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
            assert!(warp.is_some(), "{speed}: the tempos matched");
            // In song time, as at 1.
            let at_one = *at_one.get_or_insert(blend);
            assert!(
                (blend - at_one).abs() < 0.1,
                "{speed}: a {blend} s blend for {at_one} s"
            );
            assert!((position(&run) - 15.0).abs() < NEAR_SECS, "{speed}");
            assert_eq!(run.events(), ["Started", "Advanced", "Ended"], "{speed}");
        }
    }

    #[test]
    fn a_new_speed_carries_on_from_where_it_is_heard() {
        let (a, _) = track("speed-change-a", 11, 10.0);
        let (b, _) = track("speed-change-b", 12, 5.0);
        let mut run = Run::new(&a);
        run.queue(&b, Transition::Crossfade(1.0), None);
        run.play(|_, heard| heard >= 16_000);
        let at = position(&run);
        run.engine.set_speed(1.5);
        // Decoded again from the start of the WAV packet it is in.
        let from = position(&run);
        assert!(from <= at && at - from < 0.15, "{from} for {at}");
        assert!(run.engine.next.is_none(), "the next track queued again");
        run.play(|_, heard| heard >= 24_000);
        let moved = position(&run) - from;
        assert!(
            (moved - 1.5).abs() < NEAR_SECS,
            "a second heard is 1.5 s: {moved}"
        );
        run.play(|_, _| false);
        let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
        assert!((position(&run) - 10.0).abs() < NEAR_SECS);
        assert_eq!(run.events(), ["Started", "NextDropped", "Ended"]);
    }

    #[test]
    fn a_new_speed_waits_for_a_blend_heard() {
        // Automix's blend is mixed ahead into what is held, a crossfade's as decoded.
        for transition in [Transition::Crossfade(1.0), Transition::Automix] {
            let (a, _) = track("speed-heard-a", 13, 10.0);
            let (b, _) = track("speed-heard-b", 14, 5.0);
            let mut plain = Run::new(&a);
            plain.queue(&b, transition, None);
            plain.play(|_, _| false);
            let mut run = Run::new(&a);
            run.queue(&b, transition, None);
            run.play(|engine, _| engine.shared.output.lock().unwrap().advanced);
            let played = run.shared.output.lock().unwrap().frames_played;
            let blend = run.engine.blend;
            let blended = run.heard.len() + (blend - played) as usize;
            run.engine.set_speed(1.5);
            run.play(|_, _| false);
            let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
            assert!(
                run.heard[..blended] == plain.heard[..blended],
                "{transition:?}: the blend heard whole"
            );
            let rest = (run.heard.len() - blended) as f64 / 8_000.0;
            let want = (5.0 - blend as f64 / 8_000.0) / 1.5;
            assert!(
                (rest - want).abs() < 0.15,
                "{transition:?}: then at 1.5, {rest} s for {want}"
            );
            assert!((position(&run) - 5.0).abs() < NEAR_SECS, "{transition:?}");
            assert_eq!(
                run.events(),
                ["Started", "Advanced", "Ended"],
                "{transition:?}"
            );
        }
    }

    #[test]
    fn a_skip_fades_into_a_track_at_a_new_speed() {
        // Set between the skip and the load, as the app sends it, or after.
        for before in [true, false] {
            let (a, first) = track("speed-skip-a", 15, 10.0);
            let (b, _) = track("speed-skip-b", 16, 5.0);
            let mut run = Run::new(&a);
            run.play(|_, heard| heard >= 8_000);
            run.engine.fade_out();
            if before {
                run.engine.set_speed(1.25);
            }
            let download = Download::open(b.clone());
            let mut decoder = Decoder::open(download.reader(), "").unwrap();
            let start = decoder.seek(2.0).unwrap();
            run.engine.begin(decoder, download, start, 1.0);
            if !before {
                run.engine.set_speed(1.25);
            }
            let kept = matches!(run.engine.skip, Some(Skip::Into(at, _)) if at == start);
            run.play(|_, _| false);
            let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
            assert!(kept, "{before}: under the skip's fade, from its start");
            assert_eq!(run.heard[..8_000], first[..8_000], "{before}");
            assert!((position(&run) - 5.0).abs() < NEAR_SECS, "{before}");
            let secs = run.heard.len() as f64 / 8_000.0 - 1.0;
            let off = (5.0 - start) / 1.25 - secs;
            assert!(off.abs() < 0.1, "{before}: {secs} s of it");
            assert_eq!(run.events(), ["Started", "Started", "Ended"], "{before}");
        }
    }

    #[test]
    fn a_new_speed_after_the_end_plays_nothing_again() {
        let (a, _) = track("speed-ended", 17, 2.0);
        let mut run = Run::new(&a);
        run.play(|_, _| false);
        let heard = run.heard.len();
        run.engine.set_speed(1.5);
        run.play(|_, _| false);
        let _ = std::fs::remove_file(a);
        assert_eq!(run.heard.len(), heard);
        assert_eq!(run.events(), ["Started", "Ended"]);
    }

    /// Mixes each audio file in `LILY_MIX_DIR`, else the app's downloads,
    /// into the next, or a lone one into itself, from 40 s before its end to
    /// about 20 s into the next, and writes what is heard to WAVs to hear.
    #[test]
    #[ignore = "renders real tracks, to listen to"]
    fn renders_automixes() {
        struct Print;
        impl log::Log for Print {
            fn enabled(&self, metadata: &log::Metadata) -> bool {
                metadata.target().ends_with("automix")
            }
            fn log(&self, record: &log::Record) {
                if self.enabled(record.metadata()) {
                    println!("  {}", record.args());
                }
            }
            fn flush(&self) {}
        }
        let _ = log::set_logger(&Print);
        log::set_max_level(log::LevelFilter::Debug);
        let files = super::super::automix::tests::mix_files();
        let pairs: Vec<(usize, usize)> = if files.len() == 1 {
            vec![(0, 0)]
        } else {
            (1..files.len()).map(|i| (i - 1, i)).collect()
        };
        let format = |path: &Path| {
            let decoder = Decoder::open(Download::open(path.to_owned()).reader(), "").ok()?;
            Some((decoder.rate, decoder.channels))
        };
        for (a, b) in pairs {
            println!("{} into {}", files[a].display(), files[b].display());
            let (Some(from), Some(into), Some(secs)) = (
                format(&files[a]),
                format(&files[b]),
                crate::local::tests::secs(&files[a]),
            ) else {
                println!("  skipped: won't open, or has no length");
                continue;
            };
            // Automix never blends these, and the switch would open the real device.
            if from != into {
                println!("  skipped: rates or channels differ");
                continue;
            }
            let mut run = Run::new(&files[a]);
            run.engine.seek((f64::from(secs) - 40.0).max(0.0));
            run.queue(&files[b], Transition::Automix, None);
            let (rate, channels) = {
                let output = run.shared.output.lock().unwrap();
                (output.rate, output.channels)
            };
            let wanted = samples_in(60.0, rate, channels);
            run.play(|_, heard| heard >= wanted);
            let path = std::env::temp_dir().join(format!("lily-automix-{a}-{b}.wav"));
            crate::local::tests::write_wav(&path, &run.heard, rate, channels as u16);
            println!("  wrote {}", path.display());
        }
    }

    fn fade(tail: Vec<f32>, old_gain: f32) -> Fade {
        Fade {
            mixer: Mixer::new(tail.len() / 2, Style::CROSSFADE, 48_000, 2),
            tail,
            mixed: 0,
            old_gain,
            original: None,
        }
    }

    #[test]
    fn fades_with_equal_power() {
        let mut fade = fade(vec![1.0; 2_000], 1.0);
        let mut samples = vec![1.0; 2_000];
        fade.mix(&mut samples);
        assert!(fade.done());
        assert_eq!(samples[..2], [1.0, 1.0], "starts on the old track alone");
        for [left, right] in samples.as_chunks::<2>().0 {
            assert_eq!(left, right, "channels fade together");
        }
        // Halfway along the equal-power curves.
        let (fade_in, fade_out) = (500.0 / 1_000.0 * FRAC_PI_2).sin_cos();
        assert!((samples[500 * 2] - (fade_in + fade_out)).abs() < 1e-6);
        assert!(
            samples[1_998] > 0.99 && samples[1_998] < 1.01,
            "ends near the new track alone"
        );
    }

    #[test]
    fn mixes_across_packets_as_in_one() {
        let tail: Vec<f32> = (0..960).map(|i| (i as f32 * 0.01).sin()).collect();
        let new: Vec<f32> = (0..960).map(|i| (i as f32 * 0.03).cos()).collect();
        let mut whole = new.clone();
        fade(tail.clone(), 0.5).mix(&mut whole);

        let mut split = fade(tail, 0.5);
        let mut parts = new;
        for part in parts.chunks_mut(122) {
            split.mix(part);
        }
        assert_eq!(parts, whole);
    }

    #[test]
    fn leaves_samples_past_the_fade_alone() {
        let mut fade = fade(vec![0.5; 4], 2.0);
        let mut samples = vec![0.25; 10];
        fade.mix(&mut samples);
        assert!(fade.done());
        assert_eq!(samples[0], 1.0, "the old track at its relative loudness");
        assert_eq!(samples[4..], [0.25; 6]);
    }

    #[test]
    fn trims_trailing_silence() {
        let mut held: VecDeque<f32> = [0.25; 4]
            .into_iter()
            .chain([0.5; 4])
            .chain([0.0; 6])
            .collect();
        trim_silence(&mut held, 2, 20);
        assert_eq!(held, [0.25, 0.25, 0.25, 0.25, 0.5, 0.5, 0.5, 0.5]);
    }

    #[test]
    fn cuts_no_more_silence_than_allowed() {
        let mut held: VecDeque<f32> = [0.5; 4].into_iter().chain([0.0; 8]).collect();
        trim_silence(&mut held, 2, 2);
        assert_eq!(held.len(), 10, "a long silence is the music's, not the end");
    }

    #[test]
    fn spills_no_further_than_the_device_needs() {
        let (low, ahead) = (100, 200);
        assert_eq!(to_spill(1_000, 0, 0, low, ahead), ahead, "a dropped hold");
        assert_eq!(to_spill(1_000, 0, 150, low, ahead), 50, "tops up to ahead");
        assert_eq!(to_spill(50, 0, 0, low, ahead), 50, "all there is");
        assert_eq!(to_spill(900, 800, 150, low, ahead), 50, "past the hold");
        assert_eq!(
            to_spill(800, 800, 40, low, ahead),
            60,
            "up to low, from the hold"
        );
        assert_eq!(
            to_spill(300, 800, 0, low, ahead),
            0,
            "still filling the hold"
        );
    }

    #[test]
    fn hears_silence_below_the_threshold_only() {
        assert!(is_silent(&[0.0, -0.000_5]));
        assert!(!is_silent(&[0.0, 0.01]));
    }
}
