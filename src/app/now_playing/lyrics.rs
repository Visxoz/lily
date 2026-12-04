//! The lyrics panel: lyrics kept for the songs played lately and fetched
//! ahead for the next, the line and words being sung, and the lyrics hub's
//! pass.

use std::{
    borrow::Borrow,
    collections::{HashMap, VecDeque},
    ops::Range,
    rc::Rc,
    time::Duration,
};

use slint::{ComponentHandle, ModelRc, SharedString, TimerMode, VecModel};
use tokio::task::AbortHandle;

use super::super::{App, TICK, window};
use crate::{
    AppWindow, LyricLine, LyricShare, LyricWord, LyricsClock, LyricsExtras,
    api::{
        self, Track,
        lyrics::{Source, hub, picked},
    },
    downloads,
    i18n::tr,
    lyrics_pass,
    platform::romanise,
    settings::{self, Pick},
};

/// Songs whose lyrics are kept, starting over once full.
const CACHE_LIMIT: usize = 32;

/// Every source's lyrics `Api::lyrics` found for a song, its choice first;
/// empty for none.
type Found = Vec<Rc<api::Lyrics>>;

#[derive(Default)]
pub(in crate::app) struct Lyrics {
    /// The song whose lyrics are shown or loading.
    shown_for: Option<String>,
    pub(in crate::app) shown: Rc<api::Lyrics>,
    /// The shown song's, which the source picker offers.
    found: Found,
    /// Seconds the shown lyrics are moved later, earlier below zero.
    pub(in crate::app) offset: f64,
    /// With whether every source was asked, so a download can keep them.
    cache: HashMap<String, (Found, bool)>,
    fetching: HashMap<String, AbortHandle>,
    pub(in crate::app) picks: settings::LyricsPicks,
    /// Downloads whose lyrics are to be kept, looked up one at a time so a
    /// playlist's don't crowd the hub.
    keep_queue: VecDeque<Track>,
    keeping: Option<(String, AbortHandle)>,
    /// The shown lyrics' translation and romanisation, where they lack them.
    pub(in crate::app) made: super::lyric_extras::Made,
}

impl Lyrics {
    pub(in crate::app) fn load() -> Self {
        Self {
            picks: settings::LyricsPicks::load(),
            ..Self::default()
        }
    }

    /// `id`'s sung spans by its kept lyrics, `None` if none are kept. Untimed
    /// ones are final, as YouTube's timing is in them where it came.
    pub(in crate::app) fn sung(&self, id: &str) -> Option<Option<Vec<Range<f64>>>> {
        Some(sung_as_picked(&self.cache.get(id)?.0, self.picks.get(id)))
    }

    /// The song's `position` in the shown lyrics' time; a millisecond over,
    /// as a line's start moved by the offset and back can round under it.
    pub(in crate::app) fn time(&self, position: f64) -> f64 {
        position - self.offset + 0.001
    }

    pub(in crate::app) fn is_fetching(&self, id: &str) -> bool {
        self.fetching.contains_key(id)
    }

    /// The song whose lyrics are shown; none for a message.
    pub(in crate::app) fn shown_song(&self) -> Option<&str> {
        self.shown_for.as_deref().filter(|_| !self.found.is_empty())
    }
}

/// The sources `found` holds, in the order the picker lists them.
fn sources(found: &[Rc<api::Lyrics>]) -> Vec<Source> {
    let mut sources: Vec<Source> = found.iter().map(|l| Source::of(l)).collect();
    sources.sort_unstable();
    sources
}

/// `picked`'s place among `sources`, -1 for none.
fn source_index(sources: &[Source], picked: Option<Source>) -> i32 {
    (picked.and_then(|picked| sources.iter().position(|&s| s == picked))).map_or(-1, |i| i as i32)
}

