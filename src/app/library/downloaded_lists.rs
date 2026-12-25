//! Albums and playlists downloaded whole, playlists following YouTube's as they change.

use std::{
    collections::HashSet,
    rc::Rc,
    time::{Duration, Instant, SystemTime},
};

use crate::app::{App, State, browse::actions::card_kind, s};
use crate::{
    api::{self, Account, Card, CardKind, Header, Page, QueueMode, Route, Section, Track},
    downloads::{self, Collection, Saved},
    i18n::tr,
    platform::network,
};

/// The least between two checks of every playlist, as a window can come and go often.
const CHECK_EVERY: Duration = Duration::from_secs(10 * 60);

/// The album or playlist `route` opens, which can be downloaded whole.
fn list_id(route: &Route) -> Option<&str> {
    match route {
        Route::Album(id) | Route::Playlist(id) => Some(id),
        _ => None,
    }
}

/// Whether `route`'s album or playlist is downloaded whole, or on its way.
pub(in crate::app) fn is_list_downloaded(
    state: &State,
    route: &Route,
    account: Option<&Account>,
) -> bool {
    list_id(route).is_some_and(|id| state.downloads.collection(id, account).is_some())
}

/// Puts a list's songs now in `held`, with those it held that aren't there at the end.
fn gain(held: &mut Vec<Track>, now: Vec<Track>) {
    let listed: HashSet<&str> = now.iter().map(|t| t.id.as_str()).collect();
    held.retain(|t| !listed.contains(t.id.as_str()));
    drop(listed);
    held.splice(0..0, now);
}

impl App {
    /// Downloads an album or playlist with the songs it has now, to be kept in step from then
    /// on. `whole` is false should only part of it have loaded; `account` asked for it.
    pub(in crate::app) fn download_list(
        self: &Rc<Self>,
        card: Card,
        tracks: Vec<Track>,
        whole: bool,
        account: u64,
    ) {
        if downloads::held() {
            return self
                .reread_downloads(move |app| app.download_list(card, tracks, whole, account));
        }
        // Another account's answer mustn't pass for this one's list.
        if self.state.borrow().account != account {
            return;
        }
        let route = match card.kind {
            CardKind::Album => Route::Album(card.id.clone()),
            _ => Route::Playlist(card.id.clone()),
        };
        let me = self.api.active_account();
        let partial = !whole && card.kind == CardKind::Playlist;
        let (tracks, left) = {
            let downloads = &mut self.state.borrow_mut().downloads;
            if downloads.collection(&card.id, me.as_ref()).is_some() {
                // What it gained since. What it lost waits for a sync, which knows why.
                let left = (whole && !tracks.is_empty())
                    .then(|| downloads.edit(&card.id, me.as_ref(), |held| gain(held, tracks)))
                    .flatten();
                let held = downloads.collection(&card.id, me.as_ref());
                (held.map_or_else(Vec::new, |c| c.tracks.clone()), left)
            } else if tracks.is_empty() {
                (tracks, None)
            } else {
                let new = Collection::new(card, tracks.clone(), whole, me.as_ref());
                (tracks, Some(downloads.keep(new)))
            }
        };
        if let Some(left) = left {
            self.forget_downloads(&left);
            self.downloads_changed();
        }
        self.enqueue_downloads(tracks, Some(route), false);
        if partial {
            self.sync_downloads();
        }
    }

    /// A card's album or playlist, loaded first.
    pub(in crate::app) fn download_list_card(self: &Rc<Self>, card: Card) {
        let account = self.state.borrow().account;
        let api = self.api.clone();
        let (kind, id) = (card.kind, card.id.clone());
        self.spawn(
            async move {
                if kind == CardKind::Playlist
                    && let Ok(tracks) = api.whole_playlist(&id, true).await
                {
                    return Ok((tracks, true));
                }
                // An album always loads whole.
                let tracks = api.card_tracks(kind, &id).await?;
                Ok((tracks, kind == CardKind::Album))
            },
            move |app, result: api::Result<_>| match result {
                Ok((tracks, whole)) => app.download_list(card, tracks, whole, account),
                Err(e) => app.toast(tr!("Couldn't load: {}", e)),
            },
        );
    }

    /// Asks before removing a downloaded album or playlist, the page's own for `"header"`.
    pub(in crate::app) fn ask_remove_list(&self, kind: &str, id: &str) {
        let me = self.api.active_account();
        let (id, title) = {
            let state = self.state.borrow();
            let id = if kind == "header" {
                list_id(&state.route)
            } else {
                Some(id)
            };
            let held = id.and_then(|id| state.downloads.collection(id, me.as_ref()));
            let Some(held) = held else { return };
            (s(&held.card.id), s(&held.card.title))
        };
        let ui = self.ui();
        ui.set_edit_playlist(id);
        ui.set_edit_title(title);
        ui.set_remove_list_open(true);
    }

