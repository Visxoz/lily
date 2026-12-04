//! The engine thread: decodes the current track into the sample queue, and
//! moves on to the queued one without a gap, with a crossfade or by Automix,
//! or on a skip fades into the one loaded.

mod automix;
mod device;
mod gapless;
mod varispeed;

pub(super) use automix::TAIL_SECS as AUTOMIX_TAIL_SECS;

use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::Ordering,
        mpsc::{self, Receiver, RecvTimeoutError},
    },
    time::{Duration, Instant},
};

use gapless::{Fade, Next};

use super::{
    Command, Opening, PlayerEvent, Shared,
    decode::{Decoded, Decoder},
    loudness_gain,
    opus::MAX_FRAME,
    source::Download,
};

const BUFFER_AHEAD_SECS: f64 = 2.0;
const IDLE_POLL: Duration = Duration::from_millis(20);

struct Track {
    decoder: Decoder,
    download: Arc<Download>,
    finished: bool,
    started: bool,
}

/// A skip's fade, as the device plays it out.
#[derive(Clone, Copy)]
enum Skip {
    /// With nothing decoding, for the next load to start under.
    Fading,
    /// Waiting for the loaded track's first samples, which take its start
    /// and loudness as they join the fade.
    Into(f64, f32),
}

pub(super) struct Engine {
    rx: Receiver<Command>,
    shared: Arc<Shared>,
    on_event: Box<dyn Fn(PlayerEvent) + Send>,
    stream: Option<(cpal::Stream, u32, usize)>,
    /// The device the open stream plays on, by its ID then, as the default's
    /// changes under it.
    playing_on: Option<cpal::DeviceId>,
    track: Option<Track>,
    next: Option<Next>,
    /// The track still audible after the queued one took over decoding,
    /// kept so a seek before the switch can return to it.
    previous: Option<Track>,
    /// The current track's samples held back from the device while the
    /// queued one may fade in over them.
    held: VecDeque<f32>,
    fade: Option<Fade>,
    /// Frames into the track switched to that its blend lasts, which a new
    /// speed waits out, as its seek would cut the outgoing song.
    blend: u64,
    skip: Option<Skip>,
    scratch: Vec<f32>,
    /// When to stop the device after a pause.
    pause_at: Option<Instant>,
    /// When the chosen device was last looked for, while the default stands in.
    fallback_since: Option<Instant>,
    /// When the stream on the chosen device started, while it plays.
    chosen_since: Option<Instant>,
    /// Times in a row the chosen device failed to start, spacing out its rechecks.
    chosen_failures: u32,
    /// When to try again to open a device, after none would open.
    retry_at: Option<Instant>,
    /// Whether `PlayerEvent::NoDevice` was sent for the current wait.
    no_device_reported: bool,
    /// The pause last applied. The shared flag runs ahead of its command, so a
    /// loss found as Play wakes the engine was heard while paused, and one
    /// found as Pause wakes it came after the user's pause.
    paused: bool,
    /// When the open stream, on whichever device, started.
    started_at: Option<Instant>,
    /// Set while the reverb's lines, turned off, wait to ring out and be freed.
    retiring: bool,
    /// The speed chosen, which loads take; the track playing keeps the one
    /// it was decoded at (`Output::speed`) through a blend heard, or should a
    /// seek to change it fail.
    speed: f64,
}

impl Engine {
    pub(super) fn new(
        rx: Receiver<Command>,
        shared: Arc<Shared>,
        on_event: Box<dyn Fn(PlayerEvent) + Send>,
    ) -> Self {
        Self {
            rx,
            shared,
            on_event,
            stream: None,
            playing_on: None,
            track: None,
            next: None,
            previous: None,
            held: VecDeque::new(),
            fade: None,
            blend: 0,
            skip: None,
            scratch: Vec::new(),
            pause_at: None,
            fallback_since: None,
            chosen_since: None,
            chosen_failures: 0,
            retry_at: None,
            no_device_reported: false,
            paused: false,
            started_at: None,
            retiring: false,
            speed: 1.0,
        }
    }

