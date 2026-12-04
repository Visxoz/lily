//! Loading tracks and reacting to the player, with the transport controls in
//! `transport.rs`.

pub(super) mod ahead;
pub(super) mod gapless;
pub(super) mod premium_state;
pub(super) mod resolve;
pub(super) mod sleep;
pub(super) mod smart_shuffle;
pub(super) mod soak;
pub(super) mod song_version;
mod transport;

use std::{
    rc::Rc,
    time::{Duration, Instant, SystemTime},
};

use slint::{ComponentHandle, SharedString, Timer};

use super::{App, SongVersion, State};
use crate::{
    Api as ApiGlobal,
    audio_cache::AudioCache,
    images,
    platform::network::Online,
    queue::Repeat,
    streams::{ResolvedStream, premium},
};
use premium_state::{PREMIUM_NO, PREMIUM_YES, premium_dry_run};
use sleep::Sleep;

/// Stream URLs last about six hours; refresh well before.
pub(super) const PREFETCH_FRESH: Duration = Duration::from_secs(60 * 60);
const MAX_CONSECUTIVE_FAILURES: u32 = 3;
/// Opening a song again after its connection dropped, each try waiting
/// `REOPEN_AFTER` longer than the last.
const MAX_REOPENS: u32 = 3;
const REOPEN_AFTER: Duration = Duration::from_secs(5);
/// How long a song stopped offline waits for the network, so music never
/// starts hours later.
const CARRY_ON_WITHIN: Duration = Duration::from_secs(10 * 60);
/// Idle ticks before the tick stops, so a seek or pause the engine applies
/// a moment later still shows.
const IDLE_TICKS: u8 = 4;

impl App {
    pub(super) fn start_current(self: &Rc<Self>) {
        let Some(track) = self.state.borrow().queue.current().cloned() else {
            self.stop();
            return;
        };
        self.forget_carry_on();
        let (generation, fades) = {
            let mut state = self.state.borrow_mut();
            let fade_on_skip = state.settings.fade_on_skip;
            // Never between speeds, which the fading sound would take.
            let same_speed = state.speed() == self.player.speed();
            let place = state.episodes.place(&track.id);
            let playback = &mut state.playback;
            // Another song chosen as one plays, not a failure or retry moving on.
            let fades = fade_on_skip
                && same_speed
                && playback.started
                && playback.failures == 0
                && (playback.playing.as_ref()).is_some_and(|(id, ..)| *id != track.id)
                && !self.player.is_paused();
            let recorded = playback.play_recorded == Some(playback.generation);
            playback.generation += 1;
            playback.started = false;
            playback.duration = track.seconds();
            playback.requested_at = Some(Instant::now());
            // A skip to the track queued in the player plays its stream,
            // unless that is a Premium one being retried on the free path.
            if playback
                .queued
                .as_ref()
                .is_some_and(|(id, ..)| *id == track.id)
                && playback.force_free.as_ref() != Some(&track.id)
            {
                playback.unqueue();
            } else {
                playback.forget_queued();
            }
            // A song opened again carries on without a second play.
            if !playback.reopening(&track.id) {
                playback.reopen = None;
            } else if recorded {
                playback.play_recorded = Some(playback.generation);
            }
            // An episode carries on where it was left, unless told where to start.
            if let Some(place) = place
                && !matches!(&playback.resume, Some((id, _)) if *id == track.id)
            {
                playback.resume = Some((track.id.clone(), place));
            }
            (playback.generation, fades)
        };
        // A whole download played again is kept; any other is cancelled now,
        // so a decoder blocked on it wakes.
        let held = self.held_stream(&track.id);
        let replay = held.is_some();
        let prefetched =
            held.or_else(|| self.state.borrow_mut().playback.take_prefetched(&track.id));
        if replay {
            self.player.halt();
        } else if fades && prefetched.is_some() {
            // Only with its stream at hand, as one still resolving would
            // leave the fade to silence.
            self.player.skip();
        } else {
            self.player.stop();
        }
        self.player.set_paused(false);
        // Only once the last sound is stopped, or fading at the same speed.
        self.apply_speed();

        self.present(&track, self.resume_position());
        let ui = self.ui();
        ui.set_np_loading(true);
        ui.set_np_quality(SharedString::new());
        ui.set_np_premium(false);

        let resolved_at = prefetched.as_ref().map_or_else(Instant::now, |(_, at)| *at);
        let prefetched = prefetched.map(|(stream, _)| stream);
        let resolve = self.resolve_future(track.id.clone(), prefetched, false);
        self.spawn(resolve, move |app, result| {
            if app.state.borrow().playback.generation != generation {
                return;
            }
            let reopening = app.state.borrow().playback.reopening(&track.id);
            match result {
                Ok(stream) => app.load_stream(&track.id, stream, resolved_at),
                // Still offline.
                Err(e) if reopening => app.connection_lost(&e),
                Err(e) => app.playback_failed(&track.title, &e),
            }
        });
    }