/// Where `found`'s lyrics as picked are sung, moved as they are by hand.
pub(in crate::app) fn sung_as_picked<L: Borrow<api::Lyrics>>(
    found: &[L],
    pick: Pick,
) -> Option<Vec<Range<f64>>> {
    let lyrics = L::borrow(picked(found, pick.source)?);
    let by = pick.applied_to(Source::of(lyrics)).seconds();
    Some(shifted(lyrics.sung()?, by))
}

pub(in crate::app) fn shifted(mut spans: Vec<Range<f64>>, by: f64) -> Vec<Range<f64>> {
    for span in &mut spans {
        *span = span.start + by..span.end + by;
    }
    spans
}

/// The lyrics hub's pass being checked for, one check at a time.
pub(in crate::app) enum PassCheck {
    /// Held for its WebView2, which dropping closes.
    Running { _check: lyrics_pass::Check },
    /// Its WebView2 being made, which sign-in waits out.
    Starting,
    /// Its WebView2 closing, or its pass verified.
    Verifying,
}

impl App {
    /// Whether lyrics are on screen and the window can be seen.
    fn lyrics_visible(&self, ui: &AppWindow) -> bool {
        ui.get_lyrics_shown() && window::is_shown(ui)
    }

    /// Loads and lights the current song's lyrics once the window is shown again.
    pub(in crate::app) fn restore_lyrics(self: &Rc<Self>) {
        let ui = self.ui();
        if !self.lyrics_visible(&ui) {
            return;
        }
        self.load_lyrics();
        self.show_lyric_line(f64::from(ui.get_np_position()));
    }

    /// Shows the playing song's lyrics, unless they are shown or loading.
    pub(in crate::app) fn load_lyrics(self: &Rc<Self>) {
        if !self.lyrics_visible(&self.ui()) {
            return;
        }
        let mut guard = self.state.borrow_mut();
        let state = &mut *guard;
        let lyrics = &mut state.lyrics;
        let Some(track) = state.queue.current() else {
            drop(guard);
            // The same song played again then loads afresh.
            self.leave_lyrics();
            self.show_message(tr!("Play something to see its lyrics."));
            return;
        };
        if lyrics.shown_for.as_ref() == Some(&track.id) {
            return;
        }
        lyrics.shown_for = Some(track.id.clone());
        if let Some((found, _)) = lyrics.cache.get(&track.id).cloned() {
            drop(guard);
            self.show_found(found);
            return;
        }
        // One fetched ahead shows once it lands.
        let fetch = (!lyrics.fetching.contains_key(&track.id)).then(|| track.clone());
        drop(guard);
        self.ui().set_lyrics_loading(true);
        if let Some(track) = fetch {
            self.fetch_lyrics(track);
        }
    }

    /// Stops fetching the song left's lyrics, so skipping through songs asks
    /// the sites for none of them.
    pub(in crate::app) fn leave_lyrics(&self) {
        // Its line was the song left's.
        self.lyric_timer.stop();
        let mut state = self.state.borrow_mut();
        let lyrics = &mut state.lyrics;
        if let Some(handle) = lyrics
            .shown_for
            .take()
            .and_then(|id| lyrics.fetching.remove(&id))
        {
            handle.abort();
        }
        lyrics.shown = Rc::default();
        lyrics.made.forget();
    }

    /// Fetches the next song's lyrics while lyrics are on screen, so they show
    /// as it starts. A music video is left for its song version, which plays
    /// instead.
    pub(in crate::app) fn prefetch_lyrics(self: &Rc<Self>) {
        if !self.lyrics_visible(&self.ui()) {
            return;
        }
        let next = {
            let state = self.state.borrow();
            let lyrics = &state.lyrics;
            state
                .queue
                .peek_next()
                .filter(|t| {
                    !t.video
                        && !t.is_episode()
                        && !lyrics.cache.contains_key(&t.id)
                        && !lyrics.fetching.contains_key(&t.id)
                })
                .cloned()
        };
        if let Some(next) = next {
            self.fetch_lyrics(next);
        }
    }