    /// Removes a downloaded album or playlist, with the songs nothing else holds.
    pub(in crate::app) fn remove_list(self: &Rc<Self>, id: &str) {
        let left = (self.state.borrow_mut().downloads).remove_collection(id);
        let removed = self.forget_downloads(&left);
        self.downloads_changed();
        if removed > 0 {
            self.toast_removed(removed);
        }
    }

    /// Whether a card's album or playlist is downloaded, so its menu offers removing it.
    pub(in crate::app) fn is_card_downloaded(&self, kind: &str, id: &str) -> bool {
        if !matches!(card_kind(kind), Some(CardKind::Album | CardKind::Playlist)) {
            return false;
        }
        let me = self.api.active_account();
        (self.state.try_borrow())
            .is_ok_and(|state| state.downloads.collection(id, me.as_ref()).is_some())
    }

    /// Takes songs off the queue and this PC, but for any a list still holds, giving how many
    /// were downloaded. The caller saves and shows it.
    pub(super) fn forget_downloads(self: &Rc<Self>, ids: &[String]) -> usize {
        let taken: Vec<Saved> = {
            let mut guard = self.state.borrow_mut();
            let state = &mut *guard;
            let going = state.downloads.unlisted(ids);
            if going.is_empty() {
                return 0;
            }
            self.unqueue_downloads(state, &going);
            let taken: Vec<Saved> = (going.into_iter())
                .filter_map(|id| {
                    state.download_failed.remove(id);
                    let saved = state.downloads.take(id)?;
                    // Its file is going, so it's prefetched afresh.
                    state.playback.prefetched.remove(id);
                    Some(saved)
                })
                .collect();
            // There's room again.
            state.download_out_of_room &= taken.is_empty();
            taken
        };
        self.show_download_progress();
        if taken.is_empty() {
            self.download_next();
            return 0;
        }
        let count = taken.len();
        for saved in &taken {
            self.drop_download_lyrics(&saved.track.id);
        }
        self.delete_downloaded(taken);
        count
    }

    /// Takes `going` off the queue, which carries on should it have waited on one of them.
    pub(super) fn unqueue_downloads(&self, state: &mut State, going: &HashSet<&str>) {
        if let Some((id, cancel)) = &state.downloading
            && going.contains(id.as_str())
        {
            cancel.cancel();
        }
        let front = state.download_queue.front();
        if front.is_none_or(|t| going.contains(t.id.as_str())) {
            state.download_paused_offline = false;
            state.download_out_of_room = false;
        }
        let before = state.download_queue.len();
        (state.download_queue).retain(|t| !going.contains(t.id.as_str()));
        state.download_total -= before - state.download_queue.len();
        if state.download_queue.is_empty() {
            state.download_total = 0;
            state.download_page = None;
        }
        (self.download_queued_ids.borrow_mut()).retain(|id| !going.contains(id.as_str()));
    }

    /// Deletes songs' files, the next download waiting for it.
    pub(super) fn delete_downloaded(self: &Rc<Self>, taken: Vec<Saved>) {
        self.state.borrow_mut().removing_downloads += 1;
        // A big batch deletes many files, so not on the UI thread. Files are
        // named by id, so a re-download waits for the delete to finish.
        let delete = self
            .rt
            .spawn_blocking(move || taken.iter().for_each(Saved::remove_files));
        self.spawn(delete, |app, _| {
            app.state.borrow_mut().removing_downloads -= 1;
            app.download_next();
        });
    }

    /// Checks downloaded playlists, unless they just were.
    pub(in crate::app) fn sync_downloads_if_due(self: &Rc<Self>) {
        let checked = self.downloads_checked.get();
        if checked.is_none_or(|at| at.elapsed() >= CHECK_EVERY) {
            self.sync_downloads();
        }
    }

