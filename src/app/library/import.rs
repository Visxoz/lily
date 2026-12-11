//! Playlists imported from a CSV file or Spotify, each song matched by a
//! search and saved as a private playlist; also exported to CSV or JSON.

use std::{collections::HashSet, rc::Rc};

use slint::{ComponentHandle, Model, ModelRc, VecModel};
use tokio::task::AbortHandle;

use crate::{
    ImportItem, PlaylistImport,
    api::{
        self, Route, Track,
        import::{self, ImportRow, MAX_ROWS},
    },
    app::App,
    i18n::{self, tr, trn},
    motion::SpotifyPlaylist,
    platform::file_dialog::{self, Pick},
    settings,
};

/// Searches asked at once, so YouTube isn't sent a burst.
const AT_ONCE: usize = 3;
/// Failed searches in a row that mean YouTube is refusing, so the rest wait
/// for Retry.
const FAILURES_TO_STOP: u32 = 5;

/// The open import, if any.
#[derive(Default)]
pub(in crate::app) struct Import {
    /// Bumped as one opens or closes, so a late answer lands in none.
    generation: u64,
    run: Option<Run>,
    /// Spotify's playlists while one is being picked.
    playlists: Vec<SpotifyPlaylist>,
    /// Spotify's playlists or songs being read.
    reading: Option<AbortHandle>,
}

impl Import {
    /// Drops what was open, for what opens next.
    fn reset(&mut self) -> u64 {
        self.generation += 1;
        self.run = None;
        self.playlists = Vec::new();
        if let Some(task) = self.reading.take() {
            task.abort();
        }
        self.generation
    }
}

/// One search's answer: a song per row asked, or none where it missed.
type Answer = api::Result<Vec<Option<Track>>>;

/// Rows matched to YouTube Music's songs by searches, a few at a time,
/// shared by playlist and listening history imports.
pub(super) struct SearchRun {
    pub(super) rows: Vec<ImportRow>,
    found: Vec<Found>,
    /// How many rows are in each state, by `Found::kind`.
    counts: [usize; 4],
    /// Each search's rows.
    searches: Vec<Vec<usize>>,
    /// The searches this attempt asks, and how many of them have been.
    asking: Vec<usize>,
    next: usize,
    /// Searches in flight, aborted as the run goes.
    tasks: Vec<(usize, AbortHandle)>,
    failures: u32,
    /// Saving was asked and hasn't answered, so the matches are kept should it fail.
    pub(super) saving: bool,
    pub(super) items: Rc<VecModel<ImportItem>>,
}

pub(super) enum Found {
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

impl Drop for SearchRun {
    fn drop(&mut self) {
        for (_, task) in &self.tasks {
            task.abort();
        }
    }
}

impl SearchRun {
    pub(super) fn new(rows: Vec<ImportRow>) -> Self {
        let found: Vec<Found> = (rows.iter())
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
        }
    }

    pub(super) fn settle(&mut self, row: usize, found: Found) {
        self.counts[self.found[row].kind()] -= 1;
        self.counts[found.kind()] += 1;
        self.items
            .set_row_data(row, item((&self.rows[row], &found)));
        self.found[row] = found;
    }

    fn done(&self) -> bool {
        self.tasks.is_empty() && self.next >= self.asking.len()
    }

    /// Done and not saving, so it can be saved or retried.
    pub(super) fn ready(&self) -> bool {
        self.done() && !self.saving
    }

    pub(super) fn can_retry(&self) -> bool {
        self.ready() && self.counts[Found::Failed.kind()] > 0
    }

    /// How much of the rows have been searched, from 0 to 1.
    pub(super) fn progress(&self) -> f32 {
        if self.rows.is_empty() {
            return 1.0;
        }
        let settled = self.rows.len() - self.counts[Found::Searching.kind()];
        settled as f32 / self.rows.len() as f32
    }

    /// Each matched row with its song.
    pub(super) fn matches(&self) -> impl Iterator<Item = (&ImportRow, &Track)> {
        self.rows
            .iter()
            .zip(&self.found)
            .filter_map(|(row, found)| match found {
                Found::Song(track) => Some((row, track)),
                _ => None,
            })
    }

