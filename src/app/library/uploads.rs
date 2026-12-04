//! Deleting uploads, asked first: once YouTube has deleted a song or an
//! album, it leaves the lists holding it, and an album's page closes.

use std::{rc::Rc, time::Instant};

use slint::ComponentHandle;

use super::playlist_edit::{recount, songs};
use crate::app::{App, s};
use crate::i18n::tr;
use crate::{
    Api as ApiGlobal,
    api::{CardKind, Page, Route, Section, Track, UPLOADED_ALBUM, UPLOADED_SONG, UploadList},
};

/// Takes the songs `gone` picks out of `route`'s page, answering the first
/// and where it was; the header counts what is left, unless an album's,
/// which words its own.
fn take_songs(
    route: &Route,
    page: &mut Page,
    gone: impl Fn(&Track) -> bool,
) -> Option<(usize, Track)> {
    let tracks = songs(page)?;
    let at = tracks.iter().position(&gone)?;
    let first = tracks.remove(at);
    let before = tracks.len();
    tracks.retain(|t| !gone(t));
    let taken = 1 + before - tracks.len();
    if !matches!(route, Route::Album(_)) {
        recount(page, -(taken as i64));
    }
    Some((at, first))
}

/// Takes the uploaded album `id`'s card out of a list of them, saying
/// whether it held it.
fn take_card(page: &mut Page, id: &str) -> bool {
    let Some(Section::Cards { cards, .. }) = page.sections.first_mut() else {
        return false;
    };
    let held = cards.len();
    cards.retain(|c| c.id != id);
    cards.len() < held
}

impl App {
    /// Asks before deleting `track`, an uploaded song's row, or without one
    /// the uploaded album on screen; only while its page, loaded whole, offers it.
    pub(in crate::app) fn ask_delete_upload(self: &Rc<Self>, track: Option<Track>) {
        let ui = self.ui();
        let api = ui.global::<ApiGlobal>();
        let asked = match &track {
            Some(track) if api.get_uploads_shown() => {
                (track.upload_entity()).map(|e| (e.to_owned(), track.title.clone()))
            }
            None if api.get_upload_album() => {
                let state = self.state.borrow();
                let title = state.page.header.as_ref().map(|h| h.title.clone());
                (state.route.upload_entity()).map(|e| (e.to_owned(), title.unwrap_or_default()))
            }
            _ => return,
        };
        let Some((entity, title)) = asked else {
            return self.toast(tr!("Can't delete this upload"));
        };
        ui.set_edit_playlist(s(entity));
        ui.set_edit_title(s(title));
        ui.set_delete_upload_open(true);
    }

    /// Deletes the uploaded song or album `entity`, as the dialog captured
    /// it, so a page left meanwhile doesn't matter.
    pub(in crate::app) fn delete_upload(self: &Rc<Self>, entity: String) {
        let title = self.ui().get_edit_title().to_string();
        let account = {
            let mut state = self.state.borrow_mut();
            // A second delete would be refused as gone.
            if !state.library_edits.insert(entity.clone()) {
                return;
            }
            state.account
        };
        let api = self.api.clone();
        let asked = entity.clone();
        self.spawn(
            async move { api.delete_upload(&asked).await },
            move |app, result| {
                app.state.borrow_mut().library_edits.remove(&entity);
                if let Err(e) = result {
                    app.toast(tr!("Couldn't delete \u{201c}{}\u{201d}: {}", title, e));
                    return;
                }
                app.toast(tr!("Deleted \u{201c}{}\u{201d}", title));
                if app.state.borrow().account != account {
                    return;
                }
                if !entity.starts_with(UPLOADED_SONG) {
                    // An album's songs go with it, from every list.
                    let id = format!("{UPLOADED_ALBUM}{entity}");
                    app.forget_uploads(|t| t.album_id() == Some(id.as_str()), Some(&id));
                    return app.leave_deleted(Route::Album(id));
                }
                let gone = |t: &Track| t.upload_entity() == Some(entity.as_str());
                let held = app.forget_uploads(gone, None);
                let shown = {
                    let mut state = app.state.borrow_mut();
                    let state = &mut *state;
                    let shown = state.route.is_upload();
                    shown
                        .then(|| take_songs(&state.route, &mut state.page, gone))
                        .flatten()
                };
                if let Some((at, _)) = &shown {
                    app.take_row(*at);
                    app.refresh_header();
                }
                if let Some(song) = shown.map(|(_, song)| song).or(held) {
                    app.unpin(CardKind::Song, &song.id);
                }
            },
        );
    }

