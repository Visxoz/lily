//! Find in a page's song list: a filtered view over its rows, so no song is
//! copied and each row still plays and acts as unfiltered.

use std::{cell::RefCell, rc::Rc};

use slint::{ComponentHandle, FilterModel, Model, ModelRc, SharedString, VecModel};

use super::page::{fold_artist_name, visible_track_count};
use crate::app::App;
use crate::{
    PageFind, RowItem, RowKind, TrackItem,
    api::{Route, Section, lyrics::matching::fold_into},
};

/// Song lists this long offer a find.
const FIND_MIN: usize = 12;

pub(in crate::app) type Found = FilterModel<Rc<VecModel<RowItem>>, Box<dyn Fn(&RowItem) -> bool>>;

/// `query`'s words, folded as names are matched.
fn words(query: &str) -> Vec<String> {
    fold_artist_name(query)
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

/// A row's title, artists and album folded, the buffers kept across rows and keystrokes.
type Folded = [String; 3];

/// Whether every word is in the song's title, artists or album.
fn matches(words: &[String], track: &TrackItem, folded: &mut Folded) -> bool {
    for (field, into) in [&track.title, &track.artists, &track.album]
        .into_iter()
        .zip(&mut *folded)
    {
        fold_into(field, into);
    }
    words
        .iter()
        .all(|word| folded.iter().any(|field| field.contains(word.as_str())))
}

/// The rows a find shows: matching songs and what frames them, less the
/// header, so the songs found lead.
fn shows(words: &[String], row: &RowItem, folded: &mut Folded) -> bool {
    match row.kind {
        RowKind::Track => matches(words, &row.track, folded),
        RowKind::Header => false,
        _ => true,
    }
}

impl App {
    /// Offers the find for a page with a long song list, ending it otherwise,
    /// and recounts one under way.
    pub(in crate::app) fn offer_find(&self) {
        let long =
            {
                let state = self.state.borrow();
                // Lists a failed step ends, so draining them for a find can't loop.
                matches!(
                    state.route,
                    Route::Playlist(_) | Route::Album(_) | Route::LibrarySongs
                ) && state.page.sections.iter().any(
                    |s| matches!(s, Section::Tracks { tracks, .. } if tracks.len() >= FIND_MIN),
                )
            };
        self.ui().global::<PageFind>().set_available(long);
        if long {
            self.count_found();
        } else {
            self.close_find();
        }
    }

    /// Shows only the songs holding every word of `query`, an empty one all;
    /// the rest of a long list loads so every song is searched.
    pub(in crate::app) fn find_songs(self: &Rc<Self>, query: &str) {
        let words = words(query);
        if words.is_empty() {
            self.show_all_rows();
            return;
        }
        let folded = RefCell::new(Folded::default());
        let filter: Box<dyn Fn(&RowItem) -> bool> =
            Box::new(move |row| shows(&words, row, &mut folded.borrow_mut()));
        let found = Rc::new(FilterModel::new(self.rows(), filter));
        let ui = self.ui();
        ui.set_rows(ModelRc::from(Rc::clone(&found)));
        ui.set_page_scroll(0.0);
        let first = self.found.replace(Some(found)).is_none();
        self.count_found();
        if first {
            self.offer_edits();
            self.drain_if_needed();
        }
    }

    /// Ends the find, showing every row again.
    pub(in crate::app) fn close_find(&self) {
        self.ui().global::<PageFind>().set_open(false);
        self.show_all_rows();
    }

    fn show_all_rows(&self) {
        let ui = self.ui();
        ui.global::<PageFind>().set_count(SharedString::new());
        if self.found.take().is_some() {
            ui.set_rows(ModelRc::from(self.rows()));
            self.offer_edits();
        }
    }

    /// "found / total" beside the find.
    fn count_found(&self) {
        let Some(found) = self.found.borrow().clone() else {
            return;
        };
        let shown = found.iter().filter(|r| r.kind == RowKind::Track).count();
        let total = visible_track_count(&self.state.borrow().page);
        let count = SharedString::from(format!("{shown} / {total}"));
        self.ui().global::<PageFind>().set_count(count);
    }

    /// The page row behind row `row` of the list shown, which a find filters.
    pub(in crate::app) fn page_row(&self, row: i32) -> i32 {
        match (&*self.found.borrow(), usize::try_from(row)) {
            (Some(found), Ok(at)) if at < found.row_count() => found.unfiltered_row(at) as i32,
            _ => row,
        }
    }

    /// Whether a find is under way, which takes the whole list.
    pub(in crate::app) fn finding(&self) -> bool {
        self.found.borrow().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(title: &str, artists: &str, album: &str) -> TrackItem {
        TrackItem {
            title: title.into(),
            artists: artists.into(),
            album: album.into(),
            ..Default::default()
        }
    }

    #[test]
    fn finds_every_word_across_fields_ignoring_case_and_accents() {
        let track = song("Café del Mar", "Energy 52", "Café del Mar (Remixes)");
        let finds =
            |query, track: &TrackItem| matches(&words(query), track, &mut Folded::default());
        assert!(finds("cafe", &track));
        assert!(
            finds("  ENERGY   mar ", &track),
            "words in any field, any order"
        );
        assert!(!finds("cafe techno", &track), "every word must match");
        assert!(!finds("mar energy52", &track));
        assert!(
            !finds("moonlight", &song("Moon", "Light", "")),
            "a word can't span two fields"
        );
        assert!(words(" \t ").is_empty());
    }

    #[test]
    fn a_find_keeps_framing_rows_but_not_the_header() {
        let words = words("x");
        let row = |kind| RowItem {
            kind,
            ..Default::default()
        };
        let folded = &mut Folded::default();
        assert!(!shows(&words, &row(RowKind::Header), folded));
        assert!(shows(&words, &row(RowKind::Columns), folded));
        assert!(!shows(&words, &row(RowKind::Track), folded));
    }
}
