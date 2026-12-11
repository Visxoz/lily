//! Signing in to YouTube Music and keeping the session, the sidebar's
//! playlists and pins, and scrobbling to Last.fm and ListenBrainz.

pub(super) mod scrobble;
pub(super) mod spotify;

use std::{
    cell::{Cell, RefCell},
    collections::{HashSet, VecDeque},
    rc::Rc,
    time::Duration,
};

use slint::{ComponentHandle, Image, Model, SharedString, Timer, TimerMode};

use super::{App, artwork, browse::items::bare_card, now_playing::lyrics::PassCheck};
use crate::{
    Api as ApiGlobal, CardItem,
    api::{Api, Card, Route},
    google_sign_in::{self, SignIn, Site},
    i18n::tr,
    images, settings,
};

/// The least time between cookie checks, after one that didn't find the
/// cookie rejected.
const SIGN_IN_RECHECK_AFTER: Duration = Duration::from_secs(10 * 60);
/// Less often than an open YouTube tab, as a cookie found stale is renewed
/// when YouTube answers signed out.
const ROTATE_COOKIES_EVERY: Duration = Duration::from_secs(60 * 60);
/// How long a saved account picture stands in before asking YouTube again.
const ACCOUNT_CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
// Height of one sidebar LibraryRow in logical pixels (`ui/shell/sidebar.slint`).
const SIDEBAR_ROW_HEIGHT: f32 = 64.0;
// Cap populated sidebar icons so scrolling long libraries stays light in RAM.
const SIDEBAR_KEEP_ART: usize = 32;

#[derive(Default)]
struct SidebarArt {
    generation: u64,
    items: Vec<Option<(String, SharedString)>>,
    requested: HashSet<usize>,
    populated: VecDeque<usize>,
    held: Vec<usize>,
    last: usize,
}

impl SidebarArt {
    fn reset(&mut self, items: Vec<Option<(String, SharedString)>>) -> Vec<usize> {
        self.generation += 1;
        self.items = items;
        let len = self.items.len();
        // Re-ask only rows still loading so empty art-keys aren't stranded after a rebuild.
        let in_flight: Vec<usize> = self
            .requested
            .iter()
            .copied()
            .filter(|i| *i < len && !self.populated.contains(i))
            .collect();
        self.requested.clear();
        self.populated.clear();
        self.held.retain(|&i| i < len);
        in_flight
    }

    fn hold(&mut self, index: usize) {
        if !self.held.contains(&index) {
            self.held.push(index);
        }
    }

    fn hide(&mut self) {
        self.generation += 1;
        let in_flight: Vec<usize> = self
            .requested
            .iter()
            .copied()
            .filter(|i| !self.populated.contains(i))
            .collect();
        for index in in_flight {
            self.hold(index);
        }
        self.requested.clear();
        self.populated.clear();
    }

    fn clear_requested(&mut self, generation: u64, index: usize) {
        if self.generation == generation {
            self.requested.remove(&index);
        }
    }

    fn mark_populated(&mut self, index: usize, visible_rows: usize) -> Vec<usize> {
        self.populated.retain(|&i| i != index);
        self.populated.push_back(index);
        let cap = SIDEBAR_KEEP_ART.max(visible_rows.saturating_add(16));
        let anchor = self.last;
        let mut evicted = Vec::new();
        while self.populated.len() > cap {
            let Some(pos) = self
                .populated
                .iter()
                .position(|&old| old != index && old.abs_diff(anchor) > visible_rows)
            else {
                break;
            };
            let Some(old) = self.populated.remove(pos) else {
                break;
            };
            self.requested.remove(&old);
            evicted.push(old);
        }
        evicted
    }
}

thread_local! {
    // Tracks sidebar thumbnail URLs and bounded populated indices on the UI thread.
    static SIDEBAR_ART: RefCell<SidebarArt> = RefCell::default();
}