    /// Takes the songs `gone` picks, and the deleted `album`'s card, out of
    /// the uploads pages held, as YouTube's may not show the delete yet,
    /// answering a song taken. Edits are counted, so a load already on its
    /// way never brings them back, and stamped fresh, so a visit shows
    /// them. The artist list loads afresh, as its counts change, as does
    /// the album list after a song, which may have been its album's last.
    fn forget_uploads(&self, gone: impl Fn(&Track) -> bool, album: Option<&str>) -> Option<Track> {
        let mut taken = None;
        let mut state = self.state.borrow_mut();
        let state = &mut *state;
        state.page_cache.retain(|route, (page, at)| {
            if !route.is_upload() {
                return true;
            }
            *state.page_edits.entry(route.clone()).or_default() += 1;
            let held = match route {
                Route::Uploads(UploadList::Artists) => return false,
                Route::Uploads(UploadList::Albums) => match album {
                    Some(id) => take_card(page, id),
                    None => return false,
                },
                _ => match take_songs(route, page, &gone) {
                    Some((_, song)) => {
                        taken = Some(song);
                        true
                    }
                    None => false,
                },
            };
            if held {
                *at = Instant::now();
                // Emptied, it shows as having none.
                page.sections.retain(|s| !s.is_empty());
                return true;
            }
            // Not one that may hold it in the part still to load.
            page.more.is_none()
        });
        taken
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{Card, CardLayout, Header, QueueMode};

    fn page(tracks: &[(&str, &str)]) -> Page {
        let tracks = tracks.iter().map(|&(id, album)| Track {
            id: id.into(),
            album: Some((album.into(), String::new())),
            ..Default::default()
        });
        Page {
            header: Some(Header {
                meta: "3 songs".into(),
                ..Default::default()
            }),
            sections: vec![Section::Tracks {
                title: String::new(),
                tracks: tracks.collect(),
                mode: QueueMode::Section,
                numbered: false,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn takes_an_albums_songs_and_recounts_all_but_an_album() {
        let songs = [("a1", "A"), ("b1", "B"), ("a2", "A")];
        let in_a = |t: &Track| t.album_id() == Some("A");
        let list = Route::Uploads(UploadList::Songs);
        let mut listed = page(&songs);
        let (at, first) = take_songs(&list, &mut listed, in_a).unwrap();
        assert_eq!((at, &*first.id), (0, "a1"));
        assert_eq!(listed.header_tracks().len(), 1);
        assert_eq!(listed.header.unwrap().meta, "1 song");

        let mut album = page(&songs);
        take_songs(&Route::Album("A".into()), &mut album, in_a).unwrap();
        let meta = album.header.unwrap().meta;
        assert_eq!(meta, "3 songs", "an album words its own");
        assert!(take_songs(&list, &mut page(&songs), |_| false).is_none());
    }

    #[test]
    fn takes_an_albums_card() {
        let cards = ["A", "B"].map(|id| Card::bare(CardKind::Album, id, ""));
        let mut albums = Page {
            sections: vec![Section::Cards {
                title: String::new(),
                cards: cards.into(),
                layout: CardLayout::Grid,
            }],
            ..Default::default()
        };
        assert!(take_card(&mut albums, "A") && !take_card(&mut albums, "A"));
        assert_eq!(albums.sections[0].cards().len(), 1);
    }
}
