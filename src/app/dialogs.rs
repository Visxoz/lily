//! Dialog controllers for song credits, other versions, local file matching,
//! playlist folders, new playlists, page descriptions and duplicate removal.

use std::{collections::HashSet, rc::Rc};

use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, VecModel};

use super::{App, State, s};
use crate::{
    AboutTextState, AppWindow, ConfirmDedupState, CreditEntry, CreditsDialogState, FolderChoice,
    FolderDialogState, LocalMatchChoice, LocalMatchState, VersionChoice, VersionsDialogState,
    api::{self, Card, CardKind, Credit, Page, Route, SearchKind, Section, Track},
    i18n::{self, tr, trn},
    images,
    settings::{
        self,
        local_matches::{ManualMatch, MatchOverride},
    },
};

/// Cap on search candidates shown in the local-match dialog.
const MAX_MATCH_RESULTS: usize = 25;

/// Active mode and target for the shared folder / naming dialog.
enum FolderTarget {
    PickFolder(Card),
    FillFolder(String),
    NewPlaylist,
    NewFolder(Option<Card>),
    RenameFolder(String),
}

/// Unfiltered row kept while the folder dialog's search box filters visible entries.
struct FolderItem {
    id: String,
    name: String,
    subtitle: String,
    checked: bool,
    card: Option<Card>,
}

impl FolderItem {
    fn to_choice(&self) -> FolderChoice {
        FolderChoice {
            id: s(&self.id),
            name: s(&self.name),
            subtitle: s(&self.subtitle),
            checked: self.checked,
        }
    }
}

#[derive(Default)]
pub(super) struct Dialogs {
    credits_gen: u64,
    versions_gen: u64,
    versions_track: Option<Track>,
    versions_list: Vec<Track>,
    local_match_gen: u64,
    local_match_path: Option<String>,
    local_match_results: Vec<Track>,
    folder_mode_target: Option<FolderTarget>,
    folder_all_items: Vec<FolderItem>,
    folder_filtered_indices: Vec<usize>,
}

/// Formats YouTube's grouped credit sections for `CreditsDialog`.
fn format_credits(credits: &[Credit]) -> Vec<CreditEntry> {
    credits
        .iter()
        .map(|credit| CreditEntry {
            role: s(&credit.role),
            names: s(credit.names.join(", ")),
        })
        .collect()
}

/// Builds the deduplicated candidate list for "Other versions", keeping `original` and `active`.
fn build_version_candidates(original: &Track, active: &Track, found: Vec<Track>) -> Vec<Track> {
    let has_override = active.id != original.id;
    if found.is_empty() && !has_override {
        return Vec::new();
    }
    let mut seen = HashSet::with_capacity(found.len() + 2);
    let mut list = Vec::with_capacity(found.len() + 2);
    seen.insert(original.id.clone());
    list.push(original.clone());
    for track in found {
        if api::is_video_id(&track.id) && seen.insert(track.id.clone()) {
            list.push(track);
        }
    }
    if has_override && seen.insert(active.id.clone()) {
        list.insert(1, active.clone());
    }
    list
}

/// Extracts unique YouTube songs from a search page, capped for dialog responsiveness.
fn extract_search_songs(page: Page) -> Vec<Track> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for section in page.sections {
        let Section::Tracks { tracks, .. } = section else {
            continue;
        };
        for track in tracks {
            if api::is_video_id(&track.id) && seen.insert(track.id.clone()) {
                out.push(track);
                if out.len() >= MAX_MATCH_RESULTS {
                    return out;
                }
            }
        }
    }
    out
}

/// Indices into `items` matching `filter` case-insensitively on name or subtitle.
fn filter_folder_indices(items: &[FolderItem], filter: &str) -> Vec<usize> {
    let needle = filter.trim().to_lowercase();
    if needle.is_empty() {
        return (0..items.len()).collect();
    }
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            item.name.to_lowercase().contains(&needle)
                || item.subtitle.to_lowercase().contains(&needle)
        })
        .map(|(i, _)| i)
        .collect()
}