    pub(super) fn run(mut self) {
        // Whether a pass since the last command or decode found nothing to do.
        let mut settled = false;
        loop {
            let command = if self.wants_samples() {
                match self.rx.try_recv() {
                    Ok(command) => Some(command),
                    Err(mpsc::TryRecvError::Empty) => None,
                    Err(mpsc::TryRecvError::Disconnected) => return,
                }
            } else if settled && self.idle() {
                match self.rx.recv() {
                    Ok(command) => Some(command),
                    Err(_) => return,
                }
            } else {
                let wait = if settled { self.poll_wait() } else { IDLE_POLL };
                match self.rx.recv_timeout(wait) {
                    Ok(command) => Some(command),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            };
            settled = false;
            // Ahead of the command, so a resume starts the new device.
            self.reopen_lost_device();
            match command {
                Some(Command::Load(opening, download)) => self.load(opening, download),
                Some(Command::Queue(opening, download, transition, sung)) => {
                    self.queue(opening, download, transition, sung)
                }
                Some(Command::ClearNext) => self.drop_next(),
                Some(Command::Seek(secs)) => self.seek(secs),
                Some(Command::Stop) => self.clear(),
                Some(Command::Skip) => self.fade_out(),
                Some(Command::Pause) => self.apply_paused(),
                Some(Command::Reopen) => {
                    // Asked for, so not a failure to start however soon after one.
                    self.chosen_since = None;
                    self.chosen_failures = 0;
                    self.started_at = None;
                    self.retry_at = None;
                    self.no_device_reported = false;
                    if self.stream.is_some() || self.track.is_some() {
                        self.shared.device_lost.store(true, Ordering::Relaxed);
                        self.reopen_lost_device();
                    } else {
                        self.shared.device_lost.store(false, Ordering::Relaxed);
                    }
                }
                Some(Command::Speed(speed)) => self.set_speed(speed),
                Some(Command::Retire) => self.retiring = true,
                None => {
                    self.recheck_device();
                    self.pause_when_due();
                    self.poll_next();
                    self.check_advanced();
                    self.try_switch();
                    self.spill();
                    if self.retiring {
                        let mut output = self.shared.output.lock().unwrap();
                        let retired = output.reverb.retire();
                        self.retiring = output.reverb.retiring();
                        drop(output);
                        // Freed here, unlocked, rather than in the device callback.
                        drop(retired);
                    }
                    if self.wants_samples() {
                        self.decode_some();
                    } else {
                        self.check_finished();
                        settled = true;
                    }
                }
            }
        }
    }

    /// Whether only a command can change anything, so the thread may block on
    /// one: paused or stopped, the device stopped, no queued track opening.
    /// Holds only while everything done in these states arrives as a command.
    fn next_opening(&self) -> bool {
        self.next.as_ref().is_some_and(|n| n.ready.is_none())
    }

    fn idle(&self) -> bool {
        let stopped = self.track.is_none() && self.previous.is_none();
        // Only a running device rings the reverb out for its lines to go.
        let retiring = self.retiring && self.stream.is_some();
        self.pause_at.is_none()
            && !retiring
            && !self.next_opening()
            && (stopped || self.shared.paused.load(Ordering::Relaxed))
    }

    /// Sleeps straight to the next device retry while only waiting for a device.
    fn poll_wait(&self) -> Duration {
        if let Some(at) = self.retry_at
            && self.stream.is_none()
            && !self.next_opening()
            && self.pause_at.is_none()
        {
            at.saturating_duration_since(Instant::now())
        } else {
            IDLE_POLL
        }
    }

    fn clear(&mut self) {
        self.drop_tracks();
        self.shared.output.lock().unwrap().reset(0.0);
    }

    /// Stops decoding anything, leaving the device's queue as it is.
    fn drop_tracks(&mut self) {
        self.track = None;
        self.next = None;
        self.previous = None;
        // Freed rather than emptied, as a crossfade's hold is megabytes.
        self.held = VecDeque::new();
        self.fade = None;
        self.blend = 0;
        self.skip = None;
        self.retry_at = None;
        self.no_device_reported = false;
        if self.stream.is_none() {
            self.shared.device_lost.store(false, Ordering::Relaxed);
        }
    }

    fn wants_samples(&self) -> bool {
        let Some(track) = &self.track else {
            return false;
        };
        if track.finished {
            return false;
        }
        let output = self.shared.output.lock().unwrap();
        let ahead =
            output.samples.len() as f64 / (output.rate.max(1) as usize * output.channels) as f64;
        ahead < BUFFER_AHEAD_SECS || self.held.len() < self.hold()
    }

    fn load(&mut self, opening: Opening, download: Arc<Download>) {
        // Opened before anything stops, so a skip's fade plays on meanwhile.
        let mut decoder = match Decoder::open(download.reader(), &opening.mime) {
            Ok(decoder) => decoder,
            Err(e) => {
                self.clear();
                // A newer load cancelled this one; stay quiet.
                if !self.is_current(&download) {
                    return;
                }
                (self.on_event)(failed(&download, e));
                return;
            }
        };
        let (rate, channels) = (decoder.rate, decoder.channels);
        log::debug!("playing {} at {rate} Hz, {channels} ch", opening.mime);
        let mut start = 0.0;
        if opening.start_at > 0.0 {
            match decoder.seek(opening.start_at) {
                Ok(reached) => start = reached,
                Err(e) => log::warn!("could not resume at {:.0} s: {e}", opening.start_at),
            }
        }
        self.begin(decoder, download, start, loudness_gain(opening.loudness_db));
        self.open_stream_or_wait(rate, channels);
    }

    /// Makes `decoder` the track, from `start`: under what is left of a
    /// skip's fade, should one play at its format, otherwise afresh, at the
    /// speed chosen.
    fn begin(&mut self, mut decoder: Decoder, download: Arc<Download>, start: f64, loudness: f32) {
        let under = matches!(self.skip, Some(Skip::Fading))
            && gapless::same_format(&decoder, &self.shared.output.lock().unwrap());
        self.drop_tracks();
        decoder.set_speed(self.speed);
        self.shared.output.lock().unwrap().speed = self.speed;
        if under {
            self.skip = Some(Skip::Into(start, loudness));
        } else {
            self.shared.output.lock().unwrap().reset(start);
            self.shared.set_loudness(loudness);
        }
        self.track = Some(Track {
            decoder,
            download,
            finished: false,
            started: false,
        });
    }

    fn is_current(&self, download: &Arc<Download>) -> bool {
        self.shared
            .download
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|d| Arc::ptr_eq(d, download))
    }

