//! Songs downloaded to play offline, and the user's own music in the
//! folders they add.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use slint::{ComponentHandle, Model, SharedString};

use crate::app::{App, State, browse::page::track_list_page, playback::premium_state::PREMIUM_NO};
use crate::{
    Api as ApiGlobal, PageHeaderState, RowKind,
    api::{self, Header, Page, QueueMode, Route, Section, Track},
    audio::Normalise,
    audio_cache::AudioCache,
    downloads::Saved,
    i18n::{tr, trn},
    local::{self, cache::LocalCache},
    platform::file_dialog::Pick,
    settings::Quality,
    streams::{self, ResolvedStream, sabr::Cancel},
};

/// How long a song waits on its own FLAC file before it streams.
const OWN_FLAC_WAIT: Duration = Duration::from_secs(2);

/// Reads the folders' music, saving what changed, with the library's
/// revision. The folders are read once locked, so a scan waiting behind
/// another never lists a folder taken away meanwhile. Blocking.
fn scan_library(library: &Mutex<Option<local::Library>>) -> (Vec<Track>, u64) {
    let mut library = library.lock().unwrap_or_else(PoisonError::into_inner);
    let library = library.get_or_insert_with(local::Library::load);
    let (tracks, changed) = library.scan(&local::folders());
    if changed {
        library.save();
    }
    (tracks, library.revision())
}

/// Builds the Downloads page from permanent downloads plus heard songs still in the audio cache,
/// with a header alone while a `batching` download has yet to finish one.
pub(super) fn downloads_page<'a>(
    downloaded: Vec<Track>,
    heard: impl IntoIterator<Item = &'a Track>,
    cached_ids: &HashSet<String>,
    batching: bool,
) -> Option<Page> {
    let held: HashSet<&str> = downloaded.iter().map(|t| t.id.as_str()).collect();
    let saved_while_playing: Vec<Track> = heard
        .into_iter()
        .filter(|t| cached_ids.contains(&t.id) && !held.contains(t.id.as_str()))
        .cloned()
        .collect();
    if !batching && downloaded.is_empty() && saved_while_playing.is_empty() {
        return None;
    }
    let meta = if downloaded.is_empty() {
        String::new()
    } else {
        api::songs(downloaded.len() as u64)
    };
    let mut sections = Vec::with_capacity(2);
    if !downloaded.is_empty() {
        sections.push(Section::Tracks {
            title: String::new(),
            tracks: downloaded,
            mode: QueueMode::Section,
            numbered: false,
        });
    }
    if !saved_while_playing.is_empty() {
        sections.push(Section::Tracks {
            title: tr!("Saved while playing").to_owned(),
            tracks: saved_while_playing,
            mode: QueueMode::Section,
            numbered: false,
        });
    }
    Some(Page {
        header: Some(Header {
            label: tr!("Offline").to_owned(),
            title: tr!("Downloads").to_owned(),
            meta,
            ..Default::default()
        }),
        sections,
        ..Default::default()
    })
}

/// The song downloading and how many were queued, while a batch of them is under way.
fn download_count(total: usize, left: usize) -> Option<(usize, usize)> {
    (total > 1 && left > 0).then(|| (total.saturating_sub(left) + 1, total))
}

/// What `route`'s header says of the downloads: on Downloads, and on the page
/// a batch came from.
pub(in crate::app) fn download_progress(state: &State, route: &Route) -> SharedString {
    let shown = *route == Route::Downloads || state.download_page.as_ref() == Some(route);
    match download_count(state.download_total, state.download_queue.len()) {
        Some((n, total)) if shown => tr!("Downloading {} of {}", n, total).into(),
        _ => SharedString::new(),
    }
}

/// A local file plays as the decoders find it, which the badge names by
/// its extension.
fn local_stream(path: &Path) -> ResolvedStream {
    ResolvedStream {
        codec: path
            .extension()
            .map(|e| e.to_string_lossy().into_owned())
            .unwrap_or_default(),
        file: Some(path.to_owned()),
        ..Default::default()
    }
}

impl App {
    /// The user's own local file matched to `track`, if `own_flacs` is enabled.
    pub(in crate::app) fn matched_local_file(&self, track: &Track) -> Option<PathBuf> {
        let own = self.own_flacs.borrow();
        let matches = &own.as_ref()?.1;
        if !api::is_video_id(&track.id) || self.own_flacs_failed.borrow().contains(&track.id) {
            return None;
        }
        let (path, _) = matches.find(track)?;
        Some(PathBuf::from(path))
    }

