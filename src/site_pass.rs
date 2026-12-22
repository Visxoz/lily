//! A pass a site gives only for Cloudflare's check in a browser, which
//! `crate::pass_check` runs: when to use it, renew it and leave the check be.

use std::{
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

/// Used until this long before it lapses.
const USE_UNTIL: u64 = 60;
/// After a check that didn't pass, or a pass refused at once, so a failing
/// check isn't run song after song.
const BACK_OFF: Duration = Duration::from_secs(15 * 60);
/// The most times failures in a row double it, so to four hours.
const MAX_DOUBLINGS: u32 = 4;
/// After a token's exchange that couldn't reach the site.
const UNREACHABLE_BACK_OFF: Duration = Duration::from_secs(30);

/// How one site's pass is renewed.
pub struct Rules {
    /// Where the pass is spent; no check runs while it's held as busy.
    pub host: &'static str,
    /// So a check that never reports back can't keep songs waiting.
    pub renewal_limit: Duration,
    /// Renewed no earlier than this before it lapses, should each check want
    /// a click; otherwise in the last tenth of its life.
    pub renew_within: Option<Duration>,
    /// The least between a check that passed and the next, so a site refusing
    /// each pass can't run checks back to back.
    pub check_gap: Duration,
    /// Doubles the wait for passes refused at once, however many land between,
    /// rather than for any failures since the last pass.
    pub counts_refusals: bool,
}

/// Why a check didn't pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckFailure {
    /// Cloudflare's box never showed, so it neither passed nor asked.
    NoBox,
    /// A box showed at a size Cloudflare's never has.
    OddBox,
    /// A box on the card stopped looking like Cloudflare's.
    RefusedBox,
    PageFailed,
    TimedOut,
}

/// Why there's no pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Miss {
    /// One is on its way, or none was asked for yet.
    #[default]
    Checking,
    /// The box wanted a click it couldn't have.
    NeedsTap,
    /// The user put the check off, which holds until `forget`.
    Declined,
    /// The site turned the token or its own pass down.
    Refused,
    Unreachable,
    Failed(CheckFailure),
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct Pass {
    /// May be empty, for a site saying none is needed for now.
    pub token: String,
    /// Seconds since the epoch, by the site's clock.
    pub issued: u64,
    pub expiry: u64,
}

impl Pass {
    fn usable_at(&self, at: u64) -> bool {
        self.expiry > at.saturating_add(USE_UNTIL)
    }

    /// Its life and what's left of it at `now`, for a pass read from disk.
    fn left(&self, now: u64) -> (u64, u64) {
        (
            self.expiry.saturating_sub(self.issued),
            self.expiry.saturating_sub(now),
        )
    }
}

type Checker = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct State {
    pass: Option<Pass>,
    /// When this run got the pass, by its own clock, which the site's needn't match.
    got_at: Option<Instant>,
    retry_after: Option<Instant>,
    failures: u32,
    /// Exchanges in a row that didn't reach the site.
    unreached: u32,
    last_miss: Miss,
    renewal_deadline: Option<Instant>,
    missed_until: Option<Instant>,
    /// Bumped by `forget`, so what began before it stores nothing after.
    epoch: u64,
}

impl State {
    fn back_off(&mut self, now: Instant) {
        let wait = BACK_OFF * 2u32.pow(self.failures.min(MAX_DOUBLINGS));
        self.retry_after = Some(now + wait);
        self.failures = self.failures.saturating_add(1);
    }

    fn usable_token(&self, epoch: u64, mono: Instant) -> Option<String> {
        self.usable(epoch, mono)
            .then(|| self.pass.as_ref().map(|pass| pass.token.clone()))
            .flatten()
    }

    fn can_retry(&self, now: Instant) -> bool {
        self.last_miss != Miss::Declined && self.retry_after.is_none_or(|after| now >= after)
    }

    /// The pass's life and how long this run has held it, in seconds, timed
    /// by this run's clock so a skewed PC clock can't spoil it.
    fn held_for(&self, pass: &Pass, mono: Instant) -> Option<(u64, u64)> {
        let at = self.got_at?;
        let held = mono.saturating_duration_since(at).as_secs();
        Some((pass.expiry.saturating_sub(pass.issued), held))
    }

