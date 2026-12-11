//! The lyrics panel: lyrics kept for the songs played lately and fetched
//! ahead for the next, the line and words being sung, and the lyrics hub's
//! pass.

use std::{
    borrow::Borrow,
    collections::{HashMap, HashSet, VecDeque},
    ops::Range,
    path::PathBuf,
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
    local::cache::LocalCache,
    lru::LruCache,
    lyrics_cache, lyrics_pass,
    platform::romanise,
    settings::{self, Pick},
};

/// Songs whose lyrics stay in RAM, evicting the least recently used past this cap.
const CACHE_LIMIT: usize = 10;
/// Floor for single-shot waits so clock jitter before a line never busy-spins.
const MIN_LYRIC_WAIT: Duration = Duration::from_millis(10);

/// Every source's lyrics `Api::lyrics` found for a song, its choice first;
/// empty for none.
type Found = Vec<Rc<api::Lyrics>>;

struct FetchedLyrics {
    found: api::lyrics::Found,
    saved_to_download: bool,
    from_cache: bool,
}

// Checks the hub pass when word timing is missing (except whole cache hits) or on live renewal.
fn should_check_lyrics_pass(
    hub_eligible: bool,
    from_cache: bool,
    whole: bool,
    found: &[Rc<api::Lyrics>],
    renew_pass: bool,
) -> bool {
    if !hub_eligible {
        return false;
    }
    if !from_cache && renew_pass {
        return true;
    }
    let needs_words = !found.iter().any(|l| l.is_word_synced());
    needs_words && (!from_cache || !whole)
}

pub(in crate::app) struct Lyrics {
    /// The song whose lyrics are shown or loading.
    shown_for: Option<String>,
    pub(in crate::app) shown: Rc<api::Lyrics>,
    /// The shown song's, which the source picker offers.
    found: Found,
    /// Seconds the shown lyrics are moved later, earlier below zero.
    pub(in crate::app) offset: f64,
    /// With whether every source was asked, so a download can keep them.
    cache: LruCache<String, (Found, bool)>,
    fetching: HashMap<String, AbortHandle>,
    pub(in crate::app) picks: settings::LyricsPicks,
    /// Downloads whose lyrics are to be kept, looked up one at a time so a
    /// playlist's don't crowd the hub.
    keep_queue: VecDeque<Track>,
    keeping: Option<(String, AbortHandle)>,
    /// The shown lyrics' translation and romanisation, where they lack them.
    pub(in crate::app) made: super::lyric_extras::Made,
}

impl Default for Lyrics {
    fn default() -> Self {
        Self {
            shown_for: None,
            shown: Rc::default(),
            found: Vec::new(),
            offset: 0.0,
            cache: LruCache::new(CACHE_LIMIT),
            fetching: HashMap::new(),
            picks: settings::LyricsPicks::default(),
            keep_queue: VecDeque::new(),
            keeping: None,
            made: super::lyric_extras::Made::default(),
        }
    }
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
        Some(sung_as_picked(&self.cache.peek(id)?.0, self.picks.get(id)))
    }

    /// The song's `position` in the shown lyrics' time; a millisecond over,
    /// as a line's start moved by the offset and back can round under it.
    pub(in crate::app) fn time(&self, position: f64) -> f64 {
        position - self.offset + 0.001
    }

    pub(in crate::app) fn is_shown_for(&self, id: &str) -> bool {
        self.shown_for.as_deref() == Some(id)
    }

    pub(in crate::app) fn is_fetching(&self, id: &str) -> bool {
        self.fetching.contains_key(id)
    }

    pub(in crate::app) fn has_cached(&self, id: &str) -> bool {
        self.cache.peek(id).is_some()
    }

    /// The song whose lyrics are shown; none for a message.
    pub(in crate::app) fn shown_song(&self) -> Option<&str> {
        self.shown_for.as_deref().filter(|_| !self.found.is_empty())
    }
}

/// Merges embedded file lyrics with fetched sources; synced always wins over plain.
pub(in crate::app) fn merge_embedded_lyrics(
    mut found: Vec<api::Lyrics>,
    embedded: Option<api::Lyrics>,
) -> Vec<api::Lyrics> {
    let Some(file_lyrics) = embedded else {
        return found;
    };
    found.retain(|l| l.source != api::lyrics::FROM_FILE);
    if found.is_empty() || (file_lyrics.is_synced() && !found[0].is_synced()) {
        found.insert(0, file_lyrics);
    } else {
        found.push(file_lyrics);
    }
    found
}