    /// A download's saved lyrics come before the network.
    fn fetch_lyrics(self: &Rc<Self>, track: Track) {
        let api = self.api.clone();
        let id = track.id.clone();
        let downloaded = self.state.borrow().downloads.contains(&id);
        // With whether they were read from the file, so aren't saved again.
        let work = async move {
            if downloaded && let Some(lyrics) = downloads::read_lyrics(track.id.clone()).await {
                let whole = true;
                return Ok((api::lyrics::Found { lyrics, whole }, true));
            }
            Ok((api.lyrics(&track).await?, false))
        };
        let handle = self.spawn(work, {
            let id = id.clone();
            move |app, result| app.lyrics_fetched(id, result)
        });
        self.state.borrow_mut().lyrics.fetching.insert(id, handle);
    }

    /// Keeps a song just downloaded's lyrics beside it, from the panel's when
    /// it has them, else looked up in turn.
    pub(in crate::app) fn keep_download_lyrics(self: &Rc<Self>, track: Track) {
        let cached = self.state.borrow().lyrics.cache.get(&track.id).cloned();
        match cached {
            Some((found, true)) => self.keep_lyrics(&track.id, &found, true),
            _ => {
                self.state.borrow_mut().lyrics.keep_queue.push_back(track);
                self.keep_next_lyrics();
            }
        }
    }

    /// Looks up the next waiting download's lyrics, unless one is under way
    /// or the hub can't be asked, as none would be whole without it.
    fn keep_next_lyrics(self: &Rc<Self>) {
        let hub = hub::has_pass() && !crate::http::held(hub::HOST);
        let track = {
            let mut guard = self.state.borrow_mut();
            let state = &mut *guard;
            let lyrics = &mut state.lyrics;
            if lyrics.keeping.is_some() {
                return;
            }
            // Those the panel has whole were kept from there; episodes have none.
            let skipped = |t: &Track| {
                t.is_episode()
                    || !state.downloads.contains(&t.id)
                    || lyrics.cache.get(&t.id).is_some_and(|(_, whole)| *whole)
            };
            while lyrics.keep_queue.front().is_some_and(skipped) {
                lyrics.keep_queue.pop_front();
            }
            // Left waiting for the hub, which a pass or the next lookup resumes.
            match lyrics.keep_queue.front() {
                Some(t) if t.video || hub => lyrics.keep_queue.pop_front(),
                _ => None,
            }
        };
        let Some(track) = track else {
            return;
        };
        let api = self.api.clone();
        let id = track.id.clone();
        let handle = self.spawn(async move { api.lyrics(&track).await }, {
            let id = id.clone();
            move |app, result| {
                // One finished as it was aborted still lands, after the next began.
                let ours = (app.state.borrow_mut().lyrics.keeping)
                    .take_if(|(kept, _)| *kept == id)
                    .is_some();
                if !ours {
                    return;
                }
                if let Ok(found) = result {
                    app.keep_lyrics(&id, &found.lyrics, found.whole);
                }
                app.keep_next_lyrics();
            }
        });
        self.state.borrow_mut().lyrics.keeping = Some((id, handle));
    }

    /// Stops looking up a removed download's lyrics.
    pub(in crate::app) fn drop_download_lyrics(self: &Rc<Self>, id: &str) {
        let keeping = {
            let mut state = self.state.borrow_mut();
            state.lyrics.keeping.take_if(|(kept, _)| kept == id)
        };
        if let Some((_, handle)) = keeping {
            handle.abort();
            self.keep_next_lyrics();
        }
    }

