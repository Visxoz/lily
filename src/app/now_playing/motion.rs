//! The full player's animated artwork: found and downloaded on Tokio, then
//! decoded on a thread of its own and drawn frame by frame from a timer, as
//! Apple Music does, freezing while the song is paused.

use std::{
    path::PathBuf,
    rc::Rc,
    sync::mpsc::{Receiver, TryRecvError},
    time::{Duration, Instant},
};

use slint::{ComponentHandle, Image, TimerMode};

use super::super::App;
use crate::{Api as ApiGlobal, motion::video, settings};

/// While waiting on the decoder for a frame.
const FRAME_TICK: Duration = Duration::from_millis(8);
/// While paused or minimised, only to notice the change.
const IDLE_TICK: Duration = Duration::from_millis(250);
/// A tick held up longer than this, as by a stall, doesn't skip the clip on.
const MAX_STEP: Duration = Duration::from_millis(100);
/// Settle delay before fetching animated artwork over the network.
const MOTION_SETTLE: Duration = Duration::from_millis(1500);

/// A clip being drawn.
pub(in crate::app) struct Playing {
    clip: PathBuf,
    /// None while the window is hidden, so nothing decodes.
    frames: Option<Receiver<video::Frame>>,
    next: Option<video::Frame>,
    /// Time the clip has played, which stops while the song is paused.
    played: Duration,
    last_tick: Instant,
    shown: bool,
}

impl App {
    /// True while a clip is playing, waiting on its settle timer, or fetching.
    pub(in crate::app) fn motion_busy(&self) -> bool {
        if self.motion_playing.borrow().is_some() || self.motion_delay_timer.running() {
            return true;
        }
        match self.motion_fetch.take() {
            Some(handle) => {
                self.motion_fetch.set(Some(handle));
                true
            }
            None => false,
        }
    }

    /// Stops any clip, plays a disk-cached one straight away, or arms a 1.5 s settle
    /// timer for a network lookup while actively playing off metered/Battery Saver.
    pub(in crate::app) fn refresh_motion(self: &Rc<Self>) {
        self.refresh_motion_inner(None);
    }

    /// Like `refresh_motion`, reusing an already-probed disk clip (`Some(None)` = known miss).
    pub(super) fn refresh_motion_with(self: &Rc<Self>, probed: Option<PathBuf>) {
        self.refresh_motion_inner(Some(probed));
    }

    fn refresh_motion_inner(self: &Rc<Self>, probed: Option<Option<PathBuf>>) {
        self.stop_motion();
        let ui = self.ui();
        if !ui.get_full_player() {
            return;
        }
        let (animated_art, track) = {
            let state = self.state.borrow();
            (state.settings.animated_art, state.queue.current().cloned())
        };
        if self.saving_power.get() || !animated_art {
            // Static cover may have been skipped while cached motion was expected to cover it.
            if ui.get_np_cover().size().width == 0 {
                self.load_static_cover_fallback();
            }
            return;
        }
        let Some(track) = track.filter(|t| !t.is_local() && !t.upload && !t.is_episode()) else {
            return;
        };
        // Disk-cached clips start at 0 ms even on a paused or restored track.
        let cached = match probed {
            Some(clip) => clip,
            None => self.motion.cached_clip(&track),
        };
        if let Some(clip) = cached {
            self.start_motion(clip);
            return;
        }
        let playing = ui.global::<ApiGlobal>().get_is_playing()
            && !self.player.is_paused()
            && !self.stopped();
        if !playing || self.skips_prefetch() {
            return;
        }
        let generation = self.motion_generation.get();
        let weak = Rc::downgrade(self);
        self.motion_delay_timer
            .start(TimerMode::SingleShot, MOTION_SETTLE, move || {
                let Some(app) = weak.upgrade() else { return };
                if app.motion_generation.get() != generation {
                    return;
                }
                let ui = app.ui();
                let still_playing = ui.global::<ApiGlobal>().get_is_playing()
                    && !app.player.is_paused()
                    && !app.stopped();
                if !still_playing || app.skips_prefetch() || !ui.get_full_player() {
                    return;
                }
                let motion = app.motion.clone();
                let track = track.clone();
                let handle = app.spawn(
                    async move { motion.clip(&track).await },
                    move |app, found| {
                        if app.motion_generation.get() != generation {
                            return;
                        }
                        app.motion_fetch.set(None);
                        // Spotify may have taken its sign-in back.
                        app.ui()
                            .set_spotify_signed_in(app.motion.spotify_signed_in());
                        match found {
                            Ok(Some(clip)) => app.start_motion(clip),
                            Ok(None) => {}
                            Err(e) => log::warn!("{e}"),
                        }
                    },
                );
                if app.motion_generation.get() == generation {
                    if let Some(old) = app.motion_fetch.replace(Some(handle)) {
                        old.abort();
                    }
                } else {
                    handle.abort();
                }
            });
    }