    fn usable(&self, epoch: u64, mono: Instant) -> bool {
        self.pass
            .as_ref()
            .is_some_and(|pass| match self.held_for(pass, mono) {
                Some((life, held)) => life.saturating_sub(held) > USE_UNTIL,
                None => pass.usable_at(epoch),
            })
    }

    /// Into the last tenth of the pass's life, or `within` of its end if
    /// that's later, so a check renews it in time.
    fn renews_early(&self, epoch: u64, mono: Instant, within: Option<Duration>) -> bool {
        self.pass.as_ref().is_some_and(|pass| {
            let (life, left) = match self.held_for(pass, mono) {
                Some((life, held)) => (life, life.saturating_sub(held)),
                None => pass.left(epoch),
            };
            u128::from(left) * 10 < u128::from(life)
                && within.is_none_or(|within| left < within.as_secs())
        })
    }

    fn active_deadline(&self, now: Instant) -> Option<Instant> {
        self.renewal_deadline.filter(|&deadline| now < deadline)
    }

    /// Only while a renewal runs, so a backed-off check doesn't loop refetches.
    fn note_miss(&mut self, now: Instant) {
        if let Some(deadline) = self.active_deadline(now) {
            self.missed_until = Some(deadline);
        }
    }

    fn finish_renewal(&mut self, now: Instant) {
        self.renewal_deadline = None;
        if let Some(until) = self.missed_until.as_mut() {
            *until = (*until).min(now);
        }
    }
}

pub struct SitePass {
    rules: Rules,
    state: Mutex<State>,
    checker: Mutex<Option<Checker>>,
    renewal_seq: watch::Sender<u64>,
}