    /// Keeps YouTube's cover in `LocalCache` for a matched file with none of its
    /// own; embedded art is read from the file when shown, never copied.
    pub(in crate::app) fn keep_matched_cover(self: &Rc<Self>, track: &Track) {
        let Some(local_file) = self.matched_local_file(track) else {
            return;
        };
        let checked_key = local_file.to_string_lossy().into_owned();
        if self.embedded_cover_checked.borrow().contains(&checked_key) {
            return;
        }
        let id = track.id.clone();
        let url = track.large_thumb().filter(|u| crate::http::allowed(u));
        let rt = self.rt.clone();
        self.spawn(
            async move {
                let cache = LocalCache::default();
                let path = cache.cover_path(&id)?;
                let (probe, probe_id) = (cache.clone(), id.clone());
                // Some(true): the file has its own cover; Some(false): YouTube's is kept already.
                // Only its own cover or no thumbnail settles it; a kept one can be removed.
                let found = rt
                    .spawn_blocking(move || {
                        if path.is_file() {
                            return Some(false);
                        }
                        probe.read_cover(&probe_id, Some(&local_file)).map(|_| true)
                    })
                    .await
                    .ok()
                    .flatten();
                if let Some(embedded) = found {
                    return embedded.then_some(());
                }
                // No cover of its own and no thumbnail either: nothing to retry.
                let Some(url) = url else {
                    return Some(());
                };
                let bytes = match crate::http::client()
                    .get(&url)
                    .timeout(Duration::from_secs(20))
                    .send()
                    .await
                    .and_then(reqwest::Response::error_for_status)
                {
                    Ok(response) => crate::http::body(response, 10 << 20).await.ok(),
                    Err(_) => None,
                };
                if let Some(bytes) = bytes {
                    let _ = rt
                        .spawn_blocking(move || {
                            cache.keep_cover(&id, &bytes);
                        })
                        .await;
                }
                None
            },
            move |app, settled| {
                if settled.is_some() {
                    app.embedded_cover_checked.borrow_mut().insert(checked_key);
                }
            },
        );
    }

    /// Loads offline cover bytes from `LocalCache` or tags, decoded single-copy with accent only.
    pub(in crate::app) fn load_matched_offline_cover(
        self: &Rc<Self>,
        video_id: String,
        local_file: PathBuf,
        edge: u32,
        apply: impl FnOnce(&Rc<Self>, slint::Image, Option<slint::Color>) + 'static,
    ) {
        let target = crate::images::target_pixels(edge);
        self.spawn(
            async move {
                // Probe cached or embedded cover bytes before taking a decode slot.
                let bytes = tokio::task::spawn_blocking(move || {
                    LocalCache::default().read_cover(&video_id, Some(&local_file))
                })
                .await
                .ok()??;
                let slot = crate::images::acquire_decode_slot().await?;
                tokio::task::spawn_blocking(move || {
                    let _slot = slot;
                    let (buf, ..) = crate::images::decode(&bytes, target, crate::images::ROW)?;
                    let accent = (edge != crate::images::COVER)
                        .then(|| crate::images::accent_from_rgba(&buf))
                        .flatten();
                    Some((buf, accent))
                })
                .await
                .ok()?
            },
            move |app, decoded| {
                if let Some((buf, accent)) = decoded {
                    apply(app, slint::Image::from_rgba8(buf), accent);
                }
            },
        );
    }

    /// `video_id`'s song among the user's own FLAC files, while the setting
    /// is on and its file hasn't failed this run, once its file is found there.
    pub(in crate::app) fn own_flac(
        self: &Rc<Self>,
        video_id: &str,
    ) -> Option<impl Future<Output = Option<ResolvedStream>> + Send + use<>> {
        let matches = Arc::clone(&self.own_flacs.borrow().as_ref()?.1);
        // A local track plays from its own file.
        if !api::is_video_id(video_id) || self.own_flacs_failed.borrow().contains(video_id) {
            return None;
        }
        let (path, loudness_db) = {
            let state = self.state.borrow();
            // As the queue has it, with the names and length it is matched by.
            let song = state.queue.items().find(|t| t.id == video_id)?;
            let (path, loudness) = matches.find(song)?;
            (path.to_owned(), loudness)
        };
        let loudness_db = loudness_db.or_else(|| self.youtube_loudness(video_id));
        Some(async move {
            let file = PathBuf::from(&path);
            let found = move || (local::owns(&file) && file.is_file()).then_some(file);
            // Off Tokio's workers, and not for long, as a share may have gone
            // to sleep since it was read.
            match tokio::time::timeout(OWN_FLAC_WAIT, tokio::task::spawn_blocking(found)).await {
                Ok(found) => Some(ResolvedStream {
                    loudness_db,
                    ..local_stream(&found.ok()??)
                }),
                Err(_) => {
                    matches.stall(&path);
                    None
                }
            }
        })
    }