/// The sources `found` holds, in the order the picker lists them.
fn sources(found: &[Rc<api::Lyrics>]) -> Vec<Source> {
    let mut sources: Vec<Source> = found.iter().filter_map(|l| Source::of(l)).collect();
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
    let lyrics = L::borrow(picked(found, pick.source, &pick.wrong)?);
    let by = pick.applied_to(Source::of(lyrics)).seconds();
    Some(shifted(lyrics.sung()?, by))
}

pub(in crate::app) fn shifted(mut spans: Vec<Range<f64>>, by: f64) -> Vec<Range<f64>> {
    for span in &mut spans {
        *span = span.start + by..span.end + by;
    }
    spans
}

/// Known duration in seconds from active playback, prefetched streams or downloads.
fn known_duration(state: &crate::app::State, track: &Track) -> Option<f64> {
    if track.duration.is_some() {
        return None;
    }
    let current = state
        .queue
        .current()
        .filter(|c| c.id == track.id)
        .and_then(|_| (state.playback.duration > 0.0).then_some(state.playback.duration));
    current
        .or_else(|| {
            state
                .playback
                .playing
                .as_ref()
                .filter(|(id, ..)| *id == track.id)
                .and_then(|(_, stream, _)| stream.duration)
        })
        .or_else(|| {
            state
                .playback
                .queued
                .as_ref()
                .filter(|(id, ..)| *id == track.id)
                .and_then(|(_, stream, _)| stream.duration)
        })
        .or_else(|| {
            state
                .playback
                .prefetched
                .get(&track.id)
                .and_then(|(stream, _)| stream.duration)
        })
        .or_else(|| {
            state
                .downloads
                .contains(&track.id)
                .then(|| state.downloads.stream(&track.id).and_then(|s| s.duration))
                .flatten()
        })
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
    pub(in crate::app) fn lyrics_visible(&self, ui: &AppWindow) -> bool {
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
        self.cancel_lyric_picking();
        {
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
            lyrics.found.clear();
            lyrics.offset = 0.0;
            lyrics.made.forget();
        }
        let ui = self.ui();
        ui.set_lyrics(ModelRc::default());
        ui.set_lyrics_current(-1);
        ui.set_lyrics_source(SharedString::default());
        ui.set_lyrics_synced(false);
        ui.global::<LyricShare>().set_available(false);
        let extras = ui.global::<LyricsExtras>();
        extras.set_has_translation(false);
        extras.set_has_romanisation(false);
        extras.set_can_report_wrong(false);
        extras.set_machine_translated(false);
        extras.set_sources(ModelRc::default());
        extras.set_source(-1);
        extras.set_offset(0);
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
                        && lyrics.cache.peek(&t.id).is_none()
                        && !lyrics.fetching.contains_key(&t.id)
                })
                .cloned()
        };
        if let Some(next) = next {
            self.fetch_lyrics(next);
        }
    }

    /// A local file's own tags, a download's saved lyrics, or a matched file's cache come first.
    fn fetch_lyrics(self: &Rc<Self>, track: Track) {
        self.fetch_lyrics_with(track, false);
    }

    fn fetch_lyrics_with(self: &Rc<Self>, track: Track, drop_saved: bool) {
        let api = self.api.clone();
        let id = track.id.clone();
        let matched = self.matched_local_file(&track);
        let (track, downloaded, pick) = {
            let state = self.state.borrow();
            let known = known_duration(&state, &track);
            (
                api::with_known_duration(track, known),
                state.downloads.contains(&id),
                state.lyrics.picks.get(&id),
            )
        };
        let wrong: HashSet<Source> = pick.wrong.clone();
        let picked_source = pick.source;
        let hub_available = hub::has_pass() && !crate::http::held(hub::HOST);
        let hub_eligible = api::is_video_id(&track.id)
            && !track.is_local()
            && !track.upload
            && !track.is_episode()
            && !track.video;
        let work = async move {
            if !api::is_video_id(&track.id) {
                let path = PathBuf::from(&track.id);
                let lyrics = if crate::local::owns(&path) {
                    tokio::task::spawn_blocking(move || crate::local::lyrics(&path))
                        .await
                        .ok()
                        .flatten()
                } else {
                    None
                };
                return Ok(FetchedLyrics {
                    found: api::lyrics::Found {
                        lyrics: Vec::from_iter(lyrics),
                        whole: true,
                    },
                    saved_to_download: true,
                    from_cache: true,
                });
            }
            if drop_saved {
                let id_rm = track.id.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    downloads::remove_lyrics(&id_rm);
                    lyrics_cache::remove(&id_rm);
                    if let Some(path) = LocalCache::default().lyrics_path(&id_rm) {
                        let _ = std::fs::remove_file(path);
                    }
                })
                .await;
            }
            let cache_gen = lyrics_cache::generation();
            // Read embedded lyrics off-thread when a matched own file exists.
            let embedded = match matched.clone() {
                Some(path) if crate::local::owns(&path) => {
                    tokio::task::spawn_blocking(move || crate::local::lyrics(&path))
                        .await
                        .ok()
                        .flatten()
                }
                _ => None,
            };
            if !drop_saved
                && downloaded
                && let Some(lyrics) = downloads::read_lyrics(track.id.clone()).await
                && picked(&lyrics, picked_source, &wrong).is_some()
            {
                let lyrics = merge_embedded_lyrics(lyrics, embedded);
                return Ok(FetchedLyrics {
                    found: api::lyrics::Found {
                        lyrics,
                        whole: true,
                    },
                    saved_to_download: true,
                    from_cache: true,
                });
            }
            // Probe persistent disk LRU before touching the network; partial hits upgrade cleanly.
            let mut existing = Vec::new();
            if !drop_saved && !track.upload && !track.is_episode() {
                let id_disk = track.id.clone();
                if let Some(entry) =
                    tokio::task::spawn_blocking(move || lyrics_cache::get(&id_disk))
                        .await
                        .ok()
                        .flatten()
                {
                    let complete = entry.whole || !hub_available || track.video;
                    let usable_hit = picked(&entry.lyrics, picked_source, &wrong).is_some();
                    let confirmed_miss = entry.lyrics.is_empty() && wrong.is_empty();
                    if complete && (usable_hit || confirmed_miss) {
                        let lyrics = merge_embedded_lyrics(entry.lyrics, embedded);
                        // Copy a whole disk-cache hit beside the download if it lacked saved lyrics.
                        let saved_to_download = !downloaded || !entry.whole;
                        return Ok(FetchedLyrics {
                            found: api::lyrics::Found {
                                lyrics,
                                whole: entry.whole,
                            },
                            saved_to_download,
                            from_cache: true,
                        });
                    }
                    existing = entry.lyrics;
                }
            }
            match api.lyrics_with_existing(&track, existing, &wrong).await {
                Ok(mut found) => {
                    if !track.upload && !track.is_episode() {
                        let save_id = track.id.clone();
                        let save_lyrics = found.lyrics.clone();
                        let save_whole = found.whole;
                        tokio::task::spawn_blocking(move || {
                            lyrics_cache::put(&save_id, &save_lyrics, save_whole, cache_gen);
                        });
                    }
                    if let Some(ref _file) = matched
                        && !found.lyrics.is_empty()
                    {
                        let save_id = track.id.clone();
                        let save_lyrics = found.lyrics.clone();
                        tokio::task::spawn_blocking(move || {
                            LocalCache::default().keep_lyrics(&save_id, &save_lyrics);
                        });
                    }
                    found.lyrics = merge_embedded_lyrics(found.lyrics, embedded);
                    Ok(FetchedLyrics {
                        found,
                        saved_to_download: false,
                        from_cache: false,
                    })
                }
                Err(err) => {
                    // Offline fallback for matched local files: cached lyrics, then embedded tags.
                    if matched.is_some() {
                        let id_read = track.id.clone();
                        let cached = tokio::task::spawn_blocking(move || {
                            LocalCache::default().read_lyrics(&id_read)
                        })
                        .await
                        .ok()
                        .flatten()
                        .filter(|l| picked(l, picked_source, &wrong).is_some())
                        .unwrap_or_default();
                        let merged = merge_embedded_lyrics(cached, embedded);
                        if !merged.is_empty() {
                            return Ok(FetchedLyrics {
                                found: api::lyrics::Found {
                                    lyrics: merged,
                                    whole: false,
                                },
                                saved_to_download: true,
                                from_cache: true,
                            });
                        }
                    } else if let Some(file_lyrics) = embedded {
                        return Ok(FetchedLyrics {
                            found: api::lyrics::Found {
                                lyrics: vec![file_lyrics],
                                whole: false,
                            },
                            saved_to_download: true,
                            from_cache: true,
                        });
                    }
                    Err(err)
                }
            }
        };
        let handle = self.spawn(work, {
            let id = id.clone();
            move |app, result| app.lyrics_fetched(id, hub_eligible, result)
        });
        self.state.borrow_mut().lyrics.fetching.insert(id, handle);
    }

    /// Keeps a song just downloaded's lyrics beside it, from the panel's when
    /// it has them, else looked up in turn.
    pub(in crate::app) fn keep_download_lyrics(self: &Rc<Self>, track: Track) {
        let cached = self.state.borrow().lyrics.cache.peek(&track.id).cloned();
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
                    || lyrics.cache.peek(&t.id).is_some_and(|(_, whole)| *whole)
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
        let track = {
            let state = self.state.borrow();
            let known = known_duration(&state, &track);
            api::with_known_duration(track, known)
        };
        let api = self.api.clone();
        let id = track.id.clone();
        let cache_gen = lyrics_cache::generation();
        let work = async move {
            let mut existing = Vec::new();
            if !track.upload {
                let id_disk = track.id.clone();
                if let Some(entry) =
                    tokio::task::spawn_blocking(move || lyrics_cache::get(&id_disk))
                        .await
                        .ok()
                        .flatten()
                {
                    if entry.whole {
                        return Ok(api::lyrics::Found {
                            lyrics: entry.lyrics,
                            whole: true,
                        });
                    }
                    existing = entry.lyrics;
                }
            }
            let found = api
                .lyrics_with_existing(&track, existing, &HashSet::new())
                .await?;
            if !track.upload && !track.is_episode() {
                let save_id = track.id.clone();
                let save_lyrics = found.lyrics.clone();
                let save_whole = found.whole;
                tokio::task::spawn_blocking(move || {
                    lyrics_cache::put(&save_id, &save_lyrics, save_whole, cache_gen);
                });
            }
            Ok(found)
        };
        let handle = self.spawn(work, {
            let id = id.clone();
            move |app, result: api::Result<api::lyrics::Found>| {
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

    /// Saves a downloaded song's remote lyrics beside it, once every source was asked.
    fn keep_lyrics<L: Borrow<api::Lyrics>>(self: &Rc<Self>, id: &str, found: &[L], whole: bool) {
        if !whole || found.is_empty() || !self.state.borrow().downloads.contains(id) {
            return;
        }
        let lyrics: Vec<&api::Lyrics> = found
            .iter()
            .map(L::borrow)
            .filter(|l| l.source != api::lyrics::FROM_FILE)
            .collect();
        if lyrics.is_empty() {
            return;
        }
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
        hub_eligible: bool,
        result: api::Result<FetchedLyrics>,
    ) {
        let (from_cache, result) = match result {
            Ok(fetched) => {
                if !fetched.saved_to_download {
                    self.keep_lyrics(&id, &fetched.found.lyrics, fetched.found.whole);
                }
                let lyrics: Found = fetched.found.lyrics.into_iter().map(Rc::new).collect();
                (fetched.from_cache, Ok((lyrics, fetched.found.whole)))
            }
            Err(err) => (true, Err(err)),
        };
        let wants_pass = result.as_ref().is_ok_and(|(found, whole)| {
            should_check_lyrics_pass(
                hub_eligible,
                from_cache,
                *whole,
                found,
                hub::has_pass() && hub::wants_check(),
            )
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
                    lyrics.cache.set(id, (found.clone(), *whole));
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
        if wants_pass {
            self.check_lyrics_pass();
        }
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
            let shown = picked(&found, pick.source, &pick.wrong).cloned();
            let pick = match shown.as_ref() {
                Some(l) => pick.applied_to(Source::of(l)),
                None => pick,
            };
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
            let mut pick = lyrics.picks.get(id);
            pick.source = source;
            pick.tenths = 0;
            if !lyrics.picks.set(id, pick) {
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
        let (id, source) = {
            let mut guard = self.state.borrow_mut();
            let state = &mut *guard;
            let lyrics = &mut state.lyrics;
            let Some(id) = lyrics.shown_for.clone() else {
                return;
            };
            let mut pick = lyrics.picks.get(&id);
            // A pick not found shows other lyrics, which the timing then stays with.
            if pick
                .source
                .is_some_and(|s| !lyrics.found.iter().any(|l| Source::of(l) == Some(s)))
            {
                pick.source = Source::of(&lyrics.shown);
            }
            pick.tenths = tenths;
            if !lyrics.picks.set(&id, pick.clone()) {
                return;
            }
            lyrics.offset = pick.seconds();
            // A copy moved with the old timing.
            if let Some(kept) = state.sung_spans.get_mut(&id) {
                *kept = sung_as_picked(&lyrics.found, pick.clone());
            }
            let source = source_index(&sources(&lyrics.found), pick.source);
            (id, source)
        };
        // Live offset nudges replan any queued Automix blend straight away.
        self.push_queued_sung(&id);
        let ui = self.ui();
        let extras = ui.global::<LyricsExtras>();
        extras.set_source(source);
        extras.set_offset(tenths.into());
        self.persist_soon();
        self.show_lyric_line(f64::from(ui.get_np_position()));
    }

    /// Marks the currently shown source wrong, drops cached/saved lyrics, and refetches others.
    pub(in crate::app) fn report_wrong_lyrics(self: &Rc<Self>) {
        self.cancel_lyric_picking();
        let track = {
            let mut state = self.state.borrow_mut();
            let crate::app::State {
                lyrics,
                sung_spans,
                queue,
                ..
            } = &mut *state;
            let Some(id) = lyrics.shown_song().map(str::to_owned) else {
                return;
            };
            let Some(source) = Source::of(&lyrics.shown) else {
                return;
            };
            if !lyrics.picks.report_wrong(&id, source) {
                return;
            }
            lyrics.cache.remove(&id);
            if let Some(handle) = lyrics.fetching.remove(&id) {
                handle.abort();
            }
            sung_spans.remove(&id);
            let track = queue.current().filter(|t| t.id == id).cloned();
            lyrics.shown = Rc::default();
            lyrics.found.clear();
            lyrics.made.forget();
            track
        };
        self.persist_soon();
        let Some(track) = track else {
            return;
        };
        self.ui().set_lyrics_loading(true);
        self.fetch_lyrics_with(track, true);
    }

    fn show_lyrics(self: &Rc<Self>, lyrics: Rc<api::Lyrics>) {
        // Another song or source's lyrics no longer match a picked run.
        self.cancel_lyric_picking();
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
        let model = |line: &str, words: &[api::lyrics::Word]| {
            if words.is_empty() {
                return ModelRc::default();
            }
            ModelRc::new(VecModel::from_iter(words.iter().map(|word| LyricWord {
                text: word.text(line).into(),
                start: word.start,
                end: word.end,
            })))
        };
        let lines = lyrics.lines.iter().enumerate().map(|(i, text)| {
            let bg = lyrics.background.get(i).map_or("", String::as_str);
            LyricLine {
                text: text.into(),
                translation: extra(&lyrics.translations, i),
                romanised: extra(&lyrics.romanised, i),
                words: model(text, words.get(i).map_or(&[], Vec::as_slice)),
                background: extra(&lyrics.background, i),
                background_words: model(bg, lyrics.background_words(i)),
                trailing: lyrics.trailing.binary_search(&i).is_ok(),
                pickable: !api::lyrics::is_break(text),
            }
        });
        ui.set_lyrics(ModelRc::new(VecModel::from_iter(lines)));
        // A message is no lyrics, so offers neither.
        let found = self.state.borrow().lyrics.shown_song().is_some();
        let extras = ui.global::<LyricsExtras>();
        extras.set_has_translation(!lyrics.translations.is_empty() || found);
        extras.set_has_romanisation(
            !lyrics.romanised.is_empty() || found && romanise::wanted(&lyrics.lines),
        );
        extras.set_can_report_wrong(found && Source::of(&lyrics).is_some());
        extras.set_machine_translated(false);
        ui.global::<LyricShare>()
            .set_available(found && lyrics.lines.iter().any(|line| !api::lyrics::is_break(line)));
        ui.set_lyrics_synced(lyrics.is_synced());
        // Kept in English, as sources are told apart and saved by it.
        let source = if lyrics.source == api::lyrics::FROM_FILE {
            tr!("From your file").to_owned()
        } else {
            (lyrics.source.strip_prefix("Source: "))
                .map_or_else(|| lyrics.source.clone(), |site| tr!("Source: {}", site))
        };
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
                words.and_then(|words| words.map(|w| w.end).reduce(f32::max)),
                speed,
                // Until a track has started, the engine's position is not the bar's.
                state.playback.started,
                position,
            )
        };
        ui.set_lyrics_current(line);
        let playing = started && !self.player.is_paused() && !self.player.is_buffering();
        if let Some(until) = sung_until {
            let clock = ui.global::<LyricsClock>();
            clock.set_until(until);
            clock.set_at(position as f32);
            clock.set_rate(if playing { speed as f32 } else { 0.0 });
        }
        if let Some(wait) = wait.filter(|&wait| wait > 0.0 && wait < TICK.as_secs_f64())
            && playing
        {
            let weak = Rc::downgrade(self);
            self.lyric_timer.start(
                TimerMode::SingleShot,
                Duration::from_secs_f64(wait).max(MIN_LYRIC_WAIT),
                move || {
                    if let Some(app) = weak.upgrade() {
                        app.show_lyric_line(app.position());
                    }
                },
            );
        } else {
            self.lyric_timer.stop();
        }
    }

    /// Runs Cloudflare's check for the hub's pass when it's due, while the
    /// window is on screen, as it passes only there.
    fn check_lyrics_pass(self: &Rc<Self>) {
        let ui = self.ui();
        // Stay out of the way while a sign-in window is open.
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
        let pick = |source, tenths| Pick {
            source,
            tenths,
            wrong: Default::default(),
        };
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
        let mut wrong_pick = pick(None, 15);
        wrong_pick.wrong.insert(Source::YouTube);
        assert_eq!(
            sung_as_picked(&found, wrong_pick),
            Some(vec![21.5..23.5]),
            "automatic skips sources reported wrong"
        );
        assert_eq!(sung_as_picked::<api::Lyrics>(&[], pick(None, 15)), None);
    }

    #[test]
    fn merges_embedded_file_lyrics_with_synced_beating_plain() {
        let plain_remote = api::Lyrics::plain("Remote plain", "Source: YouTube".into());
        let synced_remote = api::Lyrics {
            lines: vec!["Remote synced".into()],
            starts: vec![1.0],
            source: "Source: LRCLIB".into(),
            ..Default::default()
        };
        let plain_file = api::Lyrics::plain("File plain", api::lyrics::FROM_FILE.into());
        let synced_file = api::Lyrics {
            lines: vec!["File synced".into()],
            starts: vec![1.0],
            source: api::lyrics::FROM_FILE.into(),
            ..Default::default()
        };

        // Synced embedded file lyrics beat plain remote lyrics.
        let merged = merge_embedded_lyrics(vec![plain_remote.clone()], Some(synced_file.clone()));
        assert_eq!(merged[0].source, api::lyrics::FROM_FILE);
        assert_eq!(merged.len(), 2);

        // Synced remote lyrics stay first ahead of plain embedded lyrics.
        let merged = merge_embedded_lyrics(vec![synced_remote.clone()], Some(plain_file.clone()));
        assert_eq!(merged[0].source, "Source: LRCLIB");
        assert_eq!(merged[1].source, api::lyrics::FROM_FILE);

        // Existing FROM_FILE entry is deduplicated cleanly.
        let merged = merge_embedded_lyrics(vec![plain_file, plain_remote], Some(synced_file));
        assert_eq!(
            merged
                .iter()
                .filter(|l| l.source == api::lyrics::FROM_FILE)
                .count(),
            1
        );
    }

    #[test]
    fn translation_mode_cycles_and_wrong_report_skips_reported_sources() {
        use settings::LyricsTranslation;

        assert_eq!(LyricsTranslation::Off.next(), LyricsTranslation::Under);
        assert_eq!(LyricsTranslation::Under.next(), LyricsTranslation::Only);
        assert_eq!(LyricsTranslation::Only.next(), LyricsTranslation::Off);
        assert!(!LyricsTranslation::Off.is_on());
        assert!(LyricsTranslation::Under.is_on());
        assert!(LyricsTranslation::Only.is_on());

        // Mirrors UI rule in `lyrics.slint`: Only displays translation (falling back to original)
        // and suppresses word sweep & romanisation.
        let line_for = |orig: &'static str, trans: &'static str, mode: LyricsTranslation| {
            let main = if mode == LyricsTranslation::Only && !trans.is_empty() {
                trans
            } else {
                orig
            };
            let under = (mode == LyricsTranslation::Under && !trans.is_empty()).then_some(trans);
            let show_words = mode != LyricsTranslation::Only;
            (main, under, show_words)
        };
        assert_eq!(
            line_for("Hola", "Hello", LyricsTranslation::Off),
            ("Hola", None, true)
        );
        assert_eq!(
            line_for("Hola", "Hello", LyricsTranslation::Under),
            ("Hola", Some("Hello"), true)
        );
        assert_eq!(
            line_for("Hola", "Hello", LyricsTranslation::Only),
            ("Hello", None, false)
        );
        assert_eq!(
            line_for("Instrumental", "", LyricsTranslation::Only),
            ("Instrumental", None, false),
            "falls back to original when translation is missing"
        );

        // Reporting wrong records the source and excludes it from automatic selection.
        let mut picks = settings::LyricsPicks::default();
        let found = vec![
            api::Lyrics::plain("YouTube", "Source: YouTube".into()),
            api::Lyrics::plain("KuGou", "Source: KuGou".into()),
            api::Lyrics::plain("File", api::lyrics::FROM_FILE.into()),
        ];
        assert!(picks.report_wrong("song1", Source::YouTube));
        let pick = picks.get("song1");
        let chosen = picked(&found, pick.source, &pick.wrong).unwrap();
        assert_eq!(chosen.source, "Source: KuGou");

        assert!(picks.report_wrong("song1", Source::KuGou));
        let pick = picks.get("song1");
        let chosen = picked(&found, pick.source, &pick.wrong).unwrap();
        assert_eq!(chosen.source, api::lyrics::FROM_FILE);
    }

    #[test]
    fn memory_cache_evicts_least_recently_used_past_cache_limit() {
        let mut lyrics = Lyrics::default();
        for i in 0..CACHE_LIMIT {
            lyrics.cache.set(format!("song-{i}"), (Vec::new(), true));
        }
        // Touching song-0 promotes it ahead of song-1.
        assert!(lyrics.cache.get("song-0").is_some());
        lyrics.cache.set("song-new".into(), (Vec::new(), true));
        assert!(lyrics.has_cached("song-0"));
        assert!(!lyrics.has_cached("song-1"), "oldest untouched entry went");
        assert!(lyrics.has_cached("song-new"));
        assert_eq!(lyrics.cache.len(), CACHE_LIMIT);
    }

    #[test]
    fn gates_lyrics_pass_check_to_live_fetches_without_word_timing() {
        let plain = [Rc::new(api::Lyrics::plain(
            "Hello",
            "Source: YouTube".into(),
        ))];
        let word_synced = [Rc::new(api::Lyrics {
            lines: vec!["Hello".into()],
            starts: vec![1.0],
            words: vec![vec![api::lyrics::Word {
                byte_start: 0,
                byte_end: 5,
                start: 1.0,
                end: 2.0,
            }]],
            source: "Source: lrc.red".into(),
            ..Default::default()
        })];
        assert!(should_check_lyrics_pass(true, false, false, &plain, false));
        assert!(!should_check_lyrics_pass(true, true, true, &plain, false));
        assert!(should_check_lyrics_pass(true, true, false, &plain, false));
        assert!(!should_check_lyrics_pass(
            true,
            true,
            false,
            &word_synced,
            false
        ));
        assert!(!should_check_lyrics_pass(false, false, false, &plain, true));
        assert!(!should_check_lyrics_pass(
            true,
            false,
            true,
            &word_synced,
            false
        ));
        assert!(should_check_lyrics_pass(
            true,
            false,
            true,
            &word_synced,
            true
        ));
        assert!(!should_check_lyrics_pass(
            true,
            true,
            true,
            &word_synced,
            true
        ));
    }
}
