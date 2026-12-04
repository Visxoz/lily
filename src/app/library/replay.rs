//! Replay's page: what played most on this PC in a month, a year or ever,
//! read off the UI thread only as it opens. Its plays are saved a while
//! after the first since the last save, as the file runs to megabytes.

use std::{rc::Rc, time::Duration};

use slint::{ComponentHandle, ModelRc, SharedString, TimerMode, VecModel};

use crate::app::{App, local_now};
use crate::{
    Api as ApiGlobal,
    api::{self, CardLayout, Header, Page, QueueMode, ReplayMonth, ReplayPeriod, Section},
    settings::{Replay, Summary},
};

const SAVE_AFTER: Duration = Duration::from_secs(15 * 60);
/// Songs, artists and albums each.
const TOP: usize = 10;
const EMPTY: &str = "Play some music and your Replay builds here.";

pub(in crate::app) fn this_month() -> ReplayMonth {
    let now = local_now();
    ReplayMonth {
        year: now.year(),
        month: now.month().into(),
    }
}

/// As the period pills name it.
fn title(period: ReplayPeriod, now: ReplayMonth) -> String {
    match period {
        ReplayPeriod::Month(month) if month == now => "This month".to_owned(),
        ReplayPeriod::Year(year) if year == now.year => "This year".to_owned(),
        ReplayPeriod::AllTime => "All time".to_owned(),
        ReplayPeriod::Month(month) => {
            let name = time::Month::try_from(month.month)
                .map_or_else(|_| month.month.to_string(), |name| name.to_string());
            if month.year == now.year {
                name
            } else {
                format!("{name} {}", month.year)
            }
        }
        ReplayPeriod::Year(year) => year.to_string(),
    }
}

fn page(period: ReplayPeriod, now: ReplayMonth, summary: Summary) -> Page {
    let Summary {
        minutes,
        plays,
        songs,
        artists,
        albums,
        ..
    } = summary;
    let subtitle = match (plays, minutes) {
        (0, _) => "Nothing played yet".to_owned(),
        (_, 1) => "1 minute listened".to_owned(),
        _ => format!("{minutes} minutes listened"),
    };
    let cards = |title: &str, cards: Vec<api::Card>| {
        (!cards.is_empty()).then(|| Section::Cards {
            title: title.to_owned(),
            cards,
            layout: CardLayout::Carousel,
        })
    };
    let songs = (!songs.is_empty()).then(|| Section::Tracks {
        title: "Top songs".to_owned(),
        tracks: songs,
        mode: QueueMode::Section,
        numbered: false,
    });
    Page {
        header: Some(Header {
            label: "Replay".to_owned(),
            title: title(period, now),
            subtitle,
            meta: if plays == 0 {
                String::new()
            } else {
                api::plays(plays)
            },
            ..Default::default()
        }),
        sections: [
            songs,
            cards("Top artists", artists),
            cards("Top albums", albums),
        ]
        .into_iter()
        .flatten()
        .collect(),
        ..Default::default()
    }
}

impl App {
    pub(in crate::app) fn show_replay(self: &Rc<Self>, period: ReplayPeriod, generation: u64) {
        let plays = self.state.borrow().replay.clone();
        let now = this_month();
        let read = self.rt.spawn_blocking(move || {
            let replay = Replay::load(&plays).map_err(|e| e.to_string())?;
            let summary = (!replay.is_empty()).then(|| replay.summary(period, TOP));
            api::Result::Ok((replay.periods(now), summary))
        });
        self.spawn(read, move |app, read| {
            if app.state.borrow().page_generation != generation {
                return;
            }
            let (periods, summary) = match read.map_err(|e| e.to_string()).flatten() {
                Ok(read) => read,
                Err(e) => {
                    log::warn!("could not read Replay: {e}");
                    app.ui().set_page_loading(false);
                    return app.show_error(format!("Couldn't read Replay: {e}").into());
                }
            };
            let empty = summary.is_none();
            app.state.borrow_mut().replay_periods = if empty { Vec::new() } else { periods };
            app.show_replay_periods(period);
            app.show_or_empty(summary.map(|summary| page(period, now, summary)), EMPTY);
        });
    }

    /// The periods as pills, as last read, `shown` picked; none until read.
    pub(in crate::app) fn show_replay_periods(&self, shown: ReplayPeriod) {
        let now = this_month();
        let state = self.state.borrow();
        let periods = &state.replay_periods;
        let labels: Vec<SharedString> = periods.iter().map(|&p| title(p, now).into()).collect();
        let picked = periods.iter().position(|&p| p == shown);
        let ui = self.ui();
        let global = ui.global::<ApiGlobal>();
        global.set_page_filters(ModelRc::new(VecModel::from(labels)));
        global.set_page_filter(picked.map_or(-1, |i| i as i32));
    }

    /// Arms the save, unless one is waiting, which takes these plays too.
    pub(in crate::app) fn save_replay_soon(self: &Rc<Self>) {
        if self.replay_timer.running() {
            return;
        }
        let weak = Rc::downgrade(self);
        self.replay_timer
            .start(TimerMode::SingleShot, SAVE_AFTER, move || {
                if let Some(app) = weak.upgrade() {
                    app.save_replay();
                }
            });
    }

    fn save_replay(self: &Rc<Self>) {
        let plays = std::mem::take(&mut self.state.borrow_mut().replay);
        if plays.is_empty() {
            return;
        }
        let save = self
            .rt
            .spawn_blocking(move || Replay::save(&plays).map_err(|e| (e, plays)));
        self.spawn(save, |app, saved| {
            if let Ok(Err((e, plays))) = saved {
                log::warn!("could not save Replay: {e}");
                app.state.borrow_mut().replay.absorb(plays);
                app.save_replay_soon();
            }
        });
    }

    /// On exit, on the UI thread, after any save still running.
    pub(in crate::app) fn save_replay_now(&self) {
        let plays = std::mem::take(&mut self.state.borrow_mut().replay);
        if !plays.is_empty()
            && let Err(e) = Replay::save(&plays)
        {
            log::warn!("could not save Replay: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_periods_from_this_month() {
        let now = ReplayMonth {
            year: 2026,
            month: 11,
        };
        let month = |year, month| ReplayPeriod::Month(ReplayMonth { year, month });
        assert_eq!(title(month(2026, 11), now), "This month");
        assert_eq!(title(ReplayPeriod::Year(2026), now), "This year");
        assert_eq!(title(month(2026, 10), now), "October");
        assert_eq!(title(month(2025, 10), now), "October 2025");
        assert_eq!(title(ReplayPeriod::Year(2025), now), "2025");
        assert_eq!(title(ReplayPeriod::AllTime, now), "All time");
    }
}