impl App {
    pub(super) fn sign_in(self: &Rc<Self>, cookie: String) {
        if cookie.trim().is_empty() {
            self.ui()
                .set_sign_in_error(tr!("Paste your cookies first.").into());
            return;
        }
        let ui = self.ui();
        ui.set_signing_in(true);
        ui.set_sign_in_error(SharedString::new());
        // A play just taken off History goes while the old cookie still works.
        self.send_history_removal(true, move |app| app.swap_sign_in(cookie));
    }

    fn swap_sign_in(self: &Rc<Self>, cookie: String) {
        let api = self.api.clone();
        self.spawn(
            async move { api.sign_in(&cookie).await },
            move |app, result| {
                let ui = app.ui();
                ui.set_signing_in(false);
                match result {
                    Ok(()) => {
                        {
                            let mut state = app.state.borrow_mut();
                            state.signed_in = true;
                            state.account += 1;
                            state.page_cache.clear();
                            state.page_cache.shrink_to_fit();
                            state.home_chips = Vec::new();
                        }
                        app.clear_ratings();
                        // Cancel any upload started under the previous account.
                        app.cancel_upload();
                        // Its token would go with this account's cookie.
                        app.drop_history_removal();
                        // It may be another account's.
                        settings::remove_account_data();
                        // Fresh, so a restart within the hour renews them no sooner.
                        settings::save_renewal();
                        app.load_library();
                        app.load_account_photo(true);
                        app.premium.reset();
                        app.update_settings(|s| {
                            s.premium_account = false;
                            s.no_premium = false;
                            s.account_photo = None;
                        });
                        // Fresh cookies need no renewal for the first interval.
                        app.renew_sign_in_after(ROTATE_COOKIES_EVERY);
                        ui.global::<ApiGlobal>().set_signed_in(true);
                        ui.set_sign_in_open(false);
                        if let Some(id) = app.playing_id() {
                            app.load_rating(id);
                        }
                        app.toast(tr!("Signed in"));
                        app.show_fresh(Route::Library);
                    }
                    Err(e) => ui.set_sign_in_error(tr!("Sign-in failed: {}", e).into()),
                }
            },
        );
    }

    pub(super) fn sign_in_with_google(self: &Rc<Self>) {
        self.open_sign_in(&google_sign_in::GOOGLE);
    }

    /// One sign-in window at a time, as both share WebView2's folder.
    pub(super) fn open_sign_in(self: &Rc<Self>, site: &'static Site) {
        if let Some(open) = self.sign_in_window.borrow().as_ref()
            && std::ptr::eq(open.site(), site)
        {
            let _ = open.window().show();
            return;
        }
        self.close_sign_in();
        self.stop_lyrics_pass();
        // Each step is deferred: WebView2 calls back from inside its own
        // events, and the window must not be dropped from its own handler.
        let weak = Rc::downgrade(self);
        let on_page = move || {
            let weak = weak.clone();
            Timer::single_shot(Duration::ZERO, move || {
                if let Some(app) = weak.upgrade() {
                    app.check_sign_in_window();
                }
            });
        };
        let open = match SignIn::open(site) {
            Ok(open) => open,
            Err(e) => return self.sign_in_failed(site, &e),
        };
        let weak = Rc::downgrade(self);
        open.window().on_resized(move || {
            if let Some(app) = weak.upgrade()
                && let Some(open) = app.sign_in_window.borrow().as_ref()
            {
                open.fit();
            }
        });
        let weak = Rc::downgrade(self);
        open.window().window().on_close_requested(move || {
            let weak = weak.clone();
            Timer::single_shot(Duration::ZERO, move || {
                if let Some(app) = weak.upgrade() {
                    app.close_sign_in();
                }
            });
            slint::CloseRequestResponse::HideWindow
        });
        *self.sign_in_window.borrow_mut() = Some(open);
        let ui = self.ui();
        if site.is_google() {
            ui.set_sign_in_error(SharedString::new());
            ui.set_signing_in_browser(true);
        } else {
            ui.set_spotify_signing_in(true);
        }

        // Windows creates the window a moment after it is shown. The page is
        // attached with the window out of its cell, as WebView2 pumps
        // messages meanwhile, which may call back into the app.
        let weak = Rc::downgrade(self);
        let attempts = Cell::new(0);
        self.sign_in_timer
            .start(TimerMode::Repeated, Duration::from_millis(50), move || {
                let Some(app) = weak.upgrade() else { return };
                // The lyrics check's WebView2 shares the folder.
                if matches!(*app.lyrics_pass.borrow(), Some(PassCheck::Starting)) {
                    return;
                }
                let Some(mut open) = app.sign_in_window.borrow_mut().take() else {
                    app.sign_in_timer.stop();
                    return;
                };
                let result = open.attach(on_page.clone());
                let ui = app.ui();
                // Closed while attaching, so it goes rather than being kept hidden.
                if !ui.get_signing_in_browser() && !ui.get_spotify_signing_in() {
                    app.sign_in_timer.stop();
                    return;
                }
                *app.sign_in_window.borrow_mut() = Some(open);
                attempts.set(attempts.get() + 1);
                match result {
                    Ok(false) if attempts.get() < 100 => return,
                    Ok(false) => app.sign_in_failed(site, "the sign-in window did not open"),
                    Ok(true) => {}
                    Err(e) => app.sign_in_failed(site, &e),
                }
                app.sign_in_timer.stop();
            });
    }

