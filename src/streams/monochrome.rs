//! Monochrome's lossless copies, asked only with Lossless on. It's sent a
//! song's title and first artist, its own catalogue ID and its session, never
//! anything of YouTube's or the account's. Any doubt leaves YouTube's stream.

use std::{
    path::PathBuf,
    sync::{
        Arc, LazyLock, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use reqwest::{
    StatusCode,
    header::{
        ACCEPT, ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_RANGE, CONTENT_TYPE, HeaderName, RANGE,
    },
};
use serde_json::Value;
use url::Url;

pub use crate::site_pass::CheckFailure;
use crate::{
    api::{Track, lyrics::matching},
    http,
    lru::LruCache,
    pass_check,
    site_pass::{Miss, Pass, Rules, SitePass},
};

const HOST: &str = "conductor.monochrome.st";
/// A lossless copy's own key in the play cache, far above any itag of YouTube's.
pub const ITAG: u32 = 90_000;
/// The bytes the probe reads, up to the end of STREAMINFO.
pub const HEAD_LENGTH: usize = 42;

/// Most of a song's wait for its stream, the session's check included.
const DEADLINE: Duration = Duration::from_secs(6);
/// How long a song waits on a check under way, which then carries on for the next.
const PASS_WAIT: Duration = Duration::from_secs(3);
/// How long the token's trade for a session may take.
const VERIFY_WAIT: Duration = Duration::from_secs(15);
const REST: Duration = Duration::from_secs(2 * 60);
/// A host failing streak after streak rests longer each time, never for good.
const FAILED_RESTS: [Duration; 3] = [
    REST,
    Duration::from_secs(30 * 60),
    Duration::from_secs(2 * 60 * 60),
];
/// This many failed or slow lookups in a row rest Monochrome.
const STREAK: u32 = 3;
/// A lookup this slow is one too many of these from holding up every song.
const SLOW_AFTER: Duration = Duration::from_secs(3);
/// Given up on this long after asking, a lookup was too slow to wait for.
const GIVEN_UP_AFTER: Duration = Duration::from_secs(2);
const SEARCH_LIMIT: usize = 8;
const ANSWER_LIMIT: usize = 256 * 1024;
const MAX_URL: usize = 4096;
const MAX_SESSION: usize = 4096;
/// Each song's lookup, for as long as the app runs.
const LOOKUPS_KEPT: usize = 512;
/// Real sizes are far under it, so a longer file is something else.
const MAX_LENGTH: u64 = 1 << 30;

/// A FLAC wherever Monochrome points, its first bytes checked and kept, so
/// the engine takes only that file.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub url: String,
    pub content_length: u64,
    pub head: Arc<[u8]>,
    /// When the signed link runs out, where Monochrome said and it's sane.
    pub expiry: Option<SystemTime>,
}

/// Why a song plays as it does, for Stats for nerds; nothing in it names the
/// song or Monochrome's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Lossless,
    Checking,
    NeedsTap,
    Declined,
    Refused,
    RateLimited,
    Resting,
    CheckFailed(CheckFailure),
    /// A rest after repeated failures, which ends within two hours.
    RestingLong,
    NoMatch,
    Unavailable,
    NotFlac,
    Unsupported,
    OtherLength,
    WrongSize,
    Unreadable,
    Unreachable,
    HostNotAllowed,
    NotPublic,
    NoRanges,
    TimedOut,
    FailedToPlay,
    Expired,
    Stalled,
    CutOff,
    /// The audio's own server, not Monochrome, refused the file.
    AudioRefused,
    AudioUnreachable,
    /// Not answered within the player's grace, so the song started from
    /// YouTube; rests nothing.
    Late,
    Video,
    Upload,
    NoDetails,
    Guess,
    Metered,
    Offline,
}

impl Outcome {
    /// How long the song isn't asked again: a while for one Monochrome lacks,
    /// the run for a file not to trust, minutes for one that broke off, so it
    /// isn't retried in a loop.
    fn miss_lasts(self) -> Option<Duration> {
        let minutes = match self {
            Self::NoMatch | Self::Unavailable => 30,
            Self::NotFlac
            | Self::Unsupported
            | Self::OtherLength
            | Self::WrongSize
            | Self::FailedToPlay => 30 * 24 * 60,
            Self::Expired | Self::Stalled | Self::CutOff => 5,
            _ => return None,
        };
        Some(Duration::from_secs(minutes * 60))
    }

    /// Monochrome or the audio's host is in trouble, so the songs after don't
    /// wait on it for a while; never one bad file.
    fn rests(self) -> bool {
        matches!(
            self,
            Self::Refused
                | Self::RateLimited
                | Self::Unreadable
                | Self::Unreachable
                | Self::HostNotAllowed
                | Self::NotPublic
                | Self::NoRanges
                | Self::TimedOut
                | Self::Stalled
                | Self::AudioRefused
                | Self::AudioUnreachable
        )
    }

    /// A file that passed the probe and failed after, or a host re-pointed off
    /// the public internet. A link running out isn't the host's fault.
    fn failed_after_probe(self) -> bool {
        matches!(
            self,
            Self::Stalled | Self::CutOff | Self::FailedToPlay | Self::NotPublic
        )
    }
}

/// What stops a lookup: the outcome to show, or none once Lossless is off.
struct Stop(Option<Outcome>);

impl From<Outcome> for Stop {
    fn from(outcome: Outcome) -> Self {
        Self(Some(outcome))
    }
}

/// One song's catalogue ID once matched, and how its last lookup went, a miss
/// until `until`.
#[derive(Default, Clone)]
struct Lookup {
    id: Option<String>,
    outcome: Option<Outcome>,
    until: Option<Instant>,
}

impl Lookup {
    fn misses(&self, now: Instant) -> bool {
        self.until.is_some_and(|until| now < until)
    }
}

struct Streaks {
    failed: u32,
    slow: u32,
    /// Failed streaks since a song last played through, each resting longer.
    trips: usize,
}

const NO_STREAKS: Streaks = Streaks {
    failed: 0,
    slow: 0,
    trips: 0,
};