    fn load_stream(self: &Rc<Self>, id: &str, stream: ResolvedStream, resolved_at: Instant) {
        self.show_stream(&stream);
        let start_at = self.resume_position();
        self.player
            .load(self.stream_spec(id, stream.clone(), start_at));
        (self.state.borrow_mut().playback).set_playing(id.to_owned(), stream, resolved_at);
    }

    /// Opens the song again where it stopped, a few times, then stops on it
    /// for Play, or the network coming back, to carry on.
    fn connection_lost(self: &Rc<Self>, error: &str) {
        log::warn!("lost the connection: {error}");
        let position = self.player.position();
        let (id, sounded, tries, generation, may_carry_on) = {
            let mut state = self.state.borrow_mut();
            let Some(id) = state.queue.current().map(|t| t.id.clone()) else {
                return;
            };
            let playback = &mut state.playback;
            let sounded = playback.started;
            let tries = playback.reopen_try(&id, position);
            playback.started = false;
            (
                id,
                sounded,
                tries,
                playback.generation,
                playback.may_carry_on(),
            )
        };
        let paused = self.player.is_paused();
        if paused || tries > MAX_REOPENS {
            if tries > MAX_REOPENS {
                self.toast("Lost the connection. Press play to carry on.");
            }
            self.stop();
            // Gave up while playing, not the user's pause.
            if !paused && may_carry_on {
                self.carry_on_when_online();
            }
            return;
        }
        if tries == 1 {
            self.toast("Lost the connection; trying again");
        }
        self.ui().set_np_loading(true);
        let weak = Rc::downgrade(self);
        Timer::single_shot(REOPEN_AFTER * tries, move || {
            let Some(app) = weak.upgrade() else { return };
            // A late event may have sent it after the song played on.
            let due = {
                let playback = &app.state.borrow().playback;
                playback.generation == generation && !playback.started && playback.reopen.is_some()
            };
            if !due {
                return;
            }
            {
                // The download gave up ahead of the sound, which played on
                // through what was buffered, unless sought since.
                let resume = &mut app.state.borrow_mut().playback.resume;
                if sounded && *resume == Some((id.clone(), position)) {
                    *resume = Some((id, app.player.position()));
                }
            }
            if app.player.is_paused() {
                // Play then opens it.
                app.ui().set_np_loading(false);
            } else {
                app.start_current();
            }
        });
    }

    /// Carries on the song just stopped offline once Windows says the
    /// internet is back, if left alone since.
    fn carry_on_when_online(self: &Rc<Self>) {
        let Some(online) = Online::watch() else {
            return;
        };
        let generation = self.state.borrow().playback.generation;
        // Wall-clock, as the PC may sleep through the wait.
        let armed = SystemTime::now();
        let wait = self.spawn(
            async move {
                tokio::time::timeout(CARRY_ON_WITHIN, online.back())
                    .await
                    .ok()
            },
            move |app, back| {
                let due = {
                    let state = app.state.borrow();
                    let playback = &state.playback;
                    back.is_some()
                        && armed.elapsed().is_ok_and(|e| e < CARRY_ON_WITHIN)
                        && playback.generation == generation
                        && (state.queue.current()).is_some_and(|t| playback.reopening(&t.id))
                };
                // Taken, as by a pause, after the wait ended.
                if !due || !app.stopped() || app.network_wait.take().is_none() {
                    return;
                }
                app.state.borrow_mut().playback.carry_on();
                app.toast("Back online; carrying on");
                app.start_current();
            },
        );
        self.network_wait.set(Some(wait));
    }

