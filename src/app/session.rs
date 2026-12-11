use std::{
    rc::Rc,
    time::{Duration, Instant},
};

use super::{App, State, TICK, library::playlist_edit::songs};
use crate::{
    api::{Page, Track, Watched, Watchtime},
    i18n::tr,
    settings::{self, Episodes},
};

/// How long after the last change the session and history are written.
/// Skipping through songs then costs one write, after the sound starts.
const PERSIST_AFTER: Duration = Duration::from_secs(2);
/// How long YouTube is waited on to take a play off its history.
const REMOVAL_WAIT: Duration = Duration::from_secs(3);

/// The song playing, and how much of it has been heard.
#[derive(Default)]
pub(super) struct Listening {
    /// The song's ID until the play counts; none while history is paused.
    unheard: Option<String>,
    /// The song Replay counted the play for, which extra time heard joins.
    replay: Option<String>,
    /// The setting as the play started: heard this long, or half a shorter
    /// song, the play reaches Listen again.
    counts_after: Duration,
    heard: Duration,
    /// The position at the last tick, and when that was, so only time
    /// played through counts, not stalls or seeks.
    last_tick: Option<(f64, Instant)>,
    /// Set while the play is reported to YouTube.
    watch: Option<Watch>,
}

impl Listening {
    pub(super) fn heard(&self) -> Duration {
        self.heard
    }

    /// Replay was cleared, so the time heard since joins no play.
    pub(super) fn forget_replay(&mut self) {
        self.replay = None;
    }
}

/// A play's watch-time pings.
pub(super) struct Watch {
    /// Signing in or out since stops them.
    account: u64,
    /// Also tells this play from a replay of the same song.
    started: Instant,
    /// Where they go, once the play's report is answered.
    ping: Option<Watchtime>,
    sent: usize,
    /// Since `started`.
    next_at: Duration,
    /// Stretches heard since the last ping, in song seconds.
    segments: Vec<(f64, f64)>,
    /// The end of the last stretch heard.
    position: f64,
}

/// A play taken off History while its toast offers Undo.
pub(super) struct Removal {
    /// With YouTube's token as `set_video_id`, unless the page was this PC's
    /// history.
    track: Track,
    /// Its row on the page it was taken from.
    row: usize,
    /// The row that followed it, which it goes back before, as rows above may
    /// have gone since.
    next: Option<String>,
    /// The song as this PC's history had it, and where.
    local: Option<(Track, usize)>,
    /// The History visit it was taken from, which alone gets the row back.
    page: u64,
    account: u64,
}

/// Puts `track` back among `rows` before the row `next`, else at `row`;
/// not should they hold it already, as a fresh copy would.
fn put_back_row(rows: &mut Vec<Track>, track: Track, next: Option<&str>, row: usize) {
    if rows.iter().any(|t| t.set_video_id == track.set_video_id) {
        return;
    }
    let next =
        next.and_then(|next| (rows.iter()).position(|t| t.set_video_id.as_deref() == Some(next)));
    let at = next.unwrap_or(row.min(rows.len()));
    rows.insert(at, track);
}

