//! The user's own queue and playback, set aside while Replay's soundtrack or a
//! friend's Jam holds the player, then brought back as they were.

use std::rc::Rc;

use slint::{ComponentHandle, SharedString};

use super::{jam::Session, story::StorySoundtrack};
use crate::{
    Api as ApiGlobal,
    api::Track,
    app::{App, State, session::Flush},
    queue::Queue,
};

pub(in crate::app) struct SavedPlayback {
    /// A long playlist still loading keeps landing here.
    pub(in crate::app) queue: Queue<Track>,
    pub(super) was_playing: bool,
    pub(in crate::app) position: f64,
    pub(in crate::app) duration: f64,
    was_play_recorded: bool,
    loop_a: f32,
    loop_b: f32,
    picked: String,
}

impl SavedPlayback {
    #[cfg(test)]
    pub(super) fn sample(was_playing: bool) -> Self {
        Self {
            queue: Queue::new(),
            was_playing,
            position: 42.0,
            duration: 210.0,
            was_play_recorded: true,
            loop_a: -1.0,
            loop_b: -1.0,
            picked: String::new(),
        }
    }
}

impl State {
    /// The user's own playback, while something else holds the player.
    pub(in crate::app) fn set_aside(&self) -> Option<&SavedPlayback> {
        match &self.story_soundtrack {
            Some(StorySoundtrack::Saved(saved)) => Some(&saved.playback),
            _ => self.jam.as_ref().and_then(Session::saved_playback),
        }
    }

    /// The user's queue, set aside or not.
    pub(in crate::app) fn own_queue(&self) -> &Queue<Track> {
        self.set_aside().map_or(&self.queue, |saved| &saved.queue)
    }

    pub(in crate::app) fn own_queue_mut(&mut self) -> &mut Queue<Track> {
        match &mut self.story_soundtrack {
            Some(StorySoundtrack::Saved(saved)) => &mut saved.playback.queue,
            _ => (self.jam.as_mut())
                .and_then(Session::saved_playback_mut)
                .map_or(&mut self.queue, |saved| &mut saved.queue),
        }
    }
}

impl App {
    /// Puts `queue` in place of the user's, saving their session first with the place they
    /// got to. The song playing goes on until the caller stops it.
    pub(super) fn set_aside_playback(self: &Rc<Self>, queue: Queue<Track>) -> SavedPlayback {
        let was_playing = self.ui().global::<ApiGlobal>().get_is_playing() && !self.stopped();
        let position = self.position();
        if self.is_playing_active() {
            let _ = self.record_listened(position);
        }
        if self.state.borrow().playback.started {
            self.pause_now_playing_scrobble();
            self.report_watchtime(Flush::Now);
        }
        self.save_session_now();

        let ui = self.ui();
        let (loop_a, loop_b) = (ui.get_loop_start(), ui.get_loop_end());
        let saved = {
            let state = &mut *self.state.borrow_mut();
            let playback = &mut state.playback;
            let owed = playback.record_on_resume == Some(playback.generation);
            let was_play_recorded =
                playback.started && !owed || playback.play_recorded == Some(playback.generation);
            playback.forget_track();
            playback.resume = None;
            SavedPlayback {
                // Smart stays put: its top-up skips a borrowed queue, and a fetch in flight still lands.
                queue: std::mem::replace(&mut state.queue, queue),
                was_playing,
                position,
                duration: playback.duration,
                was_play_recorded,
                loop_a,
                loop_b,
                picked: std::mem::take(&mut playback.picked),
            }
        };
        self.drop_queue_work();
        self.set_loop(-1.0, -1.0);
        saved
    }

    /// Brings the user's queue back once the borrowed one has stopped, playing on if `resume`.
    pub(super) fn restore_playback(self: &Rc<Self>, saved: SavedPlayback, resume: bool) {
        self.drop_queue_work();
        let restored = {
            let state = &mut *self.state.borrow_mut();
            state.queue = saved.queue;
            let playback = &mut state.playback;
            playback.picked = saved.picked;
            playback.forget_track();
            playback.generation += 1;
            let track = state.queue.current().cloned();
            if let Some(track) = &track {
                playback.resume = Some((track.id.clone(), saved.position));
                playback.duration = saved.duration;
                if saved.was_play_recorded {
                    playback.play_recorded = Some(playback.generation);
                }
            } else {
                playback.resume = None;
                playback.duration = 0.0;
                playback.play_recorded = None;
            }
            track
        };

        if let Some(track) = restored {
            if resume {
                self.start_current();
            } else {
                self.present_paused(&track, saved.position);
            }
            if saved.loop_a >= 0.0 || saved.loop_b >= 0.0 {
                self.set_loop(saved.loop_a, saved.loop_b);
            }
            self.persist_soon();
        } else {
            self.clear_player();
        }
    }

    /// Drops everything tied to the outgoing queue as another takes its place.
    fn drop_queue_work(self: &Rc<Self>) {
        self.clear_deferred();
        self.forget_guess();
        self.cancel_prefetches(None);
        self.player.clear_next();
        self.sponsor_timer.stop();
        self.sponsor_undo.set(None);
        self.forget_carry_on();
        // The swapped-in queue can share the shown one's revision.
        self.queue_shown.set(None);
    }

    /// Shows nothing playing, once the queue is empty and stopped.
    pub(super) fn clear_player(self: &Rc<Self>) {
        self.set_loop(-1.0, -1.0);
        self.close_lyrics_search();
        self.leave_lyrics();
        self.forget_replays();
        self.reset_rating();
        self.set_artwork_accent(None);
        let ui = self.ui();
        ui.set_has_track(false);
        ui.set_np_title(SharedString::new());
        ui.set_np_artists(SharedString::new());
        ui.set_np_has_artist(false);
        ui.set_np_has_album(false);
        ui.set_np_podcast(false);
        ui.set_np_duration(0.0);
        ui.set_np_position(0.0);
        ui.set_np_buffered(0.0);
        ui.set_np_quality(SharedString::new());
        ui.set_np_premium(false);
        ui.set_np_art(slint::Image::default());
        ui.set_np_cover(slint::Image::default());
        ui.set_np_backdrop(slint::Image::default());
        let api = ui.global::<ApiGlobal>();
        api.set_playing_id(SharedString::new());
        api.set_playing_rating(0);
        api.set_playing_local(false);
        api.set_playing_downloaded(false);
        self.stop_motion();
        self.show_playing(false);
        self.refresh_queue();
        self.apply_speed();
        self.clear_media_controls();
        self.update_presence();
        self.sync_mini();
        self.load_lyrics();
        self.load_related();
    }
}
