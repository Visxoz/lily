//! Lossless: Monochrome's FLAC of a song in place of YouTube's stream, which
//! takes back over, without a word, should anything go wrong with it.

use std::{
    future::Future,
    pin::pin,
    rc::Rc,
    time::{Duration, Instant, SystemTime},
};

use slint::ComponentHandle;

use crate::{
    LosslessState,
    api::Track,
    app::{App, state::Playback},
    audio_cache::AudioCache,
    i18n::tr,
    platform::network,
    streams::{
        ResolvedStream,
        monochrome::{self, CheckFailure, Found, Outcome},
    },
};

/// How long a song with YouTube's stream ready waits on Monochrome.
pub(super) const GRACE: Duration = Duration::from_secs(2);
/// A song kept waiting this long in all gives way to YouTube's stream, so a
/// server that trickles bytes, stall after stall, can't hold it for ever.
const PATIENCE: Duration = Duration::from_secs(10);
/// A wait begun this soon after a seek is the seek's own doing.
const SEEK_SETTLES: Duration = Duration::from_secs(2);
/// Unbroken playback that says the server is fine.
const HEALTHY_AFTER: Duration = Duration::from_secs(30);
/// How long a link that names no end is kept, as signed ones tend to last minutes.
const LINK_FRESH: Duration = Duration::from_secs(5 * 60);
/// A link this near its end counts as run out.
const LINK_MARGIN: Duration = Duration::from_secs(2 * 60);

/// The Lossless file playing, for the play it was loaded in.
pub(in crate::app) struct Playing {
    generation: u64,
    /// From Monochrome's server, not a copy kept, which nothing holds up.
    streamed: bool,
    expiry: Option<SystemTime>,
    patience: Patience,
}

impl Playing {
    pub(in crate::app) fn of(stream: &ResolvedStream, generation: u64) -> Option<Self> {
        stream.is_lossless().then(|| Self {
            generation,
            streamed: stream.lossless.is_some(),
            expiry: stream.lossless.as_ref().and_then(|found| found.expiry),
            patience: Patience::default(),
        })
    }
}

/// The Lossless file playing, unless another start has come since.
fn playing(playback: &mut Playback) -> Option<&mut Playing> {
    let generation = playback.generation;
    (playback.lossless.as_mut()).filter(|playing| playing.generation == generation)
}

/// The song playing from YouTube is asked for again, should it be started again.
fn ask_again(playback: &mut Playback) {
    if let Some((_, stream, _)) = &mut playback.playing {
        stream.unasked = !stream.is_lossless();
    }
}

/// How long a song has kept the user waiting, and played without.
#[derive(Default)]
struct Patience {
    waited: Duration,
    waiting_since: Option<Instant>,
    /// The wait began with a seek, so it has an allowance of its own.
    after_seek: bool,
    sought_at: Option<Instant>,
    playing_since: Option<Instant>,
    healthy: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    GiveUp { after_seek: bool },
    Healthy,
}

impl Patience {
    fn stop_waiting(&mut self, now: Instant) {
        if let Some(since) = self.waiting_since.take()
            && !self.after_seek
        {
            self.waited += now - since;
        }
        self.after_seek = false;
    }

    fn sought(&mut self, now: Instant) {
        self.stop_waiting(now);
        self.sought_at = Some(now);
    }

    fn step(&mut self, now: Instant, waiting: bool, sounding: bool) -> Option<Verdict> {
        if waiting {
            self.playing_since = None;
            let since = match self.waiting_since {
                Some(since) => since,
                None => {
                    self.after_seek =
                        (self.sought_at.take()).is_some_and(|at| now - at <= SEEK_SETTLES);
                    *self.waiting_since.insert(now)
                }
            };
            let before = if self.after_seek {
                Duration::ZERO
            } else {
                self.waited
            };
            return (before + (now - since) >= PATIENCE).then_some(Verdict::GiveUp {
                after_seek: self.after_seek,
            });
        }
        self.stop_waiting(now);
        if !sounding {
            self.playing_since = None;
            return None;
        }
        let since = *self.playing_since.get_or_insert_with(|| {
            self.healthy = false;
            now
        });
        if self.healthy || now - since < HEALTHY_AFTER {
            return None;
        }
        self.healthy = true;
        Some(Verdict::Healthy)
    }
}