    pub(in crate::app) fn stop_motion(&self) {
        self.motion_generation.set(self.motion_generation.get() + 1);
        self.motion_timer.stop();
        self.motion_delay_timer.stop();
        if let Some(handle) = self.motion_fetch.take() {
            handle.abort();
        }
        // Dropping the receiver ends the decoding thread.
        if self.motion_playing.borrow_mut().take().is_some() {
            self.ui().set_np_motion(Image::default());
        }
    }

    fn start_motion(self: &Rc<Self>, clip: PathBuf) {
        // Refresh the clip's mtime off-thread so cache pruning keeps recent art.
        let touch_path = clip.clone();
        self.rt.spawn_blocking(move || {
            settings::touch(&touch_path);
        });
        *self.motion_playing.borrow_mut() = Some(Playing {
            clip,
            frames: None,
            next: None,
            played: Duration::ZERO,
            last_tick: Instant::now(),
            shown: false,
        });
        self.motion_tick();
    }

    /// Draws the frame due, if any, then sets the timer for the next one.
    fn motion_tick(self: &Rc<Self>) {
        let Some(wait) = self.motion_frame() else {
            return;
        };
        let weak = Rc::downgrade(self);
        self.motion_timer
            .start(TimerMode::SingleShot, wait, move || {
                if let Some(app) = weak.upgrade() {
                    app.motion_tick();
                }
            });
    }

    /// Draws the frame due and says how long until the next, or None once
    /// the clip has stopped. Decodes only while the window is shown.
    fn motion_frame(self: &Rc<Self>) -> Option<Duration> {
        let ui = self.ui();
        let shown = super::super::window::is_shown(&ui);
        let playing = ui.global::<ApiGlobal>().get_is_playing();
        let mut slot = self.motion_playing.borrow_mut();
        let clip = slot.as_mut()?;
        let now = Instant::now();
        let step = now.duration_since(clip.last_tick).min(MAX_STEP);
        clip.last_tick = now;
        if !shown {
            // Started again from its start once shown; the last frame stays.
            clip.frames = None;
            clip.next = None;
            clip.played = Duration::ZERO;
            return Some(IDLE_TICK);
        }
        // The first frame is drawn even while paused, then held.
        let first = !clip.shown;
        if !playing && !first {
            return Some(IDLE_TICK);
        }
        if !first {
            clip.played += step;
        }
        let frames = clip
            .frames
            .get_or_insert_with(|| video::play(clip.clip.clone()));
        // Late frames are skipped, keeping the latest due.
        let mut due = None;
        loop {
            if clip.next.is_none() {
                match frames.try_recv() {
                    Ok(frame) => clip.next = Some(frame),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        // It won't decode here, so fall back to the full-player still cover.
                        drop(slot);
                        self.stop_motion();
                        if ui.get_full_player() && ui.get_np_cover().size().width == 0 {
                            self.load_static_cover_fallback();
                        }
                        return None;
                    }
                }
            }
            let Some(frame) = clip.next.take_if(|f| first || f.at <= clip.played) else {
                break;
            };
            due = Some(frame);
            if first {
                break;
            }
        }
        if let Some(frame) = due {
            if first {
                clip.played = frame.at;
            }
            clip.shown = true;
            ui.set_np_motion(Image::from_rgba8(frame.pixels));
        }
        Some(match &clip.next {
            Some(next) => next.at.saturating_sub(clip.played).min(MAX_STEP),
            None => FRAME_TICK,
        })
    }
}