    /// YouTube's loudness for `id`, for its own file without ReplayGain. Asked
    /// once, off the song's path, so known by the time it follows another;
    /// one started first plays as it is.
    fn youtube_loudness(self: &Rc<Self>, id: &str) -> Option<f32> {
        if let Some(&known) = self.own_flacs_loudness.borrow().get(id) {
            return known;
        }
        if self.state.borrow().settings.normalise == Normalise::Off {
            return None;
        }
        let (api, id, video_id) = (self.api.clone(), id.to_owned(), id.to_owned());
        (self.own_flacs_loudness.borrow_mut()).insert(id.clone(), None);
        let ask = async move {
            let visitor = api.visitor_data(false).await?;
            match streams::loudness(&video_id, &visitor).await {
                Ok(db) => Ok(db),
                // One these clients never play, as an upload, has none to give.
                Err(e) if e.lasting => Ok(None),
                Err(e) => Err(e.message),
            }
        };
        self.spawn(ask, move |app, loudness| {
            let mut known = app.own_flacs_loudness.borrow_mut();
            match loudness {
                Ok(db) => known.insert(id, db),
                // Asked again next time.
                Err(_) => known.remove(&id),
            };
        });
        None
    }

    /// Whether `file`, playing as `id`, was the user's own FLAC of the song,
    /// which then streams for the rest of the run.
    pub(in crate::app) fn own_flac_failed(&self, id: &str, file: &Path) -> bool {
        let own = api::is_video_id(id) && local::owns(file);
        if own {
            self.own_flacs_failed.borrow_mut().insert(id.to_owned());
        }
        own
    }

    /// Plays songs from the user's own audio files, or stops and clears their offline cache.
    pub(in crate::app) fn set_own_flacs(self: &Rc<Self>, on: bool) {
        self.update_settings(|s| s.own_flacs = on);
        // The next track, queued from one or the other, is queued again.
        self.unqueue_next();
        if !on {
            self.embedded_cover_checked.borrow_mut().clear();
            self.rt.spawn_blocking(|| {
                LocalCache::default().clear();
            });
        }
        self.local_files_changed();
    }

    /// The file `id` plays from: a local file's own path, or its download.
    pub(in crate::app) fn offline_stream(self: &Rc<Self>, id: &str) -> Option<ResolvedStream> {
        let path = Path::new(id);
        if local::owns(path) {
            return Some(local_stream(path));
        }
        let (stream, gone) = {
            let mut state = self.state.borrow_mut();
            let stream = state.downloads.stream(id);
            let gone = stream.is_none() && state.downloads.remove(id);
            (stream, gone)
        };
        if gone {
            log::warn!("a downloaded song's file has gone; streaming it instead");
            self.downloads_changed();
        }
        stream
    }

    /// Queues `tracks` to download one after another, skipping those
    /// downloaded or on their way.
    pub(in crate::app) fn download(self: &Rc<Self>, tracks: Vec<Track>) {
        self.queue_downloads(tracks, None);
    }

    /// An album's or playlist's songs, its page then showing how far they've got.
    pub(in crate::app) fn download_page(self: &Rc<Self>, tracks: Vec<Track>, route: Route) {
        self.queue_downloads(tracks, Some(route));
    }

    fn queue_downloads(self: &Rc<Self>, tracks: Vec<Track>, page: Option<Route>) {
        let (added, waiting) = {
            let mut state = self.state.borrow_mut();
            let before = state.download_queue.len();
            let mut waiting = false;
            for track in tracks {
                if state.download_queue.iter().any(|t| t.id == track.id) {
                    waiting = true;
                } else if !state.downloads.contains(&track.id) && api::is_video_id(&track.id) {
                    state.download_queue.push_back(track);
                }
            }
            let added = state.download_queue.len() - before;
            if before == 0 {
                state.download_total = 0;
            }
            state.download_total += added;
            if added > 0 && page.is_some() {
                state.download_page = page;
            }
            (added, waiting)
        };
        match added {
            0 if waiting => self.toast(tr!("Already downloading")),
            0 => self.toast(tr!("Already downloaded")),
            1 => self.toast(tr!("Downloading the song")),
            n => self.toast(trn!(
                "Downloading {n} song",
                "Downloading {n} songs",
                n as u64
            )),
        }
        self.show_download_progress();
        self.download_next();
    }