/// Collects every known YouTube playlist eligible for a folder, excluding Liked music.
fn collect_folder_playlists(state: &State, folder_id: &str) -> Vec<FolderItem> {
    let mut seen = HashSet::new();
    let mut items = Vec::new();
    let mut push_card = |card: &Card| {
        if card.kind != CardKind::Playlist || card.id.is_empty() || card.id == "LM" {
            return;
        }
        if !seen.insert(card.id.clone()) {
            return;
        }
        let owner = state.settings.folder_of(card.kind, &card.id);
        let checked = owner.is_some_and(|f| f.id == folder_id);
        let subtitle = match owner {
            Some(f) if f.id != folder_id => tr!("In \u{201c}{}\u{201d}", f.name),
            _ => card.subtitle.clone(),
        };
        items.push(FolderItem {
            id: card.id.clone(),
            name: card.title.clone(),
            subtitle,
            checked,
            card: Some(card.clone()),
        });
    };

    for card in &state.library {
        push_card(card);
    }
    if matches!(state.route, Route::Library | Route::LibraryPlaylists) {
        for card in state.page.sections.iter().flat_map(Section::cards) {
            push_card(card);
        }
    }
    for route in [Route::LibraryPlaylists, Route::Library] {
        if let Some((page, _)) = state.page_cache.get(&route) {
            for card in page.sections.iter().flat_map(Section::cards) {
                push_card(card);
            }
        }
    }
    for folder in &state.settings.folders {
        for card in &folder.playlists {
            push_card(card);
        }
    }
    items
}

fn track_heading(track: &Track) -> String {
    let artists = track.artist_names();
    if artists.is_empty() {
        track.title.clone()
    } else {
        format!("{} \u{2014} {artists}", track.title)
    }
}

impl App {
    /// Loads uncached row thumbnails asynchronously while `alive` still holds.
    fn load_track_thumbs(
        self: &Rc<Self>,
        tracks: &[Track],
        alive: impl Fn(&Dialogs) -> bool + Copy + 'static,
        apply: impl Fn(&AppWindow, usize, Image) + Copy + 'static,
    ) {
        for (index, track) in tracks.iter().enumerate() {
            let Some(url) = track.thumb.as_deref() else {
                continue;
            };
            if images::cached(url, images::ROW).is_some() {
                continue;
            }
            let url = Some(url.to_owned());
            self.load_image_while(
                url,
                images::ROW,
                move |app| alive(&app.dialogs.borrow()),
                move |app, image| {
                    if alive(&app.dialogs.borrow()) {
                        apply(&app.ui(), index, image);
                    }
                },
            );
        }
    }

    // -- Song credits --------------------------------------------------------

    pub(in crate::app) fn open_credits(self: &Rc<Self>, track: Track) {
        if !api::is_video_id(&track.id) {
            return;
        }
        let generation = {
            let mut dialogs = self.dialogs.borrow_mut();
            dialogs.credits_gen = dialogs.credits_gen.wrapping_add(1);
            dialogs.credits_gen
        };
        let ui = self.ui();
        let dialog = ui.global::<CreditsDialogState>();
        dialog.set_title(s(&track.title));
        dialog.set_subtitle(s(track.artist_names()));
        dialog.set_error(SharedString::new());
        dialog.set_items(ModelRc::default());
        dialog.set_loading(true);
        dialog.set_open(true);

        let api = self.api.clone();
        let id = track.id;
        self.spawn(async move { api.credits(&id).await }, move |app, result| {
            if app.dialogs.borrow().credits_gen != generation {
                return;
            }
            let ui = app.ui();
            let dialog = ui.global::<CreditsDialogState>();
            dialog.set_loading(false);
            match result {
                Ok(credits) => {
                    let entries = format_credits(&credits);
                    dialog.set_items(ModelRc::new(VecModel::from(entries)));
                }
                Err(e) => {
                    dialog.set_error(s(tr!("Couldn't load song credits: {}", i18n::text(&e))));
                }
            }
        });
    }

    pub(in crate::app) fn close_credits(&self) {
        {
            let mut dialogs = self.dialogs.borrow_mut();
            dialogs.credits_gen = dialogs.credits_gen.wrapping_add(1);
        }
        let ui = self.ui();
        let dialog = ui.global::<CreditsDialogState>();
        dialog.set_open(false);
        dialog.set_loading(false);
        dialog.set_error(SharedString::new());
        dialog.set_items(ModelRc::default());
    }

    // -- Other versions ------------------------------------------------------