type Hook<T> = Mutex<Option<Arc<dyn Fn(T) + Send + Sync>>>;

static ALLOWED: AtomicBool = AtomicBool::new(false);
static LOOKUPS: LazyLock<Mutex<LruCache<String, Lookup>>> =
    LazyLock::new(|| Mutex::new(LruCache::new(LOOKUPS_KEPT)));
static STREAKS: Mutex<Streaks> = Mutex::new(NO_STREAKS);
static RESTING_UNTIL: Mutex<Option<Instant>> = Mutex::new(None);
static STREAMS_STALE: Hook<bool> = Mutex::new(None);
static END_CHECK: Hook<()> = Mutex::new(None);
/// A song went without a session, so the next one landing readies songs again;
/// a plain renewal leaves them be.
static WENT_WITHOUT: AtomicBool = AtomicBool::new(false);
/// Held while the session's file is written or deleted, so one forgotten
/// can't be written back.
static SESSION_FILE: Mutex<()> = Mutex::new(());

/// Renewed only in its last hour, as each check may want a click, given time
/// for one on the app's card.
static PASS: LazyLock<SitePass> = LazyLock::new(|| {
    let rules = Rules {
        host: HOST,
        renewal_limit: Duration::from_secs(180),
        renew_within: Some(Duration::from_secs(60 * 60)),
        check_gap: Duration::from_secs(10 * 60),
        counts_refusals: true,
    };
    let saved = crate::platform::secret::read(&session_path())
        .and_then(|text| serde_json::from_str(&text).ok());
    SitePass::new(rules, saved)
});

fn session_path() -> PathBuf {
    crate::settings::data_dir().join("lossless-pass.bin")
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn call<T>(hook: &Hook<T>, with: T) {
    // Cloned out, so what it calls may come back here.
    let hook = lock(hook).clone();
    if let Some(hook) = hook {
        hook(with);
    }
}

/// Set from the setting, so nothing here reaches Monochrome while it's off;
/// off also ends a check under way and drops the session and the check's web
/// data, at launch too, should the last run have ended part way.
pub fn allow(on: bool) {
    let was = ALLOWED.swap(on, Ordering::Relaxed);
    if on {
        // Turned back on, the next song asks at once rather than after a rest
        // or a miss from before.
        if !was {
            reset();
        }
        return;
    }
    if was {
        call(&END_CHECK, ());
    }
    if let Some(runtime) = http::runtime() {
        runtime.spawn_blocking(|| {
            let _file = lock(&SESSION_FILE);
            PASS.forget();
            let _ = std::fs::remove_file(session_path());
        });
        pass_check::forget_monochrome();
    }
}

pub fn allowed() -> bool {
    ALLOWED.load(Ordering::Relaxed)
}

/// `check` asks the UI thread to run Cloudflare's check, and `end` to drop one
/// under way at once.
pub fn use_check(check: impl Fn() + Send + Sync + 'static, end: impl Fn() + Send + Sync + 'static) {
    *lock(&END_CHECK) = Some(Arc::new(move |()| end()));
    PASS.set_checker(check);
}

/// The session's pass, for the UI to run Cloudflare's check for.
pub fn pass() -> &'static SitePass {
    &PASS
}

/// Told when streams kept ahead are stale: `false` as a session lands, so
/// songs readied without one can be asked again, `true` as a rest begins, so
/// only lossless ones, from a host in trouble, are let go.
pub fn when_streams_stale(action: impl Fn(bool) + Send + Sync + 'static) {
    *lock(&STREAMS_STALE) = Some(Arc::new(action));
}

/// The last lookup's outcome for the song `id`.
pub fn outcome(id: &str) -> Option<Outcome> {
    lock(&LOOKUPS).peek(id)?.outcome
}

/// The song has a live miss, so no lossless copy of it is to be played.
pub fn misses(id: &str) -> bool {
    lock(&LOOKUPS)
        .peek(id)
        .is_some_and(|lookup| lookup.misses(Instant::now()))
}

/// Held by tests that read or clear the notes, which the whole run shares.
#[cfg(test)]
pub static NOTES_IN_TEST: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// As at launch, bar the session.
fn reset() {
    lock(&LOOKUPS).clear();
    *lock(&STREAKS) = NO_STREAKS;
    *lock(&RESTING_UNTIL) = None;
}

/// Why a song plays from YouTube, resting Monochrome if it says to; `true`
/// when a live miss was kept over it. `counts` is `false` for a failure the
/// user's own seek brought on, so it never adds to the streak.
pub fn note(outcome: Outcome, id: &str, counts: bool) -> bool {
    let now = Instant::now();
    let lasts = outcome.miss_lasts();
    let kept = {
        let mut lookups = lock(&LOOKUPS);
        let old = lookups.peek(id);
        // A live miss outlasts later notes and shorter misses, and isn't
        // renewed by being looked up.
        let kept = old.is_some_and(|old| {
            let longer = |until: Instant| until >= now + lasts.unwrap_or_default();
            old.misses(now) && (old.outcome == Some(outcome) || old.until.is_some_and(longer))
        });
        if !kept {
            let next = Lookup {
                id: old
                    .filter(|_| lasts.is_none())
                    .and_then(|old| old.id.clone()),
                outcome: Some(outcome),
                until: lasts.map(|lasts| now + lasts),
            };
            lookups.set(id.to_owned(), next);
        }
        kept
    };
    // Even under a kept miss, as the host's trouble isn't this song's.
    if outcome.rests() {
        rest_for(REST);
    }
    if !kept && counts && outcome.failed_after_probe() {
        count_failed();
    }
    kept
}

/// A lossless song played to its end or a good while, so the host is fine.
pub fn played_through() {
    let mut streaks = lock(&STREAKS);
    streaks.failed = 0;
    streaks.trips = 0;
}

/// Trouble that passes each probe would cost every song a restart, so a streak
/// of it rests Monochrome.
fn count_failed() {
    let length = {
        let mut streaks = lock(&STREAKS);
        streaks.failed += 1;
        if streaks.failed < STREAK {
            return;
        }
        streaks.failed = 0;
        let length = FAILED_RESTS[streaks.trips.min(FAILED_RESTS.len() - 1)];
        streaks.trips += 1;
        length
    };
    rest_for(length);
}