    /// Stops the song downloading and drops those waiting; finished ones stay.
    pub(in crate::app) fn cancel_downloads(self: &Rc<Self>) {
        {
            let state = &mut *self.state.borrow_mut();
            if let Some(cancel) = &state.downloading {
                cancel.cancel();
            }
            // The one under way leaves now too, so a batch queued behind it counts only its own.
            state.download_queue.clear();
            state.download_total = 0;
            state.download_page = None;
        }
        self.show_download_progress();
    }

    /// Shows the open page how far the downloads have got, where it should.
    fn show_download_progress(self: &Rc<Self>) {
        let progress = {
            let state = self.state.borrow();
            download_progress(&state, &state.route)
        };
        let ui = self.ui();
        let header = ui.global::<PageHeaderState>();
        let reshow = header.get_download_progress().is_empty() != progress.is_empty();
        header.set_download_progress(progress);
        // An empty Downloads page only has a header for the progress while a batch runs.
        if reshow {
            self.refresh_downloads_page();
        }
    }

    /// Starts the first queued download unless one is under way. Adopts a complete
    /// `AudioCache` copy before calling `/player` so played tracks download with zero wire cost.
    fn download_next(self: &Rc<Self>) {
        let (track, quality, allow_premium, cancel) = {
            let mut state = self.state.borrow_mut();
            if state.downloading.is_some() || state.removing_downloads > 0 {
                return;
            }
            let Some(track) = state.download_queue.front().cloned() else {
                return;
            };
            let cancel = Arc::new(Cancel::default());
            state.downloading = Some(Arc::clone(&cancel));
            let quality = state.settings.quality;
            let allow_premium = state.signed_in
                && !track.video
                && quality == Quality::High
                && self.premium.status() != PREMIUM_NO;
            (track, quality, allow_premium, cancel)
        };
        if !track.upload && AudioCache::default().may_hold(&track.id) {
            let probe_track = track.clone();
            let adopt = self.rt.spawn_blocking(move || {
                let cache = AudioCache::default();
                let mut stream = cache.find(&probe_track.id, quality, allow_premium)?;
                let src = stream.file.take()?;
                match Saved::adopt(probe_track, stream, src) {
                    Ok(saved) => {
                        cache.remove(&saved.track.id);
                        Some(saved)
                    }
                    Err(e) => {
                        log::debug!("could not adopt cached download; resolving fresh: {e}");
                        None
                    }
                }
            });
            self.spawn(adopt, move |app, result| match result {
                Ok(Some(saved)) => app.download_done(Ok(saved)),
                _ => app.resolve_download(track, cancel),
            });
            return;
        }
        self.resolve_download(track, cancel);
    }

    fn resolve_download(self: &Rc<Self>, track: Track, cancel: Arc<Cancel>) {
        let resolve = self.keeping_future(&track);
        self.spawn(resolve, move |app, result| match result {
            Ok(stream) if !cancel.is_cancelled() => app.save_download(track, stream, cancel),
            Ok(_) => app.download_done(Err((track.title, String::new()))),
            Err(e) => app.download_done(Err((track.title, e))),
        });
    }

    fn save_download(self: &Rc<Self>, track: Track, stream: ResolvedStream, cancel: Arc<Cancel>) {
        let (source, refresh) = self.remote_source(&track.id, stream.clone());
        let title = track.title.clone();
        // Blocking, as the player's download is, so off Tokio's workers.
        let save = self
            .rt
            .spawn_blocking(move || Saved::fetch(track, stream, source, refresh, cancel));
        self.spawn(save, move |app, result| {
            let result = result
                .unwrap_or_else(|_| Err("the download stopped".into()))
                .map_err(|e| (title, e));
            app.download_done(result);
        });
    }