    pub(in crate::app) fn open_versions(self: &Rc<Self>, track: Track) {
        if !api::is_video_id(&track.id) {
            return;
        }
        let (original, active) = {
            let state = self.state.borrow();
            let (orig, act) = state.versions.resolve(&track);
            (orig.clone(), act.clone())
        };
        let has_override = active.id != original.id;
        let generation = {
            let mut dialogs = self.dialogs.borrow_mut();
            dialogs.versions_gen = dialogs.versions_gen.wrapping_add(1);
            dialogs.versions_track = Some(original.clone());
            dialogs.versions_list.clear();
            dialogs.versions_gen
        };

        let ui = self.ui();
        let dialog = ui.global::<VersionsDialogState>();
        dialog.set_title(s(track_heading(&original)));
        dialog.set_error(SharedString::new());
        dialog.set_has_override(has_override);
        dialog.set_items(ModelRc::default());
        dialog.set_loading(true);
        dialog.set_open(true);

        let api = self.api.clone();
        let search_track = original.clone();
        self.spawn(
            async move { api.other_versions(&search_track).await },
            move |app, result| {
                if app.dialogs.borrow().versions_gen != generation {
                    return;
                }
                let ui = app.ui();
                let dialog = ui.global::<VersionsDialogState>();
                dialog.set_loading(false);
                match result {
                    Ok(found) => {
                        let list = build_version_candidates(&original, &active, found);
                        let choices: Vec<VersionChoice> = list
                            .iter()
                            .map(|item| VersionChoice {
                                id: s(&item.id),
                                title: s(&item.title),
                                artists: s(item.artist_names()),
                                duration: s(item
                                    .duration
                                    .map(api::format_duration)
                                    .unwrap_or_default()),
                                video: item.video,
                                current: item.id == active.id,
                                art: images::cached_or_empty(item.thumb.as_deref(), images::ROW),
                            })
                            .collect();
                        dialog.set_items(ModelRc::new(VecModel::from(choices)));
                        app.load_track_thumbs(
                            &list,
                            move |d| d.versions_gen == generation,
                            |ui, index, image| {
                                let model = ui.global::<VersionsDialogState>().get_items();
                                if let Some(mut item) = model.row_data(index) {
                                    item.art = image;
                                    model.set_row_data(index, item);
                                }
                            },
                        );
                        app.dialogs.borrow_mut().versions_list = list;
                    }
                    Err(e) => {
                        dialog
                            .set_error(s(tr!("Couldn't find other versions: {}", i18n::text(&e))));
                    }
                }
            },
        );
    }

    pub(in crate::app) fn pick_version(self: &Rc<Self>, index: usize) {
        let (original, picked) = {
            let dialogs = self.dialogs.borrow();
            let Some(original) = dialogs.versions_track.clone() else {
                return;
            };
            let Some(picked) = dialogs.versions_list.get(index).cloned() else {
                return;
            };
            (original, picked)
        };
        let current_id = {
            let state = self.state.borrow();
            state.versions.resolve(&original).1.id.clone()
        };
        let reverting = picked.id == original.id;
        let changed = picked.id != current_id;
        self.close_versions();
        if !changed {
            return;
        }
        self.pick_song_version(original, picked);
        self.toast(if reverting {
            tr!("Using original version")
        } else {
            tr!("Version updated")
        });
    }

    pub(in crate::app) fn revert_version(self: &Rc<Self>) {
        let Some(original) = self.dialogs.borrow().versions_track.clone() else {
            return;
        };
        let has_override = self.state.borrow().versions.version(&original.id).is_some();
        self.close_versions();
        if !has_override {
            return;
        }
        self.revert_song_version(&original.id);
        self.toast(tr!("Using original version"));
    }

    pub(in crate::app) fn close_versions(&self) {
        {
            let mut dialogs = self.dialogs.borrow_mut();
            dialogs.versions_gen = dialogs.versions_gen.wrapping_add(1);
            dialogs.versions_track = None;
            dialogs.versions_list.clear();
        }
        let ui = self.ui();
        let dialog = ui.global::<VersionsDialogState>();
        dialog.set_open(false);
        dialog.set_loading(false);
        dialog.set_error(SharedString::new());
        dialog.set_has_override(false);
        dialog.set_items(ModelRc::default());
    }

    // -- Local file matching -------------------------------------------------

    pub(in crate::app) fn open_local_match(self: &Rc<Self>, track: Track) {
        if !track.is_local() {
            return;
        }
        let (has_override, current_match) = {
            let state = self.state.borrow();
            match state.local_matches.get(&track.id) {
                Some(MatchOverride::Matched(matched)) => {
                    let label = if matched.artist.is_empty() {
                        tr!("Matched to {}", matched.title)
                    } else {
                        tr!("Matched to {} \u{2014} {}", matched.title, matched.artist)
                    };
                    (true, label)
                }
                Some(MatchOverride::Unmatched) => {
                    (true, tr!("Marked as no YouTube match").to_owned())
                }
                None => (false, tr!("Automatic match").to_owned()),
            }
        };
        let artists = track.artist_names();
        let (file_title, query) = if artists.is_empty() {
            (track.title.clone(), track.title.clone())
        } else {
            (
                format!("{} \u{2014} {artists}", track.title),
                format!("{} {artists}", track.title),
            )
        };
        {
            let mut dialogs = self.dialogs.borrow_mut();
            dialogs.local_match_path = Some(track.id.clone());
            dialogs.local_match_results.clear();
        }

        let ui = self.ui();
        let dialog = ui.global::<LocalMatchState>();
        dialog.set_file_title(s(&file_title));
        dialog.set_current_match(s(&current_match));
        dialog.set_has_override(has_override);
        dialog.set_query(s(&query));
        dialog.set_error(SharedString::new());
        dialog.set_results(ModelRc::default());
        dialog.set_open(true);

        self.search_local_match(&query);
    }