    /// Leaves a song stopped offline to Play.
    pub(in crate::app) fn forget_carry_on(&self) {
        if let Some(wait) = self.network_wait.take() {
            wait.abort();
        }
    }

    fn playback_failed(self: &Rc<Self>, title: &str, error: &str) {
        log::warn!("playback failed: {error}");
        // A kept copy that will not play gets one retry from the network, and
        // a Premium stream one on the free stream.
        let retry = {
            let mut state = self.state.borrow_mut();
            let State {
                queue, playback, ..
            } = &mut *state;
            let id = queue.current().map(|t| t.id.clone());
            // One that would not play is never played again from memory. The
            // playing stream may be the last song's, should this one not have resolved.
            let kept = playback.playing.take().is_some_and(|(playing, stream, _)| {
                if id.as_ref() != Some(&playing) {
                    return false;
                }
                // The user's own file steps aside, leaving any copy kept to play.
                if (stream.file.as_deref()).is_some_and(|f| self.own_flac_failed(&playing, f)) {
                    return true;
                }
                // Played from memory or kept as it streamed, the copy is refused.
                let cache = AudioCache::default();
                cache.failed_to_play(&playing);
                stream.file.is_some_and(|f| cache.owns(&f))
            });
            // A retry that fails before it sounds still carries the play.
            let recorded = playback.play_recorded == Some(playback.generation);
            match id {
                Some(id)
                    if kept
                        || playback.current_premium
                            && playback.force_free.as_ref() != Some(&id) =>
                {
                    if !kept {
                        playback.current_premium = false;
                        playback.force_free = Some(id.clone());
                        playback.prefetched.clear();
                    }
                    // Mid-song, carry on from where the sound got to, read before
                    // `start_current` stops the player; at the very end, start over.
                    let position = self.player.position();
                    let carry_on = playback.started
                        && (playback.duration <= 0.0 || position < playback.duration - 1.0);
                    if carry_on {
                        playback.resume = Some((id.clone(), position));
                    }
                    Some((id, carry_on || recorded, kept))
                }
                _ => None,
            }
        };
        if let Some((id, carry_play, kept)) = retry {
            if kept {
                log::warn!("{id}: its file failed to play ({error}); streaming it instead");
            } else {
                self.premium.suspect_player();
                premium::diag(format!(
                    "{id}: Premium stream failed to play ({error}); retrying the free stream"
                ));
            }
            self.start_current();
            if carry_play {
                let playback = &mut self.state.borrow_mut().playback;
                playback.play_recorded = Some(playback.generation);
            }
            return;
        }
        let failures = {
            let mut state = self.state.borrow_mut();
            state.playback.failures += 1;
            state.playback.failures
        };
        self.toast(format!(
            "Couldn't play \u{201c}{title}\u{201d}: {}",
            toast_reason(error)
        ));
        let has_next = self.state.borrow().queue.peek_next().is_some();
        if failures < MAX_CONSECUTIVE_FAILURES && has_next {
            self.next_after_failure();
        } else {
            // Stopped like any other end, so the device does not run on.
            self.stop();
            if !has_next {
                self.clear_song_sleep();
            }
        }
    }