impl SitePass {
    pub fn new(rules: Rules, pass: Option<Pass>) -> Self {
        Self {
            rules,
            state: Mutex::new(State {
                pass,
                ..State::default()
            }),
            checker: Mutex::new(None),
            renewal_seq: watch::channel(0).0,
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn checker(&self) -> MutexGuard<'_, Option<Checker>> {
        self.checker.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `trigger` asks the UI thread to run the check.
    pub fn set_checker(&self, trigger: impl Fn() + Send + Sync + 'static) {
        *self.checker() = Some(Arc::new(trigger));
    }

    /// The checker to call once the lock is dropped, with the renewal reserved.
    fn start_renewal(&self, state: &mut State, now: Instant) -> Option<Checker> {
        if state.active_deadline(now).is_some()
            || !state.can_retry(now)
            || crate::http::held(self.rules.host)
        {
            return None;
        }
        let trigger = self.checker().clone()?;
        state.renewal_deadline = Some(now + self.rules.renewal_limit);
        Some(trigger)
    }

    pub fn has_pass(&self) -> bool {
        self.state().usable(now(), Instant::now())
    }

    /// Whether the check should run now: the pass is missing or due, no check
    /// failed lately or was put off, and the site isn't held as busy.
    pub fn wants_check(&self) -> bool {
        let state = self.state();
        let (epoch, mono) = (now(), Instant::now());
        (!state.usable(epoch, mono) || state.renews_early(epoch, mono, self.rules.renew_within))
            && state.can_retry(mono)
            && !crate::http::held(self.rules.host)
    }

    /// A check the UI started, which songs wait on briefly.
    pub fn begin_renewal(&self) {
        self.state().renewal_deadline = Some(Instant::now() + self.rules.renewal_limit);
    }

    fn finish_renewal(&self, state: &mut State, now: Instant) {
        state.finish_renewal(now);
        self.renewal_seq
            .send_modify(|seq| *seq = seq.wrapping_add(1));
    }

    /// A check that didn't pass, or a token the site gave nothing for.
    pub fn check_failed(&self, miss: Miss) {
        let mut state = self.state();
        let mono = Instant::now();
        if self.rules.counts_refusals {
            state.retry_after = Some(mono + BACK_OFF);
        } else {
            state.back_off(mono);
        }
        state.last_miss = miss;
        self.finish_renewal(&mut state, mono);
    }

    /// A token whose exchange never reached the site, which soon runs again.
    pub fn check_unreached(&self) {
        let mut state = self.state();
        let mono = Instant::now();
        state.unreached = state.unreached.saturating_add(1);
        let wait = if state.unreached > 1 {
            UNREACHABLE_BACK_OFF.max(self.rules.check_gap)
        } else {
            UNREACHABLE_BACK_OFF
        };
        state.retry_after = Some(mono + wait);
        state.last_miss = Miss::Unreachable;
        self.finish_renewal(&mut state, mono);
    }

    /// A check dropped unfinished, which waits on nothing before the next.
    pub fn check_skipped(&self) {
        let mut state = self.state();
        if state.last_miss != Miss::Declined {
            state.last_miss = Miss::Checking;
        }
        self.finish_renewal(&mut state, Instant::now());
    }

    /// Takes a new pass into use: whether songs went without one until now.
    pub fn store(&self, pass: Pass) -> bool {
        let epoch = self.epoch();
        self.store_since(epoch, pass).unwrap_or_default()
    }

    /// `store`, or `None` with the pass dropped if forgotten since `epoch`.
    pub fn store_since(&self, epoch: u64, pass: Pass) -> Option<bool> {
        let mut state = self.state();
        if state.epoch != epoch {
            return None;
        }
        let mono = Instant::now();
        let went_without = !state.usable(now(), mono);
        state.pass = Some(pass);
        state.got_at = Some(mono);
        state.retry_after = Some(mono + self.rules.check_gap);
        state.unreached = 0;
        state.last_miss = Miss::Checking;
        if !self.rules.counts_refusals {
            state.failures = 0;
        }
        self.finish_renewal(&mut state, mono);
        Some(went_without)
    }

    pub fn epoch(&self) -> u64 {
        self.state().epoch
    }

    /// Whether `token` was the pass, now dropped, as sites refuse it once the
    /// PC's address changes.
    pub fn refused(&self, token: &str) -> bool {
        let mut state = self.state();
        if state.pass.take_if(|pass| pass.token == token).is_none() {
            return false;
        }
        let mono = Instant::now();
        if state
            .got_at
            .take()
            .is_some_and(|at| mono.saturating_duration_since(at) < Duration::from_secs(60))
        {
            state.back_off(mono);
        } else if self.rules.counts_refusals {
            state.failures = 0;
        }
        // Says why nothing runs, never undoing a check put off.
        if !state.can_retry(mono) && state.last_miss != Miss::Declined {
            state.last_miss = Miss::Refused;
        }
        state.note_miss(mono);
        true
    }

    /// Why there's no pass.
    pub fn miss(&self) -> Miss {
        let state = self.state();
        match state.active_deadline(Instant::now()) {
            Some(_) => Miss::Checking,
            None => state.last_miss,
        }
    }

    /// Drops the pass and all it remembers, as when its feature goes off, and
    /// wakes what waits; a renewal under way can't store one after.
    pub fn forget(&self) {
        let mut state = self.state();
        *state = State {
            epoch: state.epoch.wrapping_add(1),
            ..State::default()
        };
        self.finish_renewal(&mut state, Instant::now());
    }

    /// Whether a song fetched from `start` went without a pass while one was
    /// on its way.
    pub fn missed_since(&self, start: Instant) -> bool {
        self.state().missed_until.is_some_and(|until| until > start)
    }

    /// A usable pass, else one an in-flight renewal brings within `limit`;
    /// `renew` starts a renewal itself when due.
    pub async fn within(&self, limit: Duration, renew: bool) -> Option<String> {
        let (token, trigger, rx) = {
            let mut state = self.state();
            let epoch = now();
            let mono = Instant::now();
            let token = state.usable_token(epoch, mono);
            let due =
                token.is_none() || state.renews_early(epoch, mono, self.rules.renew_within);
            let trigger = (renew && due)
                .then(|| self.start_renewal(&mut state, mono))
                .flatten();
            let rx = (token.is_none() && state.active_deadline(mono).is_some())
                .then(|| self.renewal_seq.subscribe());
            (token, trigger, rx)
        };
        if let Some(trigger) = trigger {
            trigger();
        }
        if let Some(token) = token {
            return Some(token);
        }
        let mut rx = rx?;
        let wait_until = Instant::now().checked_add(limit);
        loop {
            let remaining = {
                let mut state = self.state();
                let mono = Instant::now();
                if let Some(token) = state.usable_token(now(), mono) {
                    return Some(token);
                }
                let deadline = state.active_deadline(mono)?;
                let end = wait_until.map_or(deadline, |until| until.min(deadline));
                match end.checked_duration_since(mono) {
                    Some(rem) if !rem.is_zero() => rem,
                    _ => {
                        state.note_miss(mono);
                        return None;
                    }
                }
            };
            match tokio::time::timeout(remaining, rx.changed()).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) | Err(_) => {
                    let mut state = self.state();
                    let mono = Instant::now();
                    if let Some(token) = state.usable_token(now(), mono) {
                        return Some(token);
                    }
                    state.note_miss(mono);
                    return None;
                }
            }
        }
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::sync::Notify;

    use super::*;

    fn make_pass(token: &str, issued: u64, expiry: u64) -> Pass {
        Pass {
            token: token.to_owned(),
            issued,
            expiry,
        }
    }

    /// A pass that lives a day and renews in its last tenth.
    fn lyrics(pass: Option<Pass>) -> SitePass {
        let rules = Rules {
            host: "lyrics.invalid",
            renewal_limit: Duration::from_secs(60),
            renew_within: None,
            check_gap: Duration::ZERO,
            counts_refusals: false,
        };
        SitePass::new(rules, pass)
    }

    /// A pass whose every check may want a click.
    fn clicked(pass: Option<Pass>) -> SitePass {
        let rules = Rules {
            host: "lossless.invalid",
            renewal_limit: Duration::from_secs(180),
            renew_within: Some(Duration::from_secs(60 * 60)),
            check_gap: Duration::from_secs(10 * 60),
            counts_refusals: true,
        };
        SitePass::new(rules, pass)
    }

    fn waits(pass: &SitePass) -> Duration {
        let after = pass.state().retry_after.expect("backed off");
        after.saturating_duration_since(Instant::now())
    }

    fn about(wait: Duration, minutes: u64) -> bool {
        let whole = Duration::from_secs(minutes * 60);
        wait <= whole && wait + Duration::from_secs(5) > whole
    }

    #[test]
    fn renews_in_the_last_tenth_or_hour_if_later() {
        let mono = Instant::now();
        let renews = |pass: SitePass, now: u64| {
            let within = pass.rules.renew_within;
            pass.state().renews_early(now, mono, within)
        };
        let day = |now| renews(lyrics(Some(make_pass("a", 0, 86_400))), now);
        assert!(!day(86_400 - 8_700), "over a tenth left");
        assert!(!day(86_400 - 8_640), "exactly a tenth left");
        assert!(day(86_400 - 8_600), "under a tenth left");
        let hour = |now| renews(clicked(Some(make_pass("a", 0, 864_000))), now);
        assert!(!hour(864_000 - 3_700), "used for all but its last hour");
        assert!(hour(864_000 - 3_500));
        let short = |now| renews(clicked(Some(make_pass("a", 0, 2_400))), now);
        assert!(!short(2_400 - 300), "a tenth of a short one");
        assert!(short(2_400 - 200));
    }

    #[test]
    fn says_why_there_is_no_pass() {
        let pass = clicked(None);
        assert_eq!(pass.miss(), Miss::Checking);
        pass.check_failed(Miss::Failed(CheckFailure::NoBox));
        assert_eq!(pass.miss(), Miss::Failed(CheckFailure::NoBox));
        assert!(!pass.wants_check());
        pass.begin_renewal();
        assert_eq!(pass.miss(), Miss::Checking, "another is under way");
        pass.check_unreached();
        assert_eq!(pass.miss(), Miss::Unreachable);
        assert!(waits(&pass) <= Duration::from_secs(30), "soon tried again");
        pass.check_unreached();
        assert!(about(waits(&pass), 10), "then as rarely as after a pass");
    }

    #[tokio::test]
    async fn a_check_put_off_waits_for_forget() {
        let pass = clicked(None);
        pass.set_checker(|| {});
        pass.check_failed(Miss::Declined);
        pass.state().retry_after = None;
        assert!(!pass.wants_check(), "however long ago");
        pass.check_skipped();
        assert_eq!(pass.within(Duration::from_secs(5), true).await, None);
        assert_eq!(pass.miss(), Miss::Declined);
        pass.forget();
        assert_eq!(pass.miss(), Miss::Checking);
        assert!(pass.wants_check());
    }

    #[test]
    fn passes_refused_at_once_wait_longer_each_time() {
        let pass = clicked(None);
        let fresh = || make_pass("a", now(), now() + 86_400);
        for minutes in [15, 30, 60, 120, 240, 240] {
            pass.store(fresh());
            assert!(pass.refused("a"));
            assert!(about(waits(&pass), minutes), "{minutes}");
            assert_eq!(pass.miss(), Miss::Refused);
        }
        // One that lasted a while clears the count, waiting out the gap alone.
        pass.store(fresh());
        pass.state().got_at = None;
        assert!(pass.refused("a"));
        assert!(about(waits(&pass), 10));
        assert_eq!(pass.miss(), Miss::Refused);
        pass.store(fresh());
        assert!(pass.refused("a"));
        assert!(about(waits(&pass), 15));
        // A check that fails is no refusal, so it never waits longer.
        pass.check_failed(Miss::NeedsTap);
        pass.check_failed(Miss::NeedsTap);
        assert!(about(waits(&pass), 15));
    }

    #[test]
    fn checks_that_fail_wait_longer_until_one_passes() {
        let pass = lyrics(None);
        for minutes in [15, 30, 60, 120, 240, 240] {
            pass.check_failed(Miss::Refused);
            assert!(about(waits(&pass), minutes), "{minutes}");
        }
        pass.store(make_pass("a", now(), now() + 86_400));
        pass.check_failed(Miss::Refused);
        assert!(about(waits(&pass), 15));
    }

    #[tokio::test]
    async fn forgetting_stores_nothing_after_and_wakes_waiters() {
        let pass = Arc::new(clicked(None));
        let epoch = pass.epoch();
        pass.begin_renewal();
        let waiting = Arc::clone(&pass);
        let waiter =
            tokio::spawn(async move { waiting.within(Duration::from_secs(5), false).await });
        while pass.renewal_seq.receiver_count() == 0 {
            tokio::task::yield_now().await;
        }
        let start = Instant::now();
        pass.forget();
        assert_eq!(waiter.await.unwrap(), None);
        assert!(start.elapsed() < Duration::from_secs(2), "woken at once");
        let late = make_pass("late", now(), now() + 86_400);
        assert_eq!(pass.store_since(epoch, late), None);
        assert!(!pass.has_pass());
        assert!(pass.wants_check(), "no back-off is left");
    }

    #[tokio::test]
    async fn pass_within_marks_missed_while_renewing_and_clamps_when_done() {
        let hub = Arc::new(lyrics(None));
        let gate = Arc::new(Notify::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let hub_bg = Arc::clone(&hub);
        let gate_bg = Arc::clone(&gate);
        let calls_bg = Arc::clone(&calls);
        hub.set_checker(move || {
            calls_bg.fetch_add(1, Ordering::Relaxed);
            let hub = Arc::clone(&hub_bg);
            let gate = Arc::clone(&gate_bg);
            tokio::spawn(async move {
                gate.notified().await;
                hub.check_failed(Miss::Refused);
            });
        });

        let start = Instant::now();
        assert!(!hub.missed_since(start));
        assert_eq!(
            hub.within(Duration::from_millis(50), true).await,
            None,
            "waits no longer than asked"
        );
        assert!(hub.missed_since(start), "still renewing");
        gate.notify_one();
        assert_eq!(
            hub.within(Duration::from_secs(5), true).await,
            None,
            "the check failed"
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1, "only triggered once");
        assert!(hub.missed_since(start), "ended after the fetch began");
        assert!(!hub.missed_since(Instant::now()), "fetches after it stand");
        assert!(!hub.wants_check(), "failed check backed off");
    }

    #[tokio::test]
    async fn check_skipped_unblocks_waiters_immediately_without_backoff() {
        let hub = Arc::new(lyrics(None));
        let started = Arc::new(Notify::new());
        let gate = Arc::new(Notify::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let hub_bg = Arc::clone(&hub);
        let started_bg = Arc::clone(&started);
        let gate_bg = Arc::clone(&gate);
        let calls_bg = Arc::clone(&calls);
        hub.set_checker(move || {
            calls_bg.fetch_add(1, Ordering::Relaxed);
            let hub = Arc::clone(&hub_bg);
            let started = Arc::clone(&started_bg);
            let gate = Arc::clone(&gate_bg);
            tokio::spawn(async move {
                started.notify_one();
                gate.notified().await;
                hub.check_skipped();
            });
        });

        let first_start = Instant::now();
        assert_eq!(hub.within(Duration::from_millis(30), true).await, None);
        started.notified().await;
        assert!(hub.missed_since(first_start));

        // a song fetch only waits on the check under way, never starting one
        let wait_start = Instant::now();
        let hub_wait = Arc::clone(&hub);
        let waiter =
            tokio::spawn(async move { hub_wait.within(Duration::from_secs(5), false).await });
        while hub.renewal_seq.receiver_count() == 0 {
            tokio::task::yield_now().await;
        }
        gate.notify_one();
        assert_eq!(waiter.await.unwrap(), None);
        assert!(
            wait_start.elapsed() < Duration::from_secs(2),
            "unblocked promptly instead of timing out"
        );
        assert!(hub.missed_since(first_start));
        assert!(!hub.missed_since(Instant::now()));
        assert!(hub.wants_check(), "skipped check does not back off");
        assert_eq!(hub.within(Duration::from_secs(5), false).await, None);
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        // a second asker can trigger the checker again right away
        let hub_wait = Arc::clone(&hub);
        let waiter =
            tokio::spawn(async move { hub_wait.within(Duration::from_secs(5), true).await });
        started.notified().await;
        gate.notify_one();
        assert_eq!(waiter.await.unwrap(), None);
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn pass_within_returns_stored_pass_and_triggers_early_renewal() {
        // waking on a successful pass store returns the new JWT without marking missed
        let hub = Arc::new(lyrics(None));
        let epoch = now();
        let fresh = make_pass("fresh.jwt.sig", epoch, epoch + 86_400);
        let hub_bg = Arc::clone(&hub);
        hub.set_checker(move || {
            let hub = Arc::clone(&hub_bg);
            let pass = make_pass("fresh.jwt.sig", epoch, epoch + 86_400);
            tokio::spawn(async move {
                assert!(hub.store(pass));
            });
        });
        let start = Instant::now();
        assert_eq!(
            hub.within(Duration::from_secs(5), true).await,
            Some(fresh.token)
        );
        assert!(!hub.missed_since(start));

        // a pass outside its last tenth returns right away and doesn't renew
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_bg = Arc::clone(&calls);
        hub.set_checker(move || {
            calls_bg.fetch_add(1, Ordering::Relaxed);
        });
        assert!(!hub.wants_check());
        assert_eq!(
            hub.within(Duration::from_secs(5), true)
                .await
                .as_deref(),
            Some("fresh.jwt.sig")
        );
        assert_eq!(calls.load(Ordering::Relaxed), 0);

        // a pass got this run is timed by its clock, so a PC clock far ahead can't renew it
        hub.store(make_pass(
            "skewed.jwt.sig",
            epoch.saturating_sub(80_000),
            epoch + 6_400,
        ));
        assert!(!hub.wants_check());
        {
            let mut state = hub.state();
            let got_at = state.got_at.unwrap();
            assert!(state.renews_early(epoch, got_at + Duration::from_secs(77_800), None));
            state.got_at = None;
            assert!(
                state.renews_early(epoch, got_at, None),
                "a pass from disk goes by the PC's clock"
            );
        }
        // nor lapse it, even with the PC's clock a day past its expiry
        hub.store(make_pass(
            "ahead.jwt.sig",
            epoch.saturating_sub(200_000),
            epoch.saturating_sub(113_600),
        ));
        assert!(hub.has_pass());
        assert!(!hub.wants_check());
        {
            let state = hub.state();
            let got_at = state.got_at.unwrap();
            assert!(!state.usable(epoch, got_at + Duration::from_secs(86_340)));
        }

        // a usable pass inside its last tenth returns immediately and kicks off renewal once
        let hub_early = Arc::new(lyrics(Some(make_pass(
            "aging.jwt.sig",
            epoch.saturating_sub(80_000),
            epoch + 6_400,
        ))));
        let early_calls = Arc::new(AtomicUsize::new(0));
        let early_calls_bg = Arc::clone(&early_calls);
        hub_early.set_checker(move || {
            early_calls_bg.fetch_add(1, Ordering::Relaxed);
        });
        assert!(hub_early.wants_check());
        assert_eq!(
            hub_early
                .within(Duration::from_secs(5), true)
                .await
                .as_deref(),
            Some("aging.jwt.sig")
        );
        assert_eq!(
            hub_early
                .within(Duration::from_secs(5), true)
                .await
                .as_deref(),
            Some("aging.jwt.sig")
        );
        assert_eq!(early_calls.load(Ordering::Relaxed), 1);
        // a short pass inside USE_UNTIL still wants a check even with over a tenth left
        let hub_expiring = lyrics(Some(make_pass(
            "short.jwt.sig",
            epoch.saturating_sub(10),
            epoch + 30,
        )));
        assert!(!hub_expiring.has_pass());
        assert!(hub_expiring.wants_check());
    }

    #[test]
    fn refused_pass_wants_a_check_unless_just_issued() {
        let epoch = now();
        let hub = lyrics(Some(make_pass("old.jwt.sig", epoch, epoch + 86_400)));
        assert!(!hub.refused("other.jwt.sig"));
        assert!(hub.refused("old.jwt.sig"));
        assert!(!hub.has_pass());
        assert!(hub.wants_check());

        // a brand-new pass refused at once backs off
        let hub_new = lyrics(None);
        hub_new.store(make_pass("new.jwt.sig", epoch, epoch + 86_400));
        assert!(hub_new.refused("new.jwt.sig"));
        assert!(!hub_new.wants_check());
    }

    #[tokio::test]
    async fn begin_renewal_and_hung_deadline_behave_cleanly() {
        // an external check started via begin_renewal unblocks pass_within when it finishes
        let hub = Arc::new(lyrics(None));
        hub.begin_renewal();
        let hub_bg = Arc::clone(&hub);
        let epoch = now();
        let waiter =
            tokio::spawn(async move { hub_bg.within(Duration::from_secs(5), false).await });
        while hub.renewal_seq.receiver_count() == 0 {
            tokio::task::yield_now().await;
        }
        hub.store(make_pass("direct.jwt.sig", epoch, epoch + 86_400));
        assert_eq!(waiter.await.unwrap().as_deref(), Some("direct.jwt.sig"));

        // past the 60 s cap without a checker, an expired deadline neither blocks nor marks missed
        let hung = lyrics(None);
        hung.state().renewal_deadline = Some(Instant::now());
        let start = Instant::now();
        assert_eq!(hung.within(Duration::from_secs(5), true).await, None);
        assert!(!hung.missed_since(start));

        // once a previous deadline expires, start_renewal can fire again instead of wedging forever
        let recovered = Arc::new(lyrics(None));
        recovered.state().renewal_deadline = Some(Instant::now());
        let calls = Arc::new(AtomicUsize::new(0));
        let rec_bg = Arc::clone(&recovered);
        let calls_bg = Arc::clone(&calls);
        recovered.set_checker(move || {
            calls_bg.fetch_add(1, Ordering::Relaxed);
            let hub = Arc::clone(&rec_bg);
            tokio::spawn(async move {
                hub.store(make_pass("recovered.jwt.sig", epoch, epoch + 86_400));
            });
        });
        assert_eq!(
            recovered
                .within(Duration::from_secs(5), true)
                .await
                .as_deref(),
            Some("recovered.jwt.sig")
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }
}