fn count_slow(slow: bool) {
    {
        let mut streaks = lock(&STREAKS);
        streaks.slow = if slow { streaks.slow + 1 } else { 0 };
        if streaks.slow < STREAK {
            return;
        }
        streaks.slow = 0;
    }
    rest_for(REST);
}

/// Never cuts a longer rest short, and tells the player only as one begins.
fn rest_for(length: Duration) {
    let now = Instant::now();
    let begins = {
        let mut until = lock(&RESTING_UNTIL);
        let begins = until.is_none_or(|until| until <= now);
        *until = (*until).max(Some(now + length));
        begins
    };
    if begins {
        call(&STREAMS_STALE, true);
    }
}

/// What's left of a rest.
fn resting() -> Option<Duration> {
    (*lock(&RESTING_UNTIL))?.checked_duration_since(Instant::now())
}

/// Times a lookup from its first request, so a check under way isn't
/// Monochrome being slow. Dropped part way, it says only that it was slow, if
/// it was.
struct Asked {
    at: Instant,
    answered: bool,
}

impl Drop for Asked {
    fn drop(&mut self) {
        let waited = self.at.elapsed();
        let slow = waited > SLOW_AFTER || !self.answered && waited >= GIVEN_UP_AFTER;
        if slow || self.answered {
            count_slow(slow);
        }
    }
}

/// `track`'s lossless copy, `None` on any doubt; a failure rests Monochrome so
/// the songs after don't wait on it.
pub async fn stream(track: &Track) -> Option<Found> {
    if !allowed() {
        return None;
    }
    if let Some(left) = resting() {
        let resting = if left > REST {
            Outcome::RestingLong
        } else {
            Outcome::Resting
        };
        note(resting, &track.id, true);
        return None;
    }
    let (found, outcome) = match tokio::time::timeout(DEADLINE, look_up(track)).await {
        Ok(Ok(found)) => (Some(found), Outcome::Lossless),
        // Turned off part way, which says nothing of Monochrome.
        Ok(Err(Stop(None))) => return None,
        Ok(Err(Stop(Some(outcome)))) => (None, outcome),
        Err(_) => (None, Outcome::TimedOut),
    };
    // A miss noted while this was asked wins, as a file not to trust.
    if note(outcome, &track.id, true) {
        return None;
    }
    found
}

async fn look_up(track: &Track) -> Result<Found, Stop> {
    if !allowed() {
        return Err(Stop(None));
    }
    // An episode is never a song Monochrome has, so its title isn't sent.
    if track.video || track.is_episode() {
        return Err(Outcome::Video.into());
    }
    if track.upload {
        return Err(Outcome::Upload.into());
    }
    let (Some(duration), Some(artist)) = (track.duration, matching::artist(track)) else {
        return Err(Outcome::NoDetails.into());
    };
    let known = lock(&LOOKUPS).peek(&track.id).cloned().unwrap_or_default();
    if known.misses(Instant::now()) {
        return Err(Stop(known.outcome));
    }
    // Before searching, so no title goes out while no session can be had.
    let mut held = session().await?;
    let mut asked = Asked {
        at: Instant::now(),
        answered: false,
    };
    let found = ask_for(track, f64::from(duration), &artist, known.id, &mut held).await;
    asked.answered = true;
    found
}

async fn ask_for(
    track: &Track,
    duration: f64,
    artist: &str,
    known: Option<String>,
    held: &mut String,
) -> Result<Found, Stop> {
    let id = match known {
        Some(id) => id,
        None => {
            let text = format!("{artist} {}", matching::title(&track.title));
            let limit = SEARCH_LIMIT.to_string();
            let items = [("q", text.as_str()), ("limit", limit.as_str())];
            let rows = ask(held, "/catalog/search/tracks", &items).await?;
            let rows = candidates(rows.as_deref())?;
            let id = pick(track, &rows).ok_or(Outcome::NoMatch)?.to_owned();
            // Kept through a failure after, so a retry skips the search.
            let mut lookups = lock(&LOOKUPS);
            let mut lookup = lookups.peek(&track.id).cloned().unwrap_or_default();
            lookup.id = Some(id.clone());
            lookups.set(track.id.clone(), lookup);
            id
        }
    };
    let answer = ask(held, &format!("/v2/play/{id}"), &[("q", "lossless")]).await?;
    let (url, expiry) = link(&answer.ok_or(Outcome::Unavailable)?, SystemTime::now())?;
    probe(url, expiry, duration).await
}

async fn session() -> Result<String, Stop> {
    // Before the wait, as a song past its grace drops this part way.
    if !PASS.has_pass() {
        WENT_WITHOUT.store(true, Ordering::Relaxed);
    }
    if let Some(session) = PASS.within(PASS_WAIT, true).await {
        return Ok(session);
    }
    if !allowed() {
        return Err(Stop(None));
    }
    if http::held(HOST) {
        return Err(Outcome::RateLimited.into());
    }
    let outcome = match PASS.miss() {
        Miss::Checking => Outcome::Checking,
        Miss::NeedsTap => Outcome::NeedsTap,
        Miss::Declined => Outcome::Declined,
        Miss::Refused => Outcome::Refused,
        Miss::Unreachable => Outcome::Unreachable,
        Miss::Failed(failure) => Outcome::CheckFailed(failure),
    };
    Err(outcome.into())
}

enum Answer {
    Body(Vec<u8>),
    Missing,
    /// The session sent isn't taken, as after the PC's address changes.
    SessionRefused,
}

