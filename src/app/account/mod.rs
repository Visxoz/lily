//! Signing in to YouTube Music and keeping the session, the sidebar's
//! playlists and pins, and scrobbling to Last.fm and ListenBrainz.

pub(super) mod scrobble;
pub(super) mod spotify;

use std::{cell::Cell, rc::Rc, time::Duration};

use slint::{ComponentHandle, Image, Model, SharedString, Timer, TimerMode};

use super::{App, browse::items::card_item, now_playing::lyrics::PassCheck};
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
                        }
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
                        app.warm_premium();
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
        self.spawn(
            async move { api.library_playlists().await },
            move |app, result| match result {
                Ok(cards)
                    if app.state.borrow().account == account
                        && app.state.borrow().library_generation == generation =>
                {
                    app.show_library(cards.clone());
                    app.spawn(async move { settings::save_library(&cards) }, |_, ()| {});
                }
                Ok(_) => {}
                Err(e) => log::warn!("{e}"),
            },
        );
    }

    /// The sidebar's playlists, as saved by the last run or freshly loaded,
    /// in YouTube's order.
    pub(super) fn show_library(self: &Rc<Self>, cards: Vec<Card>) {
        self.state.borrow_mut().library = cards;
        self.list_library();
    }

    /// Lists the playlists kept: pinned first, folders, unfiled YouTube playlists, then PC playlists.
    pub(super) fn list_library(self: &Rc<Self>) {
        use crate::app::browse::items::{
            folder_card_item, local_playlist_card_item, local_playlist_thumb,
        };
        let (items, art) = {
            let state = self.state.borrow();
            let mut items = Vec::new();
            let mut art = Vec::new();
            if state.signed_in {
                let mut filed = std::collections::HashSet::new();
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
                        ..card_item(card, images::ROW)
                    };
                    let need =
                        (item.art.size().width == 0).then(|| (card.thumb.clone(), item.id.clone()));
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
                    let item = card_item(card, images::ROW);
                    let need =
                        (item.art.size().width == 0).then(|| (card.thumb.clone(), item.id.clone()));
                    items.push(item);
                    art.push(need);
                }
            }
            for playlist in state.local_library.playlists() {
                let item = local_playlist_card_item(playlist);
                let need = (item.art.size().width == 0)
                    .then(|| (local_playlist_thumb(playlist), item.id.clone()));
                items.push(item);
                art.push(need);
            }
            (items, art)
        };
        self.library.set_vec(items);
        for (i, art) in art.into_iter().enumerate() {
            let Some((thumb, id)) = art else { continue };
            // The saved list is replaced by the fresh one while its art loads.
            self.load_image(thumb, images::ROW, move |app, image| {
                if let Some(mut item) = app.library.row_data(i)
                    && item.id == id
                {
                    item.art = image;
                    app.library.set_row_data(i, item);
                }
            });
        }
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
            let reload = matches!(
                app.state.borrow().route,
                Route::Home | Route::Library | Route::History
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
            state.library.clear();
        }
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
        let weak = Rc::downgrade(self);
        self.cookie_timer
            .start(TimerMode::SingleShot, after, move || {
                if let Some(app) = weak.upgrade() {
                    app.renew_sign_in_when_due();
                }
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
}