    fn download_done(self: &Rc<Self>, result: Result<Saved, (String, String)>) {
        let (finished, cancelled) = {
            let mut state = self.state.borrow_mut();
            let cancelled = (state.downloading.take()).is_some_and(|c| c.is_cancelled());
            // A cancel already took it off the queue.
            if !cancelled {
                state.download_queue.pop_front();
            }
            let finished = state.download_queue.is_empty();
            if finished {
                state.download_page = None;
            }
            (finished, cancelled)
        };
        match result {
            // Done before the cancel reached it, so kept.
            Ok(saved) => {
                let track = saved.track.clone();
                self.state.borrow_mut().downloads.insert(saved);
                self.downloads_changed();
                self.keep_download_lyrics(track.clone());
                self.prefetch_sponsorblock(track);
                if finished && !cancelled {
                    self.toast(tr!("Downloads are ready to play offline"));
                }
            }
            Err(_) if cancelled => {}
            Err((title, e)) => {
                self.toast(tr!("Couldn't download \u{201c}{}\u{201d}: {}", title, e))
            }
        }
        self.show_download_progress();
        self.download_next();
    }

    /// Queues a batch of selected tracks for offline download.
    pub(in crate::app) fn download_tracks_batch(self: &Rc<Self>, tracks: Vec<Track>) {
        if !tracks.is_empty() {
            self.download(tracks);
        }
    }

    pub(in crate::app) fn remove_download(self: &Rc<Self>, id: &str) {
        let removed = {
            let mut state = self.state.borrow_mut();
            // Its file is going, so it's prefetched afresh.
            state.playback.prefetched.remove(id);
            state.downloads.remove(id)
        };
        if removed {
            self.drop_download_lyrics(id);
            self.downloads_changed();
        }
    }

    /// Removes multiple downloaded tracks in one save and UI refresh.
    pub(in crate::app) fn remove_downloads_batch(self: &Rc<Self>, ids: &[String]) {
        let mut removed = Vec::new();
        let mut taken = Vec::new();
        {
            let mut state = self.state.borrow_mut();
            for id in ids {
                state.playback.prefetched.remove(id.as_str());
                if let Some(saved) = state.downloads.take(id) {
                    taken.push(saved);
                    removed.push(id.clone());
                }
            }
            if removed.is_empty() {
                return;
            }
            state.removing_downloads += 1;
        }
        // A big batch deletes many files, so not on the UI thread. Files are
        // named by id, so a re-download waits for the delete to finish.
        let delete = self
            .rt
            .spawn_blocking(move || taken.iter().for_each(Saved::remove_files));
        self.spawn(delete, |app, _| {
            app.state.borrow_mut().removing_downloads -= 1;
            app.download_next();
        });
        for id in &removed {
            self.drop_download_lyrics(id);
        }
        self.downloads_changed();
        self.toast(trn!(
            "Removed {n} download",
            "Removed {n} downloads",
            removed.len() as u64
        ));
    }

    fn downloads_changed(self: &Rc<Self>) {
        self.state.borrow().downloads.save();
        self.show_downloaded();
        self.refresh_downloads_page();
    }

    /// Marks the rows and the playing song as downloaded or not, after one changed.
    fn show_downloaded(&self) {
        let state = self.state.borrow();
        let ui = self.ui();
        let api = ui.global::<ApiGlobal>();
        api.set_playing_downloaded(state.downloads.contains(&api.get_playing_id()));
        for i in 0..self.queue_model.row_count() {
            if let Some(mut item) = self.queue_model.row_data(i) {
                let downloaded = state.downloads.contains(&item.id);
                if std::mem::replace(&mut item.downloaded, downloaded) != downloaded {
                    self.queue_model.set_row_data(i, item);
                }
            }
        }
        if !ui.get_page_loading()
            && ui.get_page_error().is_empty()
            && state.page.header.is_some()
            && self.find_row(RowKind::Header).is_some()
        {
            let header = state.page.header_tracks();
            let all = !header.is_empty() && header.iter().all(|t| state.downloads.contains(&t.id));
            let hdr = ui.global::<PageHeaderState>();
            if hdr.get_downloaded() != all {
                hdr.set_downloaded(all);
            }
        }
        for i in 0..self.rows().row_count() {
            let Some(mut row) = self.rows().row_data(i) else {
                continue;
            };
            let changed = match row.kind {
                RowKind::Track => {
                    let downloaded = state.downloads.contains(&row.track.id);
                    std::mem::replace(&mut row.track.downloaded, downloaded) != downloaded
                }
                // Changed in the shelf's own model, so the row itself isn't.
                RowKind::Songs => {
                    for t in 0..row.tracks.row_count() {
                        if let Some(mut track) = row.tracks.row_data(t) {
                            let downloaded = state.downloads.contains(&track.id);
                            if std::mem::replace(&mut track.downloaded, downloaded) != downloaded {
                                row.tracks.set_row_data(t, track);
                            }
                        }
                    }
                    false
                }
                _ => false,
            };
            if changed {
                self.rows().set_row_data(i, row);
            }
        }
    }