/// Whether a link given `age` ago, which runs out at `expiry` if it says, may still be opened.
pub(in crate::app) fn is_fresh(expiry: Option<SystemTime>, now: SystemTime, age: Duration) -> bool {
    match expiry {
        Some(end) => (end.duration_since(now)).is_ok_and(|left| left > LINK_MARGIN),
        None => age < LINK_FRESH,
    }
}

/// Lossless may have gone off, or the song's file failed, since `stream` was resolved.
pub(super) fn usable(id: &str, stream: &ResolvedStream) -> bool {
    !stream.is_lossless() || plays(id)
}

/// Whether a Lossless file of `id`, should there be one, may play.
pub(super) fn plays(id: &str) -> bool {
    monochrome::allowed() && !monochrome::misses(id)
}

/// Whether Monochrome is still to be asked, and may be, for better than `stream`.
pub(super) fn will_ask(stream: &ResolvedStream) -> bool {
    stream.unasked && monochrome::allowed() && !network::metered() && !network::offline()
}

/// Whether `id` plays from a Lossless copy kept.
pub(super) fn has_copy(id: &str) -> bool {
    plays(id) && AudioCache::lossless().is_ready_complete(id)
}

/// Whether to ask Monochrome for `id` with Lossless on, noting why not for
/// Stats for nerds. Never for a guess, so it's sent only songs played or up next.
pub(super) fn may_ask(id: &str, guess: bool) -> bool {
    let reason = if guess {
        Outcome::Guess
    } else if network::metered() {
        Outcome::Metered
    } else if network::offline() {
        Outcome::Offline
    } else {
        return true;
    };
    monochrome::note(reason, id, true);
    false
}

/// `track` with YouTube's length for one listed without, never Monochrome's,
/// so the match keeps its reference.
fn timed(track: &Track, youtube: &ResolvedStream) -> Option<Track> {
    let seconds = youtube.duration.filter(|d| d.is_finite())?.round();
    (seconds > 0.0).then(|| Track {
        duration: Some(seconds as u32),
        ..track.clone()
    })
}

/// Monochrome's file should `ask` find one within `grace` of YouTube's stream
/// being ready, else that stream. Both are asked at once.
pub(super) async fn better<F: Future<Output = Option<Found>>>(
    track: Track,
    youtube: impl Future<Output = Result<ResolvedStream, String>>,
    ask: impl Fn(Track) -> F,
    grace: Duration,
) -> Result<ResolvedStream, String> {
    let early = track.duration.is_some().then(|| ask(track.clone()));
    let mut early = pin!(async move {
        match early {
            Some(asked) => asked.await,
            None => std::future::pending().await,
        }
    });
    let mut youtube = pin!(youtube);
    let (stream, found) = tokio::select! {
        biased;
        stream = &mut youtube => (stream?, None),
        found = &mut early => (youtube.await?, Some(found)),
    };
    let found = match found {
        Some(found) => found,
        None => {
            let late = async {
                if track.duration.is_some() {
                    return early.await;
                }
                match timed(&track, &stream) {
                    Some(track) => ask(track).await,
                    None => None,
                }
            };
            (tokio::time::timeout(grace, late).await).unwrap_or_else(|_| {
                monochrome::note(Outcome::Late, &track.id, true);
                None
            })
        }
    };
    let duration = (stream.duration)
        .or(track.duration.map(f64::from))
        .filter(|&secs| secs > 0.0);
    Ok(match found.filter(|f| f.content_length > 0).zip(duration) {
        Some((found, duration)) => ResolvedStream::lossless(found, &stream, duration),
        None => ResolvedStream {
            unasked: false,
            ..stream
        },
    })
}

/// Why a file broke off part way: the connection gone metered or its link run
/// out, neither the server's fault, or else the download itself.
fn broken_off(expiry: Option<SystemTime>, now: SystemTime, metered: bool) -> Outcome {
    if metered {
        Outcome::Metered
    } else if expiry.is_some_and(|end| !is_fresh(Some(end), now, Duration::ZERO)) {
        Outcome::Expired
    } else {
        Outcome::CutOff
    }
}

