//! Release Radar's page: the radar kept shows at once, then the artists due
//! are read a few at a time, and the radar saved for the account that read it.

use std::rc::Rc;

use tokio::task::JoinSet;

use crate::app::App;
use crate::{
    api::{self, CardKind, Route, Section},
    i18n::tr,
    settings::Radar,
};

/// Artists' pages asked for together.
const READS_AT_ONCE: usize = 3;

fn empty() -> &'static str {
    tr!("No new releases from the artists you follow yet.")
}

fn now() -> u64 {
    u64::try_from(time::OffsetDateTime::now_utc().unix_timestamp()).unwrap_or(0)
}

/// Notes each artist's releases, `READS_AT_ONCE` pages at a time, until a
/// read finds no connection; those not read stay due. Says whether one did.
async fn read(api: api::Api, radar: &mut Radar, due: Vec<String>, now: u64) -> bool {
    for chunk in due.chunks(READS_AT_ONCE) {
        let mut reads = JoinSet::new();
        for id in chunk {
            let (api, id) = (api.clone(), id.clone());
            reads.spawn(async move {
                let read = api.latest_releases(&id).await;
                (id, read)
            });
        }
        let mut offline = false;
        while let Some(joined) = reads.join_next().await {
            let Ok((id, read)) = joined else {
                continue;
            };
            match read {
                Ok(cards) => radar.note(&id, Some(cards), now),
                Err(e) if e.offline => offline = true,
                Err(e) => {
                    log::debug!("release radar could not read an artist: {}", e.message);
                    radar.note(&id, None, now);
                }
            }
        }
        if offline {
            return true;
        }
    }
    false
}

impl App {
    pub(in crate::app) fn show_release_radar(self: &Rc<Self>, generation: u64) {
        let account = self.state.borrow().account;
        let load = self.rt.spawn_blocking(|| Radar::load(now()));
        self.spawn(load, move |app, radar| {
            {
                let state = app.state.borrow();
                if state.page_generation != generation || state.account != account {
                    return;
                }
            }
            let radar = radar.unwrap_or_default();
            if let Some(page) = radar.page() {
                app.show_or_empty(Some(page), empty());
            }
            app.read_radar(radar, account);
        });
    }

    /// Reads the artists due, one read at a time: a visit meanwhile shows
    /// what that read finds.
    fn read_radar(self: &Rc<Self>, mut radar: Radar, account: u64) {
        let now = now();
        let due = {
            let state = self.state.borrow();
            if state.radar_reading {
                return;
            }
            // Library's artists are the account's subscriptions.
            let library = state.page_cache.get(&Route::Library).map(|(page, _)| page);
            let subscribed = (library.into_iter())
                .flat_map(|page| page.sections.iter().flat_map(Section::cards))
                .filter(|card| card.kind == CardKind::Artist)
                .map(|card| card.id.as_str());
            radar.due(&Radar::artists(subscribed, state.history.heard()), now)
        };
        if due.is_empty() {
            return self.show_radar(radar, false, false);
        }
        self.state.borrow_mut().radar_reading = true;
        let api = self.api.clone();
        self.spawn(
            async move {
                let offline = read(api, &mut radar, due, now).await;
                radar.trim(now);
                // A `Result`, so a read that panics still clears the flag.
                api::Result::Ok((radar, offline))
            },
            move |app, result| {
                app.state.borrow_mut().radar_reading = false;
                if app.state.borrow().account != account {
                    return;
                }
                match result {
                    Ok((radar, offline)) => app.show_radar(radar, offline, true),
                    Err(e) => log::warn!("release radar failed: {e}"),
                }
            },
        );
    }

    /// Shows `radar` should Release Radar be open, saving it if `read`.
    fn show_radar(self: &Rc<Self>, radar: Radar, offline: bool, read: bool) {
        let page = radar.page();
        if read {
            self.rt.spawn_blocking(move || radar.save());
        }
        let (shown, loading) = {
            let state = self.state.borrow();
            let changed = page
                .as_ref()
                .is_none_or(|p| p.sections != state.page.sections);
            (
                state.route == Route::ReleaseRadar && changed,
                self.ui().get_page_loading(),
            )
        };
        if !shown {
            return;
        }
        if !loading {
            self.prepare_reshow();
        }
        if page.is_none() && offline {
            // A failure, so Try again shows.
            self.ui().set_page_loading(false);
            return self.show_error(tr!("Release Radar couldn't reach YouTube.").into());
        }
        self.show_or_empty(page, empty());
    }
}