    pub(in crate::app) fn show_downloads(self: &Rc<Self>) {
        let cache = AudioCache::default();
        if let Some(cached_ids) = cache.ready_complete_ids() {
            self.show_downloads_with(&cached_ids);
            return;
        }
        // Startup sweep hasn't finished yet, so show permanent downloads now and fill cached ones off-thread.
        self.show_downloads_with(&HashSet::new());
        let generation = self.state.borrow().page_generation;
        let scan = self.rt.spawn_blocking(move || cache.complete_ids());
        self.spawn(scan, move |app, result| {
            let Ok(cached_ids) = result else { return };
            let still_here = {
                let state = app.state.borrow();
                state.route == Route::Downloads && state.page_generation == generation
            };
            if still_here && !cached_ids.is_empty() {
                app.prepare_reshow();
                app.show_downloads_with(&cached_ids);
            }
        });
    }

    fn show_downloads_with(self: &Rc<Self>, cached_ids: &HashSet<String>) {
        let page = {
            let state = self.state.borrow();
            let batching =
                download_count(state.download_total, state.download_queue.len()).is_some();
            downloads_page(
                state.downloads.tracks(),
                state.history.heard(),
                cached_ids,
                batching,
            )
        };
        self.show_or_empty(page, tr!("Songs you download will show up here."));
    }

    /// Shows the Downloads page again where it was scrolled, should it be open.
    fn refresh_downloads_page(self: &Rc<Self>) {
        if self.state.borrow().route != Route::Downloads {
            return;
        }
        self.prepare_reshow();
        self.show_downloads();
    }

    /// Lists the folders' music, reading only files new since the last time.
    pub(in crate::app) fn load_local_files(self: &Rc<Self>, generation: u64) {
        if self.state.borrow().settings.local_folders.is_empty() {
            self.show_or_empty(None, tr!("Add a folder of your music to play it here."));
            return;
        }
        let library = Arc::clone(&self.local);
        let scan = self.rt.spawn_blocking(move || scan_library(&library));
        self.spawn(scan, move |app, scanned| {
            if app.state.borrow().page_generation == generation {
                let (tracks, revision) = scanned.unwrap_or_default();
                app.show_local_files(tracks, revision);
            }
        });
    }

    fn show_local_files(self: &Rc<Self>, tracks: Vec<Track>, revision: u64) {
        self.local_shown.set(revision);
        let page = track_list_page(tr!("On this PC"), tr!("Local files"), tracks);
        self.show_or_empty(page, tr!("No music was found in your folders."));
    }

    fn next_own_flacs_generation(&self) -> u64 {
        let next = self.own_flacs_generation.get().wrapping_add(1);
        self.own_flacs_generation.set(next);
        next
    }

    /// Installs freshly built local FLAC matches and re-queues the next track if its file changed.
    fn apply_own_flacs(self: &Rc<Self>, flacs: Option<(u64, Arc<local::Matches>)>) {
        if flacs.is_some() && self.state.borrow().settings.own_flacs {
            let old = self.own_flacs.replace(flacs);
            self.own_flacs_failed.borrow_mut().clear();
            self.embedded_cover_checked.borrow_mut().clear();
            let differs = (self.state.borrow().queue.peek_next()).is_some_and(|next| {
                let new = self.own_flacs.borrow();
                let was = old.as_ref().and_then(|(_, m)| m.find(next));
                was != new.as_ref().and_then(|(_, m)| m.find(next))
            });
            if differs {
                self.unqueue_next();
            }
        }
    }