    /// `lines`, then how far the searches got or, once done, `summary` and
    /// what couldn't be matched.
    pub(super) fn status(
        &self,
        mut lines: Vec<String>,
        summary: impl FnOnce() -> String,
    ) -> String {
        let [_, matched, missed, failed] = self.counts;
        if !self.done() {
            lines.push(tr!("Matched {} of {}", matched, self.rows.len()));
            return lines.join("\n");
        }
        lines.push(summary());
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

    /// Starts searches until `AT_ONCE` are in flight, each answer going to
    /// `answered` with `generation`.
    pub(super) fn ask(
        &mut self,
        app: &Rc<App>,
        generation: u64,
        answered: fn(&Rc<App>, u64, usize, Answer),
    ) {
        while self.tasks.len() < AT_ONCE && self.next < self.asking.len() {
            let search = self.asking[self.next];
            self.next += 1;
            let rows: Vec<ImportRow> = (self.searches[search].iter())
                .map(|&i| self.rows[i].clone())
                .collect();
            let api = app.api.clone();
            let task = app.spawn(
                async move { api.find_songs(&rows).await },
                move |app, found| answered(app, generation, search, found),
            );
            self.tasks.push((search, task));
        }
    }

    /// Settles `search`'s rows by its answer, giving up on the rest after
    /// `FAILURES_TO_STOP` failures in a row.
    pub(super) fn answer(&mut self, search: usize, found: Answer) {
        self.tasks.retain(|&(asked, _)| asked != search);
        let rows = self.searches[search].clone();
        match found {
            Ok(songs) => {
                self.failures = 0;
                for (row, song) in rows.into_iter().zip(songs) {
                    self.settle(row, song.map_or(Found::Missed, Found::Song));
                }
            }
            Err(e) => {
                log::debug!("an import's search failed: {e}");
                self.failures += 1;
                for row in rows {
                    self.settle(row, Found::Failed);
                }
                if self.failures >= FAILURES_TO_STOP {
                    let left: Vec<usize> = (self.asking[self.next..].iter())
                        .flat_map(|&s| self.searches[s].iter().copied())
                        .collect();
                    for row in left {
                        self.settle(row, Found::Failed);
                    }
                    self.next = self.asking.len();
                }
            }
        }
    }

    /// Asks again the searches that failed, once ready; returns whether it did.
    pub(super) fn retry(&mut self) -> bool {
        if !self.ready() {
            return false;
        }
        let failed =
            |rows: &Vec<usize>| rows.iter().any(|&i| matches!(self.found[i], Found::Failed));
        self.asking = (0..self.searches.len())
            .filter(|&s| failed(&self.searches[s]))
            .collect();
        self.next = 0;
        self.failures = 0;
        let rows: Vec<usize> = (self.asking.iter())
            .flat_map(|&s| self.searches[s].iter().copied())
            .collect();
        for row in rows {
            self.settle(row, Found::Searching);
        }
        true
    }
}

struct Run {
    search: SearchRun,
    /// The file held more than a playlist does.
    cut: bool,
}

impl Run {
    fn songs(&self) -> impl Iterator<Item = &Track> {
        self.search.matches().map(|(_, track)| track)
    }

    fn status(&self) -> String {
        let cut = self.cut.then(|| {
            trn!(
                "Only the first {n} song, as many as a playlist holds, is here.",
                "Only the first {n} songs, as many as a playlist holds, are here.",
                MAX_ROWS as u64
            )
        });
        self.search.status(cut.into_iter().collect(), || {
            // A song listed twice is added once.
            let unique: HashSet<&str> = self.songs().map(|t| t.id.as_str()).collect();
            match unique.len() {
                0 => tr!("No songs to add").to_owned(),
                n => trn!(
                    "{n} song will be added",
                    "{n} songs will be added",
                    n as u64
                ),
            }
        })
    }
}

/// The matched song, else the row as the file has it.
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

impl App {
    pub(in crate::app) fn import_from_file(self: &Rc<Self>) {
        self.pick(
            Pick::Csv,
            |path| {
                let name = path.file_stem().map(|n| n.to_string_lossy().into_owned());
                (name.unwrap_or_default(), import::read(&path))
            },
            |app, (name, read)| match read {
                Ok((rows, cut)) => app.start_import(name, rows, cut),
                Err(e) => app.toast(e),
            },
        );
    }