/// Why `id` plays `stream`, for Stats for nerds; nothing with Lossless off.
pub(super) fn status(id: &str, stream: &ResolvedStream) -> Option<&'static str> {
    if !monochrome::allowed() {
        return None;
    }
    Some(if stream.is_lossless() {
        tr!("Playing lossless")
    } else {
        monochrome::outcome(id).map_or(tr!("Not asked yet"), outcome_text)
    })
}

fn outcome_text(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Lossless => tr!("Found, but YouTube's playing"),
        Outcome::Checking => tr!("Waiting for Cloudflare's check"),
        Outcome::CheckFailed(CheckFailure::NoBox) => {
            tr!("Cloudflare's check didn't pass: no box appeared")
        }
        Outcome::CheckFailed(CheckFailure::OddBox) => {
            tr!("Cloudflare's check didn't pass: the box was an unexpected size")
        }
        Outcome::CheckFailed(CheckFailure::RefusedBox) => {
            tr!("Cloudflare's check didn't pass: the box failed Lily's checks")
        }
        Outcome::CheckFailed(CheckFailure::PageFailed) => {
            tr!("Cloudflare's check didn't pass: the page failed to load")
        }
        Outcome::CheckFailed(CheckFailure::TimedOut) => {
            tr!("Cloudflare's check didn't pass: it timed out")
        }
        Outcome::NeedsTap => tr!(
            "Cloudflare's check wants a click; Lily asks again later, or turn Lossless off and on"
        ),
        Outcome::Declined => {
            tr!("Cloudflare's check was put off; turn Lossless off and on to try again")
        }
        Outcome::Refused => tr!(
            "Monochrome refused the session; Lily tries again later, or turn Lossless off and on"
        ),
        Outcome::RateLimited => tr!("Monochrome asked Lily to slow down"),
        Outcome::Resting => tr!("Resting after a failure"),
        Outcome::RestingLong => tr!(
            "Resting after repeated failures; Lily tries again within two hours, or turn Lossless off and on"
        ),
        Outcome::NoMatch => tr!("No exact match on Monochrome"),
        Outcome::Unavailable => tr!("Monochrome doesn't have it"),
        Outcome::NotFlac => tr!("The file isn't FLAC"),
        Outcome::Unsupported => tr!("A FLAC Lily can't play"),
        Outcome::OtherLength => tr!("The file's length doesn't match"),
        Outcome::WrongSize => tr!("The file's size doesn't fit its length"),
        Outcome::Unreadable => tr!("Monochrome's answer couldn't be read"),
        Outcome::Unreachable => tr!("Monochrome couldn't be reached"),
        Outcome::HostNotAllowed => tr!("Audio from an address Lily won't open"),
        Outcome::NotPublic => {
            tr!("The audio's address isn't public; a VPN or proxy can cause this")
        }
        Outcome::AudioRefused => tr!("The audio's server refused it"),
        Outcome::AudioUnreachable => tr!("The audio's server couldn't be reached"),
        Outcome::NoRanges => tr!("The file can't be streamed in parts"),
        Outcome::TimedOut | Outcome::Late => tr!("Monochrome took too long"),
        Outcome::FailedToPlay => tr!("The file failed to play"),
        Outcome::Expired => tr!("The file's link ran out"),
        Outcome::Stalled => tr!("The file's server stopped sending it"),
        Outcome::CutOff => tr!("The download broke off"),
        Outcome::Video => tr!("Not asked for videos"),
        Outcome::Upload => tr!("Not asked for uploads"),
        Outcome::NoDetails => tr!("Not asked without a length and artist"),
        Outcome::Guess => tr!("Not asked ahead of time"),
        Outcome::Metered => tr!("Not asked on metered connections"),
        Outcome::Offline => tr!("Not asked offline"),
    }
}

impl App {
    /// Turns Lossless on, which only its dialog does, or off, dropping every
    /// Lossless file with it.
    pub(in crate::app) fn set_lossless(self: &Rc<Self>, on: bool) {
        self.ui().global::<LosslessState>().set_on(on);
        if self.state.borrow().settings.lossless == on {
            return;
        }
        self.update_settings(|s| s.lossless = on);
        monochrome::allow(on);
        // Songs readied the other way are resolved again.
        self.forget_readied();
        if on {
            ask_again(&mut self.state.borrow_mut().playback);
            self.refresh_stats();
            return;
        }
        let plays_one = playing(&mut self.state.borrow_mut().playback).is_some();
        if plays_one && !self.stopped() {
            self.restart_current();
        }
        self.show_storage(|| {
            AudioCache::lossless().clear();
            // The copy playing is let go a moment later.
            std::thread::sleep(Duration::from_secs(1));
            if !monochrome::allowed() {
                AudioCache::lossless().clear();
            }
        });
        self.refresh_stats();
    }