    fn sign_in_failed(self: &Rc<Self>, site: &'static Site, error: &str) {
        log::warn!("{error}");
        self.close_sign_in();
        if site.is_google() {
            self.ui().set_sign_in_error(
                tr!(
                    "Couldn't sign in with Google: {}. You can paste cookies instead.",
                    error
                )
                .into(),
            );
        } else {
            self.toast(tr!("Couldn't sign in to Spotify: {}", error));
        }
    }

    fn check_sign_in_window(self: &Rc<Self>) {
        let session = self
            .sign_in_window
            .borrow()
            .as_ref()
            .and_then(|open| Some((open.site().is_google(), open.session()?)));
        let Some((google, cookie)) = session else {
            return;
        };
        self.close_sign_in();
        if google {
            self.sign_in(cookie);
        } else {
            self.spotify_signed_in(cookie);
        }
    }

    pub(super) fn close_sign_in(&self) {
        if let Some(open) = self.sign_in_window.borrow_mut().take() {
            let _ = open.window().hide();
        }
        let ui = self.ui();
        ui.set_signing_in_browser(false);
        ui.set_spotify_signing_in(false);
    }

    pub(super) fn load_library(self: &Rc<Self>) {
        let api = self.api.clone();
        // Signing in or out meanwhile makes the playlists another account's.
        let account = self.state.borrow().account;
        let generation = {
            let mut state = self.state.borrow_mut();
            state.library_generation += 1;
            state.library_generation
        };
        // Cleared as it tries again, so Retry shows it did something.
        self.ui().set_library_error(SharedString::new());
        self.spawn(
            async move { api.library_playlists().await },
            move |app, result| {
                let current = {
                    let state = app.state.borrow();
                    state.account == account && state.library_generation == generation
                };
                if !current {
                    return;
                }
                match result {
                    Ok(cards) => {
                        app.show_library(cards.clone());
                        app.spawn(async move { settings::save_library(&cards) }, |_, ()| {});
                    }
                    Err(e) => {
                        log::warn!("{e}");
                        app.ui()
                            .set_library_error(tr!("Couldn't load your playlists: {}", e).into());
                    }
                }
            },
        );
    }

    /// The sidebar's playlists, as saved by the last run or freshly loaded,
    /// in YouTube's order.
    pub(super) fn show_library(self: &Rc<Self>, cards: Vec<Card>) {
        self.state.borrow_mut().library = cards;
        self.list_library();
    }