    pub(in crate::app) fn search_local_match(self: &Rc<Self>, query: &str) {
        let query = query.trim();
        let generation = {
            let mut dialogs = self.dialogs.borrow_mut();
            dialogs.local_match_gen = dialogs.local_match_gen.wrapping_add(1);
            dialogs.local_match_results.clear();
            dialogs.local_match_gen
        };
        let ui = self.ui();
        let dialog = ui.global::<LocalMatchState>();
        dialog.set_query(s(query));
        dialog.set_error(SharedString::new());
        dialog.set_results(ModelRc::default());
        if query.is_empty() {
            dialog.set_loading(false);
            return;
        }
        dialog.set_loading(true);

        let api = self.api.clone();
        let q = query.to_owned();
        self.spawn(
            async move {
                api.page(&Route::Search(q, Some(SearchKind::Songs)), false)
                    .await
            },
            move |app, result| {
                if app.dialogs.borrow().local_match_gen != generation {
                    return;
                }
                let ui = app.ui();
                let dialog = ui.global::<LocalMatchState>();
                dialog.set_loading(false);
                match result {
                    Ok(page) => {
                        let songs = extract_search_songs(page);
                        let choices: Vec<LocalMatchChoice> = songs
                            .iter()
                            .map(|item| LocalMatchChoice {
                                id: s(&item.id),
                                title: s(&item.title),
                                artists: s(item.artist_names()),
                                duration: s(item
                                    .duration
                                    .map(api::format_duration)
                                    .unwrap_or_default()),
                                art: images::cached_or_empty(item.thumb.as_deref(), images::ROW),
                            })
                            .collect();
                        dialog.set_results(ModelRc::new(VecModel::from(choices)));
                        app.load_track_thumbs(
                            &songs,
                            move |d| d.local_match_gen == generation,
                            |ui, index, image| {
                                let model = ui.global::<LocalMatchState>().get_results();
                                if let Some(mut item) = model.row_data(index) {
                                    item.art = image;
                                    model.set_row_data(index, item);
                                }
                            },
                        );
                        app.dialogs.borrow_mut().local_match_results = songs;
                    }
                    Err(e) => {
                        dialog.set_error(s(i18n::text(&e)));
                    }
                }
            },
        );
    }

    pub(in crate::app) fn pick_local_match(self: &Rc<Self>, index: usize) {
        let (path, picked) = {
            let dialogs = self.dialogs.borrow();
            let Some(path) = dialogs.local_match_path.clone() else {
                return;
            };
            let Some(picked) = dialogs.local_match_results.get(index).cloned() else {
                return;
            };
            (path, picked)
        };
        let matched = ManualMatch {
            video_id: picked.id.clone(),
            title: picked.title.clone(),
            artist: picked.artist_names(),
        };
        let (changed, stale) = self.update_local_match(path, |m, p| m.set_match(p, matched));
        self.finish_local_match(
            changed,
            stale,
            tr!("Matched to \u{201c}{}\u{201d}", picked.title),
        );
    }

    pub(in crate::app) fn mark_local_unmatched(self: &Rc<Self>) {
        let Some(path) = self.dialogs.borrow().local_match_path.clone() else {
            return;
        };
        let (changed, stale) = self.update_local_match(path, |m, p| m.set_unmatched(p));
        self.finish_local_match(changed, stale, tr!("Marked as no YouTube match"));
    }

    pub(in crate::app) fn clear_local_match_override(self: &Rc<Self>) {
        let Some(path) = self.dialogs.borrow().local_match_path.clone() else {
            return;
        };
        let (changed, stale) = self.update_local_match(path, |m, p| m.clear(&p));
        self.finish_local_match(changed, stale, tr!("Using automatic match"));
    }

