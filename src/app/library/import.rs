//! A playlist imported from a CSV file: each song matched to YouTube Music's
//! by a search, a few at a time, then saved as a private playlist.

use std::{collections::HashSet, rc::Rc};

use slint::{ComponentHandle, Model, ModelRc, VecModel};
use tokio::task::AbortHandle;

use crate::{
    ImportItem, PlaylistImport,
    api::{
        self, Track,
        import::{self, ImportRow, MAX_ROWS},
    },
    app::App,
    platform::file_dialog::Pick,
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
}

struct Run {
    rows: Vec<ImportRow>,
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
    /// The file held more than a playlist does.
    cut: bool,
    /// Create was pressed and YouTube hasn't answered, so the matches are
    /// kept should it fail.
    saving: bool,
    items: Rc<VecModel<ImportItem>>,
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

impl Drop for Run {
    fn drop(&mut self) {
        for (_, task) in &self.tasks {
            task.abort();
        }
    }
}

impl Run {
    fn new(rows: Vec<ImportRow>, cut: bool) -> Self {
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
            cut,
            saving: false,
            counts,
            items: Rc::new(VecModel::from(items)),
            found,
            rows,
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

    /// Done and not saving, so it can be made or retried.
    fn ready(&self) -> bool {
        self.done() && !self.saving
    }

    fn songs(&self) -> impl Iterator<Item = &Track> {
        self.found.iter().filter_map(|found| match found {
            Found::Song(track) => Some(track),
            _ => None,
        })
    }

    fn status(&self) -> String {
        let [_, matched, missed, failed] = self.counts;
        let mut lines = Vec::new();
        if self.cut {
            lines.push(format!(
                "Only the first {}, as many as a playlist holds, are here.",
                api::songs(MAX_ROWS as u64)
            ));
        }
        if !self.done() {
            lines.push(format!("Matched {matched} of {}", self.rows.len()));
            return lines.join("\n");
        }
        // A song listed twice is added once.
        let unique: HashSet<&str> = self.songs().map(|t| t.id.as_str()).collect();
        lines.push(match unique.len() {
            0 => "No songs to add".to_owned(),
            n => format!("{} will be added", api::songs(n as u64)),
        });
        if missed > 0 {
            let n = api::songs(missed as u64);
            lines.push(format!("{n} couldn't be matched."));
        }
        if failed > 0 {
            let n = api::songs(failed as u64);
            lines.push(format!(
                "Couldn't search for {n}. YouTube may be busy or you may be offline."
            ));
        }
        lines.join("\n")
    }
}

/// The matched song, else the row as the file has it.
fn item((row, found): (&ImportRow, &Found)) -> ImportItem {
    let note = match found {
        Found::Searching | Found::Song(_) => "",
        Found::Missed => "No match",
        Found::Failed => "Couldn't search",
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

    fn start_import(self: &Rc<Self>, name: String, rows: Vec<ImportRow>, cut: bool) {
        if rows.is_empty() {
            return self.toast(format!("Found no songs in \u{201c}{name}\u{201d}"));
        }
        let run = Run::new(rows, cut);
        let ui = self.ui();
        let global = ui.global::<PlaylistImport>();
        global.set_name(name.into());
        global.set_items(ModelRc::from(run.items.clone()));
        {
            let mut import = self.import.borrow_mut();
            import.generation += 1;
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
        while run.tasks.len() < AT_ONCE && run.next < run.asking.len() {
            let search = run.asking[run.next];
            run.next += 1;
            let rows: Vec<ImportRow> = (run.searches[search].iter())
                .map(|&i| run.rows[i].clone())
                .collect();
            let api = self.api.clone();
            let task = self.spawn(
                async move { api.find_songs(&rows).await },
                move |app, found| app.searched(generation, search, found),
            );
            run.tasks.push((search, task));
        }
        let ui = self.ui();
        let global = ui.global::<PlaylistImport>();
        global.set_status(run.status().into());
        let ready = run.ready();
        global.set_done(ready);
        global.set_can_retry(ready && run.counts[Found::Failed.kind()] > 0);
    }

    fn searched(
        self: &Rc<Self>,
        generation: u64,
        search: usize,
        found: api::Result<Vec<Option<Track>>>,
    ) {
        {
            let mut import = self.import.borrow_mut();
            if import.generation != generation {
                return;
            }
            let Some(run) = import.run.as_mut() else {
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
                    log::debug!("an import's search failed: {e}");
                    run.failures += 1;
                    for row in rows {
                        run.settle(row, Found::Failed);
                    }
                    if run.failures >= FAILURES_TO_STOP {
                        let left: Vec<usize> = (run.asking[run.next..].iter())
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
        self.ask_searches();
    }

    /// Searches again for the songs whose search failed.
    pub(in crate::app) fn retry_import(self: &Rc<Self>) {
        {
            let mut import = self.import.borrow_mut();
            let Some(run) = import.run.as_mut().filter(|run| run.ready()) else {
                return;
            };
            let failed =
                |rows: &Vec<usize>| rows.iter().any(|&i| matches!(run.found[i], Found::Failed));
            run.asking = (0..run.searches.len())
                .filter(|&s| failed(&run.searches[s]))
                .collect();
            run.next = 0;
            run.failures = 0;
            let rows: Vec<usize> = (run.asking.iter())
                .flat_map(|&s| run.searches[s].iter().copied())
                .collect();
            for row in rows {
                run.settle(row, Found::Searching);
            }
        }
        self.ask_searches();
    }

    pub(in crate::app) fn create_import(self: &Rc<Self>, name: &str) {
        let title = name.trim();
        if title.is_empty() {
            return self.toast("Give the playlist a name");
        }
        let (generation, ids, thumb): (_, Vec<String>, _) = {
            let mut import = self.import.borrow_mut();
            let generation = import.generation;
            let Some(run) = import.run.as_mut().filter(|run| run.ready()) else {
                return;
            };
            let ids: Vec<String> = run.songs().map(|t| t.id.clone()).collect();
            run.saving = !ids.is_empty();
            (generation, ids, run.songs().find_map(|t| t.thumb.clone()))
        };
        if ids.is_empty() {
            return self.toast("No songs to add");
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
                run.saving = false;
            }
            app.ask_searches();
        });
    }

    /// Ends the import, aborting its searches.
    pub(in crate::app) fn close_import(&self) {
        {
            let mut import = self.import.borrow_mut();
            import.generation += 1;
            import.run = None;
        }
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
        let mut run = Run::new(vec![row("A"), id, row("B"), row("A")], false);
        assert_eq!(run.searches, [vec![0, 3], vec![2]]);
        assert_eq!(run.counts, [3, 1, 0, 0], "a video ID needs no search");
        run.next = run.asking.len();
        let song = Track {
            id: "kJQP7kiw5Fk".into(),
            ..row("A").track()
        };
        run.settle(0, Found::Song(song));
        run.settle(3, Found::Missed);
        run.settle(2, Found::Failed);
        assert_eq!(run.counts, [0, 2, 1, 1]);
        assert_eq!(run.items.row_data(3).unwrap().note, "No match");
        assert!(!run.items.row_data(0).unwrap().dim);
        assert_eq!(
            run.status(),
            "2 songs will be added\n1 song couldn't be matched.\n\
             Couldn't search for 1 song. YouTube may be busy or you may be offline."
        );
    }
}