    pub(super) fn on_player_event(self: &Rc<Self>, kind: &str, message: &str) {
        match kind {
            "started" => {
                // One paused while loading starts with its bar to fill.
                self.wake_tick();
                let (waited, premium_stream, recorded) = {
                    let mut state = self.state.borrow_mut();
                    let playback = &mut state.playback;
                    playback.started = true;
                    // Not `failures`: a song that sounds and then fails, as every one
                    // does once googlevideo cuts all clients off, counts towards
                    // the run that stops. Played through, chosen (`skip`, `previous`,
                    // a queue row) or replayed resets it.
                    playback.reopen = None;
                    playback.resume = None;
                    let waited = playback.requested_at.take().map(|t| t.elapsed());
                    let recorded = playback.play_recorded.take() == Some(playback.generation);
                    (waited, playback.current_premium, recorded)
                };
                if !recorded {
                    self.record_play();
                }
                if let Some(waited) = waited {
                    let line = format!(
                        "first sound after {} ms ({}, {})",
                        waited.as_millis(),
                        if premium_stream { "Premium" } else { "free" },
                        self.ui().get_np_quality()
                    );
                    if premium_stream || premium_dry_run() {
                        premium::diag(&line);
                    } else {
                        log::info!("{line}");
                    }
                }
                self.ui().set_np_loading(false);
                self.report_playback();
                self.extend_with_radio_if_ending();
                self.prefetch_next();
            }
            "advanced" => self.advance_gapless(),
            "next-dropped" => self.state.borrow_mut().playback.unqueue(),
            // A stream that dropped is kept, so its track rides out the
            // drop as it plays rather than failing to resolve offline.
            "next-failed" if message != "dropped" => {
                let playback = &mut self.state.borrow_mut().playback;
                playback.queued_failed = true;
                // A kept copy that would not open is refused before it is
                // current, and the user's own file steps aside.
                if let Some((id, stream, _)) = &playback.queued
                    && let Some(file) = &stream.file
                {
                    let own = self.own_flac_failed(id, file);
                    let cache = AudioCache::default();
                    if !own && cache.owns(file) {
                        cache.failed_to_play(id);
                    }
                }
            }
            "ended" => {
                self.state.borrow_mut().playback.failures = 0;
                if !self.sleep_at_end() {
                    self.next(false);
                }
            }
            "dropped" => self.connection_lost(message),
            // The player paused itself; the rest follows as for the user's pause.
            "unplugged" => {
                self.set_paused(true);
                self.toast("Paused, as the device playing was unplugged");
            }
            "no-device" => self.toast("No audio output device"),
            "output" => {
                *self.playing_on.borrow_mut() = Some(message.to_owned());
                // Windows' default as opened, newer than the last listing.
                if self.state.borrow().settings.output_device.is_none() {
                    *self.default_output.borrow_mut() = Some(message.to_owned());
                }
                self.output_changed();
            }
            "error" => {
                let title = self
                    .state
                    .borrow()
                    .queue
                    .current()
                    .map(|t| t.title.clone())
                    .unwrap_or_default();
                self.playback_failed(&title, message);
            }
            _ => {}
        }
    }

    /// Resolves the next track's stream ahead of time to skip the wait.
    pub(super) fn prefetch_next(self: &Rc<Self>) {
        // A skip that stopped for a radio on its way carries on into it, as
        // it would had the radio landed first.
        let (skipped, started) = {
            let state = &mut *self.state.borrow_mut();
            let due = state.playback.skip_due();
            let blocked = &state.settings.blocked_artists;
            let skipped = (state.queue.current().filter(|_| due)).map(|t| {
                let uid = state.queue.current_uid().filter(|_| blocked.has(t));
                (t.id.clone(), uid)
            });
            (skipped, state.playback.started)
        };
        if let Some((id, blocked_uid)) = skipped {
            self.skip_past(&id);
            // A blocked artist's entry goes, as when skipped at once.
            let row = blocked_uid.and_then(|uid| self.state.borrow().queue.find_uid(uid));
            self.queue_remove(row.into_iter().collect());
            return;
        }
        // Let the current song have the network until it sounds.
        if !started {
            return;
        }
        // Smart Shuffle places its recommendations first, as the next track
        // may be one of them.
        self.smart_top_up();
        // Never waits: a music video is looked up alongside, and its song
        // version swapped in once found and prefetched.
        let video = self
            .state
            .borrow()
            .queue
            .peek_next()
            .filter(|t| t.video)
            .cloned();
        if let Some(video) = video {
            self.swap_in_song_version(&video);
        }
        // At the sizes `present` shows the moment the track starts; the
        // queue panel loads its own while open.
        let art = self
            .state
            .borrow()
            .queue
            .peek_next()
            .and_then(|t| t.thumb.clone());
        if self.ui().get_full_player() && !self.art_hidden.get() {
            self.load_image(art.clone(), images::COVER, |_, _| {});
        }
        self.load_image(art, images::PLAYER, |_, _| {});
        self.prefetch_lyrics();
        self.prefetch_sung();
        let next = {
            let state = self.state.borrow();
            let Some(next) = state.queue.peek_next().cloned() else {
                return;
            };
            // A video whose song version is known has that resolving in its
            // place. One still being looked up resolves too, for a quick skip.
            // The one playing, as on repeat-one, plays again from its download.
            let replaced = matches!(
                state.song_versions.get(&next.id),
                Some(SongVersion::Known(Some(_)))
            );
            if replaced
                || state.queue.current().is_some_and(|t| t.id == next.id)
                || state.playback.has_prefetched(&next.id)
                || state.playback.prefetching.contains(&next.id)
            {
                return;
            }
            next
        };
        self.resolve_ahead(next.id, None);
    }