/// One of the two ways out, with the probe, so nothing leaves once Lossless is
/// off, whatever was awaited before.
async fn send(request: reqwest::RequestBuilder) -> Result<Answer, Stop> {
    if !allowed() {
        return Err(Stop(None));
    }
    if http::held(HOST) {
        return Err(Outcome::RateLimited.into());
    }
    let response = http::send_unless_busy(request.header(ACCEPT, "application/json"))
        .await
        .map_err(|_| Outcome::Unreachable)?;
    match response.status() {
        StatusCode::NOT_FOUND => return Ok(Answer::Missing),
        StatusCode::UNAUTHORIZED => return Ok(Answer::SessionRefused),
        StatusCode::FORBIDDEN => return Err(Outcome::Refused.into()),
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => {
            return Err(Outcome::RateLimited.into());
        }
        status if !status.is_success() => return Err(Outcome::Unreadable.into()),
        _ => {}
    }
    let body = http::body(response, ANSWER_LIMIT)
        .await
        .map_err(|_| Outcome::Unreadable)?;
    Ok(Answer::Body(body))
}

fn address(path: &str, items: &[(&str, &str)], session: &str) -> Result<Url, Outcome> {
    // An empty session is Monochrome saying none is needed.
    let session = (!session.is_empty()).then_some(("s", session));
    Url::parse_with_params(
        &format!("https://{HOST}{path}"),
        items.iter().copied().chain(session),
    )
    .map_err(|_| Outcome::Unreadable)
}

/// Asks with the held session, and should Monochrome refuse it, once more with
/// a fresh one. `None` when it has nothing there.
async fn ask(
    held: &mut String,
    path: &str,
    items: &[(&str, &str)],
) -> Result<Option<Vec<u8>>, Stop> {
    for fresh in [false, true] {
        if fresh {
            *held = session().await?;
        }
        let request = http::lossless_client().get(address(path, items, held)?);
        match send(request).await? {
            Answer::Body(body) => return Ok(Some(body)),
            Answer::Missing => return Ok(None),
            // A fresh one refused too backs the pass off, so the check isn't
            // run song after song.
            Answer::SessionRefused => refused(held),
        }
    }
    Err(Outcome::Refused.into())
}

fn refused(session: &str) {
    let _file = lock(&SESSION_FILE);
    if PASS.refused(session) {
        let _ = std::fs::remove_file(session_path());
    }
}

/// Trades the check's token for a session, kept for the next start, or backs
/// the check off when it gives none.
pub async fn verify(token: String) {
    let epoch = PASS.epoch();
    let request = http::lossless_client()
        .post(format!("https://{HOST}/session"))
        .timeout(VERIFY_WAIT)
        .header(CONTENT_TYPE, "application/json")
        .body(serde_json::json!({ "token": token }).to_string());
    let answer = send(request).await;
    let session = match &answer {
        Ok(Answer::Body(body)) => read_session(body, SystemTime::now()),
        _ => None,
    };
    let _file = lock(&SESSION_FILE);
    // Forgotten meanwhile, so neither its session nor its failure counts.
    if PASS.epoch() != epoch {
        return;
    }
    let Some(session) = session else {
        log::info!("Monochrome gave no session");
        return match answer {
            Err(Stop(Some(Outcome::Unreachable))) => PASS.check_unreached(),
            Err(Stop(None)) => PASS.check_skipped(),
            _ => PASS.check_failed(Miss::Refused),
        };
    };
    let saved = serde_json::to_string(&session)
        .map_err(std::io::Error::from)
        .and_then(|text| crate::platform::secret::write(&session_path(), &text));
    if let Err(e) = saved {
        log::warn!("could not save the lossless session: {e}");
    }
    let stored = PASS.store_since(epoch, session).is_some();
    if stored && WENT_WITHOUT.swap(false, Ordering::Relaxed) {
        call(&STREAMS_STALE, false);
    }
}

fn unix_secs(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// A finite number, written as one or as text.
fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|number: &f64| number.is_finite())
}

/// `{session, expires}`, an empty session meaning none is needed for a while.
fn read_session(answer: &[u8], now: SystemTime) -> Option<Pass> {
    const SOON: u64 = 10 * 60;
    const UNSAID: u64 = 40 * 60;
    const LONGEST: u64 = 30 * 24 * 60 * 60;
    let json: Value = serde_json::from_slice(answer).ok()?;
    let token = json["session"].as_str()?.to_owned();
    if token.len() > MAX_SESSION {
        return None;
    }
    let issued = unix_secs(now);
    let expiry = match number(&json["expires"]) {
        Some(expires) if !token.is_empty() => {
            // One about to lapse would never be used, and asking again at once
            // would run the check every song.
            let expires = expires as u64;
            if expires <= issued + SOON {
                return None;
            }
            expires.min(issued + LONGEST)
        }
        _ => issued + UNSAID,
    };
    Some(Pass {
        token,
        issued,
        expiry,
    })
}

struct Candidate {
    id: String,
    title: String,
    artist: String,
    duration: Option<f64>,
    /// `None` where the row doesn't say.
    explicit: Option<bool>,
}

/// Search rows that can play; an answer that isn't a search's is no miss.
fn candidates(answer: Option<&[u8]>) -> Result<Vec<Candidate>, Outcome> {
    let json: Value = answer
        .and_then(|answer| serde_json::from_slice(answer).ok())
        .ok_or(Outcome::Unreadable)?;
    let rows = json["tracks"].as_array().ok_or(Outcome::Unreadable)?;
    Ok(rows
        .iter()
        .take(SEARCH_LIMIT)
        .filter_map(candidate)
        .collect())
}

fn candidate(row: &Value) -> Option<Candidate> {
    if row["playable"].as_bool() == Some(false) {
        return None;
    }
    let names = |list: &str, name: fn(&Value) -> Option<&str>| {
        let rows = row[list].as_array().into_iter().flatten();
        rows.filter_map(name)
            .filter(|name| !name.trim().is_empty())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut artist = names("artistNames", Value::as_str);
    if artist.is_empty() {
        artist = names("artists", |artist| {
            artist["displayName"]
                .as_str()
                .or_else(|| artist["name"].as_str())
        });
    }
    if artist.is_empty() {
        return None;
    }
    // Milliseconds, though older answers gave seconds.
    let duration = number(&row["duration"]).map(|d| if d > 10_000.0 { d / 1000.0 } else { d });
    Some(Candidate {
        id: plain_id(&row["trackId"]).or_else(|| plain_id(&row["id"]))?,
        title: row["title"].as_str()?.to_owned(),
        artist,
        duration,
        explicit: row["explicit"].as_bool(),
    })
}

/// Only plain IDs, as one goes into a path; Monochrome's own start "x:".
fn plain_id(value: &Value) -> Option<String> {
    let id = match value {
        Value::String(id) => id.clone(),
        Value::Number(id) => id.as_i64()?.to_string(),
        _ => return None,
    };
    let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':');
    ((1..=64).contains(&id.len()) && id.bytes().all(plain)).then_some(id)
}

