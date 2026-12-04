//! Work ahead off a metered connection: the next songs read whole into the
//! audio cache while one plays, so a lost connection doesn't stop the music,
//! and the song row under the pointer resolved, so a click starts at once.

use std::{
    cell::Cell,
    rc::Rc,
    time::{Duration, Instant},
};

use slint::{Timer, TimerMode};
use tokio::task::AbortHandle;

use super::{PREFETCH_FRESH, sleep::Sleep};
use crate::{
    app::{App, State},
    audio_cache::{self, AudioCache},
    platform::network,
    queue::Repeat,
    streams::ResolvedStream,
};

/// Heard of the playing song first, so skimming through reads nothing.
const READ_AFTER: Duration = Duration::from_secs(15);
const READ_SONGS: usize = 2;
/// A long mix is left to stream.
const READ_MAX: u64 = 30_000_000;
/// The pointer rests this long on a row before its song is resolved.
const GUESS_AFTER: Duration = Duration::from_millis(400);
/// At most this many rows warmed a minute, as a burst of requests draws
/// YouTube's bot checks onto real plays.
const GUESSES: u8 = 6;
const GUESS_WINDOW: Duration = Duration::from_secs(60);
/// Two seconds of ticks.
const METERED_EVERY: u8 = 8;

#[derive(Default, PartialEq)]
enum Step {
    #[default]
    Idle,
    Resolving,
    Reading,
    /// Nothing more until the songs change.
    Over,
}

#[derive(Default)]
pub(in crate::app) struct ReadAhead {
    /// The playing song and those after it to read; a change starts over.
    key: Vec<String>,
    /// Of those after it, the ones done with.
    done: usize,
    /// Bytes read, kept with the playing song's under the cache's budget.
    held: u64,
    /// The size of the song being read.
    reading: u64,
    step: Step,
    /// Bumped as it starts over, so a resolve landing after is dropped.
    generation: u64,
    /// Its resolve, aborted as it starts over.
    resolving: Option<AbortHandle>,
    /// Ticks while reading, as Windows is asked whether it is metered only
    /// every `METERED_EVERY`.
    ticks: u8,
}

/// The song row the pointer rests on, warmed once it stays.
#[derive(Default)]
pub(in crate::app) struct Guess {
    row: Cell<Option<(usize, usize)>>,
    timer: Timer,
    /// Its song, held among those prefetching, and its resolve, aborted as
    /// the next starts, so one runs at a time.
    resolving: Cell<Option<(String, AbortHandle)>>,
    /// When the window counted began, and the rows warmed in it.
    warms: Cell<Option<(Instant, u8)>>,
}

/// `warms` with one more, or `None` once the window is full.
fn warm_counted(warms: Option<(Instant, u8)>, now: Instant) -> Option<(Instant, u8)> {
    match warms {
        Some((since, count)) if now.duration_since(since) < GUESS_WINDOW => {
            (count < GUESSES).then_some((since, count + 1))
        }
        _ => Some((now, 1)),
    }
}

impl ReadAhead {
    /// Starts over for the songs `ids`, keeping a read whose song is still
    /// among those after the first, as on moving to the next. One now first
    /// is left for its load to take over. Whether the read must stop.
    fn start_over<'a>(&mut self, ids: impl Iterator<Item = &'a str>) -> bool {
        let key: Vec<String> = ids.map(str::to_owned).collect();
        let reading = (self.step == Step::Reading)
            .then(|| self.key.get(1 + self.done))
            .flatten();
        let at = reading.and_then(|song| key.iter().position(|id| id == song));
        let stop = reading.is_some() && at.is_none();
        if let Some(resolving) = self.resolving.take() {
            resolving.abort();
        }
        let mut next = ReadAhead {
            key,
            generation: self.generation + 1,
            ..ReadAhead::default()
        };
        if let Some(at) = at.filter(|&at| at > 0) {
            next.done = at - 1;
            next.step = Step::Reading;
            next.held = self.reading;
            next.reading = self.reading;
        }
        *self = next;
        stop
    }
}

/// How many songs after the playing one to read: none on repeat-one, and
/// none the sleep timer would stop before.
fn songs_ahead(repeat: Repeat, sleep: Option<Sleep>) -> usize {
    if repeat == Repeat::One {
        return 0;
    }
    match sleep {
        Some(Sleep::EndOfSong) => 0,
        Some(Sleep::Songs(left)) => (left as usize).saturating_sub(1).min(READ_SONGS),
        _ => READ_SONGS,
    }
}