    /// Saves a downloaded song's lyrics beside it, once every source was asked.
    fn keep_lyrics<L: Borrow<api::Lyrics>>(self: &Rc<Self>, id: &str, found: &[L], whole: bool) {
        if !whole || found.is_empty() || !self.state.borrow().downloads.contains(id) {
            return;
        }
        let lyrics: Vec<&api::Lyrics> = found.iter().map(L::borrow).collect();
        let Ok(json) = serde_json::to_vec(&lyrics) else {
            return;
        };
        let id = id.to_owned();
        let save = self.rt.spawn_blocking({
            let id = id.clone();
            move || downloads::keep_lyrics(&id, &json)
        });
        self.spawn(save, move |app, _| {
            app.state.borrow().downloads.drop_stray_lyrics(&id);
        });
    }

    fn lyrics_fetched(
        self: &Rc<Self>,
        id: String,
        result: api::Result<(api::lyrics::Found, bool)>,
    ) {
        if let Ok((found, false)) = &result {
            self.keep_lyrics(&id, &found.lyrics, found.whole);
        }
        let result = result.map(|(found, _)| {
            let lyrics: Found = found.lyrics.into_iter().map(Rc::new).collect();
            (lyrics, found.whole)
        });
        // Not while it is already showing, as after the hub's pass.
        let loading = self.ui().get_lyrics_loading();
        let shown = {
            let mut state = self.state.borrow_mut();
            let lyrics = &mut state.lyrics;
            lyrics.fetching.remove(&id);
            let mut shown = lyrics.shown_for.as_ref() == Some(&id);
            match &result {
                Ok((found, whole)) => {
                    shown &= loading || *found != lyrics.found;
                    if lyrics.cache.len() >= CACHE_LIMIT {
                        lyrics.cache.clear();
                    }
                    lyrics.cache.insert(id, (found.clone(), *whole));
                }
                // A failure keeps the lyrics showing; one loading is asked
                // again when next shown.
                Err(e) => {
                    if shown && !loading {
                        log::debug!("lyrics looked up again failed: {e}");
                    }
                    shown &= loading;
                    if shown {
                        lyrics.shown_for = None;
                    }
                }
            }
            shown
        };
        if shown {
            match result {
                Ok((found, _)) => self.show_found(found),
                Err(e) => self.show_message(&tr!("Couldn't load lyrics: {}", e)),
            }
        }
        // `prefetch_sung` waited for these, or asks itself after a failure.
        self.prefetch_sung();
        self.check_lyrics_pass();
        // A download waiting on a hold of the hub, which this may outlast.
        self.keep_next_lyrics();
    }

    fn show_found(self: &Rc<Self>, found: Found) {
        match self.keep_found(found) {
            Some(lyrics) => self.show_lyrics(lyrics),
            None => self.show_message(tr!("Lyrics aren't available for this song.")),
        }
    }

    fn show_message(self: &Rc<Self>, message: &str) {
        self.keep_found(Found::new());
        self.show_lyrics(Rc::new(api::Lyrics::plain(message, String::new())));
    }

    /// Keeps the shown song's lyrics for the picker, with its timing, and
    /// returns those picked.
    fn keep_found(&self, found: Found) -> Option<Rc<api::Lyrics>> {
        let (names, index, pick, shown) = {
            let mut state = self.state.borrow_mut();
            let lyrics = &mut state.lyrics;
            let pick = (lyrics.shown_for.as_deref())
                .map(|id| lyrics.picks.get(id))
                .unwrap_or_default();
            let sources = sources(&found);
            let index = source_index(&sources, pick.source);
            let names: Vec<SharedString> = sources.iter().map(|s| s.name().into()).collect();
            let shown = picked(&found, pick.source).cloned();
            let pick = shown
                .as_ref()
                .map_or(pick, |l| pick.applied_to(Source::of(l)));
            lyrics.found = found;
            lyrics.offset = pick.seconds();
            (names, index, pick, shown)
        };
        let ui = self.ui();
        let extras = ui.global::<LyricsExtras>();
        extras.set_sources(ModelRc::new(VecModel::from(names)));
        extras.set_source(index);
        extras.set_offset(pick.tenths.into());
        shown
    }