    /// Streams kept ahead went stale: Lossless ones as Monochrome begins a
    /// rest, or all as it can first be asked.
    pub(super) fn lossless_streams_stale(self: &Rc<Self>, only_lossless: bool) {
        if !only_lossless && (!monochrome::allowed() || network::metered() || network::offline()) {
            return;
        }
        let stale = |stream: &ResolvedStream| !only_lossless || stream.is_lossless();
        let queued = {
            let playback = &mut self.state.borrow_mut().playback;
            if !only_lossless {
                ask_again(playback);
            }
            playback.prefetched.retain(|_, (stream, _)| !stale(stream));
            // One still resolving is left to, as it's asking already.
            let queued = (playback.queued.as_ref()).is_some_and(|(_, s, _)| stale(s));
            if queued {
                playback.forget_queued();
            }
            queued
        };
        if queued {
            self.player.clear_next();
        }
    }

    /// The current song's download broke off for good. False when it isn't Lossless.
    pub(super) fn lossless_broke_off(self: &Rc<Self>) -> bool {
        let Some(expiry) = playing(&mut self.state.borrow_mut().playback).map(|p| p.expiry) else {
            return false;
        };
        let outcome = broken_off(expiry, SystemTime::now(), network::metered());
        self.lossless_failed(outcome, true)
    }

    /// Notes the failure, so the song isn't asked for again for a while, and
    /// carries on from YouTube's stream. False when it isn't playing a Lossless
    /// file; `counts` is false for a wait the user's own seek began.
    pub(super) fn lossless_failed(self: &Rc<Self>, outcome: Outcome, counts: bool) -> bool {
        let id = {
            let mut state = self.state.borrow_mut();
            let Some(id) = state.queue.current().map(|t| t.id.clone()) else {
                return false;
            };
            let playback = &mut state.playback;
            if playing(playback).is_none() {
                return false;
            }
            playback.prefetched.remove(&id);
            // On repeat-one the same file is queued next, and isn't to be handed back.
            if (playback.queued.as_ref()).is_some_and(|(next, s, _)| *next == id && s.is_lossless())
            {
                playback.queued_failed = true;
            }
            id
        };
        log::warn!("{id}: its Lossless file failed ({outcome:?}); playing YouTube's stream");
        monochrome::note(outcome, &id, counts);
        if outcome == Outcome::FailedToPlay {
            AudioCache::lossless().failed_to_play(&id);
        }
        self.restart_current();
        true
    }

    /// Lets go of a Lossless file that failed while queued, so YouTube's
    /// stream is queued in its place. False when the one queued isn't Lossless.
    pub(super) fn queued_lossless_failed(&self, dropped: bool) -> bool {
        let (id, expiry) = {
            let playback = &mut self.state.borrow_mut().playback;
            let Some((id, stream, _)) =
                (playback.queued.as_ref()).filter(|(_, stream, _)| stream.is_lossless())
            else {
                return false;
            };
            let expiry = stream.lossless.as_ref().and_then(|found| found.expiry);
            let id = id.clone();
            playback.prefetched.remove(&id);
            playback.forget_queued();
            (id, expiry)
        };
        self.player.clear_next();
        if dropped {
            let outcome = broken_off(expiry, SystemTime::now(), network::metered());
            monochrome::note(outcome, &id, !network::offline());
        } else {
            monochrome::note(Outcome::FailedToPlay, &id, true);
            AudioCache::lossless().failed_to_play(&id);
        }
        true
    }