    /// Resolves `id`'s stream and warms its first bytes; with `generation`,
    /// kept only if nothing started since.
    pub(super) fn resolve_ahead(self: &Rc<Self>, id: String, generation: Option<u64>) {
        (self.state.borrow_mut().playback.prefetching).insert(id.clone());
        let resolve = self.resolve_future(id.clone(), None, false);
        self.spawn(resolve, move |app, result| {
            let mut state = app.state.borrow_mut();
            state.playback.prefetching.remove(&id);
            match result {
                Ok(_) if generation.is_some_and(|g| g != state.playback.generation) => {}
                Ok(stream) => {
                    app.warm_stream(&stream);
                    state.playback.store_prefetched(id, stream, None);
                }
                Err(e) => log::debug!("prefetch failed: {e}"),
            }
        });
    }

    /// Fetches a prefetched stream's first bytes on Tokio's blocking pool,
    /// as the download's blocking client must never run on its workers.
    pub(super) fn warm_stream(&self, stream: &ResolvedStream) {
        if stream.file.is_some() {
            return;
        }
        let stream = stream.clone();
        self.rt
            .spawn_blocking(move || crate::streams::warm(&stream));
    }

    /// Queues a radio when the last track starts, so playback carries on.
    pub(super) fn extend_with_radio_if_ending(self: &Rc<Self>) {
        // Never from a song skipped past, whose radio failed to land.
        if self.state.borrow_mut().playback.skip_due() {
            return;
        }
        let (seed, queue_generation, radio_generation) = {
            let state = self.state.borrow();
            if !state.settings.autoplay
                || state.queue.repeat != Repeat::Off
                || state.queue.peek_next().is_some()
                || state.playback.extending
            {
                return;
            }
            // A local file, upload or episode has no radio to carry on with.
            let Some(current) = state.queue.current().filter(|t| t.seeds_radio()) else {
                return;
            };
            (
                current.id.clone(),
                state.queue_generation,
                state.playback.radio_generation,
            )
        };
        {
            let mut state = self.state.borrow_mut();
            state.playback.extending = true;
            state.playback.autoplayed = Some((seed.clone(), None));
        }
        let api = self.api.clone();
        let asked = seed.clone();
        self.spawn(
            async move { api.track_radio(&asked).await },
            move |app, result| {
                // Dropped, as from a song blocked, and `extending` cleared then.
                if app.state.borrow().playback.radio_generation != radio_generation {
                    return;
                }
                app.state.borrow_mut().playback.extending = false;
                // Another queue the radio is not for; should that one end,
                // `next` asks again.
                let replaced = app.state.borrow().queue_generation != queue_generation;
                match result {
                    Ok(_) if replaced => {}
                    Ok(tracks) => {
                        let first = app.state.borrow().queue.uid_mark();
                        app.append_unique(tracks);
                        let mut state = app.state.borrow_mut();
                        let end = state.queue.uid_mark();
                        // Should it still be this song's radio.
                        if let Some((song, entries)) = &mut state.playback.autoplayed
                            && *song == seed
                        {
                            *entries = Some(first..end);
                        }
                    }
                    Err(e) => log::warn!("autoplay radio failed: {e}"),
                }
                // A skip that waited on it and was not taken would fire later.
                app.state.borrow_mut().playback.skip_waits = None;
            },
        );
    }