/// Bounded when `waited_on`, as quitting, signing in or out and opening
/// History are; `None` for no answer by then, perhaps held in a back-off.
async fn send_removal(
    api: crate::api::Api,
    token: String,
    waited_on: bool,
) -> Option<crate::api::Result<()>> {
    let send = api.remove_from_history(&token);
    if waited_on {
        tokio::time::timeout(REMOVAL_WAIT, send).await.ok()
    } else {
        Some(send.await)
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Flush {
    /// On the web player's schedule.
    Due,
    /// On pausing.
    Now,
    /// The play ended.
    Last,
}

/// Whether a watch-time ping goes out for `flush`; empty stretches send none, even at the end.
fn watchtime_due(flush: Flush, heard: bool, elapsed: Duration, next_at: Duration) -> bool {
    match flush {
        Flush::Due => heard && elapsed >= next_at,
        Flush::Now | Flush::Last => heard,
    }
}

/// Adds a stretch played through, joining the last one it carries on from.
fn add_stretch(segments: &mut Vec<(f64, f64)>, from: f64, to: f64) {
    match segments.last_mut() {
        // `from` is the last tick's position, the very float that ended it.
        Some(last) if last.1 == from => last.1 = to,
        _ => segments.push((from, to)),
    }
}

/// What a tick adds to the time heard: forward movement no greater than the
/// song time elapsed at `speed`, so a seek adds nothing while a tick held up
/// by the UI thread loses nothing, as the sound plays on its own thread.
fn played_through(moved: f64, elapsed: Duration, speed: f64) -> Duration {
    if moved > 0.0 && moved <= (elapsed + TICK).as_secs_f64() * speed {
        Duration::from_secs_f64(moved)
    } else {
        Duration::ZERO
    }
}

/// After `after`, or half a shorter song; one of unknown length takes all of `after`.
fn play_counts(heard: Duration, length: Duration, after: Duration) -> bool {
    let needed = match length {
        Duration::ZERO => after,
        length => after.min(length / 2),
    };
    heard >= needed
}

impl App {
    /// Run as the track's sound starts: the one place a play is recorded.
    pub(super) fn record_play(self: &Rc<Self>) {
        // Gapless, repeat and restarting start a play without stopping.
        self.report_watchtime(Flush::Last);
        let reported = {
            let mut state = self.state.borrow_mut();
            let reports = state.reports_plays();
            let State {
                history,
                played,
                queue,
                playback,
                account,
                settings,
                ..
            } = &mut *state;
            let Some(track) = queue.current() else {
                return;
            };
            let kept = !settings.history_paused;
            if kept {
                history.record(track);
            }
            played.record(&track.id);
            // As YouTube Music does, so the account's recommendations and
            // Listen again follow what plays here too.
            let reported = reports && !track.is_local();
            let watch = reported.then(|| Watch {
                account: *account,
                started: Instant::now(),
                ping: None,
                sent: 0,
                next_at: Duration::ZERO,
                segments: Vec::new(),
                position: 0.0,
            });
            let reported = watch.as_ref().map(|w| (track.id.clone(), w.started));
            playback.listening = Listening {
                unheard: kept.then(|| track.id.clone()),
                counts_after: Duration::from_secs(settings.play_counts_after.into()),
                watch,
                ..Listening::default()
            };
            reported
        };
        self.persist_soon();
        self.scrobble_started();
        if let Some((id, started)) = reported {
            self.report_play(id, started);
        }
    }

    /// Counts what was heard since the last tick, letting the play into
    /// Listen again and Replay once it counts; saved with the next play or
    /// on exit, Replay's later. Time heard with history paused leaves Replay out.
    pub(super) fn listened(self: &Rc<Self>, position: f64) {
        let (heard, length, unsaved, minute) = {
            let mut state = self.state.borrow_mut();
            let speed = f64::from(state.speed());
            let State {
                playback,
                settings,
                history,
                queue,
                replay,
                ..
            } = &mut *state;
            let length = Duration::from_secs_f64(playback.duration.max(0.0));
            let listening = &mut playback.listening;
            let before = listening.heard.as_secs() / 60;
            let now = Instant::now();
            if let Some((last, at)) = listening.last_tick.replace((position, now)) {
                let moved = played_through(position - last, now - at, speed);
                listening.heard += moved;
                if let Some(watch) = listening.watch.as_mut().filter(|_| !moved.is_zero()) {
                    add_stretch(&mut watch.segments, last, position);
                    watch.position = position;
                }
                if let Some(id) = &listening.replay
                    && !moved.is_zero()
                    && !settings.history_paused
                {
                    replay.heard_at(id, moved, super::local_now());
                }
            }
            let heard = listening.heard;
            let counts = play_counts(heard, length, listening.counts_after);
            if let Some(id) = listening.unheard.take_if(|_| counts) {
                history.mark_heard(&id);
                if !settings.history_paused
                    && let Some(track) = queue.current().filter(|t| t.id == id)
                {
                    replay.count_at(track, heard, super::local_now());
                    listening.replay = Some(id);
                }
            }
            (
                heard,
                length,
                !replay.is_empty(),
                heard.as_secs() / 60 != before,
            )
        };
        if unsaved {
            self.save_replay_soon();
        }
        // Saved each minute heard, so a crash loses a minute at most.
        if self.keep_place() && minute {
            self.persist_soon();
        }
        self.scrobble_heard(heard, length);
        self.report_watchtime(Flush::Due);
    }

    /// The tick may be stopped while paused, so the first after Play would
    /// otherwise count the jump as heard.
    pub(super) fn sought_while_paused(&self, position: f64) {
        let listening = &mut self.state.borrow_mut().playback.listening;
        if let Some(last) = &mut listening.last_tick {
            *last = (position, Instant::now());
        }
    }

    fn report_play(self: &Rc<Self>, id: String, started: Instant) {
        let api = self.api.clone();
        self.spawn(
            async move { api.report_play(&id).await },
            move |app, result| {
                let listening = &mut app.state.borrow_mut().playback.listening;
                let Some(watch) = listening.watch.as_mut().filter(|w| w.started == started) else {
                    return;
                };
                match result {
                    Ok(Some(ping)) => {
                        watch.next_at = ping.due(0, Duration::ZERO);
                        watch.ping = Some(ping);
                    }
                    Ok(None) => listening.watch = None,
                    Err(e) => {
                        log::warn!("could not add a play to the YouTube history: {e}");
                        listening.watch = None;
                    }
                }
            },
        );
    }

    /// Tells YouTube how much of the play was heard since the last ping, as
    /// the web player does. shortcut: quitting mid-song loses what was heard
    /// since the last ping, as the runtime stops with the window; flush from
    /// `persist` should that matter.
    pub(super) fn report_watchtime(self: &Rc<Self>, flush: Flush) {
        let paused = self.player.is_paused();
        let sending = {
            let mut state = self.state.borrow_mut();
            let reporting = state.reports_plays();
            let account = state.account;
            let listening = &mut state.playback.listening;
            let Some(watch) = listening.watch.as_mut() else {
                return;
            };
            // An old play's URL never goes out with another account's cookie.
            if !reporting || watch.account != account {
                listening.watch = None;
                return;
            }
            let elapsed = watch.started.elapsed();
            let last = flush == Flush::Last;
            let heard = !watch.segments.is_empty();
            let due = watchtime_due(flush, heard, elapsed, watch.next_at);
            let url = match &watch.ping {
                Some(ping) if due => {
                    let watched = Watched {
                        segments: std::mem::take(&mut watch.segments),
                        position: watch.position,
                        elapsed,
                        paused,
                        last,
                    };
                    watch.sent += 1;
                    watch.next_at = ping.due(watch.sent, elapsed);
                    // What it reports, without the URL's tokens.
                    log::debug!(
                        "watch time {} at {:.0} s: heard {:?}, at {:.1} s{}{}",
                        watch.sent,
                        elapsed.as_secs_f64(),
                        watched.segments,
                        watched.position,
                        if paused { ", paused" } else { "" },
                        if last { ", final" } else { "" }
                    );
                    Some(ping.url(&watched))
                }
                _ => None,
            };
            if last {
                listening.watch = None;
            }
            url
        };
        let Some(url) = sending else {
            return;
        };
        let api = self.api.clone();
        self.spawn(
            async move { api.report_watchtime(url).await },
            |_, result| {
                if let Err(e) = result {
                    log::debug!("could not report the watch time: {e}");
                }
            },
        );
    }

    pub(super) fn history_page(&self) -> Option<Page> {
        let tracks = self.state.borrow().history.tracks().cloned().collect();
        super::browse::page::track_list_page(tr!("Recently played"), tr!("History"), tracks)
    }

    /// This PC's History, or the message in its place.
    pub(super) fn show_local_history(self: &Rc<Self>) {
        self.show_or_empty(
            self.history_page(),
            tr!("Songs you play will show up here."),
        );
    }

    /// Takes the play at `index` off History at once, from this PC's history
    /// too; YouTube's, which has no undo, is told once the toast's Undo goes.
    pub(super) fn remove_from_history(self: &Rc<Self>, index: usize, track: Track) {
        // Rows still shown while History loads are the last page's.
        let loading = self.ui().get_page_loading();
        let (page, online, next, local, account) = {
            let mut state = self.state.borrow_mut();
            let Some((page, online)) = state.history_shown.filter(|_| !loading) else {
                return;
            };
            let mut next = None;
            if online {
                if track.set_video_id.is_none() {
                    drop(state);
                    return self.toast(tr!("YouTube offers no way to remove this play"));
                }
                let Some(rows) = songs(Rc::make_mut(&mut state.page))
                    .filter(|rows| rows.get(index) == Some(&track))
                else {
                    return;
                };
                rows.remove(index);
                next = rows.get(index).and_then(|t| t.set_video_id.clone());
            }
            let local = state.history.remove(&track.id);
            (page, online, next, local, state.account)
        };
        if !online && local.is_none() {
            return;
        }
        self.show_history(online);
        // First, as it sends the removal before this one.
        self.toast_with(tr!("Removed from history").into(), tr!("Undo"));
        self.history_removal.set(Some(Removal {
            track,
            row: index,
            next,
            local,
            page,
            account,
        }));
        self.persist_soon();
    }

    /// The History page on screen again, as it is now.
    fn show_history(self: &Rc<Self>, online: bool) {
        self.prepare_reshow();
        if online {
            let page = Rc::clone(&self.state.borrow().page);
            self.show_page(page);
        } else {
            self.show_local_history();
        }
    }

    pub(super) fn undo_history_removal(self: &Rc<Self>) {
        if let Some(removal) = self.history_removal.take() {
            self.put_back_play(removal);
        }
    }

    /// Undone, or refused by YouTube: back in this PC's history, and on the
    /// page it was taken from should that still show.
    fn put_back_play(self: &Rc<Self>, removal: Removal) {
        let Removal {
            track,
            row,
            next,
            local,
            page,
            account,
        } = removal;
        let online = track.set_video_id.is_some();
        let shown = {
            let mut state = self.state.borrow_mut();
            if let Some((track, at)) = local {
                state.history.put_back(track, at);
            }
            let shown = state.history_shown == Some((page, online)) && state.account == account;
            if shown
                && online
                && let Some(rows) = songs(Rc::make_mut(&mut state.page))
            {
                put_back_row(rows, track, next.as_deref(), row);
            }
            shown
        };
        self.persist_soon();
        if shown {
            self.show_history(online);
        }
    }

    /// Tells YouTube of the play taken off History, as its toast goes or
    /// another takes its place, then runs `then`, soon if `waited_on`.
    pub(super) fn send_history_removal(
        self: &Rc<Self>,
        waited_on: bool,
        then: impl FnOnce(&Rc<Self>) + 'static,
    ) {
        let Some(removal) = self.history_removal.take() else {
            return then(self);
        };
        // Too late for Undo.
        self.ui().set_toast_action(slint::SharedString::new());
        let Some(token) = removal.track.set_video_id.clone() else {
            return then(self);
        };
        let send = send_removal(self.api.clone(), token, waited_on);
        let sending = self.spawn(send, move |app, result| {
            // Unanswered, it may have gone or still be held, so isn't put back.
            let Some(result) = result else {
                log::warn!("YouTube didn't answer a removal from history in time");
                return then(app);
            };
            if let Err(e) = result {
                let title = removal.track.title.clone();
                app.put_back_play(removal);
                // Toasting would send a later removal and lose its Undo;
                // the play showing again says as much.
                let pending = app.history_removal.take();
                let later = pending.is_some();
                app.history_removal.set(pending);
                if later {
                    log::warn!("could not remove a play from YouTube's history: {e}");
                } else {
                    app.toast(tr!(
                        "Couldn't remove \u{201c}{}\u{201d} from your history: {}",
                        title,
                        e
                    ));
                }
            }
            then(app);
        });
        self.history_removal_send.set(Some(sending));
    }

    /// Drops the pending removal and stops one being sent, as the account changes.
    pub(super) fn drop_history_removal(&self) {
        self.history_removal.take();
        if let Some(sending) = self.history_removal_send.take() {
            sending.abort();
        }
    }

    /// The pending removal, sent before the runtime stops, waiting a little.
    pub(super) fn send_history_removal_on_exit(&self) {
        let Some(token) = (self.history_removal.take()).and_then(|r| r.track.set_video_id) else {
            return;
        };
        let task = self.rt.spawn(send_removal(self.api.clone(), token, true));
        let sent = (self.rt.block_on(task).map_err(|e| e.to_string()))
            .and_then(|sent| sent.unwrap_or_else(|| Err("YouTube didn't answer".into())));
        if let Err(e) = sent {
            log::warn!("could not remove a play from YouTube's history: {e}");
        }
        // Any cookie its answer renewed.
        self.api.save_session();
    }

    pub(super) fn persist_soon(self: &Rc<Self>) {
        self.after(&self.persist_timer, PERSIST_AFTER, |app| {
            app.persist_in_background()
        });
    }

    /// The UI thread only takes copies, so a scroll never waits on the disk.
    fn persist_in_background(self: &Rc<Self>) {
        let session = self.session();
        self.keep_place();
        let (history, picks, episodes, versions) = {
            let mut state = self.state.borrow_mut();
            let picks = state.lyrics.picks.unsaved();
            let versions = state.versions_dirty.then(|| {
                state.versions_dirty = false;
                state.versions.clone()
            });
            (
                state.history.unsaved(),
                picks,
                state.episodes.unsaved(),
                versions,
            )
        };
        let session_ticket = settings::SESSION_SAVES.ticket();
        let history_ticket = settings::HISTORY_SAVES.ticket();
        let picks_ticket = settings::LYRICS_PICKS_SAVES.ticket();
        let episodes_ticket = settings::EPISODES_SAVES.ticket();
        let versions_ticket = settings::VERSIONS_SAVES.ticket();
        let api = self.api.clone();
        self.spawn(
            async move {
                // So a crash loses no renewed cookie; free when unchanged.
                api.save_session();
                if let Some(session) = session {
                    session.save(session_ticket);
                }
                let history = history.and_then(|(history, revision)| {
                    history.save(history_ticket).then_some(revision)
                });
                let picks = picks
                    .and_then(|(picks, revision)| picks.save(picks_ticket).then_some(revision));
                let episodes = episodes.and_then(|(episodes, revision)| {
                    episodes.save(episodes_ticket).then_some(revision)
                });
                let versions_ok = versions.is_none_or(|v| v.save(versions_ticket));
                ((history, picks), episodes, versions_ok)
            },
            |app, ((history, picks), episodes, versions_ok)| {
                let mut state = app.state.borrow_mut();
                if let Some(revision) = history {
                    state.history.saved_up_to(revision);
                }
                if let Some(revision) = picks {
                    state.lyrics.picks.saved_up_to(revision);
                }
                if let Some(revision) = episodes {
                    state.episodes.saved_up_to(revision);
                }
                if !versions_ok {
                    state.versions_dirty = true;
                }
            },
        );
    }

    /// On exit, stopping the sound once its place is read; the recent
    /// searches are saved again in case an earlier save failed.
    pub(super) fn persist(&self) {
        self.persist_timer.stop();
        let session = self.session();
        self.keep_place();
        self.player.stop();
        if let Some(session) = session {
            session.save(settings::SESSION_SAVES.ticket());
        }
        let mut state = self.state.borrow_mut();
        if let Some((history, revision)) = state.history.unsaved()
            && history.save(settings::HISTORY_SAVES.ticket())
        {
            state.history.saved_up_to(revision);
        }
        if let Some((picks, revision)) = state.lyrics.picks.unsaved()
            && picks.save(settings::LYRICS_PICKS_SAVES.ticket())
        {
            state.lyrics.picks.saved_up_to(revision);
        }
        if let Some((episodes, revision)) = state.episodes.unsaved()
            && episodes.save(settings::EPISODES_SAVES.ticket())
        {
            state.episodes.saved_up_to(revision);
        }
        if state.versions_dirty && state.versions.save(settings::VERSIONS_SAVES.ticket()) {
            state.versions_dirty = false;
        }
        state.searches.save();
        state.scrobbler.save();
        drop(state);
        self.save_replay_now();
        self.save_automix_now();
        self.save_song_versions_now();
        self.save_segments_now();
        self.api.save_session();
    }

    /// Marks the playing episode finished, or forgets a long track's place,
    /// when playback reaches its natural end.
    pub(super) fn mark_ended(self: &Rc<Self>) {
        let changed = {
            let state = &mut *self.state.borrow_mut();
            let duration = state.playback.duration;
            let Some(track) = (state.queue.current()).filter(|t| Episodes::keeps(t, duration))
            else {
                return;
            };
            let length = duration.max(track.seconds());
            if length > 0.0 {
                (state.episodes).leave(&track.id, length, length, track.is_episode())
            } else {
                state.episodes.set_listened(&track.id, true)
            }
        };
        if changed {
            self.persist_soon();
        }
    }

    /// Marks episode `id` listened or unlistened.
    pub(in crate::app) fn set_episode_listened(self: &Rc<Self>, id: &str, listened: bool) {
        let changed = self.state.borrow_mut().episodes.set_listened(id, listened);
        if changed {
            self.persist_soon();
        }
    }

    /// Keeps where the episode or long track shown got to, once it has
    /// sounded or knows where to start, as one stopped was kept as it
    /// stopped. Returns whether that moved. Each tick moves it in memory, so
    /// a skip keeps it and an ending clears it, and any save then writes it.
    pub(super) fn keep_place(&self) -> bool {
        let state = &mut *self.state.borrow_mut();
        let playback = &state.playback;
        let Some(track) = (state.queue.current()).filter(|t| Episodes::keeps(t, playback.duration))
        else {
            return false;
        };
        // As `position` reads it, only once known to keep a place.
        let position = match &playback.resume {
            _ if playback.started => self.player.position(),
            Some((id, position)) if *id == track.id => *position,
            _ => return false,
        };
        let length = playback.duration;
        (state.episodes).leave(&track.id, position, length, track.is_episode())
    }

    pub(super) fn resume_position(&self) -> f64 {
        let state = self.state.borrow();
        let current = state.queue.current().map(|t| t.id.as_str());
        match &state.playback.resume {
            Some((id, position)) if Some(id.as_str()) == current => *position,
            _ => 0.0,
        }
    }

    /// Where the current song is: the player's place once it sounds, else
    /// where it is to start, as the player holds nothing of it yet.
    pub(super) fn position(&self) -> f64 {
        if self.state.borrow().playback.started {
            self.player.position()
        } else {
            self.resume_position()
        }
    }

    /// A long queue is cut to the part around the current track before copying.
    fn session(&self) -> Option<settings::Session> {
        let state = self.state.borrow();
        let index = state.queue.current_index()?;
        let position = self.position();
        let window = settings::Session::window(state.queue.len(), index);
        Some(settings::Session {
            queue: state
                .queue
                .items()
                .skip(window.start)
                .take(window.len())
                .cloned()
                .collect(),
            index: index - window.start,
            position,
            duration: state.playback.duration,
            recommended: state
                .queue
                .recommended()
                .filter(|i| window.contains(i))
                .map(|i| i - window.start)
                .collect(),
            queued: state
                .queue
                .queued()
                .filter(|i| window.contains(i))
                .map(|i| i - window.start)
                .collect(),
        })
    }

    pub(super) fn restore_session(self: &Rc<Self>) {
        let Some(session) = settings::Session::load() else {
            return;
        };
        let track = session.queue[session.index].clone();
        let position = {
            let mut state = self.state.borrow_mut();
            // An episode's or long track's place may have been kept since, as by a pause.
            let position = if Episodes::keeps(&track, session.duration) {
                state.episodes.place(&track.id).unwrap_or(0.0)
            } else {
                session.position
            };
            state.set_queue(session.queue, session.index, false);
            state.queue.mark_recommended(session.recommended);
            state.queue.mark_queued(session.queued);
            state.playback.resume = Some((track.id.clone(), position));
            state.playback.duration = track.duration.map_or(session.duration, f64::from);
            position
        };
        self.apply_speed();
        self.show_track_details(&self.ui(), &track, position);
        self.show_playing(false);
        self.load_player_art(&track);
        self.refresh_queue();
    }

    /// Plays the restored track from where it was, should Settings ask.
    pub fn resume_on_open(self: &Rc<Self>) {
        if self.state.borrow().settings.resume_on_open && self.stopped() {
            self.toggle_play();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_removal_goes_back_before_the_row_that_followed_it() {
        let row = |token: &str| Track {
            set_video_id: Some(token.into()),
            ..Default::default()
        };
        let order = |rows: &[Track]| {
            (rows.iter())
                .map(|t| t.set_video_id.clone().unwrap())
                .collect::<Vec<_>>()
        };
        // "c" was taken from row 2 before "d", then "a" from above it.
        let mut rows = vec![row("b"), row("d")];
        put_back_row(&mut rows, row("c"), Some("d"), 2);
        assert_eq!(order(&rows), ["b", "c", "d"]);
        put_back_row(&mut rows, row("e"), None, 9);
        assert_eq!(order(&rows), ["b", "c", "d", "e"], "last, as it was");
        put_back_row(&mut rows, row("a"), Some("gone"), 0);
        assert_eq!(order(&rows), ["a", "b", "c", "d", "e"], "where it was");
        put_back_row(&mut rows, row("c"), Some("d"), 2);
        assert_eq!(rows.len(), 5, "a fresh copy holding it");
    }

    #[test]
    fn counts_only_time_played_through() {
        let ms = Duration::from_millis;
        assert_eq!(played_through(0.25, ms(250), 1.0), ms(250), "a tick");
        assert_eq!(
            played_through(5.0, ms(5000), 1.0),
            ms(5000),
            "a tick held up by the UI thread"
        );
        assert_eq!(played_through(30.0, ms(250), 1.0), Duration::ZERO, "a seek");
        assert_eq!(played_through(-30.0, ms(250), 1.0), Duration::ZERO, "back");
        assert_eq!(played_through(0.0, ms(250), 1.0), Duration::ZERO, "paused");
        assert_eq!(
            played_through(0.5, ms(250), 2.0),
            ms(500),
            "a tick at twice the speed"
        );
    }

    #[test]
    fn a_play_counts_after_its_delay_or_half_a_short_song() {
        let secs = Duration::from_secs;
        let counts = |heard, length| play_counts(secs(heard), secs(length), secs(30));
        assert!(!counts(1, 200), "a skip");
        assert!(!counts(29, 200));
        assert!(counts(30, 200));
        assert!(counts(10, 20), "half a short song");
        assert!(!counts(0, 0), "an unknown length");
        assert!(counts(30, 0));
        assert!(play_counts(secs(10), secs(200), secs(10)));
        assert!(!play_counts(secs(59), secs(200), secs(60)));
        assert!(
            play_counts(secs(45), secs(90), secs(60)),
            "half a song shorter than two delays"
        );
    }

    #[test]
    fn joins_stretches_played_on_and_splits_them_at_a_seek() {
        let mut segments = Vec::new();
        add_stretch(&mut segments, 0.0, 0.25);
        add_stretch(&mut segments, 0.25, 0.5);
        assert_eq!(segments, [(0.0, 0.5)], "played on");
        add_stretch(&mut segments, 60.0, 60.25);
        assert_eq!(segments, [(0.0, 0.5), (60.0, 60.25)], "after a seek");
    }

    #[test]
    fn skips_final_watchtime_ping_when_nothing_was_heard() {
        let secs = Duration::from_secs;
        assert!(!watchtime_due(Flush::Last, false, secs(10), secs(5)));
        assert!(watchtime_due(Flush::Last, true, secs(0), secs(5)));
        assert!(!watchtime_due(Flush::Now, false, secs(10), secs(5)));
        assert!(watchtime_due(Flush::Now, true, secs(0), secs(5)));
        assert!(!watchtime_due(Flush::Due, false, secs(10), secs(5)));
        assert!(!watchtime_due(Flush::Due, true, secs(4), secs(5)));
        assert!(watchtime_due(Flush::Due, true, secs(5), secs(5)));
    }
}