    fn seek(&mut self, secs: f64) {
        // A seek lands in the track still audible, so a queued track that
        // already took over decoding is dropped, and the app queues it again.
        if self.undo_switch() {
            (self.on_event)(PlayerEvent::NextDropped);
        }
        let Some(track) = &mut self.track else {
            return;
        };
        match track.decoder.seek(secs) {
            Ok(reached) => {
                track.finished = false;
                self.held.clear();
                self.fade = None;
                self.blend = 0;
                // Cuts a skip's fade still waiting for the track's first samples.
                if let Some(Skip::Into(_, loudness)) = self.skip.take() {
                    self.shared.set_loudness(loudness);
                }
                let mut output = self.shared.output.lock().unwrap();
                // Decoded afresh, so at the speed chosen, should a failed seek
                // have left it waiting.
                let respeed = output.speed != self.speed;
                if respeed {
                    output.speed = self.speed;
                    track.decoder.set_speed(self.speed);
                }
                output.reset(reached);
                drop(output);
                // One queued meanwhile was stretched to the old speed.
                if respeed && self.next.take().is_some() {
                    (self.on_event)(PlayerEvent::NextDropped);
                }
            }
            Err(e) => log::warn!("{e}"),
        }
    }

    /// Decodes afresh from where it is heard at `speed`, and drops the queued
    /// track for the app to queue again, as both were stretched to the old one.
    /// A failed seek plays on at the old speed until one lands or a load.
    fn set_speed(&mut self, speed: f64) {
        self.speed = speed;
        {
            let output = self.shared.output.lock().unwrap();
            // A blend heard plays out first (`check_advanced`).
            let blending = output.switch_at.is_none() && output.frames_played < self.blend;
            if output.speed == speed || blending {
                return;
            }
        }
        // A switch already heard stands, so only what goes is reported.
        let undone = self.undo_switch();
        if self.next.take().is_some() || undone {
            (self.on_event)(PlayerEvent::NextDropped);
        }
        // Read once nothing can cross, so it is the track's that stays.
        let position = self.shared.output.lock().unwrap().position();
        match (&mut self.track, &mut self.skip) {
            // Nothing heard of it yet, so it starts where it was to, still
            // under the skip's fade.
            (Some(track), Some(Skip::Into(start, _))) => match track.decoder.seek(*start) {
                Ok(reached) => {
                    (*start, track.finished) = (reached, false);
                    track.decoder.set_speed(speed);
                    self.shared.output.lock().unwrap().speed = speed;
                }
                Err(e) => log::warn!("{e}"),
            },
            (Some(_), _) => self.seek(position),
            (None, _) => self.shared.output.lock().unwrap().speed = speed,
        }
    }