    /// Shows the shown song's lyrics from `index` among the picker's sources,
    /// or as found for -1, its timing reset, as one site's fits no other.
    pub(in crate::app) fn pick_lyrics_source(self: &Rc<Self>, index: i32) {
        let found = {
            let mut guard = self.state.borrow_mut();
            let state = &mut *guard;
            let lyrics = &mut state.lyrics;
            let Some(id) = lyrics.shown_for.as_deref() else {
                return;
            };
            let source = usize::try_from(index)
                .ok()
                .and_then(|i| sources(&lyrics.found).get(i).copied());
            if !lyrics.picks.set(id, Pick { source, tenths: 0 }) {
                return;
            }
            // Copied from the lyrics as picked before, so copied again.
            state.sung_spans.remove(id);
            lyrics.found.clone()
        };
        self.persist_soon();
        self.show_found(found);
        self.prefetch_sung();
    }

    /// Moves the shown song's lyrics `tenths` of a second later, earlier
    /// below zero.
    pub(in crate::app) fn set_lyrics_offset(self: &Rc<Self>, tenths: i32) {
        let max = i32::from(settings::MAX_TENTHS);
        let tenths = tenths.clamp(-max, max) as i8;
        let source = {
            let mut guard = self.state.borrow_mut();
            let state = &mut *guard;
            let lyrics = &mut state.lyrics;
            let Some(id) = lyrics.shown_for.as_deref() else {
                return;
            };
            let mut pick = lyrics.picks.get(id);
            // A pick not found shows other lyrics, which the timing then stays with.
            if pick
                .source
                .is_some_and(|s| !lyrics.found.iter().any(|l| Source::of(l) == s))
            {
                pick.source = Some(Source::of(&lyrics.shown));
            }
            pick.tenths = tenths;
            if !lyrics.picks.set(id, pick) {
                return;
            }
            lyrics.offset = pick.seconds();
            // A copy moved with the old timing.
            if let Some(kept) = state.sung_spans.get_mut(id) {
                *kept = sung_as_picked(&lyrics.found, pick);
            }
            source_index(&sources(&lyrics.found), pick.source)
        };
        let ui = self.ui();
        let extras = ui.global::<LyricsExtras>();
        extras.set_source(source);
        extras.set_offset(tenths.into());
        self.persist_soon();
        self.show_lyric_line(f64::from(ui.get_np_position()));
    }

    fn show_lyrics(self: &Rc<Self>, lyrics: Rc<api::Lyrics>) {
        let ui = self.ui();
        let words: &[Vec<api::lyrics::Word>] = if lyrics.is_word_synced() {
            &lyrics.words
        } else {
            &[]
        };
        // Skips the empty ones, as a `SharedString` of "" still allocates.
        let extra = |lines: &[String], i: usize| {
            lines
                .get(i)
                .filter(|text| !text.is_empty())
                .map(Into::into)
                .unwrap_or_default()
        };
        let model = |words: &[api::lyrics::Word]| {
            if words.is_empty() {
                return ModelRc::default();
            }
            ModelRc::new(VecModel::from_iter(words.iter().map(|word| LyricWord {
                text: word.text.as_str().into(),
                start: word.start as f32,
                end: word.end as f32,
            })))
        };
        let lines = lyrics.lines.iter().enumerate().map(|(i, text)| LyricLine {
            text: text.into(),
            translation: extra(&lyrics.translations, i),
            romanised: extra(&lyrics.romanised, i),
            words: model(words.get(i).map_or(&[], Vec::as_slice)),
            background: extra(&lyrics.background, i),
            background_words: model(lyrics.background_words(i)),
            trailing: lyrics.trailing.binary_search(&i).is_ok(),
        });
        ui.set_lyrics(ModelRc::new(VecModel::from_iter(lines)));
        // A message is no lyrics, so offers neither.
        let found = self.state.borrow().lyrics.shown_song().is_some();
        let extras = ui.global::<LyricsExtras>();
        extras.set_has_translation(!lyrics.translations.is_empty() || found);
        extras.set_has_romanisation(
            !lyrics.romanised.is_empty() || found && romanise::wanted(&lyrics.lines),
        );
        extras.set_machine_translated(false);
        ui.global::<LyricShare>()
            .set_available(found && lyrics.lines.iter().any(|line| !api::lyrics::is_break(line)));
        ui.set_lyrics_synced(lyrics.is_synced());
        // Kept in English, as sources are told apart and saved by it.
        let source = (lyrics.source.strip_prefix("Source: "))
            .map_or_else(|| lyrics.source.clone(), |site| tr!("Source: {}", site));
        ui.set_lyrics_source(source.into());
        ui.set_lyrics_current(-1);
        ui.set_lyrics_loading(false);
        {
            let panel = &mut self.state.borrow_mut().lyrics;
            panel.shown = lyrics;
            panel.made.forget();
        }
        self.make_lyrics_extras();
        // The bar's position, which is the restored one before playing.
        self.show_lyric_line(f64::from(ui.get_np_position()));
    }