impl App {
    /// Run each tick: once enough of the playing song is heard and all of it
    /// held, reads the songs after it whole, one at a time.
    pub(in crate::app) fn read_ahead(self: &Rc<Self>, buffered: f32) {
        let mut state = self.state.borrow_mut();
        let State {
            queue,
            playback,
            read_ahead,
            sleep,
            ..
        } = &mut *state;
        let songs = songs_ahead(queue.repeat, *sleep);
        // None with no song current, so a queue cleared stops a read too.
        let current = queue.current_index();
        let ids = || {
            (current.into_iter())
                .flat_map(|current| queue.items().skip(current).take(songs + 1))
                .map(|t| t.id.as_str())
        };
        if !read_ahead.key.iter().map(String::as_str).eq(ids()) && read_ahead.start_over(ids()) {
            self.player.stop_reading_ahead();
        }
        let Some(current) = current else {
            return;
        };
        match read_ahead.step {
            Step::Resolving | Step::Over => return,
            Step::Reading if self.player.reading_ahead() => {
                read_ahead.ticks = read_ahead.ticks.wrapping_add(1);
                if read_ahead.ticks % METERED_EVERY == 0 && network::metered() {
                    self.player.stop_reading_ahead();
                    read_ahead.step = Step::Over;
                }
                return;
            }
            // Kept, failed or taken over by the player.
            Step::Reading => {
                read_ahead.done += 1;
                read_ahead.step = Step::Idle;
            }
            Step::Idle => {}
        }
        // A pause keeps a read going but starts none.
        if read_ahead.done >= songs
            || !playback.started
            || self.player.is_paused()
            || playback.listening.heard() < READ_AFTER
            || buffered < 1.0
        {
            return;
        }
        let Some(track) = queue.get(current + 1 + read_ahead.done) else {
            return;
        };
        if track.is_local() {
            read_ahead.done += 1;
            return;
        }
        // A video's song version may play instead, and a song queued in the
        // player downloads there.
        if track.video
            || (playback.queued.as_ref()).is_some_and(|(id, ..)| *id == track.id)
            || network::metered()
        {
            read_ahead.step = Step::Over;
            return;
        }
        // Its prefetch is on its way.
        if playback.prefetching.contains(&track.id) {
            return;
        }
        let id = track.id.clone();
        let prefetched = (playback.prefetched.get(&id))
            .filter(|(_, at)| at.elapsed() < PREFETCH_FRESH)
            .map(|(stream, _)| stream.clone());
        read_ahead.step = Step::Resolving;
        let generation = read_ahead.generation;
        drop(state);
        let resolve = self.resolve_future(id.clone(), prefetched, false);
        let resolving = self.spawn(resolve, move |app, result| {
            app.read_whole(id, generation, result);
        });
        self.state.borrow_mut().read_ahead.resolving = Some(resolving);
    }

    fn read_whole(
        self: &Rc<Self>,
        id: String,
        generation: u64,
        result: Result<ResolvedStream, String>,
    ) {
        let fits = {
            let state = self.state.borrow();
            if state.read_ahead.generation != generation {
                return;
            }
            let playing = (state.playback.playing.as_ref()).map_or(0, |(_, s, _)| s.size);
            let held = playing + state.read_ahead.held;
            move |size: u64| size <= READ_MAX && held + size <= audio_cache::budget()
        };
        let step = match result {
            // Downloaded, local or kept already.
            Ok(stream) if stream.file.is_some() => Step::Idle,
            Ok(stream) => {
                {
                    // Its load then asks nothing, and takes the read by its URL.
                    let state = &mut *self.state.borrow_mut();
                    if !(state.playback.prefetched.get(&id))
                        .is_some_and(|(s, _)| s.url == stream.url)
                    {
                        let next = state.queue.peek_next().map(|t| t.id.as_str());
                        (state.playback).store_prefetched(id.clone(), stream.clone(), next);
                    }
                }
                let keep = fits(stream.size)
                    .then(|| AudioCache::default().keep(&id, &stream))
                    .flatten();
                match keep {
                    Some(keep) => {
                        {
                            let read_ahead = &mut self.state.borrow_mut().read_ahead;
                            read_ahead.held += stream.size;
                            read_ahead.reading = stream.size;
                        }
                        let (source, refresh) = self.remote_source(&id, stream);
                        self.player.read_ahead(source, refresh, keep);
                        // The tick watches it, though paused since it was asked for.
                        self.wake_tick();
                        Step::Reading
                    }
                    None => Step::Over,
                }
            }
            Err(e) => {
                log::debug!("{id}: could not read ahead: {e}");
                Step::Over
            }
        };
        let read_ahead = &mut self.state.borrow_mut().read_ahead;
        if step == Step::Idle {
            read_ahead.done += 1;
        }
        read_ahead.step = step;
    }

    /// The pointer entering or leaving a song row, by its section and index.
    /// A leave ends only its own row, as the next row's enter may come first.
    pub(in crate::app) fn hover_track(self: &Rc<Self>, section: usize, index: usize, on: bool) {
        let guess = &self.guess;
        let row = Some((section, index));
        if !on {
            if guess.row.get() == row {
                self.forget_guess();
            }
            return;
        }
        guess.row.set(row);
        let weak = Rc::downgrade(self);
        guess
            .timer
            .start(TimerMode::SingleShot, GUESS_AFTER, move || {
                if let Some(app) = weak.upgrade() {
                    app.warm_guess();
                }
            });
    }