/// The same recording or none: the same title to its last bracket and dash, a
/// shared artist, within 3 s and marked as explicit as the song is; the
/// nearest length of those.
fn pick<'a>(track: &Track, rows: &'a [Candidate]) -> Option<&'a str> {
    let length = f64::from(track.duration?);
    let same: Vec<&Candidate> = rows
        .iter()
        .filter(|row| {
            matching::same_whole_title(&track.title, &row.title)
                && matching::same_song(track, &row.title, &row.artist, row.duration)
        })
        .collect();
    // Never another cut: an explicit song takes only rows marked explicit, an
    // unmarked one, perhaps clean, only when every row is marked clean.
    if !track.explicit && same.iter().any(|row| row.explicit != Some(false)) {
        return None;
    }
    same.into_iter()
        .filter(|row| row.explicit == Some(track.explicit))
        .filter_map(|row| Some((row, (row.duration? - length).abs())))
        .min_by(|(_, a), (_, b)| a.total_cmp(b))
        .map(|(row, _)| row.id.as_str())
}

/// The stream's address, resolved against the API and held to the public-host
/// rule, and when its link runs out, trusted no further than a YouTube stream
/// is kept; one ending within minutes is no use.
fn link(answer: &[u8], now: SystemTime) -> Result<(Url, Option<SystemTime>), Outcome> {
    const SOON: Duration = Duration::from_secs(3 * 60);
    const LONGEST: Duration = Duration::from_secs(3 * 60 * 60);
    let json: Value = serde_json::from_slice(answer).map_err(|_| Outcome::Unreadable)?;
    let base = Url::parse(&format!("https://{HOST}/")).map_err(|_| Outcome::Unreadable)?;
    let url = json["url"]
        .as_str()
        .filter(|url| (1..=MAX_URL).contains(&url.len()))
        .and_then(|url| base.join(url).ok())
        .ok_or(Outcome::Unreadable)?;
    if !http::is_lossless_stream(&url) {
        return Err(Outcome::HostNotAllowed);
    }
    let Some(ends) = number(&json["exp"]) else {
        return Ok((url, None));
    };
    let latest = now + LONGEST;
    let expiry = if ends >= unix_secs(latest) as f64 {
        latest
    } else {
        UNIX_EPOCH + Duration::from_secs(ends as u64)
    };
    if expiry < now + SOON {
        return Err(Outcome::Expired);
    }
    Ok((url, Some(expiry)))
}

/// What a FLAC's STREAMINFO, its first block, says of the file.
#[derive(Debug, PartialEq)]
struct Head {
    rate: u32,
    channels: u32,
    bits: u32,
    samples: u64,
}

impl Head {
    /// Refused as the engine's FLAC reader would, so nothing more is fetched.
    fn read(bytes: &[u8]) -> Result<Self, Outcome> {
        let bytes = bytes
            .first_chunk::<HEAD_LENGTH>()
            .filter(|b| b.starts_with(b"fLaC") && b[4] & 0x7f == 0 && b[5..8] == [0, 0, 34])
            .ok_or(Outcome::NotFlac)?;
        let whole = |range: std::ops::Range<usize>| {
            bytes[range]
                .iter()
                .fold(0_u32, |n, &byte| (n << 8) | u32::from(byte))
        };
        let (min_block, max_block) = (whole(8..10), whole(10..12));
        let max_frame = whole(15..18);
        let head = Self {
            rate: whole(18..21) >> 4,
            channels: u32::from((bytes[20] >> 1) & 0x07) + 1,
            bits: ((whole(20..22) >> 4) & 0x1f) + 1,
            samples: (u64::from(bytes[21] & 0x0f) << 32) | u64::from(whole(22..26)),
        };
        let playable = (8_000..=192_000).contains(&head.rate)
            && head.channels <= 2
            && matches!(head.bits, 16 | 20 | 24)
            && head.samples > 0
            && (16..=32_768).contains(&max_block)
            && (16..=max_block).contains(&min_block)
            && max_frame <= 0xffff;
        playable.then_some(head).ok_or(Outcome::Unsupported)
    }

    fn seconds(&self) -> f64 {
        self.samples as f64 / f64::from(self.rate)
    }

    /// A FLAC is never much over the PCM it decodes to, nor music far under,
    /// and art takes a few MB at most.
    fn fits(&self, total: u64) -> bool {
        let pcm = self.samples * u64::from(self.channels * self.bits) / 8;
        total >= pcm / 10 && total <= pcm + pcm / 50 + (8 << 20)
    }
}

/// The file's whole length, from exactly the slice asked of its first bytes.
fn whole_length(content_range: Option<&str>) -> Option<u64> {
    let total = content_range?
        .strip_prefix("bytes 0-")?
        .strip_prefix(&(HEAD_LENGTH - 1).to_string())?
        .strip_prefix('/')?;
    if !total.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let total = total.parse().ok()?;
    (HEAD_LENGTH as u64 + 1..=MAX_LENGTH)
        .contains(&total)
        .then_some(total)
}