    /// Lights up the lyric line being sung at `position` and sets the clock
    /// its words fill by, when synced lyrics are on screen. A line starting
    /// before the next tick is lit by a timer, so it lands on the beat.
    pub(in crate::app) fn show_lyric_line(self: &Rc<Self>, position: f64) {
        let ui = self.ui();
        if !self.lyrics_visible(&ui) {
            return;
        }
        let (line, wait, sung_until, speed, started, position) = {
            let state = self.state.borrow();
            let lyrics = &state.lyrics.shown;
            if !lyrics.is_synced() {
                return;
            }
            let position = state.lyrics.time(position);
            let speed = f64::from(state.speed());
            let line = lyrics.starts.partition_point(|&start| start <= position);
            let words = line.checked_sub(1).map(|i| {
                let own = lyrics.words.get(i).map_or(&[][..], Vec::as_slice);
                own.iter().chain(lyrics.background_words(i))
            });
            (
                line as i32 - 1,
                // On the clock, as the timer counts.
                lyrics
                    .starts
                    .get(line)
                    .map(|start| (start - position) / speed),
                words.and_then(|words| words.map(|w| w.end).reduce(f64::max)),
                speed,
                // Until a track has started, the engine's position is not the bar's.
                state.playback.started,
                position,
            )
        };
        ui.set_lyrics_current(line);
        let playing = started && !self.player.is_paused();
        if let Some(until) = sung_until {
            let clock = ui.global::<LyricsClock>();
            clock.set_until(until as f32);
            clock.set_at(position as f32);
            clock.set_rate(if playing { speed as f32 } else { 0.0 });
        }
        if let Some(wait) = wait.filter(|&wait| wait < TICK.as_secs_f64())
            && playing
        {
            let weak = Rc::downgrade(self);
            self.lyric_timer.start(
                TimerMode::SingleShot,
                Duration::from_secs_f64(wait),
                move || {
                    if let Some(app) = weak.upgrade() {
                        app.show_lyric_line(app.player.position());
                    }
                },
            );
        }
    }

    /// Runs Cloudflare's check for the hub's pass when it's due, while the
    /// window is on screen, as it passes only there.
    fn check_lyrics_pass(self: &Rc<Self>) {
        let ui = self.ui();
        // Its WebView2 shares sign-in's folder, which one window at a time uses;
        // sign-in's window is out of its cell while its page is attached.
        let signing_in = || {
            self.sign_in_window.borrow().is_some()
                || ui.get_signing_in_browser()
                || ui.get_spotify_signing_in()
        };
        if self.lyrics_pass.borrow().is_some()
            || signing_in()
            || !window::is_shown(&ui)
            || !hub::wants_check()
        {
            return;
        }
        // Held while the WebView2 is made, as that pumps messages that may
        // land here again.
        *self.lyrics_pass.borrow_mut() = Some(PassCheck::Starting);
        let weak = Rc::downgrade(self);
        let done = move |token| {
            if let Some(app) = weak.upgrade() {
                app.lyrics_pass_checked(token);
            }
        };
        let started = lyrics_pass::Check::start(&ui, done);
        let pass = match started {
            Ok(check) if !signing_in() => Some(PassCheck::Running { _check: check }),
            // Sign-in opened meanwhile; the check closes as it drops.
            Ok(_) => None,
            Err(e) => {
                log::warn!("could not run the lyrics check: {e}");
                hub::check_failed();
                None
            }
        };
        *self.lyrics_pass.borrow_mut() = pass;
    }