    // Lists pinned playlists, folders, unfiled YouTube playlists, then local playlists lazily.
    pub(super) fn list_library(self: &Rc<Self>) {
        use crate::app::browse::items::{
            folder_card_item, local_playlist_card_item, local_playlist_thumb,
        };
        let (items, art) = {
            let state = self.state.borrow();
            let mut items = Vec::new();
            let mut art = Vec::new();
            if state.signed_in {
                let mut filed = HashSet::new();
                for folder in &state.settings.folders {
                    for card in &folder.playlists {
                        filed.insert(card.id.as_str());
                    }
                }
                let ordered = pinned_first(&state.library, &state.settings.pinned);
                for &(card, pin) in &ordered {
                    if pin.is_none() {
                        break;
                    }
                    let item = CardItem {
                        pinned: true,
                        ..bare_card(card)
                    };
                    let need = card.thumb.clone().map(|url| (url, item.id.clone()));
                    items.push(item);
                    art.push(need);
                }
                for folder in &state.settings.folders {
                    items.push(folder_card_item(folder));
                    art.push(None);
                }
                for (card, pin) in ordered {
                    if pin.is_some() || filed.contains(card.id.as_str()) {
                        continue;
                    }
                    let item = bare_card(card);
                    let need = card.thumb.clone().map(|url| (url, item.id.clone()));
                    items.push(item);
                    art.push(need);
                }
            }
            for playlist in state.local_library.playlists() {
                let item = local_playlist_card_item(playlist);
                let need = local_playlist_thumb(playlist).map(|url| (url, item.id.clone()));
                items.push(item);
                art.push(need);
            }
            (items, art)
        };
        let in_flight = SIDEBAR_ART.with_borrow_mut(|slot| slot.reset(art));
        self.library.set_vec(items);
        for index in in_flight {
            self.load_sidebar_art(index);
        }
    }

    // Clears populated sidebar tracking while hidden and holds any in-flight rows for restore.
    pub(super) fn hide_sidebar_art(&self) {
        SIDEBAR_ART.with_borrow_mut(SidebarArt::hide);
    }

    // Reloads only the visible sidebar icons held while hidden instead of rebuilding the model.
    pub(super) fn restore_sidebar_art(self: &Rc<Self>) {
        let held = SIDEBAR_ART.with_borrow_mut(|slot| std::mem::take(&mut slot.held));
        for index in held {
            self.load_sidebar_art(index);
        }
    }

    // Defers sidebar artwork requests until Slint's layout pass finishes.
    pub(in crate::app) fn on_sidebar_art(self: &Rc<Self>, index: usize) {
        let app = Rc::clone(self);
        Timer::single_shot(Duration::ZERO, move || app.load_sidebar_art(index));
    }

