//! Scrobbling to Last.fm and ListenBrainz: connecting the accounts, and
//! logging each song once enough of it has been heard.

use std::{
    cell::{Ref, RefMut},
    rc::Rc,
    time::{Duration, Instant},
};

use slint::{SharedString, Timer};

use crate::app::App;
use crate::i18n::tr;
use crate::lastfm;
use crate::scrobbling::{self, Error, Pending, Play, Service, Session};

/// Polling for access allowed in the browser. The token lasts an hour, and
/// someone who first has to sign up or reset a password can take a while.
const POLL_EVERY: Duration = Duration::from_secs(3);
const POLL_FOR: Duration = Duration::from_secs(20 * 60);
const RETRY_AFTER: Duration = Duration::from_secs(60);
/// Debounce before sending `nowPlaying` so quick skips never hit scrobble services.
const NOW_PLAYING_DELAY: Duration = Duration::from_secs(4);

/// One service's account and the plays it has yet to take.
#[derive(Default)]
struct Link {
    session: Option<Session>,
    pending: Pending,
    sending: bool,
    /// After a refused batch, this many go one by one to find the bad play.
    singles: usize,
    /// Bumped on connect and disconnect, so late replies are ignored.
    generation: u64,
}

impl Link {
    fn load(service: Service) -> Self {
        let session = service.load_session();
        let mut pending = service.pending();
        if let Some(session) = &session {
            pending.for_account(&session.name);
        }
        Self {
            session,
            pending,
            ..Default::default()
        }
    }
}

pub(in crate::app) struct Scrobbler {
    /// By `Service::ALL`'s order.
    links: [Link; 2],
    /// The song playing, until enough of it has been heard to count.
    playing: Option<Play>,
    /// Unsent `nowPlaying` update waiting on the 4 s settle timer (generation + play).
    now_playing_pending: Option<(u64, Play)>,
}

impl Scrobbler {
    pub(in crate::app) fn load() -> Self {
        Self {
            links: Service::ALL.map(Link::load),
            playing: None,
            now_playing_pending: None,
        }
    }

    fn has_connected_service(&self) -> bool {
        self.links.iter().any(|link| link.session.is_some())
    }

    /// Takes the pending `nowPlaying` update when unpaused and still on the same play generation.
    fn take_due_now_playing(&mut self, generation: u64, paused: bool) -> Option<Play> {
        if paused {
            return None;
        }
        self.now_playing_pending
            .take_if(|(pending_gen, _)| *pending_gen == generation)
            .map(|(_, play)| play)
    }

    fn cancel_now_playing(&mut self) {
        self.now_playing_pending = None;
    }

    pub(in crate::app) fn save(&mut self) {
        for link in &mut self.links {
            link.pending.save();
        }
    }
}