    /// Writes the playlist shown to a CSV or JSON file picked first, loading
    /// the songs the page doesn't hold yet.
    pub(in crate::app) fn export_playlist(self: &Rc<Self>, csv: bool) {
        let (id, title, shown) = {
            let state = self.state.borrow();
            let (Route::Playlist(id), Some(header)) = (&state.route, &state.page.header) else {
                return;
            };
            // Whole, the page has every song already, less any held behind Undo.
            let whole = state.page.more.is_none();
            (
                id.clone(),
                header.title.clone(),
                whole.then(|| state.page.header_tracks().to_vec()),
            )
        };
        let name = format!(
            "{}.{}",
            file_dialog::file_stem(&title),
            if csv { "csv" } else { "json" }
        );
        self.pick(
            Pick::Save(name),
            |path| path,
            move |app, path| {
                let whole = shown.is_some();
                let export = move |app: &Rc<App>, id: String| {
                    let api = app.api.clone();
                    app.spawn(
                        async move {
                            let tracks = match shown {
                                Some(tracks) => tracks,
                                None => api.whole_playlist(&id).await?,
                            };
                            let write = move || {
                                settings::write_atomic_parts(&path, |file| {
                                    let mut to = std::io::BufWriter::new(file);
                                    if csv {
                                        api::export::csv(&tracks, &mut to)?;
                                    } else {
                                        api::export::json(&tracks, &mut to)?;
                                    }
                                    std::io::Write::flush(&mut to)
                                })
                                .map(|()| tracks.len())
                            };
                            let written = tokio::task::spawn_blocking(write).await;
                            (written.map_err(|e| e.to_string())?).map_err(|e| e.to_string())
                        },
                        |app, written: api::Result<usize>| match written {
                            Ok(n) => {
                                app.toast(trn!("Exported {n} song", "Exported {n} songs", n as u64))
                            }
                            Err(e) => app.toast(tr!("Couldn't export the playlist: {}", e)),
                        },
                    );
                };
                if whole {
                    export(app, id);
                } else {
                    // A removal held behind Undo goes first, so the fetch leaves it out.
                    let route = Route::Playlist(id.clone());
                    app.commit_undo_for(route, move |app, _| export(app, id));
                }
            },
        );
    }

    /// Opens on Spotify's playlists, to pick one.
    pub(in crate::app) fn import_from_spotify(self: &Rc<Self>) {
        let generation = self.import_waiting(tr!("Reading your Spotify playlists\u{2026}"));
        let motion = self.motion.clone();
        let task = self.spawn(
            async move { motion.spotify_playlists().await },
            move |app, listed| app.spotify_listed(generation, listed),
        );
        self.import.borrow_mut().reading = Some(task);
    }

    fn spotify_listed(self: &Rc<Self>, generation: u64, listed: api::Result<Vec<SpotifyPlaylist>>) {
        if !self.spotify_answered(generation) {
            return;
        }
        let playlists = match listed {
            Ok(playlists) if !playlists.is_empty() => playlists,
            Ok(_) => return self.import_failed(tr!("there are no playlists in your library")),
            Err(e) => return self.import_failed(&e),
        };
        let items: Vec<ImportItem> = (playlists.iter())
            .map(|playlist| ImportItem {
                title: playlist.name.as_str().into(),
                detail: playlist.count.map(api::songs).unwrap_or_default().into(),
                ..Default::default()
            })
            .collect();
        let ui = self.ui();
        let global = ui.global::<PlaylistImport>();
        global.set_items(ModelRc::new(VecModel::from(items)));
        global.set_status(tr!("Pick a playlist to import").into());
        self.import.borrow_mut().playlists = playlists;
    }

    pub(in crate::app) fn pick_spotify_playlist(self: &Rc<Self>, index: usize) {
        let Some(SpotifyPlaylist { uri, name, .. }) =
            self.import.borrow().playlists.get(index).cloned()
        else {
            return;
        };
        let status = tr!("Reading \u{201c}{}\u{201d}\u{2026}", name);
        let generation = self.import_waiting(&status);
        let motion = self.motion.clone();
        let task = self.spawn(
            async move { motion.spotify_rows(&uri).await },
            move |app, read| {
                if app.spotify_answered(generation) {
                    match read {
                        Ok((rows, cut)) => app.start_import(name, rows, cut),
                        Err(e) => app.import_failed(&e),
                    }
                }
            },
        );
        self.import.borrow_mut().reading = Some(task);
    }

    /// Shows the dialog waiting on Spotify, past whatever it held, without a
    /// name to edit until the songs are in.
    fn import_waiting(&self, status: &str) -> u64 {
        let generation = self.import.borrow_mut().reset();
        let ui = self.ui();
        let global = ui.global::<PlaylistImport>();
        global.set_items(ModelRc::default());
        global.set_name("".into());
        global.set_status(status.into());
        global.set_done(false);
        global.set_can_retry(false);
        global.set_choosing(true);
        global.set_open(true);
        generation
    }

    /// Whether Spotify's answer is still the one waited on; Spotify may have
    /// taken its sign-in back either way.
    fn spotify_answered(&self, generation: u64) -> bool {
        self.ui()
            .set_spotify_signed_in(self.motion.spotify_signed_in());
        let mut import = self.import.borrow_mut();
        if import.generation != generation {
            return false;
        }
        import.reading = None;
        true
    }

    fn import_failed(self: &Rc<Self>, e: &str) {
        self.close_import();
        let e = i18n::text(e).trim_end_matches('.');
        self.toast(tr!("Couldn't import from Spotify: {}", e));
    }