    /// Updates `state.local_matches` for `path` and returns any replaced video ID now unused.
    fn update_local_match(
        &self,
        path: String,
        edit: impl FnOnce(&mut settings::local_matches::LocalMatches, String) -> bool,
    ) -> (bool, Option<String>) {
        let mut state = self.state.borrow_mut();
        let old_id = match state.local_matches.get(&path) {
            Some(MatchOverride::Matched(old)) => Some(old.video_id.clone()),
            _ => None,
        };
        let changed = edit(&mut state.local_matches, path);
        let stale = old_id.filter(|id| changed && !state.local_matches.has_video_id(id));
        (changed, stale)
    }

    fn finish_local_match(
        self: &Rc<Self>,
        changed: bool,
        stale_video_id: Option<String>,
        message: impl Into<String>,
    ) {
        self.close_local_match();
        if changed {
            if let Some(video_id) = stale_video_id {
                self.rt.spawn_blocking(move || {
                    crate::local::cache::LocalCache::default().remove(&video_id);
                });
            }
            self.save_local_matches_in_background();
            self.reload_own_flacs_with_overrides();
        }
        self.toast(message);
    }

    pub(in crate::app) fn close_local_match(&self) {
        {
            let mut dialogs = self.dialogs.borrow_mut();
            dialogs.local_match_gen = dialogs.local_match_gen.wrapping_add(1);
            dialogs.local_match_path = None;
            dialogs.local_match_results.clear();
        }
        let ui = self.ui();
        let dialog = ui.global::<LocalMatchState>();
        dialog.set_open(false);
        dialog.set_loading(false);
        dialog.set_error(SharedString::new());
        dialog.set_results(ModelRc::default());
    }

    /// Writes `local_matches.json` atomically off the UI thread in ticket order.
    fn save_local_matches_in_background(self: &Rc<Self>) {
        let Some((copy, revision)) = self.state.borrow().local_matches.unsaved() else {
            return;
        };
        let ticket = settings::LOCAL_MATCHES_SAVES.ticket();
        let save = self
            .rt
            .spawn_blocking(move || copy.save(ticket).then_some(revision));
        self.spawn(save, |app, saved| {
            if let Ok(Some(revision)) = saved {
                app.state.borrow_mut().local_matches.saved_up_to(revision);
            }
        });
    }

    // -- Folders & new playlist naming ---------------------------------------

    pub(in crate::app) fn open_folder_picker(self: &Rc<Self>, card: Card) {
        if card.id.is_empty() || card.id == "LM" {
            return;
        }
        let (items, current_folder_name) = {
            let state = self.state.borrow();
            let items: Vec<FolderItem> = state
                .settings
                .folders
                .iter()
                .map(|folder| FolderItem {
                    id: folder.id.clone(),
                    name: folder.name.clone(),
                    subtitle: trn!(
                        "{n} playlist",
                        "{n} playlists",
                        folder.playlists.len() as u64
                    ),
                    checked: folder
                        .playlists
                        .iter()
                        .any(|c| c.kind == card.kind && c.id == card.id),
                    card: None,
                })
                .collect();
            let current = state
                .settings
                .folder_of(card.kind, &card.id)
                .map(|f| f.name.clone())
                .unwrap_or_default();
            (items, current)
        };
        let choices: Vec<FolderChoice> = items.iter().map(FolderItem::to_choice).collect();
        let indices: Vec<usize> = (0..items.len()).collect();
        {
            let mut dialogs = self.dialogs.borrow_mut();
            dialogs.folder_mode_target = Some(FolderTarget::PickFolder(card));
            dialogs.folder_all_items = items;
            dialogs.folder_filtered_indices = indices;
        }

        let ui = self.ui();
        let dialog = ui.global::<FolderDialogState>();
        dialog.set_mode(0);
        dialog.set_title(s(tr!("Move to folder")));
        dialog.set_current_folder_name(s(&current_folder_name));
        dialog.set_input_text(SharedString::new());
        dialog.set_filter(SharedString::new());
        dialog.set_items(ModelRc::new(VecModel::from(choices)));
        dialog.set_open(true);
    }

    pub(in crate::app) fn open_folder_fill(self: &Rc<Self>, folder_id: String) {
        let (folder_name, items) = {
            let state = self.state.borrow();
            let Some(folder) = state.settings.folders.iter().find(|f| f.id == folder_id) else {
                return;
            };
            (
                folder.name.clone(),
                collect_folder_playlists(&state, &folder_id),
            )
        };
        let choices: Vec<FolderChoice> = items.iter().map(FolderItem::to_choice).collect();
        let indices: Vec<usize> = (0..items.len()).collect();
        {
            let mut dialogs = self.dialogs.borrow_mut();
            dialogs.folder_mode_target = Some(FolderTarget::FillFolder(folder_id));
            dialogs.folder_all_items = items;
            dialogs.folder_filtered_indices = indices;
        }

        let ui = self.ui();
        let dialog = ui.global::<FolderDialogState>();
        dialog.set_mode(1);
        dialog.set_title(s(tr!("Add playlists to \u{201c}{}\u{201d}", folder_name)));
        dialog.set_current_folder_name(SharedString::new());
        dialog.set_input_text(SharedString::new());
        dialog.set_filter(SharedString::new());
        dialog.set_items(ModelRc::new(VecModel::from(choices)));
        dialog.set_open(true);
    }