    /// Drops the radio on its way to carry the queue on, so the queue's end
    /// may ask for one again.
    pub(super) fn cancel_extending(&self) {
        let playback = &mut self.state.borrow_mut().playback;
        playback.radio_generation += 1;
        playback.extending = false;
    }

    /// Drops the radio autoplay queued, or is fetching, from a song disliked
    /// or blocked, with Smart Shuffle's picks put in since.
    pub(super) fn drop_autoplay_radio(self: &Rc<Self>, id: &str) {
        let radio = {
            let mut state = self.state.borrow_mut();
            let Some((_, entries)) = (state.playback.autoplayed).take_if(|(seed, _)| seed == id)
            else {
                return;
            };
            entries.map(|entries| state.queue.added(&entries))
        };
        match radio {
            Some(rows) => self.queue_remove(rows),
            // Still on its way, it would join behind the song skipped to.
            None => self.cancel_extending(),
        }
    }

    pub(super) fn on_tick(self: &Rc<Self>) {
        let ui = self.ui();
        let status = self.premium.status();
        if self.premium_shown.replace(status) != status {
            ui.set_premium_status(
                match status {
                    PREMIUM_YES => "Active: playing 256 kbps Premium streams.",
                    PREMIUM_NO => "This account has no Premium; playing standard streams.",
                    _ => "When signed in with YouTube Premium, plays 256 kbps Opus.",
                }
                .into(),
            );
            // Remembered across restarts either way, so neither answer is
            // asked for again on the first songs.
            let (known, none) = (status == PREMIUM_YES, status == PREMIUM_NO);
            let saved = {
                let settings = &self.state.borrow().settings;
                (settings.premium_account, settings.no_premium)
            };
            if (known || none) && saved != (known, none) {
                self.update_settings(|s| {
                    s.premium_account = known;
                    s.no_premium = none;
                });
            }
        }
        let started = self.state.borrow().playback.started;
        let mut filling = false;
        let mut buffered = 0.0;
        if ui.get_has_track() && started {
            let position = self.player.position();
            ui.set_np_position(position as f32);
            self.show_lyric_line(position);
            self.listened(position);
            buffered = self.player.buffered();
            // Only while it moves, as a long stream's or a stalled one's never fills.
            filling = buffered < 1.0 && buffered != ui.get_np_buffered();
            ui.set_np_buffered(buffered);
            let stalled = self.player.is_buffering() && !self.player.is_paused();
            ui.set_np_loading(stalled && filling);
            self.update_gapless(position);
        }
        self.read_ahead(buffered);
        self.check_sleep();
        self.sync_mini();
        // Paused, the bar still fills as the download goes on; Settings shows
        // the Premium status, which changes off the UI thread.
        // A read ahead goes on through a pause, and the queue may change meanwhile.
        let busy = ui.global::<ApiGlobal>().get_is_playing()
            || filling
            || self.player.reading_ahead()
            || matches!(self.state.borrow().sleep, Some(Sleep::At(_)))
            || self.mini.borrow().is_some()
            || ui.get_settings_open();
        let idle = if busy { 0 } else { self.tick_idle.get() + 1 };
        self.tick_idle.set(idle);
        if idle >= IDLE_TICKS {
            self.tick.stop();
        }
    }

    /// Starts the tick again for something that needs it; idle, it stops.
    /// The first runs at once, so Play moves the bar and the words without
    /// waiting out a whole tick.
    pub(in crate::app) fn wake_tick(self: &Rc<Self>) {
        self.tick_idle.set(0);
        if !self.tick.running() {
            self.tick.restart();
            let weak = Rc::downgrade(self);
            Timer::single_shot(Duration::ZERO, move || {
                if let Some(app) = weak.upgrade() {
                    app.on_tick();
                }
            });
        }
    }
}

/// The toast's words for a failure: googlevideo refusing every URL it was
/// asked for reads better than the decoder's wrapping of the 403.
fn toast_reason(error: &str) -> &str {
    if error.contains("403 Forbidden") {
        "YouTube refused the stream"
    } else {
        error
    }
}