    /// Brings downloaded playlists in step with YouTube's: each is asked about with one small
    /// request, and loads whole only if it changed or hasn't today. Then downloads what's missing.
    pub(in crate::app) fn sync_downloads(self: &Rc<Self>) {
        if self.downloads_syncing.get() {
            // Asked again once this lands, as the account may only now be known.
            self.downloads_checked.set(None);
            return;
        }
        if downloads::held() || network::offline() || network::metered() {
            return;
        }
        self.downloads_checked.set(Some(Instant::now()));
        let me = self.api.active_account();
        let (checks, account) = {
            let state = self.state.borrow();
            let checks = (state.downloads).checks(me.as_ref(), SystemTime::now());
            (checks, state.account)
        };
        if checks.is_empty() {
            return self.download_missing();
        }
        self.downloads_syncing.set(true);
        self.spawn(
            downloads::ask_all(self.api.clone(), checks),
            move |app, answers| {
                app.downloads_syncing.set(false);
                // Another account's answers never land in this one's lists.
                if app.state.borrow().account != account {
                    return app.sync_downloads();
                }
                let me = app.api.active_account();
                let now = SystemTime::now();
                let landed: Vec<Vec<String>> = {
                    let mut state = app.state.borrow_mut();
                    (answers.into_iter())
                        .filter_map(|(check, answer)| {
                            (state.downloads).land(&check, answer, me.as_ref(), now)
                        })
                        .collect()
                };
                if !landed.is_empty() {
                    app.forget_downloads(&landed.concat());
                    app.downloads_changed();
                }
                app.download_missing();
                if app.downloads_checked.get().is_none() {
                    app.sync_downloads();
                }
            },
        );
    }

    /// Queues what downloaded albums and playlists still lack, saying nothing. One that failed
    /// this run waits for its own retry, and a paused queue for what it waits on.
    fn download_missing(self: &Rc<Self>) {
        let me = self.api.active_account();
        let missing: Vec<Track> = {
            let state = self.state.borrow();
            if state.download_out_of_room || state.download_paused_offline {
                return;
            }
            let queued = self.download_queued_ids.borrow();
            (state.downloads.missing(me.as_ref()).into_iter())
                .filter(|t| !queued.contains(&t.id) && !state.download_failed_contains(&t.id))
                .collect()
        };
        if !missing.is_empty() {
            self.enqueue_downloads(missing, None, true);
        }
    }

    /// Brings the downloaded playlist `id` in step with an edit YouTube took, made in `account`.
    pub(in crate::app) fn edit_downloaded(
        self: &Rc<Self>,
        id: &str,
        account: u64,
        change: impl FnOnce(&mut Vec<Track>),
    ) {
        if self.state.borrow().account != account {
            return;
        }
        let me = self.api.active_account();
        let left = (self.state.borrow_mut().downloads).edit(id, me.as_ref(), change);
        if let Some(left) = left {
            self.forget_downloads(&left);
            self.downloads_changed();
            if !network::metered() {
                self.download_missing();
            }
        }
    }

    pub(super) fn retitle_downloaded(self: &Rc<Self>, id: &str, title: &str) {
        if (self.state.borrow_mut().downloads).retitle(id, title) {
            self.downloads_changed();
        }
    }

    /// Notes the account's name and handle as YouTube now gives them, `saved` being the last.
    pub(in crate::app) fn account_found(self: &Rc<Self>, saved: Option<&Account>, now: &Account) {
        if saved.is_some_and(|saved| saved.is(now)) {
            return;
        }
        let renamed = saved
            .is_some_and(|saved| (self.state.borrow_mut().downloads).account_renamed(saved, now));
        if renamed {
            self.downloads_changed();
        }
        // Only now is it known whose Liked music to follow.
        self.sync_downloads();
    }

    /// A downloaded album or playlist as this PC holds it, for when YouTube can't be reached.
    pub(in crate::app) fn downloaded_list_page(&self, route: &Route) -> Option<Page> {
        let me = self.api.active_account();
        let state = self.state.borrow();
        let held = (state.downloads).collection(list_id(route)?, me.as_ref())?;
        let tracks: Vec<Track> = (held.tracks.iter())
            .filter(|t| state.downloads.contains(&t.id))
            .cloned()
            .collect();
        let album = held.card.kind == CardKind::Album;
        let cut_short = !held.is_whole() || tracks.len() < held.tracks.len();
        (!tracks.is_empty()).then(|| Page {
            header: Some(Header {
                label: if album { tr!("Album") } else { tr!("Playlist") }.to_owned(),
                title: held.card.title.clone(),
                subtitle: held.card.subtitle.clone(),
                meta: api::songs(tracks.len() as u64),
                // A song's cover is on this PC, where the playlist's own may not be.
                thumb: (tracks[0].thumb.clone()).or_else(|| held.card.thumb.clone()),
                ..Default::default()
            }),
            sections: vec![Section::Tracks {
                title: String::new(),
                tracks,
                mode: QueueMode::Section,
                numbered: album,
            }],
            cut_short,
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_gains_songs_and_loses_none() {
        let songs = |ids: &[&str]| -> Vec<Track> {
            (ids.iter())
                .map(|id| Track {
                    id: (*id).to_owned(),
                    ..Default::default()
                })
                .collect()
        };
        let mut held = songs(&["a", "gone", "b"]);
        gain(&mut held, songs(&["new", "b", "a"]));
        assert_eq!(held, songs(&["new", "b", "a", "gone"]));
    }
}
