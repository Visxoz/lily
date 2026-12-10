//! Listening history import into Replay from Spotify JSON exports, Google
//! Takeout `watch-history.json` or a public Last.fm account.

use std::{
    collections::HashMap,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use tokio::task::AbortHandle;

use crate::{
    HistoryImport, ImportItem,
    api::{
        self, Route, Track,
        import::{self, ImportRow},
        listening_history::{HistorySource, ListeningHistory, SongKey},
    },
    app::{App, local_now},
    i18n::{tr, trn},
    lastfm,
    platform::file_dialog::Pick,
    settings::Replay,
};

/// Top unmatched songs searched on YouTube Music; the rest still add their time.
const MAX_SEARCHED: usize = 300;
/// Concurrent searches so YouTube isn't sent a burst.
const AT_ONCE: usize = 3;
/// Consecutive search failures before stopping and offering Retry.
const FAILURES_TO_STOP: u32 = 5;
/// Safety cap on Last.fm pagination (500 * 200 = 100k scrobbles).
const MAX_LASTFM_PAGES: u32 = 500;
const LASTFM_PAGE_LIMIT: u32 = 200;

/// Active history import dialog state held on `App`.
pub(in crate::app) struct HistoryImportState {
    generation: Arc<AtomicU64>,
    reading: Option<AbortHandle>,
    run: Option<Run>,
}

impl Default for HistoryImportState {
    fn default() -> Self {
        Self {
            generation: Arc::new(AtomicU64::new(0)),
            reading: None,
            run: None,
        }
    }
}

impl HistoryImportState {
    fn reset(&mut self) -> u64 {
        let next = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        if let Some(task) = self.reading.take() {
            task.abort();
        }
        self.run = None;
        next
    }
}

impl Drop for HistoryImportState {
    fn drop(&mut self) {
        if let Some(task) = self.reading.take() {
            task.abort();
        }
    }
}

enum Found {
    Searching,
    Song(Track),
    Missed,
    Failed,
}

impl Found {
    fn kind(&self) -> usize {
        match self {
            Found::Searching => 0,
            Found::Song(_) => 1,
            Found::Missed => 2,
            Found::Failed => 3,
        }
    }
}

struct Run {
    history: ListeningHistory,
    rows: Vec<ImportRow>,
    found: Vec<Found>,
    counts: [usize; 4],
    searches: Vec<Vec<usize>>,
    asking: Vec<usize>,
    next: usize,
    tasks: Vec<(usize, AbortHandle)>,
    failures: u32,
    saving: bool,
    items: Rc<VecModel<ImportItem>>,
}

impl Drop for Run {
    fn drop(&mut self) {
        for (_, task) in &self.tasks {
            task.abort();
        }
    }
}

impl Run {
    fn new(history: ListeningHistory) -> Self {
        let limit = history.searched().min(MAX_SEARCHED);
        let rows: Vec<ImportRow> = history.songs()[..limit].to_vec();
        let found: Vec<Found> = rows
            .iter()
            .map(|row| match row.video_id {
                Some(_) => Found::Song(row.track()),
                None => Found::Searching,
            })
            .collect();
        let mut counts = [0; 4];
        for f in &found {
            counts[f.kind()] += 1;
        }
        let items: Vec<ImportItem> = rows.iter().zip(&found).map(item).collect();
        let searches = import::searches(&rows);
        Self {
            asking: (0..searches.len()).collect(),
            searches,
            next: 0,
            tasks: Vec::new(),
            failures: 0,
            saving: false,
            counts,
            items: Rc::new(VecModel::from(items)),
            found,
            rows,
            history,
        }
    }

    fn settle(&mut self, row: usize, found: Found) {
        self.counts[self.found[row].kind()] -= 1;
        self.counts[found.kind()] += 1;
        self.items
            .set_row_data(row, item((&self.rows[row], &found)));
        self.found[row] = found;
    }

    fn done(&self) -> bool {
        self.tasks.is_empty() && self.next >= self.asking.len()
    }

    fn ready(&self) -> bool {
        self.done() && !self.saving
    }

    fn progress(&self) -> f32 {
        if self.rows.is_empty() {
            return 1.0;
        }
        let settled = self.rows.len() - self.counts[Found::Searching.kind()];
        settled as f32 / self.rows.len() as f32
    }

    fn matched_map(&self) -> HashMap<SongKey, Track> {
        self.rows
            .iter()
            .zip(&self.found)
            .filter_map(|(row, found)| match found {
                Found::Song(track) => Some((SongKey::from_row(row), track.clone())),
                _ => None,
            })
            .collect()
    }

    fn status(&self) -> String {
        let [_, matched, missed, failed] = self.counts;
        let plays = self.history.plays().len() as u64;
        if !self.done() {
            return tr!("Matched {} of {}", matched, self.rows.len());
        }
        let mut lines = vec![trn!(
            "{n} play ready to add",
            "{n} plays ready to add",
            plays
        )];
        if missed > 0 {
            lines.push(trn!(
                "{n} song couldn't be matched.",
                "{n} songs couldn't be matched.",
                missed as u64
            ));
        }
        if failed > 0 {
            lines.push(trn!(
                "Couldn't search for {n} song. YouTube may be busy or you may be offline.",
                "Couldn't search for {n} songs. YouTube may be busy or you may be offline.",
                failed as u64
            ));
        }
        lines.join("\n")
    }
}

fn item((row, found): (&ImportRow, &Found)) -> ImportItem {
    let note = match found {
        Found::Searching | Found::Song(_) => "",
        Found::Missed => tr!("No match"),
        Found::Failed => tr!("Couldn't search"),
    };
    let (title, detail) = match found {
        Found::Song(track) => (track.title.clone(), track.artist_names()),
        _ => (row.title.clone(), row.artist.clone()),
    };
    ImportItem {
        title: title.into(),
        detail: detail.into(),
        note: note.into(),
        dim: !matches!(found, Found::Song(_)),
    }
}

/// Reads Spotify or Google Takeout JSON files sequentially so each drops before the next.
fn read_history_files(
    paths: Vec<PathBuf>,
    cancelled: impl Fn() -> bool,
) -> api::Result<Option<ListeningHistory>> {
    let mut history = ListeningHistory::new();
    for path in paths {
        if cancelled() {
            return Ok(None);
        }
        history.read_file(&path)?;
    }
    if cancelled() {
        return Ok(None);
    }
    if history.is_empty() {
        return Err(tr!("Found no listening history in those files").to_owned());
    }
    Ok(Some(history))
}

impl App {
    /// Opens the listening history import dialog on the source chooser.
    pub(in crate::app) fn open_history_import(&self) {
        self.history_import.borrow_mut().reset();
        let ui = self.ui();
        let lastfm_user = ui.get_lastfm_user();
        let global = ui.global::<HistoryImport>();
        global.set_lastfm_available(lastfm::available());
        global.set_lastfm_user(lastfm_user);
        global.set_phase(0);
        global.set_status(SharedString::new());
        global.set_note(SharedString::new());
        global.set_progress(0.0);
        global.set_items(ModelRc::default());
        global.set_done(false);
        global.set_can_retry(false);
        global.set_saving(false);
        global.set_open(true);
    }

    /// Returns from an empty/error state back to choosing a source.
    pub(in crate::app) fn reset_history_import(&self) {
        self.history_import.borrow_mut().reset();
        let ui = self.ui();
        let global = ui.global::<HistoryImport>();
        global.set_phase(0);
        global.set_status(SharedString::new());
        global.set_note(SharedString::new());
        global.set_items(ModelRc::default());
        global.set_done(false);
        global.set_can_retry(false);
        global.set_saving(false);
    }

    /// Opens the multi-file JSON picker for Spotify or Google Takeout exports.
    pub(in crate::app) fn pick_history_files(self: &Rc<Self>) {
        let generation = self
            .history_import
            .borrow()
            .generation
            .load(Ordering::Acquire);
        self.pick_many(
            Pick::JsonFiles,
            std::convert::identity,
            move |app, paths| {
                if app
                    .history_import
                    .borrow()
                    .generation
                    .load(Ordering::Acquire)
                    != generation
                {
                    return;
                }
                app.prepare_history_import(paths);
            },
        );
    }

    /// Reads recent scrobbles for a public Last.fm username within Replay's window.
    pub(in crate::app) fn fetch_lastfm_history(self: &Rc<Self>, username: &str) {
        let username = username.trim().to_owned();
        if username.is_empty() {
            return self.toast(tr!("Enter a Last.fm username"));
        }
        Replay::hand_over(std::mem::take(&mut self.state.borrow_mut().replay));
        let (generation, counter) = {
            let mut state = self.history_import.borrow_mut();
            let generation = state.reset();
            (generation, Arc::clone(&state.generation))
        };
        let ui = self.ui();
        let global = ui.global::<HistoryImport>();
        global.set_phase(1);
        global.set_status(tr!("Reading from Last.fm…").into());

        let now = local_now();
        let offset = now.offset();
        let weak_ui = self.ui.clone();
        let task = self.spawn(
            async move {
                let replay = tokio::task::spawn_blocking(Replay::load)
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(|e| e.to_string())?;
                let Some((from, to)) = replay.scrobble_window(now) else {
                    return api::Result::Ok(None);
                };
                let mut history = ListeningHistory::with_source(HistorySource::LastFm);
                let mut page = 1u32;
                loop {
                    let resp = lastfm::recent_tracks_in(
                        &username,
                        Some(from),
                        Some(to),
                        page,
                        LASTFM_PAGE_LIMIT,
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                    history.append_lastfm(&resp.tracks);
                    let total = resp.total_pages;
                    if total > 1 {
                        let c = Arc::clone(&counter);
                        let msg = tr!("Read {} of {} pages from Last.fm", page, total);
                        let _ = weak_ui.upgrade_in_event_loop(move |ui| {
                            if c.load(Ordering::Acquire) == generation {
                                ui.global::<HistoryImport>().set_status(msg.into());
                            }
                        });
                    }
                    if total == 0
                        || page >= total
                        || page >= MAX_LASTFM_PAGES
                        || resp.tracks.is_empty()
                    {
                        break;
                    }
                    page += 1;
                }
                let ranked =
                    tokio::task::spawn_blocking(move || replay.importable(&history, offset))
                        .await
                        .map_err(|e| e.to_string())?;
                Ok((!ranked.is_empty()).then_some(ranked))
            },
            move |app, result| {
                let mut state = app.history_import.borrow_mut();
                if state.generation.load(Ordering::Acquire) != generation {
                    return;
                }
                state.reading = None;
                drop(state);
                match result {
                    Ok(Some(ranked)) => app.start_history_matching(ranked),
                    Ok(None) => app.show_history_empty(),
                    Err(e) => app.show_history_message(&tr!("Couldn't read Last.fm: {}", e)),
                }
            },
        );
        self.history_import.borrow_mut().reading = Some(task);
    }

    fn prepare_history_import(self: &Rc<Self>, paths: Vec<PathBuf>) {
        Replay::hand_over(std::mem::take(&mut self.state.borrow_mut().replay));
        let (generation, counter) = {
            let mut state = self.history_import.borrow_mut();
            let generation = state.reset();
            (generation, Arc::clone(&state.generation))
        };
        let ui = self.ui();
        let global = ui.global::<HistoryImport>();
        global.set_phase(1);
        global.set_status(tr!("Reading listening history…").into());

        let offset = local_now().offset();
        let work = self.rt.spawn_blocking(move || {
            let cancelled = || counter.load(Ordering::Acquire) != generation;
            let Some(history) = read_history_files(paths, cancelled)? else {
                return api::Result::Ok(None);
            };
            let replay = Replay::load().map_err(|e| tr!("Couldn't read Replay: {}", e))?;
            if cancelled() {
                return api::Result::Ok(None);
            }
            let ranked = replay.importable(&history, offset);
            api::Result::Ok((!ranked.is_empty()).then_some(ranked))
        });
        let task = self.spawn(work, move |app, result| {
            let mut state = app.history_import.borrow_mut();
            if state.generation.load(Ordering::Acquire) != generation {
                return;
            }
            state.reading = None;
            drop(state);
            match result
                .map_err(|e| tr!("Couldn't read Replay: {}", e))
                .flatten()
            {
                Ok(Some(ranked)) => app.start_history_matching(ranked),
                Ok(None) => app.show_history_empty(),
                Err(e) => app.show_history_message(&e),
            }
        });
        self.history_import.borrow_mut().reading = Some(task);
    }

    fn show_history_empty(&self) {
        self.show_history_message(tr!(
            "Nothing new to add. Replay has these plays already, or they're older than it keeps."
        ));
    }

    fn show_history_message(&self, message: &str) {
        let ui = self.ui();
        let global = ui.global::<HistoryImport>();
        global.set_phase(2);
        global.set_status(message.into());
        global.set_note(SharedString::new());
        global.set_done(false);
        global.set_can_retry(false);
    }

    fn start_history_matching(self: &Rc<Self>, history: ListeningHistory) {
        let note = if history.source() != Some(HistorySource::Spotify) {
            tr!("These don't say how long you listened, so each play counts the whole song.")
        } else {
            ""
        };
        let run = Run::new(history);
        let ui = self.ui();
        let global = ui.global::<HistoryImport>();
        global.set_phase(3);
        global.set_note(note.into());
        global.set_items(ModelRc::from(run.items.clone()));
        global.set_saving(false);
        {
            let mut state = self.history_import.borrow_mut();
            state.reset();
            state.run = Some(run);
        }
        self.ask_history_searches();
    }

    fn ask_history_searches(self: &Rc<Self>) {
        let mut state = self.history_import.borrow_mut();
        let generation = state.generation.load(Ordering::Acquire);
        let Some(run) = state.run.as_mut() else {
            return;
        };
        while run.tasks.len() < AT_ONCE && run.next < run.asking.len() {
            let search = run.asking[run.next];
            run.next += 1;
            let rows: Vec<ImportRow> = run.searches[search]
                .iter()
                .map(|&i| run.rows[i].clone())
                .collect();
            let api = self.api.clone();
            let task = self.spawn(
                async move { api.find_songs(&rows).await },
                move |app, found| app.history_searched(generation, search, found),
            );
            run.tasks.push((search, task));
        }
        let ui = self.ui();
        let global = ui.global::<HistoryImport>();
        global.set_status(run.status().into());
        global.set_progress(run.progress());
        let ready = run.ready();
        global.set_done(ready);
        global.set_can_retry(ready && run.counts[Found::Failed.kind()] > 0);
        global.set_saving(run.saving);
    }

    fn history_searched(
        self: &Rc<Self>,
        generation: u64,
        search: usize,
        found: api::Result<Vec<Option<Track>>>,
    ) {
        {
            let mut state = self.history_import.borrow_mut();
            if state.generation.load(Ordering::Acquire) != generation {
                return;
            }
            let Some(run) = state.run.as_mut() else {
                return;
            };
            run.tasks.retain(|&(asked, _)| asked != search);
            let rows = run.searches[search].clone();
            match found {
                Ok(songs) => {
                    run.failures = 0;
                    for (row, song) in rows.into_iter().zip(songs) {
                        run.settle(row, song.map_or(Found::Missed, Found::Song));
                    }
                }
                Err(e) => {
                    log::debug!("a history import search failed: {e}");
                    run.failures += 1;
                    for row in rows {
                        run.settle(row, Found::Failed);
                    }
                    if run.failures >= FAILURES_TO_STOP {
                        let left: Vec<usize> = run.asking[run.next..]
                            .iter()
                            .flat_map(|&s| run.searches[s].iter().copied())
                            .collect();
                        for row in left {
                            run.settle(row, Found::Failed);
                        }
                        run.next = run.asking.len();
                    }
                }
            }
        }
        self.ask_history_searches();
    }

    /// Retries any searches that failed during history matching.
    pub(in crate::app) fn retry_history_import(self: &Rc<Self>) {
        {
            let mut state = self.history_import.borrow_mut();
            let Some(run) = state.run.as_mut().filter(|run| run.ready()) else {
                return;
            };
            let failed =
                |rows: &Vec<usize>| rows.iter().any(|&i| matches!(run.found[i], Found::Failed));
            run.asking = (0..run.searches.len())
                .filter(|&s| failed(&run.searches[s]))
                .collect();
            run.next = 0;
            run.failures = 0;
            let rows: Vec<usize> = run
                .asking
                .iter()
                .flat_map(|&s| run.searches[s].iter().copied())
                .collect();
            for row in rows {
                run.settle(row, Found::Searching);
            }
        }
        self.ask_history_searches();
    }

    /// Merges the matched history into `replay.json`, refreshes Replay and toasts the result.
    pub(in crate::app) fn confirm_history_import(self: &Rc<Self>) {
        let (generation, history, found, plays) = {
            let mut state = self.history_import.borrow_mut();
            let generation = state.generation.load(Ordering::Acquire);
            let Some(run) = state.run.as_mut().filter(|run| run.ready()) else {
                return;
            };
            run.saving = true;
            let plays = run.history.plays().len() as u64;
            (generation, run.history.clone(), run.matched_map(), plays)
        };
        self.ui().global::<HistoryImport>().set_saving(true);
        Replay::hand_over(std::mem::take(&mut self.state.borrow_mut().replay));
        let offset = local_now().offset();
        let save = self
            .rt
            .spawn_blocking(move || Replay::save_import(&history, &found, offset));
        self.spawn(save, move |app, saved| {
            if app
                .history_import
                .borrow()
                .generation
                .load(Ordering::Acquire)
                != generation
            {
                return;
            }
            match saved {
                Ok(Ok(true)) => {
                    app.close_history_import();
                    app.toast(trn!(
                        "Imported {n} play into Replay",
                        "Imported {n} plays into Replay",
                        plays
                    ));
                    let route = app.state.borrow().route.clone();
                    if matches!(route, Route::Replay(_)) {
                        app.navigate(route, false);
                    }
                }
                Ok(Ok(false)) => {
                    app.close_history_import();
                    app.toast(tr!("Nothing new to add"));
                }
                Ok(Err(e)) => {
                    log::warn!("could not save imported history: {e}");
                    if let Some(run) = app.history_import.borrow_mut().run.as_mut() {
                        run.saving = false;
                    }
                    app.ui().global::<HistoryImport>().set_saving(false);
                    app.toast(tr!("Couldn't save Replay: {}", e));
                }
                Err(_) => {
                    if let Some(run) = app.history_import.borrow_mut().run.as_mut() {
                        run.saving = false;
                    }
                    app.ui().global::<HistoryImport>().set_saving(false);
                    app.toast(tr!("Couldn't save Replay"));
                }
            }
        });
    }

    /// Closes the dialog and cancels any file read, Last.fm fetch or YouTube search.
    pub(in crate::app) fn close_history_import(&self) {
        self.history_import.borrow_mut().reset();
        self.ui().global::<HistoryImport>().set_open(false);
    }

    /// Drops the items model once the close animation finishes.
    pub(in crate::app) fn history_import_closed(&self) {
        let ui = self.ui();
        let global = ui.global::<HistoryImport>();
        if !global.get_open() {
            global.set_items(ModelRc::default());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_searched_rows_at_top_300_and_tracks_progress() {
        let mut history = ListeningHistory::with_source(HistorySource::Spotify);
        for i in 0..350 {
            history.append(&format!("Song {i}"), "Band", "Record", 1_760_000_000 + i);
        }
        let replay = Replay::default();
        let ranked = replay.importable(&history, time::UtcOffset::UTC);
        let mut run = Run::new(ranked);
        assert_eq!(run.rows.len(), MAX_SEARCHED);
        assert_eq!(run.progress(), 0.0);

        let track = Track {
            id: "dQw4w9WgXcQ".into(),
            title: run.rows[0].title.clone(),
            ..Default::default()
        };
        run.settle(0, Found::Song(track.clone()));
        assert!(run.progress() > 0.0);
        let matched = run.matched_map();
        assert_eq!(matched.len(), 1);
        assert_eq!(
            matched
                .get(&SongKey::from_row(&run.rows[0]))
                .map(|t| t.id.as_str()),
            Some("dQw4w9WgXcQ")
        );
    }
}