impl App {
    fn link(&self, service: Service) -> Ref<'_, Link> {
        Ref::map(self.state.borrow(), |state| {
            &state.scrobbler.links[service as usize]
        })
    }

    fn link_mut(&self, service: Service) -> RefMut<'_, Link> {
        RefMut::map(self.state.borrow_mut(), |state| {
            &mut state.scrobbler.links[service as usize]
        })
    }

    pub(in crate::app) fn show_scrobbling(&self) {
        self.ui().set_lastfm_available(lastfm::available());
        for service in Service::ALL {
            self.show_scrobbling_account(service);
        }
    }

    fn show_scrobbling_account(&self, service: Service) {
        let name: SharedString = self
            .link(service)
            .session
            .as_ref()
            .map_or_else(SharedString::new, |s| s.name.as_str().into());
        let ui = self.ui();
        match service {
            Service::LastFm => ui.set_lastfm_user(name),
            Service::ListenBrainz => ui.set_listenbrainz_user(name),
        }
    }

    fn show_scrobbling_connecting(&self, service: Service, connecting: bool) {
        let ui = self.ui();
        match service {
            Service::LastFm => ui.set_lastfm_connecting(connecting),
            Service::ListenBrainz => ui.set_listenbrainz_connecting(connecting),
        }
    }

    /// Starts logging the song just started, and debounces `nowPlaying` by 4 s.
    pub(in crate::app) fn scrobble_started(self: &Rc<Self>) {
        self.scrobble_now_playing_timer.stop();
        {
            let mut state = self.state.borrow_mut();
            let state = &mut *state;
            let generation = state.playback.generation;
            let scrobbler = &mut state.scrobbler;
            scrobbler.playing = None;
            scrobbler.cancel_now_playing();
            if !scrobbler.has_connected_service() {
                return;
            }
            // An episode is no music to log.
            let Some(track) = state.queue.current().filter(|t| !t.is_episode()) else {
                return;
            };
            let play = Play {
                // The first artist, as Last.fm's catalogue lists features
                // in the title rather than as artists.
                artist: track
                    .artists
                    .first()
                    .map(|a| a.name.clone())
                    .unwrap_or_default(),
                track: track.title.clone(),
                album: track.album.as_ref().map(|(_, name)| name.clone()),
                duration: track.duration,
                timestamp: time::OffsetDateTime::now_utc().unix_timestamp(),
                local: track.is_local(),
            };
            // Both refuse a play without either.
            if play.artist.is_empty() || play.track.is_empty() {
                return;
            }
            scrobbler.playing = Some(play.clone());
            scrobbler.now_playing_pending = Some((generation, play));
        }
        // Always register the callback so `scrobble_paused(false)` can restart it via `&self`.
        self.after(&self.scrobble_now_playing_timer, NOW_PLAYING_DELAY, |app| {
            app.send_pending_now_playing()
        });
        if self.player.is_paused() {
            self.scrobble_now_playing_timer.stop();
        }
    }

    /// Pauses or re-arms the 4 s `nowPlaying` timer across pause and resume.
    pub(in crate::app) fn scrobble_paused(&self, paused: bool) {
        if paused {
            self.scrobble_now_playing_timer.stop();
        } else if self.state.borrow().scrobbler.now_playing_pending.is_some()
            && !self.scrobble_now_playing_timer.running()
        {
            self.scrobble_now_playing_timer.restart();
        }
    }

    /// Cancels any unsent `nowPlaying` update on skip, stop or disconnect.
    pub(in crate::app) fn cancel_now_playing_scrobble(&self) {
        self.scrobble_now_playing_timer.stop();
        self.state.borrow_mut().scrobbler.cancel_now_playing();
    }

    fn send_pending_now_playing(self: &Rc<Self>) {
        let paused = self.player.is_paused();
        let (play, sends) = {
            let mut state = self.state.borrow_mut();
            let generation = state.playback.generation;
            let scrobbler = &mut state.scrobbler;
            let Some(play) = scrobbler.take_due_now_playing(generation, paused) else {
                return;
            };
            let sends: Vec<_> = Service::ALL
                .into_iter()
                .zip(&scrobbler.links)
                .filter_map(|(service, link)| {
                    Some((service, link.session.clone()?, link.generation))
                })
                .collect();
            (play, sends)
        };
        for (service, session, generation) in sends {
            let play = play.clone();
            self.spawn(
                async move { service.now_playing(&session, &play).await },
                move |app, result| app.scrobble_answered(service, result, generation),
            );
        }
    }

    /// Logs the song once half of it or four minutes has been heard.
    pub(in crate::app) fn scrobble_heard(self: &Rc<Self>, heard: Duration, length: Duration) {
        {
            let scrobbler = &mut self.state.borrow_mut().scrobbler;
            let Some(play) = scrobbler
                .playing
                .take_if(|_| scrobbling::counts(heard, length))
            else {
                return;
            };
            let links = Service::ALL.into_iter().zip(&mut scrobbler.links);
            for (service, link) in links.filter(|(_, l)| l.session.is_some()) {
                link.pending.push(play.clone());
                // Saved now, so a crash before the service answers loses nothing.
                let Some(save) = link.pending.save_later() else {
                    continue;
                };
                self.spawn(self.rt.spawn_blocking(save), move |app, saved| {
                    if !matches!(saved, Ok(true)) {
                        app.link_mut(service).pending.save_failed();
                    }
                });
            }
        }
        self.send_scrobbles();
    }

    /// Sends every service its pending plays.
    pub(in crate::app) fn send_scrobbles(self: &Rc<Self>) {
        for service in Service::ALL {
            self.send_scrobbles_to(service);
        }
    }

    /// Sends the oldest pending plays, then the rest, saving them once the
    /// service answers.
    fn send_scrobbles_to(self: &Rc<Self>, service: Service) {
        let (session, batch, generation) = {
            let mut link = self.link_mut(service);
            if link.sending || link.pending.is_empty() {
                return;
            }
            let Some(session) = link.session.clone() else {
                return;
            };
            link.sending = true;
            let batch = link.pending.batch(link.singles > 0);
            (session, batch, link.generation)
        };
        // A copy, as `work` returns only the result, which a panic still delivers.
        let sent = batch.clone();
        self.spawn(
            async move { service.scrobble(&session, &sent).await },
            move |app, result| {
                let more = {
                    let link = &mut *app.link_mut(service);
                    link.sending = false;
                    let more = match &result {
                        // An earlier account's reply; send what queued behind it.
                        _ if link.generation != generation => true,
                        Ok(()) => {
                            link.pending.sent(&batch);
                            link.singles = link.singles.saturating_sub(1);
                            true
                        }
                        // One play spoils a batch; find it, and drop it alone.
                        Err(Error::Rejected(_)) if batch.len() > 1 => {
                            link.singles = batch.len();
                            true
                        }
                        // Wait, so a refusal not about the play costs one a minute, not all.
                        Err(Error::Rejected(e)) => {
                            log::warn!("{} refused a play: {e}", service.name());
                            link.pending.sent(&batch);
                            link.singles = link.singles.saturating_sub(1);
                            false
                        }
                        Err(_) => false,
                    };
                    let more = (!link.pending.is_empty()).then_some(more);
                    // Once the drain stops; the exit save covers a crash mid-drain.
                    if more != Some(true) {
                        link.pending.save();
                    }
                    more
                };
                app.scrobble_answered(service, result, generation);
                match more {
                    Some(true) => app.send_scrobbles_to(service),
                    Some(false) => app.send_scrobbles_later(),
                    None => {}
                }
            },
        );
    }

    /// Tries the plays again in a while, as nothing else may send them until
    /// another song counts.
    fn send_scrobbles_later(self: &Rc<Self>) {
        self.after(&self.scrobble_timer, RETRY_AFTER, |app| {
            app.send_scrobbles()
        });
    }

    /// Forgets a revoked account, keeping its plays; logs other failures.
    fn scrobble_answered(
        self: &Rc<Self>,
        service: Service,
        result: Result<(), Error>,
        generation: u64,
    ) {
        match result {
            Ok(()) | Err(Error::Rejected(_)) => {}
            Err(_) if self.link(service).generation != generation => {}
            Err(Error::SignedOut) => {
                self.end_scrobbling(service);
                self.toast(tr!(
                    "{} no longer allows access. Connect it again in Settings.",
                    service.name()
                ));
            }
            Err(e) => log::warn!("{}: {e}", service.name()),
        }
    }

    /// Starts an attempt to connect, returning its generation.
    fn begin_scrobbling_connect(&self, service: Service) -> u64 {
        let generation = {
            let mut link = self.link_mut(service);
            link.generation += 1;
            link.generation
        };
        self.show_scrobbling_connecting(service, true);
        generation
    }

    /// Opens Last.fm in the browser for the user to allow access, then
    /// waits for them to.
    pub(in crate::app) fn connect_lastfm(self: &Rc<Self>) {
        let generation = self.begin_scrobbling_connect(Service::LastFm);
        self.spawn(lastfm::authorise(), move |app, result| {
            if app.link(Service::LastFm).generation != generation {
                return;
            }
            match result {
                Ok((page, token)) => {
                    crate::http::open_in_browser(&page);
                    app.poll_lastfm(token, generation, Instant::now());
                }
                Err(e) => app.scrobbling_not_connected(Service::LastFm, &e),
            }
        });
    }

    /// Asks whether access was allowed, again every few seconds until it is,
    /// through any brief failure to reach Last.fm.
    fn poll_lastfm(self: &Rc<Self>, token: String, generation: u64, since: Instant) {
        let asked = token.clone();
        self.spawn(
            async move { lastfm::session(&asked).await },
            move |app, result| {
                if app.link(Service::LastFm).generation != generation {
                    return;
                }
                match result {
                    Ok(session) => app.scrobbling_connected(Service::LastFm, session),
                    Err(Error::NotYetAllowed | Error::Failed(_)) if since.elapsed() < POLL_FOR => {
                        let weak = Rc::downgrade(app);
                        Timer::single_shot(POLL_EVERY, move || {
                            if let Some(app) = weak.upgrade() {
                                app.poll_lastfm(token, generation, since);
                            }
                        });
                    }
                    Err(e) => app.scrobbling_not_connected(Service::LastFm, &e),
                }
            },
        );
    }

    /// Connects ListenBrainz with the user token pasted in Settings.
    pub(in crate::app) fn connect_listenbrainz(self: &Rc<Self>, token: &str) {
        let generation = self.begin_scrobbling_connect(Service::ListenBrainz);
        let token = token.trim().to_owned();
        self.spawn(crate::listenbrainz::validate(token), move |app, result| {
            if app.link(Service::ListenBrainz).generation != generation {
                return;
            }
            match result {
                Ok(session) => app.scrobbling_connected(Service::ListenBrainz, session),
                Err(e) => app.scrobbling_not_connected(Service::ListenBrainz, &e),
            }
        });
    }

    fn scrobbling_connected(self: &Rc<Self>, service: Service, session: Session) {
        service.save_session(&session);
        self.toast(tr!("Scrobbling to {} as {}", service.name(), session.name));
        {
            let mut link = self.link_mut(service);
            link.pending.for_account(&session.name);
            link.pending.save();
            link.session = Some(session);
        }
        self.show_scrobbling_connecting(service, false);
        self.show_scrobbling_account(service);
        self.send_scrobbles_to(service);
    }

    fn scrobbling_not_connected(self: &Rc<Self>, service: Service, error: &Error) {
        let name = service.name();
        log::warn!("could not connect {name}: {error}");
        self.show_scrobbling_connecting(service, false);
        self.toast(match error {
            // Only a token can be refused while connecting.
            Error::SignedOut => tr!("{} didn't accept that token.", name),
            _ => tr!("Couldn't connect to {}. Try again in Settings.", name),
        });
    }

    /// Disconnecting drops unsent plays so no other account gets them;
    /// cancelling a wait keeps a revoked account's.
    pub(in crate::app) fn disconnect_scrobbling(&self, service: Service) {
        let connected = self.link(service).session.is_some();
        self.end_scrobbling(service);
        if connected {
            let pending = &mut self.link_mut(service).pending;
            pending.clear();
            pending.save();
        }
    }

    /// Forgets the account's session, and any reply on its way for it.
    fn end_scrobbling(&self, service: Service) {
        {
            let mut link = self.link_mut(service);
            link.generation += 1;
            link.session = None;
            link.singles = 0;
        }
        if !self.state.borrow().scrobbler.has_connected_service() {
            self.cancel_now_playing_scrobble();
        }
        service.remove_session();
        self.show_scrobbling_connecting(service, false);
        self.show_scrobbling_account(service);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_play(track: &str) -> Play {
        Play {
            artist: "Artist".into(),
            track: track.into(),
            album: Some("Album".into()),
            duration: Some(180),
            timestamp: 1_750_000_000,
            local: false,
        }
    }

    fn empty_scrobbler() -> Scrobbler {
        Scrobbler {
            links: [Link::default(), Link::default()],
            playing: None,
            now_playing_pending: None,
        }
    }

    #[test]
    fn debounced_now_playing_survives_pause_fires_once_and_drops_on_skip_or_cancel() {
        let mut scrobbler = empty_scrobbler();
        let play = sample_play("Song A");
        scrobbler.now_playing_pending = Some((7, play.clone()));

        // Pausing holds the pending update without firing or discarding it.
        assert_eq!(scrobbler.take_due_now_playing(7, true), None);
        assert!(scrobbler.now_playing_pending.is_some());

        // Advancing to another generation (skip within 4 s) refuses to fire the old play.
        assert_eq!(scrobbler.take_due_now_playing(8, false), None);
        assert!(scrobbler.now_playing_pending.is_some());

        // Matching generation when unpaused fires once and clears pending.
        assert_eq!(scrobbler.take_due_now_playing(7, false), Some(play));
        assert_eq!(scrobbler.take_due_now_playing(7, false), None);

        // Explicit cancellation (skip, stop or disconnect) drops pending immediately.
        scrobbler.now_playing_pending = Some((9, sample_play("Song B")));
        scrobbler.cancel_now_playing();
        assert_eq!(scrobbler.take_due_now_playing(9, false), None);
    }
}
