//! The side panel's Related tab: songs, playlists and artists like the one
//! playing, asked for only while the tab is open, once per song.

use std::rc::Rc;

use slint::{ComponentHandle, Image, Model};

use super::super::{App, s, window};
use crate::{
    Api as ApiGlobal, AppWindow, RelatedItem,
    api::{CardKind, Section, Track},
};

/// What the tab shows, for the song it was asked for.
#[derive(Default)]
pub(in crate::app) struct Related {
    /// The song shown or on its way, and its ask, so a late answer is dropped.
    for_id: Option<String>,
    ask: u64,
    rows: Vec<Row>,
}

/// A row's artwork and, for a song, the song itself.
type Row = (Option<String>, Option<Track>);

/// The rows for `sections`, each shelf's first carrying its title.
fn rows(sections: Vec<Section>) -> (Vec<RelatedItem>, Vec<Row>) {
    let mut items = Vec::new();
    let mut rows = Vec::new();
    for section in sections {
        let mut header = s(section.title());
        let mut push = |item: RelatedItem, thumb: Option<String>, track: Option<Track>| {
            items.push(RelatedItem {
                header: std::mem::take(&mut header),
                ..item
            });
            rows.push((thumb, track));
        };
        match section {
            Section::Tracks { tracks, .. } => {
                for track in tracks {
                    let item = RelatedItem {
                        id: s(&track.id),
                        kind: s("song"),
                        title: s(&track.title),
                        subtitle: s(track.artist_names()),
                        ..Default::default()
                    };
                    push(item, track.thumb.clone(), Some(track));
                }
            }
            Section::Cards { cards, .. } => {
                for card in cards {
                    let item = RelatedItem {
                        id: s(&card.id),
                        kind: s(card.kind.as_str()),
                        title: s(&card.title),
                        subtitle: s(&card.subtitle),
                        round: card.kind == CardKind::Artist,
                        ..Default::default()
                    };
                    push(item, card.thumb, card.track.map(|t| *t));
                }
            }
        }
    }
    (items, rows)
}

impl App {
    fn related_visible(&self, ui: &AppWindow) -> bool {
        ui.get_related_shown() && window::is_shown(ui)
    }

    /// Asks for the playing song's Related tab while it is open, unless shown or on its way.
    pub(in crate::app) fn load_related(self: &Rc<Self>) {
        let ui = self.ui();
        if !self.related_visible(&ui) {
            return;
        }
        let id = {
            let state = self.state.borrow();
            let track = state.queue.current().filter(|t| t.seeds_radio());
            let mut related = self.related.borrow_mut();
            let id = track.map(|t| t.id.clone());
            if related.for_id == id {
                // Nothing to ask for, so the wait `leave_related` began ends.
                if id.is_none() {
                    ui.global::<ApiGlobal>().set_related_loading(false);
                }
                return;
            }
            related.for_id.clone_from(&id);
            related.ask += 1;
            id.map(|id| (id, related.ask))
        };
        self.show_related(Vec::new(), Vec::new());
        ui.global::<ApiGlobal>().set_related_loading(id.is_some());
        let Some((id, ask)) = id else {
            return;
        };
        let api = self.api.clone();
        self.spawn(async move { api.related(&id).await }, move |app, result| {
            if app.related.borrow().ask != ask {
                return;
            }
            app.ui().global::<ApiGlobal>().set_related_loading(false);
            match result {
                Ok(sections) => {
                    let (items, rows) = rows(sections);
                    app.show_related(items, rows);
                }
                Err(e) => {
                    log::warn!("related failed: {e}");
                    // Asked again when next opened.
                    app.related.borrow_mut().for_id = None;
                }
            }
        });
    }

    /// Drops the song left's rows; while open, the tab waits on the new song's.
    pub(in crate::app) fn leave_related(&self) {
        {
            let mut related = self.related.borrow_mut();
            related.for_id = None;
            related.ask += 1;
        }
        let ui = self.ui();
        ui.global::<ApiGlobal>()
            .set_related_loading(self.related_visible(&ui));
        self.show_related(Vec::new(), Vec::new());
    }

    fn show_related(&self, items: Vec<RelatedItem>, rows: Vec<Row>) {
        self.related.borrow_mut().rows = rows;
        self.related_model.set_vec(items);
        self.related_art.reset();
    }

    /// Plays the song at Related row `row`, with its radio after.
    pub(in crate::app) fn play_related(self: &Rc<Self>, row: usize) {
        let track = self
            .related
            .borrow()
            .rows
            .get(row)
            .and_then(|(_, t)| t.clone());
        if let Some(track) = track {
            self.play_with_radio(track);
        }
    }

    /// Loads the artwork of Related row `index`, asked for by the row once on screen.
    pub(in crate::app) fn load_related_art(self: &Rc<Self>, index: usize) {
        let (Some(item), Some(url)) = (
            self.related_model.row_data(index),
            (self.related.borrow().rows.get(index)).and_then(|(thumb, _)| thumb.clone()),
        ) else {
            return;
        };
        let id = item.id;
        self.load_row_image(
            Some(url),
            index,
            |app| &app.related_art,
            move |app| {
                (app.related_model.row_data(index))
                    .is_some_and(|item| item.id == id && item.art.size().width == 0)
            },
            move |app, image| {
                if let Some(mut item) = app.related_model.row_data(index) {
                    item.art = image;
                    app.related_model.set_row_data(index, item);
                }
            },
            |app, row| app.drop_related_art(row),
        );
    }

    /// Lets go of Related row `row`'s artwork, should it have any.
    pub(in crate::app) fn drop_related_art(&self, row: usize) {
        if let Some(mut item) =
            (self.related_model.row_data(row)).filter(|i| i.art.size().width > 0)
        {
            item.art = Image::default();
            self.related_model.set_row_data(row, item);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{Card, CardLayout, QueueMode};

    #[test]
    fn each_shelf_titles_its_first_row_and_songs_keep_their_track() {
        let track = Track {
            id: "TjsfgUkT0eg".into(),
            title: "Plug Walk".into(),
            thumb: Some("https://lh3.googleusercontent.com/a".into()),
            ..Default::default()
        };
        let sections = vec![
            Section::Tracks {
                title: "You might also like".into(),
                tracks: vec![track.clone(), track],
                mode: QueueMode::Radio,
                numbered: false,
            },
            Section::Cards {
                title: "Similar artists".into(),
                cards: vec![Card::bare(CardKind::Artist, "UCu", "Lil Uzi Vert")],
                layout: CardLayout::Carousel,
            },
        ];
        let (items, rows) = rows(sections);
        let headers: Vec<&str> = items.iter().map(|i| i.header.as_str()).collect();
        assert_eq!(headers, ["You might also like", "", "Similar artists"]);
        assert_eq!(items[0].kind, "song");
        assert!(rows[0].1.is_some() && rows[0].0.is_some());
        assert_eq!(items[2].kind, "artist");
        assert!(items[2].round && rows[2].1.is_none());
    }
}