    fn load_sidebar_art(self: &Rc<Self>, index: usize) {
        if self.art_hidden.get() {
            SIDEBAR_ART.with_borrow_mut(|slot| slot.hold(index));
            return;
        }
        let Some(row) = self
            .library
            .row_data(index)
            .filter(|item| item.art.size().width == 0)
        else {
            return;
        };
        let Some((generation, url, id)) = SIDEBAR_ART.with_borrow_mut(|slot| {
            slot.last = index;
            let (url, id) = slot.items.get(index)?.as_ref()?;
            if *id != row.id {
                return None;
            }
            let url = url.clone();
            let id = id.clone();
            slot.requested
                .insert(index)
                .then_some((slot.generation, url, id))
        }) else {
            return;
        };
        let wanted = move |app: &Rc<Self>| {
            if app.art_hidden.get() {
                SIDEBAR_ART.with_borrow_mut(|slot| slot.hold(index));
                return false;
            }
            SIDEBAR_ART.with_borrow(|slot| slot.generation == generation)
        };
        self.load_image_or(
            Some(url),
            images::ROW,
            wanted,
            move |app, image| {
                if !wanted(app) {
                    return;
                }
                if let Some(mut item) = app.library.row_data(index)
                    && item.id == id
                    && item.art.size().width == 0
                {
                    item.art = image;
                    app.library.set_row_data(index, item);
                    let visible = artwork::visible_rows(&app.ui(), SIDEBAR_ROW_HEIGHT);
                    let evicted =
                        SIDEBAR_ART.with_borrow_mut(|slot| slot.mark_populated(index, visible));
                    for old in evicted {
                        if let Some(mut old_item) = app.library.row_data(old)
                            && old_item.art.size().width > 0
                        {
                            old_item.art = Image::default();
                            app.library.set_row_data(old, old_item);
                        }
                    }
                } else {
                    SIDEBAR_ART.with_borrow_mut(|slot| slot.clear_requested(generation, index));
                }
            },
            move |app| {
                let hidden = app.art_hidden.get();
                SIDEBAR_ART.with_borrow_mut(|slot| {
                    if hidden {
                        slot.hold(index);
                    }
                    slot.clear_requested(generation, index);
                });
            },
        );
    }

    /// Waits for YouTube to answer a signed-in request as signed out, then
    /// checks the cookie, as the session can end at any time.
    pub(super) fn watch_sign_in(self: &Rc<Self>) {
        let api = self.api.clone();
        self.spawn(async move { api.sign_in_lost().await }, |app, ()| {
            app.check_sign_in();
        });
    }

    fn check_sign_in(self: &Rc<Self>) {
        let (signed_in, account) = {
            let state = self.state.borrow();
            (state.signed_in, state.account)
        };
        // An answer to a request sent before the cookie was removed.
        if !signed_in {
            return self.watch_sign_in();
        }
        let api = self.api.clone();
        self.spawn(
            async move {
                // A stale cookie may only need renewing, which the first
                // check of a run can beat.
                match api.cookie_valid().await {
                    Some(false) => {
                        renew(&api).await;
                        api.cookie_valid().await
                    }
                    valid => valid,
                }
            },
            move |app, valid| {
                // Signing in or out meanwhile makes the answer another account's.
                if app.state.borrow().account != account {
                    return app.watch_sign_in();
                }
                if valid == Some(false) {
                    return app.sign_in_expired();
                }
                // Otherwise the cookie isn't checked again at every answer.
                let weak = Rc::downgrade(app);
                Timer::single_shot(SIGN_IN_RECHECK_AFTER, move || {
                    if let Some(app) = weak.upgrade() {
                        app.watch_sign_in();
                    }
                });
            },
        );
    }

    /// Removes the dead cookie too, so the next start doesn't sign in with it.
    fn sign_in_expired(self: &Rc<Self>) {
        log::warn!("the stored sign-in was rejected");
        let api = self.api.clone();
        let account = self.state.borrow().account;
        self.spawn(async move { api.sign_out().await }, move |app, ()| {
            // The user signed out themselves meanwhile.
            if app.state.borrow().account != account {
                return app.watch_sign_in();
            }
            app.show_signed_out();
            app.toast(tr!("YouTube signed you out"));
            // A search drops the account's own filters.
            let reload = matches!(
                app.state.borrow().route,
                Route::Home
                    | Route::HomeMood(_)
                    | Route::Library
                    | Route::History
                    | Route::Search(..)
            );
            if reload {
                app.reload();
            }
            app.watch_sign_in();
        });
    }