    /// Starts the current song again from where it got to, its play not
    /// counted twice; paused, it waits for Play.
    pub(super) fn restart_current(self: &Rc<Self>) {
        let position = self.position();
        let paused = self.player.is_paused();
        let (generation, carries) = {
            let mut state = self.state.borrow_mut();
            let Some(id) = state.queue.current().map(|t| t.id.clone()) else {
                return;
            };
            let playback = &mut state.playback;
            // The old stream is never handed back, not even from memory.
            playback.playing = None;
            // YouTube's stream may be a touch shorter.
            let position = if playback.duration > 0.0 {
                position.min((playback.duration - 1.0).max(0.0))
            } else {
                position
            };
            let generation = playback.generation;
            let carries = playback.started || playback.play_recorded == Some(generation);
            if paused {
                playback.reopen_try(&id, position);
            } else if playback.started {
                playback.resume = Some((id, position));
            }
            (generation, carries)
        };
        if paused {
            self.stop();
            return;
        }
        self.start_current();
        if carries {
            self.carry_play(generation);
        }
    }

    /// Tells Monochrome its server is fine, as a file from it played to its end.
    pub(super) fn lossless_played_through(&self) {
        let streamed = playing(&mut self.state.borrow_mut().playback).is_some_and(|p| p.streamed);
        if streamed {
            monochrome::played_through();
        }
    }

    /// A seek may wait on what isn't downloaded yet.
    pub(super) fn lossless_sought(&self) {
        if let Some(playing) = playing(&mut self.state.borrow_mut().playback) {
            playing.patience.sought(Instant::now());
        }
    }