    fn start_import(self: &Rc<Self>, name: String, rows: Vec<ImportRow>, cut: bool) {
        if rows.is_empty() {
            self.close_import();
            return self.toast(tr!("Found no songs in \u{201c}{}\u{201d}", name));
        }
        let run = Run {
            search: SearchRun::new(rows),
            cut,
        };
        let ui = self.ui();
        let global = ui.global::<PlaylistImport>();
        global.set_name(name.into());
        global.set_items(ModelRc::from(run.search.items.clone()));
        global.set_choosing(false);
        {
            let mut import = self.import.borrow_mut();
            import.reset();
            import.run = Some(run);
        }
        global.set_open(true);
        self.ask_searches();
    }

    /// Starts searches until `AT_ONCE` are in flight, then shows how far it
    /// has got.
    fn ask_searches(self: &Rc<Self>) {
        let mut import = self.import.borrow_mut();
        let generation = import.generation;
        let Some(run) = import.run.as_mut() else {
            return;
        };
        run.search.ask(self, generation, Self::searched);
        let ui = self.ui();
        let global = ui.global::<PlaylistImport>();
        global.set_status(run.status().into());
        global.set_done(run.search.ready());
        global.set_can_retry(run.search.can_retry());
    }

    fn searched(self: &Rc<Self>, generation: u64, search: usize, found: Answer) {
        {
            let mut import = self.import.borrow_mut();
            if import.generation != generation {
                return;
            }
            let Some(run) = import.run.as_mut() else {
                return;
            };
            run.search.answer(search, found);
        }
        self.ask_searches();
    }

    /// Searches again for the songs whose search failed.
    pub(in crate::app) fn retry_import(self: &Rc<Self>) {
        let retried = (self.import.borrow_mut().run.as_mut()).is_some_and(|run| run.search.retry());
        if retried {
            self.ask_searches();
        }
    }

    pub(in crate::app) fn create_import(self: &Rc<Self>, name: &str) {
        let title = name.trim();
        if title.is_empty() {
            return self.toast(tr!("Give the playlist a name"));
        }
        let (generation, ids, thumb): (_, Vec<String>, _) = {
            let mut import = self.import.borrow_mut();
            let generation = import.generation;
            let Some(run) = import.run.as_mut().filter(|run| run.search.ready()) else {
                return;
            };
            let ids: Vec<String> = run.songs().map(|t| t.id.clone()).collect();
            run.search.saving = !ids.is_empty();
            (generation, ids, run.songs().find_map(|t| t.thumb.clone()))
        };
        if ids.is_empty() {
            return self.toast(tr!("No songs to add"));
        }
        self.ask_searches();
        self.save_playlist(title.to_owned(), ids, thumb, move |app, made| {
            if app.import.borrow().generation != generation {
                return;
            }
            if made {
                return app.close_import();
            }
            // Kept open, so Create can be pressed again without searching anew.
            if let Some(run) = app.import.borrow_mut().run.as_mut() {
                run.search.saving = false;
            }
            app.ask_searches();
        });
    }

    /// Ends the import, aborting its searches.
    pub(in crate::app) fn close_import(&self) {
        self.import.borrow_mut().reset();
        self.ui().global::<PlaylistImport>().set_open(false);
    }

    /// Lets go of its rows once the dialog has gone.
    pub(in crate::app) fn import_closed(&self) {
        let ui = self.ui();
        let global = ui.global::<PlaylistImport>();
        if !global.get_open() {
            global.set_items(ModelRc::default());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(title: &str) -> ImportRow {
        ImportRow {
            title: title.into(),
            artist: "Band".into(),
            ..Default::default()
        }
    }

    #[test]
    fn counts_and_words_what_the_searches_found() {
        let id = ImportRow {
            video_id: Some("dQw4w9WgXcQ".into()),
            ..Default::default()
        };
        let mut run = Run {
            search: SearchRun::new(vec![row("A"), id, row("B"), row("A")]),
            cut: false,
        };
        let search = &mut run.search;
        assert_eq!(search.searches, [vec![0, 3], vec![2]]);
        assert_eq!(search.counts, [3, 1, 0, 0], "a video ID needs no search");
        search.next = search.asking.len();
        let song = Track {
            id: "kJQP7kiw5Fk".into(),
            ..row("A").track()
        };
        search.settle(0, Found::Song(song));
        search.settle(3, Found::Missed);
        search.settle(2, Found::Failed);
        assert_eq!(search.counts, [0, 2, 1, 1]);
        assert_eq!(search.items.row_data(3).unwrap().note, "No match");
        assert!(!search.items.row_data(0).unwrap().dim);
        assert!(search.can_retry());
        assert!(search.retry());
        assert_eq!(search.asking, [1], "only the failed search goes again");
        assert_eq!(search.counts, [1, 2, 1, 0]);
        search.next = search.asking.len();
        search.settle(2, Found::Failed);
        assert_eq!(
            run.status(),
            "2 songs will be added\n1 song couldn't be matched.\n\
             Couldn't search for 1 song. YouTube may be busy or you may be offline."
        );
    }
}