    /// Stops waiting on a row, as when the pointer leaves or the page goes.
    pub(in crate::app) fn forget_guess(&self) {
        self.guess.row.set(None);
        self.guess.timer.stop();
    }

    /// Resolves the song under the pointer and fetches its first bytes, as
    /// for the next song, so a click on it starts at once.
    fn warm_guess(self: &Rc<Self>) {
        let Some((section, index)) = self.guess.row.get() else {
            return;
        };
        let Some(track) = self.section_track(section, index) else {
            return;
        };
        {
            let state = &mut *self.state.borrow_mut();
            let playback = &mut state.playback;
            // Never one playing, held or on its way, local or downloaded, nor
            // a video whose song version would play instead.
            if track.is_local()
                || track.video
                || state.downloads.contains(&track.id)
                || state.queue.current().is_some_and(|t| t.id == track.id)
                || playback.has_prefetched(&track.id)
                || playback.prefetching.contains(&track.id)
                || network::metered()
            {
                return;
            }
            let Some(warms) = warm_counted(self.guess.warms.get(), Instant::now()) else {
                return;
            };
            self.guess.warms.set(Some(warms));
            // So the next song's prefetch and the read ahead wait on it.
            playback.prefetching.insert(track.id.clone());
            if let Some((old, resolving)) = self.guess.resolving.take() {
                resolving.abort();
                playback.prefetching.remove(&old);
            }
        }
        let id = track.id;
        let resolve = self.resolve_future(id.clone(), None, true);
        let asked = id.clone();
        let resolving = self.spawn(resolve, move |app, result| {
            app.state.borrow_mut().playback.prefetching.remove(&id);
            if let Some(other) = (app.guess.resolving.take()).filter(|(song, _)| *song != id) {
                app.guess.resolving.set(Some(other));
            }
            let stream = match result {
                Ok(stream) if stream.file.is_none() => stream,
                Ok(_) => return,
                Err(e) => {
                    log::debug!("{id}: could not warm it: {e}");
                    return;
                }
            };
            app.warm_stream(&stream);
            let state = &mut *app.state.borrow_mut();
            // The next song's first bytes stay for it.
            let next = state.queue.peek_next().map(|t| t.id.as_str());
            state.playback.store_prefetched(id, stream, next);
        });
        self.guess.resolving.set(Some((asked, resolving)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_no_further_than_play_will_go() {
        let ahead = |sleep| songs_ahead(Repeat::Off, sleep);
        assert_eq!(ahead(None), READ_SONGS);
        assert_eq!(ahead(Some(Sleep::At(Instant::now()))), READ_SONGS);
        assert_eq!(ahead(Some(Sleep::Songs(2))), 1, "the next is the last");
        assert_eq!(ahead(Some(Sleep::Songs(10))), READ_SONGS);
        assert_eq!(ahead(Some(Sleep::EndOfSong)), 0);
        assert_eq!(songs_ahead(Repeat::One, None), 0, "the same again");
        assert_eq!(songs_ahead(Repeat::All, None), READ_SONGS);
    }

    #[test]
    fn warms_a_few_rows_a_minute() {
        let start = Instant::now();
        let mut warms = None;
        for _ in 0..GUESSES {
            warms = warm_counted(warms, start);
        }
        assert_eq!(warms, Some((start, GUESSES)));
        assert_eq!(warm_counted(warms, start + GUESS_WINDOW / 2), None);
        let later = start + GUESS_WINDOW;
        assert_eq!(warm_counted(warms, later), Some((later, 1)), "a new minute");
    }

    #[test]
    fn a_read_still_ahead_carries_on() {
        // Playing a, b read, c being read.
        let reading = || ReadAhead {
            key: ["a", "b", "c"].map(str::to_owned).to_vec(),
            done: 1,
            held: 9,
            reading: 5,
            step: Step::Reading,
            ..ReadAhead::default()
        };
        let mut ahead = reading();
        assert!(!ahead.start_over(["b", "c", "d"].into_iter()), "on to b");
        assert!(ahead.step == Step::Reading && ahead.done == 0);
        assert_eq!((ahead.held, ahead.generation), (5, 1));
        let mut ahead = reading();
        assert!(!ahead.start_over(["c", "d"].into_iter()), "c loads");
        assert!(ahead.step == Step::Idle && ahead.done == 0 && ahead.held == 0);
        assert!(reading().start_over(["a", "x", "b"].into_iter()), "c gone");
        assert!(reading().start_over(std::iter::empty()), "cleared");
    }
}