    fn show_signed_out(self: &Rc<Self>) {
        self.cancel_upload();
        {
            let mut state = self.state.borrow_mut();
            state.signed_in = false;
            state.account += 1;
            state.page_cache.clear();
            state.page_cache.shrink_to_fit();
            state.home_chips = Vec::new();
            state.page_edits.clear();
            state.page_edits.shrink_to_fit();
            state.playback.prefetched.clear();
            state.playback.prefetched.shrink_to_fit();
            state.library.clear();
            state.library.shrink_to_fit();
            // load local playlists on sign-out since signed-in startup skips them
            state.local_library = settings::LocalLibrary::load();
        }
        self.clear_ratings();
        crate::streams::evict_solver();
        crate::streams::evict_po_tokens();
        crate::streams::evict_player();
        // Its token would go with the next account's cookie.
        self.drop_history_removal();
        settings::remove_account_data();
        self.list_library();
        let ui = self.ui();
        ui.global::<ApiGlobal>().set_signed_in(false);
        self.offer_edits();
        ui.set_account_photo(Image::default());
        self.premium.reset();
        self.update_settings(|s| {
            s.premium_account = false;
            s.no_premium = false;
            s.account_photo = None;
        });
    }

    /// Refreshes the account's picture at most once a day unless forced (as on sign-in).
    pub(in crate::app) fn load_account_photo(self: &Rc<Self>, force: bool) {
        // Signing in or out meanwhile makes the photo another account's.
        let (account, has_photo) = {
            let state = self.state.borrow();
            (state.account, state.settings.account_photo.is_some())
        };
        let api = self.api.clone();
        self.spawn(
            async move {
                if !force && has_photo {
                    let due = tokio::task::spawn_blocking(|| {
                        settings::account_check_due(ACCOUNT_CHECK_EVERY)
                    })
                    .await
                    .unwrap_or(true);
                    if !due {
                        return None;
                    }
                }
                Some(api.account_photo().await)
            },
            move |app, result| match result {
                Some(Ok(found)) if app.state.borrow().account == account => {
                    app.rt.spawn_blocking(settings::save_account_checked);
                    if let Some(url) = found {
                        // Kept for the next start, written only as it changes.
                        if app.state.borrow().settings.account_photo.as_ref() != Some(&url) {
                            app.update_settings(|s| s.account_photo = Some(url.clone()));
                        }
                        app.show_account_photo(url);
                    }
                }
                Some(Ok(_)) | None => {}
                Some(Err(e)) => log::warn!("could not load the account's picture: {e}"),
            },
        );
    }

    pub(super) fn show_account_photo(self: &Rc<Self>, url: String) {
        // Only while it is still the account's latest picture; signing in or
        // out clears it, and the saved one may load after a fresh one.
        let shown = url.clone();
        self.load_image(Some(url), images::AVATAR, move |app, image| {
            if app.state.borrow().settings.account_photo.as_ref() == Some(&shown) {
                app.ui().set_account_photo(image);
            }
        });
    }

    /// Renews the session `ROTATE_COOKIES_EVERY` after its last renewal in any
    /// run, as RotateCookies refuses renewals close together; signing in rearms it.
    pub(super) fn renew_sign_in_when_due(self: &Rc<Self>) {
        if !self.state.borrow().signed_in {
            return;
        }
        let api = self.api.clone();
        self.spawn(
            async move {
                let due = settings::renewal_due(ROTATE_COOKIES_EVERY);
                if !due.is_zero() {
                    return Some(due);
                }
                // A failure waits the whole interval too, so the timer never spins.
                renew(&api).await;
                Some(ROTATE_COOKIES_EVERY)
            },
            // `None` only should the work panic.
            |app, after| app.renew_sign_in_after(after.unwrap_or(ROTATE_COOKIES_EVERY)),
        );
    }

    fn renew_sign_in_after(self: &Rc<Self>, after: Duration) {
        self.after(&self.cookie_timer, after, |app| {
            app.renew_sign_in_when_due()
        });
    }