    fn lyrics_pass_checked(self: &Rc<Self>, token: Option<String>) {
        // The first answer ends the check; any after it are dropped.
        let Some(check) = self.stop_lyrics_pass() else {
            return;
        };
        // Held while its WebView2 closes, so no check starts meanwhile.
        *self.lyrics_pass.borrow_mut() = Some(PassCheck::Verifying);
        drop(check);
        let Some(token) = token else {
            log::info!("the lyrics check didn't pass");
            hub::check_failed();
            *self.lyrics_pass.borrow_mut() = None;
            return;
        };
        self.spawn(hub::verify(token), |app, verified| {
            *app.lyrics_pass.borrow_mut() = None;
            match verified {
                Some(true) => {
                    app.refetch_lyrics();
                    app.keep_next_lyrics();
                }
                Some(false) => {}
                None => {
                    log::info!("the lyrics hub gave no pass");
                    hub::check_failed();
                }
            }
        });
    }

    /// Songs looked up without a pass went without the hub's lyrics, so the
    /// cache is dropped and the song shown looked up again, its lyrics staying
    /// until the new ones arrive.
    fn refetch_lyrics(self: &Rc<Self>) {
        let visible = self.lyrics_visible(&self.ui());
        let track = {
            let mut guard = self.state.borrow_mut();
            let state = &mut *guard;
            let lyrics = &mut state.lyrics;
            lyrics.cache.clear();
            let track = state
                .queue
                .current()
                .filter(|t| lyrics.shown_for.as_ref() == Some(&t.id))
                .cloned();
            // One in flight started without the pass.
            if let Some(handle) = track.as_ref().and_then(|t| lyrics.fetching.remove(&t.id)) {
                handle.abort();
            }
            if !visible {
                lyrics.shown_for = None;
                return;
            }
            track
        };
        if let Some(track) = track {
            self.fetch_lyrics(track);
        }
    }

    /// Takes out a running check, as sign-in's WebView2 would share its folder.
    /// It closes as the caller drops it, once the borrow is released.
    pub(in crate::app) fn stop_lyrics_pass(&self) -> Option<PassCheck> {
        self.lyrics_pass
            .borrow_mut()
            .take_if(|pass| matches!(pass, PassCheck::Running { .. }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sung_spans_move_with_the_timing_set_for_the_lyrics_shown() {
        let timed = |start: f64, source: &str| api::Lyrics {
            lines: vec!["Alpha".into()],
            starts: vec![start],
            ends: vec![start + 2.0],
            source: source.into(),
            ..api::Lyrics::default()
        };
        let found = [timed(10.0, ""), timed(20.0, "Source: KuGou")];
        let pick = |source, tenths| Pick { source, tenths };
        assert_eq!(
            sung_as_picked(&found, pick(None, 15)),
            Some(vec![11.5..13.5])
        );
        assert_eq!(
            sung_as_picked(&found, pick(Some(Source::KuGou), -5)),
            Some(vec![19.5..21.5])
        );
        assert_eq!(
            sung_as_picked(&found, pick(Some(Source::SpicyLyrics), 15)),
            Some(vec![10.0..12.0]),
            "set for a source not found"
        );
        assert_eq!(sung_as_picked::<api::Lyrics>(&[], pick(None, 15)), None);
    }
}