    fn decode_some(&mut self) {
        let Some(track) = &mut self.track else {
            return;
        };
        let mut scratch = std::mem::take(&mut self.scratch);
        scratch.clear();
        let channels = track.decoder.channels;
        match track.decoder.decode_next(&mut scratch) {
            Ok(decoded) => {
                if let Decoded::EndOfStream = decoded {
                    track.finished = true;
                    // A track shorter than the fade ends inside it, and the
                    // rest of the tail fades out over silence.
                    if let Some(remaining) = self.fade.as_ref().map(Fade::remaining) {
                        scratch.resize(scratch.len().max(remaining), 0.0);
                    }
                }
                // A seek's pre-roll, or what the stretch holds, decodes to
                // nothing, which is not a sound.
                if !scratch.is_empty() {
                    let first = !std::mem::replace(&mut track.started, true);
                    self.push(&mut scratch);
                    if first {
                        (self.on_event)(PlayerEvent::Started);
                    }
                }
                // Back to a packet's room after a stretch's flush or a fade's end.
                if let Decoded::EndOfStream = decoded {
                    scratch.shrink_to(MAX_FRAME * channels);
                }
            }
            Err(e) => {
                track.finished = true;
                // Errors from a download cancelled by a newer load are expected.
                let download = Arc::clone(&track.download);
                if self.is_current(&download) {
                    // Dropped, or as a finished track it would also report
                    // that it ended, skipping a second track.
                    self.track = None;
                    (self.on_event)(failed(&download, e));
                }
            }
        }
        self.scratch = scratch;
    }

    fn check_finished(&mut self) {
        let Some(track) = &self.track else {
            return;
        };
        // A queued track still opening takes over once it can.
        if self.next.is_some() {
            return;
        }
        if track.finished && self.shared.output.lock().unwrap().samples.is_empty() {
            // A stream that ends without a sound is broken, not finished: as
            // "ended" it would skip through the queue fetching every track.
            let event = if track.started {
                PlayerEvent::Ended
            } else {
                PlayerEvent::Error("the stream ended before playing".into())
            };
            self.track = None;
            (self.on_event)(event);
        }
    }
}

/// A track's failure, as a dropped connection when its download says so.
fn failed(download: &Download, error: String) -> PlayerEvent {
    if download.dropped() {
        PlayerEvent::Dropped(error)
    } else {
        PlayerEvent::Error(error)
    }
}