    /// Rebuilds `own_flacs` from the in-memory scan with current manual match overrides.
    pub(in crate::app) fn reload_own_flacs_with_overrides(self: &Rc<Self>) {
        let matches_gen = self.next_own_flacs_generation();
        let overrides = {
            let state = self.state.borrow();
            if !state.settings.own_flacs || state.settings.local_folders.is_empty() {
                drop(state);
                self.own_flacs.take();
                return;
            }
            state.local_matches.clone()
        };
        // Mark the cached revision dirty so a concurrent folder scan still rebuilds with these overrides.
        if let Some((revision, _)) = self.own_flacs.borrow_mut().as_mut() {
            *revision = u64::MAX;
        }
        let library = Arc::clone(&self.local);
        let rebuild = self.rt.spawn_blocking(move || {
            let mut library = library.lock().unwrap_or_else(PoisonError::into_inner);
            let library = library.get_or_insert_with(local::Library::load);
            (
                library.revision(),
                Arc::new(local::Matches::with_overrides(library, &overrides)),
            )
        });
        self.spawn(rebuild, move |app, result| {
            if app.own_flacs_generation.get() != matches_gen {
                return;
            }
            if let Ok(flacs) = result {
                app.apply_own_flacs(Some(flacs));
            }
        });
    }

    /// After files in the folders came, went or changed, as at the start:
    /// songs whose files have gone leave the queue, and Local files is read
    /// again should it be open, as are the FLAC files songs play from. One
    /// check runs at a time, and changes meanwhile bring one more.
    pub(in crate::app) fn local_files_changed(self: &Rc<Self>) {
        let matching = {
            let settings = &self.state.borrow().settings;
            settings.own_flacs && !settings.local_folders.is_empty()
        };
        if !matching {
            self.next_own_flacs_generation();
            self.own_flacs.take();
        }
        if self.local_check.get().is_some() {
            self.local_check.set(Some(true));
            return;
        }
        let (paths, scan, shown, generation, overrides) = {
            let state = self.state.borrow();
            let paths: HashSet<String> = (state.queue.items())
                .filter(|t| t.is_local())
                .map(|t| t.id.clone())
                .collect();
            let shown =
                state.route == Route::LocalFiles && !state.settings.local_folders.is_empty();
            let scan = (matching || shown).then(|| Arc::clone(&self.local));
            let overrides = matching.then(|| state.local_matches.clone());
            (paths, scan, shown, state.page_generation, overrides)
        };
        if paths.is_empty() && scan.is_none() {
            return;
        }
        let matches_gen = matching.then(|| self.next_own_flacs_generation());
        // Read again only once the library changed.
        let read = (self.own_flacs.borrow().as_ref()).map(|(revision, _)| *revision);
        self.local_check.set(Some(false));
        let check = self.rt.spawn_blocking(move || {
            let scanned = scan.as_deref().map(scan_library);
            let flacs = scan.zip(overrides).and_then(|(library, overrides)| {
                let library = library.lock().unwrap_or_else(PoisonError::into_inner);
                let library = library.as_ref()?;
                let revision = library.revision();
                (read != Some(revision)).then(|| {
                    (
                        revision,
                        Arc::new(local::Matches::with_overrides(library, &overrides)),
                    )
                })
            });
            (local::gone(paths), scanned, flacs)
        });
        self.spawn(check, move |app, result| {
            let again = app.local_check.take() == Some(true);
            if let Ok((gone, scanned, flacs)) = result {
                if matches_gen == Some(app.own_flacs_generation.get()) {
                    app.apply_own_flacs(flacs);
                }
                if !gone.is_empty() {
                    app.remove_gone(&gone);
                }
                if let Some((tracks, revision)) = scanned.filter(|_| shown)
                    && revision != app.local_shown.get()
                    && app.state.borrow().page_generation == generation
                {
                    let ui = app.ui();
                    {
                        let mut state = app.state.borrow_mut();
                        // A page still loading takes this as its first list, so its
                        // scroll, as Back gives, stands.
                        if !ui.get_page_loading() {
                            state.restore_scroll = Some(ui.get_page_scroll());
                        }
                        // Rows move, so art still on its way to their old places is
                        // dropped, as is a first list now older than this.
                        state.page_generation += 1;
                    }
                    app.show_local_files(tracks, revision);
                }
            }
            if again {
                app.local_files_changed();
            }
        });
    }