/// The engine reads by range, so only a 206 with its length will play; a miss
/// for a file that isn't FLAC, one the engine couldn't play, one of another
/// recording's length or whose size doesn't fit it.
async fn probe(url: Url, expiry: Option<SystemTime>, duration: f64) -> Result<Found, Stop> {
    if !allowed() {
        return Err(Stop(None));
    }
    let response = http::lossless_client()
        .get(url.clone())
        .header(RANGE, format!("bytes=0-{}", HEAD_LENGTH - 1))
        .header(ACCEPT_ENCODING, "identity")
        .send()
        .await
        .map_err(|e| {
            if http::is_not_public(&e) {
                Outcome::NotPublic
            } else {
                Outcome::AudioUnreachable
            }
        })?;
    if !http::came_from_public(&response) {
        return Err(Outcome::NotPublic.into());
    }
    match response.status() {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            return Err(Outcome::AudioRefused.into());
        }
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => {
            return Err(Outcome::RateLimited.into());
        }
        status if status.is_redirection() => return Err(Outcome::HostNotAllowed.into()),
        status if !status.is_success() => return Err(Outcome::Unreadable.into()),
        _ => {}
    }
    let header = |name: HeaderName| response.headers().get(name)?.to_str().ok();
    // An encoded body's bytes aren't the file's, so its ranges wouldn't line up.
    let encoded = response.headers().contains_key(CONTENT_ENCODING)
        && header(CONTENT_ENCODING).is_none_or(|e| !e.eq_ignore_ascii_case("identity"));
    let content_length = whole_length(header(CONTENT_RANGE))
        .filter(|_| response.status() == StatusCode::PARTIAL_CONTENT && !encoded)
        .ok_or(Outcome::NoRanges)?;
    let bytes = http::body(response, HEAD_LENGTH)
        .await
        .map_err(|_| Outcome::AudioUnreachable)?;
    let head = Head::read(&bytes)?;
    if (head.seconds() - duration).abs() > 3.0 {
        return Err(Outcome::OtherLength.into());
    }
    if !head.fits(content_length) {
        return Err(Outcome::WrongSize.into());
    }
    Ok(Found {
        url: url.into(),
        content_length,
        head: bytes.into(),
        expiry,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::ArtistRef;

    /// Monochrome's answer as its own client reads it, trimmed to the fields read.
    const SEARCH: &str = r#"{"tracks":[
        {"playable":false,"trackId":"1","title":"Eastside","artistNames":["benny blanco"],"duration":173000},
        {"playable":true,"trackId":"x:CvYk8qA7Rg9ctaeBzs08OVABQSVc_lIoufUEI_Dg3Xg","title":"Eastside","artistNames":["benny blanco","Halsey","Khalid"],"duration":173000,"explicit":false},
        {"trackId":86474019,"title":"Eastside","artistNames":["benny blanco"],"duration":173000,"explicit":true},
        {"id":"99","title":"Eastside (Live)","artists":[{"displayName":"benny blanco"},{"name":"Halsey"}],"duration":190},
        {"trackId":"../x","title":"Eastside","artistNames":["benny blanco"],"duration":173000},
        {"trackId":"7","title":"Eastside","artistNames":[" "],"duration":173000}
    ]}"#;
    const EASTSIDE: &str = "x:CvYk8qA7Rg9ctaeBzs08OVABQSVc_lIoufUEI_Dg3Xg";

    fn track(title: &str, duration: Option<u32>, explicit: bool) -> Track {
        let artist = |name: &str| ArtistRef {
            id: None,
            name: name.into(),
        };
        Track {
            id: "v".into(),
            title: title.into(),
            artists: vec![artist("benny blanco"), artist("Halsey")],
            duration,
            explicit,
            ..Track::default()
        }
    }

    fn row(id: &str, title: &str, duration: f64, explicit: Option<bool>) -> Candidate {
        Candidate {
            id: id.into(),
            title: title.into(),
            artist: "benny blanco".into(),
            duration: Some(duration),
            explicit,
        }
    }

    fn rows(answer: &str) -> Vec<Candidate> {
        candidates(Some(answer.as_bytes())).unwrap()
    }

    #[test]
    fn reads_search_rows() {
        let rows = rows(SEARCH);
        let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(
            ids,
            [EASTSIDE, "86474019", "99"],
            "unplayable, path-like and artistless rows dropped"
        );
        assert_eq!(rows[0].artist, "benny blanco, Halsey, Khalid");
        assert_eq!(rows[0].duration, Some(173.0), "milliseconds");
        assert_eq!(
            rows[2].duration,
            Some(190.0),
            "seconds from an older answer"
        );
        assert_eq!(
            rows[2].artist, "benny blanco, Halsey",
            "either artist shape"
        );
        assert!(candidates(Some(br#"{"tracks":[]}"#)).unwrap().is_empty());
        for odd in [None, Some("<html>"), Some(r#"{"error":"busy"}"#)] {
            let answer = candidates(odd.map(str::as_bytes));
            assert_eq!(answer.err(), Some(Outcome::Unreadable), "no miss");
        }
    }

    #[test]
    fn matches_only_the_same_recording() {
        let rows = rows(SEARCH);
        let plain = track("Eastside", Some(174), false);
        let explicit = track("Eastside", Some(174), true);
        assert_eq!(pick(&plain, &rows), None, "rows that disagree give none");
        assert_eq!(pick(&explicit, &rows), Some("86474019"));
        let clean = || row("clean", "Eastside", 173.0, Some(false));
        let unsaid = || row("unsaid", "Eastside", 173.0, None);
        assert_eq!(pick(&plain, &[clean()]), Some("clean"));
        assert_eq!(pick(&plain, &[clean(), unsaid()]), None, "unsaid disagrees");
        assert_eq!(pick(&plain, &[unsaid()]), None);
        assert_eq!(pick(&explicit, &[unsaid()]), None);
        let marked = [row("e", "Eastside", 173.0, Some(true))];
        assert_eq!(
            pick(&plain, &marked),
            None,
            "never explicit for an unmarked song"
        );
        let live = track("Eastside (Live)", Some(190), true);
        assert_eq!(pick(&live, &rows), None, "unsaid isn't taken as explicit");
        let row_live = [row("live", "Eastside (Live)", 190.0, Some(true))];
        assert_eq!(pick(&live, &row_live), Some("live"));
        let other = |title, duration| pick(&track(title, duration, true), &rows);
        assert_eq!(other("Eastside", Some(180)), None, "another length");
        assert_eq!(other("Eastside", None), None, "no length, no match");
        assert_eq!(other("Westside", Some(174)), None);
    }

    #[test]
    fn takes_the_whole_version_and_the_nearest_length() {
        let rows = [
            row("club", "Eastside (Club Mix)", 174.0, Some(false)),
            row("far", "Eastside", 176.5, Some(false)),
            row("near", "Eastside", 174.5, Some(false)),
            row("remaster", "Eastside - 2021 Remaster", 174.0, Some(false)),
        ];
        let picked = |title| pick(&track(title, Some(174), false), &rows);
        assert_eq!(picked("Eastside"), Some("near"));
        assert_eq!(picked("Eastside (Radio Edit)"), None, "another mix");
        assert_eq!(picked("Eastside (Club Mix)"), Some("club"));
        assert_eq!(picked("Eastside (Remastered)"), None, "another remaster");
        let same = matching::same_whole_title;
        assert!(!same("Señorita ft. Lizzo - Acoustic", "Señorita"));
        assert!(same("Señorita feat. Lizzo", "Señorita"), "the credit alone");
    }

    struct Info {
        rate: u32,
        channels: u8,
        bits: u8,
        samples: u64,
        block: u8,
        min_block: u16,
        max_block: u16,
        max_frame: u32,
    }

    /// 174 s of CD audio.
    const CD: Info = Info {
        rate: 44_100,
        channels: 2,
        bits: 16,
        samples: 7_673_400,
        block: 0x80,
        min_block: 4_096,
        max_block: 4_096,
        max_frame: 14_000,
    };

    fn flac(info: Info) -> Vec<u8> {
        let mut bytes = b"fLaC".to_vec();
        bytes.extend([info.block, 0, 0, 34]);
        bytes.extend(info.min_block.to_be_bytes());
        bytes.extend(info.max_block.to_be_bytes());
        bytes.extend([0; 3]);
        bytes.extend(&info.max_frame.to_be_bytes()[1..]);
        let packed = (u64::from(info.rate) << 44)
            | (u64::from(info.channels - 1) << 41)
            | (u64::from(info.bits - 1) << 36)
            | info.samples;
        bytes.extend(packed.to_be_bytes());
        bytes.extend([0; 16]);
        bytes
    }

    #[test]
    fn reads_stream_info_as_the_engine_would() {
        let read = |info| Head::read(&flac(info));
        let cd = read(CD).unwrap();
        assert_eq!((cd.rate, cd.channels, cd.bits), (44_100, 2, 16));
        assert_eq!((cd.samples, cd.seconds()), (7_673_400, 174.0));
        let long = read(Info {
            rate: 96_000,
            bits: 24,
            samples: 1 << 33,
            ..CD
        });
        assert_eq!(long.unwrap().samples, 1 << 33, "the top bits");
        let mono = read(Info {
            rate: 192_000,
            channels: 1,
            bits: 20,
            ..CD
        });
        assert_eq!(mono.unwrap().bits, 20);
        for (info, why) in [
            (
                Info {
                    rate: 192_001,
                    ..CD
                },
                "above 192 kHz",
            ),
            (Info { rate: 7_999, ..CD }, "below 8 kHz"),
            (Info { rate: 0, ..CD }, "no rate"),
            (Info { samples: 0, ..CD }, "length unknown"),
            (Info { channels: 6, ..CD }, "surround"),
            (Info { bits: 8, ..CD }, "8-bit"),
            (Info { bits: 32, ..CD }, "32-bit"),
            (
                Info {
                    max_block: 65_535,
                    ..CD
                },
                "a block too long",
            ),
            (
                Info {
                    min_block: 8,
                    max_block: 8,
                    ..CD
                },
                "blocks too short",
            ),
            (
                Info {
                    min_block: 4_608,
                    ..CD
                },
                "shortest over longest",
            ),
            (Info { min_block: 8, ..CD }, "a block too short"),
            (
                Info {
                    max_frame: 70_000,
                    ..CD
                },
                "a frame too long",
            ),
        ] {
            assert_eq!(read(info), Err(Outcome::Unsupported), "{why}");
        }
        let not_flac = |bytes: &[u8]| assert_eq!(Head::read(bytes), Err(Outcome::NotFlac));
        not_flac(&flac(Info { block: 4, ..CD }));
        not_flac(&flac(CD)[..41]);
        not_flac(&[b"ID3".as_slice(), &flac(CD)].concat());
        not_flac(&[b"OggS".as_slice(), &flac(CD)[4..]].concat());

        // 174 s of CD audio is 30_693_600 bytes as PCM.
        assert!(cd.fits(18_000_000) && cd.fits(30_693_600 + (8 << 20)));
        assert!(
            cd.fits(3_069_360) && !cd.fits(3_069_359),
            "a tenth at least"
        );
        assert!(!cd.fits(30_693_600 + 613_872 + (8 << 20) + 1));
        assert!(!cd.fits(4_000_000_000));
    }

    #[test]
    fn resolves_the_audio_against_the_api() {
        let at = |secs| UNIX_EPOCH + Duration::from_secs(secs);
        let now = at(1_800_000_000);
        let read = |url: &str, exp: &str| {
            let answer = format!(r#"{{"url":"{url}","quality":"lossless","exp":{exp}}}"#);
            link(answer.as_bytes(), now).map(|(url, expiry)| (url.to_string(), expiry))
        };
        let expiry = |exp| read("/a", exp).map(|(_, expiry)| expiry);
        assert_eq!(expiry("1800000300"), Ok(Some(at(1_800_000_300))));
        assert_eq!(expiry("1800000180"), Ok(Some(at(1_800_000_180))));
        assert_eq!(expiry("1800000170"), Err(Outcome::Expired), "too soon");
        assert_eq!(expiry("1"), Err(Outcome::Expired), "already past");
        assert_eq!(expiry("-1"), Err(Outcome::Expired));
        let three_hours = Ok(Some(at(1_800_010_800)));
        assert_eq!(expiry("1800000300000"), three_hours, "no further");
        for odd in ["null", "\"soon\"", "\"nan\"", "\"inf\""] {
            assert_eq!(expiry(odd), Ok(None), "{odd}");
        }
        let url = |url| read(url, "null").map(|(url, _)| url);
        assert_eq!(
            url("/v2/stream/abc?t=1").unwrap(),
            "https://conductor.monochrome.st/v2/stream/abc?t=1"
        );
        let stored = "https://a.r2.cloudflarestorage.com/a.flac";
        assert_eq!(url(stored).unwrap(), stored);
        assert_eq!(url("//127.0.0.1/a.flac"), Err(Outcome::HostNotAllowed));
        assert_eq!(
            url("https://localhost/a.flac"),
            Err(Outcome::HostNotAllowed)
        );
        assert_eq!(url(""), Err(Outcome::Unreadable));
    }

    /// One test, as notes, misses and rests are shared by the whole run.
    #[test]
    fn tells_what_went_wrong() {
        let _notes = NOTES_IN_TEST.blocking_lock();
        let long_rest = || resting().is_some_and(|left| left > Duration::from_secs(29 * 60));
        reset();
        note(Outcome::OtherLength, "miss", true);
        note(Outcome::Resting, "miss", true);
        note(Outcome::Guess, "miss", true);
        assert_eq!(
            outcome("miss"),
            Some(Outcome::OtherLength),
            "outlasts notes"
        );
        note(Outcome::WrongSize, "miss", true);
        assert_eq!(outcome("miss"), Some(Outcome::WrongSize));
        assert!(note(Outcome::Lossless, "miss", true), "a copy isn't played");
        assert!(
            note(Outcome::Expired, "miss", true),
            "nor a month cut short"
        );
        assert!(misses("miss"));
        assert_eq!(outcome("miss"), Some(Outcome::WrongSize));
        assert!(!note(Outcome::Expired, "short", true));
        assert!(!note(Outcome::FailedToPlay, "short", true), "a longer miss");
        assert_eq!(outcome("short"), Some(Outcome::FailedToPlay));

        played_through();
        for id in ["cut-1", "cut-2", "cut-1"] {
            note(Outcome::CutOff, id, true);
        }
        assert_eq!(resting(), None, "a miss kept isn't counted again");
        note(Outcome::CutOff, "cut-3", true);
        assert!(
            resting().is_some() && !long_rest(),
            "three in a row rest it"
        );
        for id in ["cut-4", "cut-5", "cut-6"] {
            note(Outcome::CutOff, id, true);
        }
        assert!(long_rest(), "a second streak rests far longer");
        note(Outcome::Unreachable, "down", true);
        assert!(long_rest(), "a short rest never cuts a long one");

        reset();
        assert!(
            !misses("miss") && resting().is_none(),
            "nothing from before"
        );
        note(Outcome::WrongSize, "kept", true);
        assert!(note(Outcome::AudioUnreachable, "kept", true));
        assert!(resting().is_some(), "a kept miss still rests the host");

        reset();
        for id in ["seek-1", "seek-2", "seek-3"] {
            note(Outcome::CutOff, id, false);
        }
        assert_eq!(resting(), None, "the user's own seeks count for nothing");
        assert!(!note(Outcome::Late, "late", true));
        assert_eq!(resting(), None, "given up at the grace rests nothing");
        assert_eq!(outcome("late"), Some(Outcome::Late));

        for slow in [true, true, false, true, true] {
            count_slow(slow);
        }
        assert_eq!(resting(), None, "a quick one starts the streak again");
        count_slow(true);
        assert!(resting().is_some());
        reset();
    }

    #[test]
    fn reads_the_length_from_the_first_slice() {
        let length = |range| whole_length(Some(range));
        assert_eq!(length("bytes 0-41/31457280"), Some(31_457_280));
        assert_eq!(length("bytes 0-41/1073741824"), Some(1 << 30));
        for refused in [
            "bytes 0-41/*",
            "bytes 42-83/31457280",
            "bytes 0-41/40",
            "bytes 0-99/31457280",
            "bytes 0-41/31457280x",
            "bytes 0-41/+31457280",
            "bytes 0-41/1073741825",
            "bytes 0-41/",
        ] {
            assert_eq!(length(refused), None, "{refused}");
        }
        assert_eq!(whole_length(None), None);
    }

    #[test]
    fn reads_the_session() {
        let now = UNIX_EPOCH + Duration::from_secs(1_000_000);
        let read = |answer: &str| read_session(answer.as_bytes(), now);
        let expiry = |expires: &str| {
            read(&format!(r#"{{"session":"abc","expires":{expires}}}"#)).map(|pass| pass.expiry)
        };
        assert_eq!(expiry("1003600"), Some(1_003_600));
        assert_eq!(expiry("1604800"), Some(1_604_800));
        assert_eq!(expiry("1e15"), Some(1_000_000 + 30 * 24 * 60 * 60));
        assert_eq!(expiry("1000601"), Some(1_000_601));
        assert_eq!(expiry("1000600"), None, "about to lapse");
        assert_eq!(expiry("1"), None, "lapsed");
        assert_eq!(expiry("\"nan\""), Some(1_002_400), "no sane expiry");
        let none = read(r#"{"session":""}"#).unwrap();
        assert!(none.token.is_empty(), "none needed");
        assert_eq!(none.expiry, 1_002_400, "asked again later");
        assert_eq!(read(r#"{"error":"bad token"}"#), None);
        let long = "a".repeat(MAX_SESSION + 1);
        assert_eq!(read(&format!(r#"{{"session":"{long}"}}"#)), None);
    }

    /// Lossless is off unless turned on, which no test does.
    #[tokio::test]
    async fn asks_nothing_while_off() {
        let song = track("Eastside", Some(174), false);
        assert_eq!(stream(&song).await, None);
        assert!(matches!(look_up(&song).await, Err(Stop(None))));
        let request = http::lossless_client().get("https://conductor.monochrome.st/session");
        assert!(matches!(send(request).await, Err(Stop(None))));
    }
}