    fn open_name_dialog(&self, mode: i32, title: &str, input_text: &str, target: FolderTarget) {
        {
            let mut dialogs = self.dialogs.borrow_mut();
            dialogs.folder_mode_target = Some(target);
            dialogs.folder_all_items.clear();
            dialogs.folder_filtered_indices.clear();
        }
        let ui = self.ui();
        let dialog = ui.global::<FolderDialogState>();
        dialog.set_mode(mode);
        dialog.set_title(s(title));
        dialog.set_current_folder_name(SharedString::new());
        dialog.set_input_text(s(input_text));
        dialog.set_filter(SharedString::new());
        dialog.set_items(ModelRc::default());
        dialog.set_open(true);
    }

    pub(in crate::app) fn open_new_playlist_dialog(&self) {
        self.open_name_dialog(2, tr!("New playlist"), "", FolderTarget::NewPlaylist);
    }

    pub(in crate::app) fn open_new_folder_dialog(&self) {
        self.open_name_dialog(3, tr!("New folder"), "", FolderTarget::NewFolder(None));
    }

    pub(in crate::app) fn open_rename_folder_dialog(&self, folder_id: String) {
        let current_name = {
            let state = self.state.borrow();
            let Some(folder) = state.settings.folders.iter().find(|f| f.id == folder_id) else {
                return;
            };
            folder.name.clone()
        };
        self.open_name_dialog(
            3,
            tr!("Rename folder"),
            &current_name,
            FolderTarget::RenameFolder(folder_id),
        );
    }

    pub(in crate::app) fn folder_dialog_toggle(self: &Rc<Self>, index: usize) {
        enum Action {
            Pick {
                card: Card,
                folder_id: String,
                folder_name: String,
                already_in: bool,
            },
            Fill {
                folder_id: String,
                real_index: usize,
                card: Card,
                was_checked: bool,
            },
        }
        let action = {
            let dialogs = self.dialogs.borrow();
            let Some(&real_index) = dialogs.folder_filtered_indices.get(index) else {
                return;
            };
            let Some(item) = dialogs.folder_all_items.get(real_index) else {
                return;
            };
            match &dialogs.folder_mode_target {
                Some(FolderTarget::PickFolder(card)) => Action::Pick {
                    card: card.clone(),
                    folder_id: item.id.clone(),
                    folder_name: item.name.clone(),
                    already_in: item.checked,
                },
                Some(FolderTarget::FillFolder(folder_id)) => {
                    let Some(card) = item.card.clone() else {
                        return;
                    };
                    Action::Fill {
                        folder_id: folder_id.clone(),
                        real_index,
                        card,
                        was_checked: item.checked,
                    }
                }
                _ => return,
            }
        };
        match action {
            Action::Pick {
                card,
                folder_id,
                folder_name,
                already_in,
            } => {
                self.close_folder_dialog();
                if already_in {
                    return;
                }
                let mut moved = false;
                self.update_settings(|s| moved = s.add_to_folder(&folder_id, card));
                if moved {
                    self.refresh_library_view();
                    self.toast(tr!("Moved to \u{201c}{}\u{201d}", folder_name));
                }
            }
            Action::Fill {
                folder_id,
                real_index,
                card,
                was_checked,
            } => {
                let subtitle = card.subtitle.clone();
                self.update_settings(|s| {
                    if was_checked {
                        s.remove_from_folder(card.kind, &card.id);
                    } else {
                        s.add_to_folder(&folder_id, card);
                    }
                });
                let updated = {
                    let mut dialogs = self.dialogs.borrow_mut();
                    dialogs.folder_all_items.get_mut(real_index).map(|item| {
                        item.checked = !was_checked;
                        item.subtitle = subtitle;
                        item.to_choice()
                    })
                };
                if let Some(choice) = updated {
                    let model = self.ui().global::<FolderDialogState>().get_items();
                    model.set_row_data(index, choice);
                }
                self.refresh_library_view();
            }
        }
    }