    pub(super) fn sign_out(self: &Rc<Self>) {
        let account = self.state.borrow().account;
        // A play just taken off History goes while the cookie still works.
        self.send_history_removal(true, move |app| {
            // Signed out or in again meanwhile, by a click that didn't wait.
            if app.state.borrow().account != account {
                return;
            }
            let api = app.api.clone();
            app.spawn(async move { api.sign_out().await }, move |app, ()| {
                if app.state.borrow().account != account {
                    return;
                }
                app.show_signed_out();
                app.ui().set_settings_open(false);
                app.toast(tr!("Signed out"));
                app.show_fresh(Route::Home);
            });
        });
    }
}

/// Keeps the time only of a renewal Google took for the login still stored,
/// for the next to wait on.
async fn renew(api: &Api) {
    match api.rotate_cookies().await {
        Ok(true) => settings::save_renewal(),
        Ok(false) => {}
        Err(e) => log::warn!("could not renew the sign-in: {e}"),
    }
}

/// `cards` with the pinned ones first, in the order they were pinned, then
/// the rest in theirs, each with its place among the pins. A pin not among
/// them is passed over.
fn pinned_first<'a>(cards: &'a [Card], pins: &settings::Pins) -> Vec<(&'a Card, Option<usize>)> {
    let mut sorted: Vec<_> = cards
        .iter()
        .map(|card| (card, pins.position(card.kind, &card.id)))
        .collect();
    sorted.sort_by_key(|&(_, pin)| pin.unwrap_or(usize::MAX));
    sorted
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::CardKind;

    #[test]
    fn pinned_playlists_lead_in_the_order_pinned() {
        let cards = ["a", "b", "c", "d"].map(|id| Card::bare(CardKind::Playlist, id, ""));
        let mut pins = settings::Pins::default();
        for (kind, id) in [
            (CardKind::Playlist, "d"),
            (CardKind::Playlist, "gone"),
            (CardKind::Album, "c"),
            (CardKind::Playlist, "b"),
        ] {
            pins.add(Card::bare(kind, id, ""));
        }
        let order: Vec<(&str, Option<usize>)> = pinned_first(&cards, &pins)
            .iter()
            .map(|(c, pin)| (c.id.as_str(), *pin))
            .collect();
        assert_eq!(
            order,
            [("d", Some(0)), ("b", Some(3)), ("a", None), ("c", None)]
        );
    }

    #[test]
    fn sidebar_art_evicts_only_off_screen_rows_and_clears_failed_requests() {
        let mut art = SidebarArt::default();
        let items = (0..80)
            .map(|i| {
                Some((
                    format!("https://example.com/{i}"),
                    SharedString::from(i.to_string()),
                ))
            })
            .collect();
        assert!(art.reset(items).is_empty());
        let visible = 10;
        for i in 0..SIDEBAR_KEEP_ART {
            art.last = i;
            art.requested.insert(i);
            assert!(art.mark_populated(i, visible).is_empty());
        }
        art.last = SIDEBAR_KEEP_ART;
        art.requested.insert(SIDEBAR_KEEP_ART);
        assert_eq!(art.mark_populated(SIDEBAR_KEEP_ART, visible), vec![0]);
        assert!(!art.requested.contains(&0));
        assert!(art.requested.contains(&SIDEBAR_KEEP_ART));

        // Scrolling back to the top protects rows near `last` and evicts far rows instead.
        art.last = 1;
        art.requested.insert(0);
        assert_eq!(art.mark_populated(0, visible), vec![12]);
        assert!(art.populated.contains(&1));
        assert!(!art.requested.contains(&12));

        // Tall portrait viewport showing > 32 rows never evicts visible rows.
        let mut tall = SidebarArt::default();
        for i in 0..60 {
            tall.last = i;
            tall.requested.insert(i);
            assert!(tall.mark_populated(i, 62).is_empty());
        }

        // Failed request clears only for the matching generation.
        let generation = art.generation;
        art.requested.insert(70);
        art.clear_requested(generation + 1, 70);
        assert!(art.requested.contains(&70));
        art.clear_requested(generation, 70);
        assert!(!art.requested.contains(&70));
    }
}