    /// Runs every tick: gives up on a Lossless file that keeps the user
    /// waiting. True while it does, so the tick runs on.
    pub(super) fn watch_lossless(self: &Rc<Self>) -> bool {
        let (verdict, waiting) = {
            let playback = &mut self.state.borrow_mut().playback;
            let started = playback.started;
            let Some(playing) = playing(playback).filter(|p| p.streamed) else {
                return false;
            };
            let paused = self.player.is_paused();
            let waiting = !paused && (!started || self.player.is_buffering());
            let sounding = !paused && !waiting;
            (
                playing.patience.step(Instant::now(), waiting, sounding),
                waiting,
            )
        };
        match verdict {
            // Any stream would wait offline, so its time starts again.
            Some(Verdict::GiveUp { .. }) if network::offline() => {
                if let Some(playing) = playing(&mut self.state.borrow_mut().playback) {
                    playing.patience.waiting_since = None;
                }
            }
            Some(Verdict::GiveUp { after_seek }) => {
                let outcome = if after_seek {
                    Outcome::CutOff
                } else {
                    Outcome::Stalled
                };
                self.lossless_failed(outcome, !after_seek);
            }
            Some(Verdict::Healthy) => monochrome::played_through(),
            None => {}
        }
        waiting
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    fn found() -> Found {
        Found {
            url: "https://audio.example/a".into(),
            content_length: 30_000_000,
            head: Arc::from([0; monochrome::HEAD_LENGTH]),
            expiry: None,
        }
    }

    fn track(id: &str, duration: Option<u32>) -> Track {
        Track {
            id: id.into(),
            duration,
            ..Default::default()
        }
    }

    fn youtube(duration: Option<f64>) -> ResolvedStream {
        ResolvedStream {
            itag: 251,
            duration,
            loudness_db: Some(-3.0),
            levelled: Some(true),
            unasked: true,
            ..Default::default()
        }
    }

    #[test]
    fn a_link_lasts_as_it_says_or_a_few_minutes() {
        let now = SystemTime::now();
        assert!(is_fresh(Some(now + 121 * SECOND), now, 1000 * SECOND));
        assert!(!is_fresh(Some(now + 119 * SECOND), now, Duration::ZERO));
        assert!(!is_fresh(Some(now - SECOND), now, Duration::ZERO));
        assert!(is_fresh(None, now, 299 * SECOND));
        assert!(!is_fresh(None, now, 300 * SECOND));
    }

    #[test]
    fn a_broken_download_blames_the_server_last() {
        let now = SystemTime::now();
        let soon = Some(now + SECOND);
        assert_eq!(broken_off(soon, now, true), Outcome::Metered);
        assert_eq!(broken_off(soon, now, false), Outcome::Expired);
        assert_eq!(
            broken_off(Some(now + 600 * SECOND), now, false),
            Outcome::CutOff
        );
        assert_eq!(broken_off(None, now, false), Outcome::CutOff);
    }

    #[test]
    fn stalls_add_up_until_it_gives_way() {
        let start = Instant::now();
        let mut patience = Patience::default();
        assert_eq!(patience.step(start, true, false), None);
        assert_eq!(patience.step(start + 6 * SECOND, false, true), None);
        assert_eq!(patience.step(start + 20 * SECOND, true, false), None);
        assert_eq!(patience.step(start + 23 * SECOND, true, false), None);
        assert_eq!(
            patience.step(start + 24 * SECOND, true, false),
            Some(Verdict::GiveUp { after_seek: false })
        );
    }

    #[test]
    fn a_seeks_wait_is_its_own() {
        let start = Instant::now();
        let mut patience = Patience::default();
        patience.step(start, true, false);
        // Moves the 9 s waited to the total, which the seek's wait leaves alone.
        patience.sought(start + 9 * SECOND);
        assert_eq!(patience.step(start + 10 * SECOND, true, false), None);
        assert_eq!(patience.step(start + 19 * SECOND, true, false), None);
        assert_eq!(
            patience.step(start + 20 * SECOND, true, false),
            Some(Verdict::GiveUp { after_seek: true })
        );
        patience.step(start + 21 * SECOND, false, true);
        assert_eq!(patience.waited, 9 * SECOND);
        // A stall long after a seek is the server's.
        patience.sought(start + 30 * SECOND);
        patience.step(start + 40 * SECOND, true, false);
        assert_eq!(
            patience.step(start + 41 * SECOND, true, false),
            Some(Verdict::GiveUp { after_seek: false })
        );
    }

    #[test]
    fn half_a_minute_unbroken_is_healthy_once() {
        let start = Instant::now();
        let mut patience = Patience::default();
        patience.step(start, false, true);
        patience.step(start + 20 * SECOND, false, false);
        patience.step(start + 21 * SECOND, false, true);
        assert_eq!(patience.step(start + 50 * SECOND, false, true), None);
        assert_eq!(
            patience.step(start + 51 * SECOND, false, true),
            Some(Verdict::Healthy)
        );
        assert_eq!(patience.step(start + 52 * SECOND, false, true), None);
    }

    #[tokio::test]
    async fn a_file_found_takes_the_streams_place() {
        let stream = better(
            track("lossless-found", Some(200)),
            async { Ok(youtube(None)) },
            |_| async { Some(found()) },
            GRACE,
        )
        .await
        .unwrap();
        assert!(stream.is_lossless() && stream.lossless.is_some());
        assert_eq!(stream.duration, Some(200.0), "the list's, not YouTube's");
        assert_eq!((stream.size, stream.bitrate_kbps), (30_000_000, 1200.0));
        assert_eq!(stream.loudness_db, Some(-3.0));
        assert!(stream.url.starts_with("https://") && !stream.premium);
    }

    #[tokio::test]
    async fn youtubes_stream_plays_when_monochrome_has_none_or_is_late() {
        let _notes = monochrome::NOTES_IN_TEST.lock().await;
        let id = "lossless-late";
        let none = better(
            track(id, Some(200)),
            async { Ok(youtube(Some(200.0))) },
            |_| async { None },
            GRACE,
        );
        let stream = none.await.unwrap();
        assert!(!stream.is_lossless() && !stream.unasked, "asked now");
        let late = better(
            track(id, Some(200)),
            async { Ok(youtube(Some(200.0))) },
            |_| std::future::pending(),
            Duration::ZERO,
        );
        assert!(!late.await.unwrap().is_lossless());
        assert_eq!(monochrome::outcome(id), Some(Outcome::Late));
        let failed = better(
            track(id, Some(200)),
            async { Err("offline".to_owned()) },
            |_| async { Some(found()) },
            GRACE,
        );
        assert!(failed.await.is_err(), "YouTube's failure is the song's");
    }

    #[tokio::test]
    async fn a_song_listed_without_its_length_is_asked_for_with_youtubes() {
        let ask = |track: Track| async move { (track.duration == Some(201)).then(found) };
        let asked = async |secs| {
            let youtube = async move { Ok(youtube(secs)) };
            better(track("lossless-timed", None), youtube, ask, GRACE).await
        };
        assert!(asked(Some(200.6)).await.unwrap().is_lossless());
        assert!(!asked(Some(0.2)).await.unwrap().is_lossless());
        assert!(!asked(None).await.unwrap().is_lossless());
    }
}