    pub(in crate::app) fn folder_dialog_remove_from_folder(self: &Rc<Self>) {
        let card = {
            let dialogs = self.dialogs.borrow();
            match &dialogs.folder_mode_target {
                Some(FolderTarget::PickFolder(card)) => card.clone(),
                _ => return,
            }
        };
        self.close_folder_dialog();
        let mut removed = false;
        self.update_settings(|s| removed = s.remove_from_folder(card.kind, &card.id));
        if removed {
            self.refresh_library_view();
            self.toast(tr!("Removed from folder"));
        }
    }

    pub(in crate::app) fn folder_dialog_submit_name(self: &Rc<Self>, name: &str) {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            let playlist = matches!(
                self.dialogs.borrow().folder_mode_target,
                Some(FolderTarget::NewPlaylist)
            );
            self.toast(if playlist {
                tr!("A playlist needs a name")
            } else {
                tr!("A folder needs a name")
            });
            return;
        }
        let target = self.dialogs.borrow_mut().folder_mode_target.take();
        self.close_folder_dialog();
        match target {
            Some(FolderTarget::NewPlaylist) => {
                if self.state.borrow().signed_in {
                    self.create_empty_playlist(trimmed.to_owned());
                } else if self
                    .create_local_playlist(trimmed.to_owned(), Vec::new())
                    .is_some()
                {
                    self.toast(tr!("Created \u{201c}{}\u{201d} on this PC", trimmed));
                }
            }
            Some(FolderTarget::NewFolder(card)) => {
                let moved = card.is_some();
                let mut created = None;
                self.update_settings(|s| created = s.create_folder(trimmed, card));
                if let Some(folder) = created {
                    self.refresh_library_view();
                    self.toast(if moved {
                        tr!("Moved to \u{201c}{}\u{201d}", folder.name)
                    } else {
                        tr!("Created folder \u{201c}{}\u{201d}", folder.name)
                    });
                }
            }
            Some(FolderTarget::RenameFolder(folder_id)) => {
                let mut changed = false;
                self.update_settings(|s| changed = s.rename_folder(&folder_id, trimmed));
                if changed {
                    self.refresh_library_view();
                    self.toast(tr!("Renamed to \u{201c}{}\u{201d}", trimmed));
                }
            }
            _ => {}
        }
    }

    pub(in crate::app) fn folder_dialog_start_new_folder(&self) {
        let card = match self.dialogs.borrow_mut().folder_mode_target.take() {
            Some(FolderTarget::PickFolder(card)) => Some(card),
            _ => None,
        };
        self.open_name_dialog(3, tr!("New folder"), "", FolderTarget::NewFolder(card));
    }

    pub(in crate::app) fn folder_dialog_filter(&self, text: &str) {
        let choices: Vec<FolderChoice> = {
            let mut dialogs = self.dialogs.borrow_mut();
            let indices = filter_folder_indices(&dialogs.folder_all_items, text);
            let choices = indices
                .iter()
                .map(|&i| dialogs.folder_all_items[i].to_choice())
                .collect();
            dialogs.folder_filtered_indices = indices;
            choices
        };
        self.ui()
            .global::<FolderDialogState>()
            .set_items(ModelRc::new(VecModel::from(choices)));
    }

    pub(in crate::app) fn close_folder_dialog(&self) {
        {
            let mut dialogs = self.dialogs.borrow_mut();
            dialogs.folder_mode_target = None;
            dialogs.folder_all_items.clear();
            dialogs.folder_filtered_indices.clear();
        }
        let ui = self.ui();
        let dialog = ui.global::<FolderDialogState>();
        dialog.set_open(false);
        dialog.set_current_folder_name(SharedString::new());
        dialog.set_input_text(SharedString::new());
        dialog.set_filter(SharedString::new());
        dialog.set_items(ModelRc::default());
    }

    // -- About text ----------------------------------------------------------

    pub(in crate::app) fn open_about_text(&self) {
        let (title, text) = {
            let state = self.state.borrow();
            let Some(header) = state.page.header.as_ref() else {
                return;
            };
            let Some(description) = header.description.as_deref().filter(|d| !d.is_empty()) else {
                return;
            };
            (header.title.clone(), description.to_owned())
        };
        let ui = self.ui();
        let dialog = ui.global::<AboutTextState>();
        dialog.set_title(s(&title));
        dialog.set_text(s(&text));
        dialog.set_open(true);
    }

    pub(in crate::app) fn copy_about_text(self: &Rc<Self>) {
        let text = self.ui().global::<AboutTextState>().get_text().to_string();
        if text.is_empty() {
            return;
        }
        match clipboard_win::set_clipboard_string(&text) {
            Ok(()) => self.toast(tr!("Copied")),
            Err(e) => self.toast(tr!("Couldn't copy: {}", e)),
        }
    }

    pub(in crate::app) fn close_about_text(&self) {
        let ui = self.ui();
        let dialog = ui.global::<AboutTextState>();
        dialog.set_open(false);
        dialog.set_text(SharedString::new());
    }

    // -- Duplicate removal confirmation --------------------------------------

    pub(in crate::app) fn open_dedup_confirm(&self, playlist_id: String, count: usize) {
        if count == 0 {
            return;
        }
        self.state.borrow_mut().dedup_pending = Some(playlist_id);
        let ui = self.ui();
        let dialog = ui.global::<ConfirmDedupState>();
        dialog.set_message(s(trn!(
            "Remove {n} duplicate song from this playlist? The first copy of each song will be kept.",
            "Remove {n} duplicate songs from this playlist? The first copy of each song will be kept.",
            count as u64
        )));
        dialog.set_open(true);
    }

    pub(in crate::app) fn confirm_dedup(self: &Rc<Self>) {
        let ui = self.ui();
        let dialog = ui.global::<ConfirmDedupState>();
        dialog.set_open(false);
        dialog.set_message(SharedString::new());
        let Some(playlist_id) = self.state.borrow_mut().dedup_pending.take() else {
            return;
        };
        self.remove_playlist_duplicates(playlist_id);
    }

    pub(in crate::app) fn close_dedup(&self) {
        self.state.borrow_mut().dedup_pending = None;
        let ui = self.ui();
        let dialog = ui.global::<ConfirmDedupState>();
        dialog.set_open(false);
        dialog.set_message(SharedString::new());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::QueueMode;

    fn song(id: &str, title: &str) -> Track {
        Track {
            id: id.into(),
            title: title.into(),
            ..Default::default()
        }
    }

    #[test]
    fn formats_credits_and_builds_version_lists() {
        let credits = vec![
            Credit {
                role: "Performed by".into(),
                names: vec!["Tame Impala".into(), "Kevin Parker".into()],
            },
            Credit {
                role: "Written by".into(),
                names: vec!["Kevin Parker".into()],
            },
        ];
        let entries = format_credits(&credits);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].role, "Performed by");
        assert_eq!(entries[0].names, "Tame Impala, Kevin Parker");
        assert_eq!(entries[1].names, "Kevin Parker");

        let orig = song("aaaaaaaaaaa", "Original");
        let picked = song("bbbbbbbbbbb", "Live");
        let alt = song("ccccccccccc", "Acoustic");
        // No alternatives and no override -> empty so the empty state shows.
        assert!(build_version_candidates(&orig, &orig, Vec::new()).is_empty());
        // With an override, both original and picked appear even if search returns nothing.
        let ids: Vec<String> = build_version_candidates(&orig, &picked, Vec::new())
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(ids, ["aaaaaaaaaaa", "bbbbbbbbbbb"]);
        // Deduplicates and skips invalid IDs.
        let ids: Vec<String> = build_version_candidates(
            &orig,
            &picked,
            vec![orig.clone(), alt.clone(), alt, song("bad", "Bad")],
        )
        .into_iter()
        .map(|t| t.id)
        .collect();
        assert_eq!(ids, ["aaaaaaaaaaa", "bbbbbbbbbbb", "ccccccccccc"]);
    }

    #[test]
    fn extracts_unique_youtube_songs_and_filters_folder_items() {
        let page = Page {
            sections: vec![Section::Tracks {
                title: String::new(),
                tracks: vec![
                    song("aaaaaaaaaaa", "One"),
                    song("aaaaaaaaaaa", "Dup"),
                    song(r"C:\Music\local.flac", "Local"),
                    song("bbbbbbbbbbb", "Two"),
                ],
                mode: QueueMode::Radio,
                numbered: false,
            }],
            ..Default::default()
        };
        let ids: Vec<String> = extract_search_songs(page)
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(ids, ["aaaaaaaaaaa", "bbbbbbbbbbb"]);

        let items = vec![
            FolderItem {
                id: "1".into(),
                name: "Chill Mix".into(),
                subtitle: "12 songs".into(),
                checked: false,
                card: None,
            },
            FolderItem {
                id: "2".into(),
                name: "Workout".into(),
                subtitle: "In \u{201c}Gym\u{201d}".into(),
                checked: true,
                card: None,
            },
        ];
        assert_eq!(filter_folder_indices(&items, ""), [0, 1]);
        assert_eq!(filter_folder_indices(&items, "CHILL"), [0]);
        assert_eq!(filter_folder_indices(&items, "gym"), [1]);
        assert!(filter_folder_indices(&items, "jazz").is_empty());
    }
}