    /// One playing moves on to the next; one paused or not yet started stays,
    /// and plays on from what it read, as its file is still open, or fails to start.
    fn remove_gone(self: &Rc<Self>, gone: &HashSet<String>) {
        let (rows, current) = {
            let state = self.state.borrow();
            let rows = (state.queue.items().enumerate())
                .filter(|(_, t)| gone.contains(&t.id))
                .map(|(i, _)| i)
                .collect();
            let current = state.queue.current().is_some_and(|t| gone.contains(&t.id));
            (rows, current)
        };
        // All but the current go first, so what it moves on to is still there.
        self.queue_remove(rows);
        if !current || !self.ui().global::<ApiGlobal>().get_is_playing() {
            return;
        }
        let (old, moved) = {
            let mut state = self.state.borrow_mut();
            let old = state.queue.current_index();
            let moved = state.queue.advance(true).is_some() && state.queue.current_index() != old;
            (old, moved)
        };
        if moved {
            self.queue_remove(old.into_iter().collect());
            self.start_current();
        } else {
            // Last in the queue, it stops and stays shown, as one that failed to play.
            self.stop();
        }
    }

    /// Asks for a folder of music to add, and shows Local files with it.
    pub(in crate::app) fn add_folder(self: &Rc<Self>) {
        self.pick(Pick::Folder, |folder| folder, Self::folder_added);
    }

    fn folder_added(self: &Rc<Self>, folder: PathBuf) {
        if !self.state.borrow().settings.local_folders.contains(&folder) {
            self.update_settings(|s| s.local_folders.push(folder));
            self.show_folders();
            self.local_files_changed();
        }
        self.show_fresh(Route::LocalFiles);
    }

    pub(in crate::app) fn remove_folder(self: &Rc<Self>, index: usize) {
        if index >= self.state.borrow().settings.local_folders.len() {
            return;
        }
        self.update_settings(|s| {
            s.local_folders.remove(index);
        });
        self.show_folders();
        self.local_files_changed();
        if self.state.borrow().route == Route::LocalFiles {
            self.reload();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::History;

    fn song(id: &str) -> Track {
        Track {
            id: id.into(),
            title: format!("Song {id}"),
            ..Default::default()
        }
    }

    #[test]
    fn downloads_page_lists_saved_while_playing_newest_heard_first_excluding_downloaded() {
        let mut history = History::default();
        for id in ["aaaaaaaaaaa", "bbbbbbbbbbb", "ccccccccccc", "ddddddddddd"] {
            history.record(&song(id));
            if id != "ccccccccccc" {
                history.mark_heard(id);
            }
        }
        let cached = HashSet::from([
            "bbbbbbbbbbb".to_owned(),
            "ccccccccccc".to_owned(),
            "ddddddddddd".to_owned(),
            "xxxxxxxxxxx".to_owned(),
        ]);

        // Only cached songs: page shows them under "Saved while playing" with blank download count.
        let page = downloads_page(Vec::new(), history.heard(), &cached, false).unwrap();
        assert_eq!(page.header.as_ref().unwrap().meta, "");
        assert_eq!(page.sections.len(), 1);
        assert_eq!(page.sections[0].title(), "Saved while playing");
        let ids: Vec<&str> = page.header_tracks().iter().map(|t| t.id.as_str()).collect();
        assert_eq!(
            ids,
            ["ddddddddddd", "bbbbbbbbbbb"],
            "heard only, newest first, skipping unplayed/skipped"
        );

        // Once ddddddddddd is downloaded, it leaves "Saved while playing" and leads Downloads.
        let both =
            downloads_page(vec![song("ddddddddddd")], history.heard(), &cached, false).unwrap();
        assert_eq!(both.header.as_ref().unwrap().meta, "1 song");
        assert_eq!(both.sections.len(), 2);
        assert_eq!(both.sections[0].title(), "");
        assert_eq!(both.sections[1].title(), "Saved while playing");
        let Section::Tracks { tracks, .. } = &both.sections[1] else {
            panic!("expected tracks section");
        };
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].id, "bbbbbbbbbbb");

        // Nothing downloaded or cached returns None.
        assert!(downloads_page(Vec::new(), history.heard(), &HashSet::new(), false).is_none());
        // A batch under way keeps a header for its progress.
        let batching = downloads_page(Vec::new(), history.heard(), &HashSet::new(), true).unwrap();
        assert!(batching.header.is_some() && batching.sections.is_empty());
    }

    #[test]
    fn counts_a_batch_from_the_song_downloading() {
        assert_eq!(download_count(12, 12), Some((1, 12)));
        assert_eq!(download_count(12, 1), Some((12, 12)));
        assert_eq!(download_count(1, 1), None, "a lone song isn't a batch");
        assert_eq!(download_count(12, 0), None, "all done");
    }
}
