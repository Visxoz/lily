//! Replay's page: what played most on this PC in a month, a year or ever,
//! read off the UI thread only as it opens. Its plays are saved a while
//! after the first since the last save, as the file runs to megabytes.

use std::{rc::Rc, time::Duration};

use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, TimerMode, VecModel};

use crate::app::{App, local_now, now_playing::lyric_card::Picture};
use crate::{
    Api as ApiGlobal, ReplayCardWindow, ReplayStory, StoryRow,
    api::{self, CardLayout, Header, Page, QueueMode, ReplayMonth, ReplayPeriod, Route, Section},
    i18n::{self, tr, trn},
    images,
    settings::{Replay, Summary},
};

const SAVE_AFTER: Duration = Duration::from_secs(15 * 60);
/// Songs, artists and albums each.
const TOP: usize = 10;
/// Of each in the story.
const LISTED: usize = 5;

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
        ReplayPeriod::Month(month) if month == now => tr!("This month").to_owned(),
        ReplayPeriod::Year(year) if year == now.year => tr!("This year").to_owned(),
        ReplayPeriod::AllTime => tr!("All time").to_owned(),
        ReplayPeriod::Month(month) => {
            let name = month_name(month.month);
            if month.year == now.year {
                name
            } else {
                tr!("{0} {1}", name, month.year)
            }
        }
        ReplayPeriod::Year(year) => year.to_string(),
    }
}

/// A year as Replay last showed it, told a page at a time.
pub(in crate::app) struct Story {
    year: i32,
    summary: Summary,
    /// Minutes heard each month, January first.
    months: [u64; 12],
}

/// The story's pages, each only with something to show.
fn story_pages(summary: &Summary, months: &[u64; 12]) -> Vec<&'static str> {
    [
        ("minutes", summary.minutes > 0),
        ("top-song", !summary.songs.is_empty()),
        ("songs", summary.songs.len() > 1),
        ("artist", !summary.artists.is_empty()),
        ("artists", summary.artists.len() > 1),
        ("albums", !summary.albums.is_empty()),
        ("month", months.iter().any(|&m| m > 0)),
        ("summary", true),
    ]
    .into_iter()
    .filter_map(|(page, shown)| shown.then_some(page))
    .collect()
}

/// The month heard most, the earliest of a tie, and its minutes.
fn best_month(months: &[u64; 12]) -> (usize, u64) {
    (months.iter().copied().enumerate()).fold(
        (0, 0),
        |best, (i, m)| if m > best.1 { (i, m) } else { best },
    )
}

fn month_name(month: u8) -> String {
    time::Month::try_from(month).map_or_else(|_| month.to_string(), |m| i18n::month(m).to_owned())
}

/// Puts `art` in row `i` while it still shows `title`, as a story
/// reopened may have been read afresh.
fn set_art(rows: &ModelRc<StoryRow>, i: usize, title: &str, art: Image) {
    if let Some(mut row) = rows.row_data(i).filter(|row| row.title == title) {
        row.art = art;
        rows.set_row_data(i, row);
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
    let subtitle = match plays {
        0 => tr!("Nothing played yet").to_owned(),
        _ => trn!("{n} minute listened", "{n} minutes listened", minutes),
    };
    let cards = |title: &str, cards: Vec<api::Card>| {
        (!cards.is_empty()).then(|| Section::Cards {
            title: title.to_owned(),
            cards,
            layout: CardLayout::Carousel,
        })
    };
    let songs = (!songs.is_empty()).then(|| Section::Tracks {
        title: tr!("Top songs").to_owned(),
        tracks: songs,
        mode: QueueMode::Section,
        numbered: false,
    });
    Page {
        header: Some(Header {
            label: tr!("Replay").to_owned(),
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
            cards(tr!("Top artists"), artists),
            cards(tr!("Top albums"), albums),
        ]
        .into_iter()
        .flatten()
        .collect(),
        ..Default::default()
    }
}

impl App {
    pub(in crate::app) fn show_replay(self: &Rc<Self>, period: ReplayPeriod, generation: u64) {
        // Handed over rather than copied, so a save due meanwhile can't count them twice.
        Replay::hand_over(std::mem::take(&mut self.state.borrow_mut().replay));
        let now = this_month();
        let read = self.rt.spawn_blocking(move || {
            let replay = Replay::load().map_err(|e| e.to_string())?;
            let summary = (!replay.is_empty()).then(|| replay.summary(period, TOP));
            let year = match period {
                ReplayPeriod::Year(year) => Some((year, replay.minutes_by_month(year))),
                _ => None,
            };
            api::Result::Ok((replay.periods(now), summary, year))
        });
        self.spawn(read, move |app, read| {
            if app.state.borrow().page_generation != generation {
                return;
            }
            let (periods, summary, year) = match read.map_err(|e| e.to_string()).flatten() {
                Ok(read) => read,
                Err(e) => {
                    log::warn!("could not read Replay: {e}");
                    app.ui().set_page_loading(false);
                    return app.show_error(tr!("Couldn't read Replay: {}", e).into());
                }
            };
            let empty = summary.is_none();
            let story = (year.zip(summary.as_ref())).map(|((year, months), summary)| Story {
                year,
                summary: summary.clone(),
                months,
            });
            let mut state = app.state.borrow_mut();
            state.replay_periods = if empty { Vec::new() } else { periods };
            state.replay_story = story;
            drop(state);
            app.show_replay_periods(period);
            app.show_or_empty(
                summary.map(|summary| page(period, now, summary)),
                tr!("Play some music and your Replay builds here."),
            );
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

    /// Tells the year shown, its artwork loading behind.
    pub(in crate::app) fn open_replay_story(self: &Rc<Self>) {
        let state = self.state.borrow();
        let Some(Story {
            year,
            summary,
            months,
        }) = &state.replay_story
        else {
            return;
        };
        let year = *year;
        let rows = |rows: Vec<(&str, String)>| {
            let rows: Vec<StoryRow> = (rows.into_iter())
                .take(LISTED)
                .map(|(title, subtitle)| StoryRow {
                    title: title.into(),
                    subtitle: subtitle.into(),
                    art: Image::default(),
                })
                .collect();
            ModelRc::new(VecModel::from(rows))
        };
        let cards = |cards: &[api::Card]| {
            rows(
                (cards.iter())
                    .map(|card| (card.title.as_str(), card.subtitle.clone()))
                    .collect(),
            )
        };
        let (best, best_minutes) = best_month(months);
        let shares: Vec<f32> = (months.iter())
            .map(|&m| m as f32 / best_minutes.max(1) as f32)
            .collect();
        let pages: Vec<SharedString> = (story_pages(summary, months).into_iter())
            .map(Into::into)
            .collect();
        let ui = self.ui();
        let story = ui.global::<ReplayStory>();
        story.set_year(year);
        story.set_pages(ModelRc::new(VecModel::from(pages)));
        story.set_minutes(i32::try_from(summary.minutes).unwrap_or(i32::MAX));
        story.set_plays(api::plays(summary.plays).into());
        story.set_top_plays(api::plays(summary.top_song_plays.into()).into());
        story.set_songs(rows(
            (summary.songs.iter())
                .map(|t| (t.title.as_str(), t.artist_names()))
                .collect(),
        ));
        story.set_artists(cards(&summary.artists));
        story.set_albums(cards(&summary.albums));
        story.set_months(ModelRc::new(VecModel::from(shares)));
        story.set_best_month(best as i32);
        story.set_best_name(month_name(best as u8 + 1).into());
        story.set_best_minutes(trn!("{n} minute", "{n} minutes", best_minutes).into());
        story.set_cover(Image::default());
        story.set_backdrop(Image::default());
        story.set_open(true);

        let songs: Vec<_> = (summary.songs.iter().take(LISTED))
            .map(|t| (t.title.clone(), t.thumb.clone()))
            .collect();
        let albums: Vec<_> = (summary.albums.iter().take(LISTED))
            .map(|card| (card.title.clone(), card.thumb.clone()))
            .collect();
        drop(state);
        if let Some(url) = songs.first().and_then(|(_, url)| url.clone()) {
            self.load_story_art(year, Some(url.clone()), images::HEADER, |story, cover| {
                story.set_cover(cover);
            });
            self.load_story_art(year, Some(url.clone()), images::PLAYER, move |story, _| {
                let backdrop = images::backdrop(&url, images::PLAYER);
                story.set_backdrop(backdrop.unwrap_or_default());
            });
        }
        for (i, (title, url)) in songs.into_iter().enumerate() {
            self.load_story_art(year, url, images::ROW, move |story, art| {
                set_art(&story.get_songs(), i, &title, art);
            });
        }
        for (i, (title, url)) in albums.into_iter().enumerate() {
            self.load_story_art(year, url, images::CARD, move |story, art| {
                set_art(&story.get_albums(), i, &title, art);
            });
        }
    }

    /// Loads `url` at `edge` for `apply` while the story of `year` is open.
    fn load_story_art(
        self: &Rc<Self>,
        year: i32,
        url: Option<String>,
        edge: u32,
        apply: impl FnOnce(&ReplayStory<'_>, Image) + 'static,
    ) {
        let open = move |app: &Rc<Self>| {
            let ui = app.ui();
            let story = ui.global::<ReplayStory>();
            story.get_open() && story.get_year() == year
        };
        self.load_image_while(url, edge, open, move |app, image| {
            if open(app) {
                apply(&app.ui().global::<ReplayStory>(), image);
            }
        });
    }

    pub(in crate::app) fn save_replay_card(self: &Rc<Self>) {
        let year = self.ui().global::<ReplayStory>().get_year();
        self.save_card(format!("{}.png", tr!("Replay {}", year)), Self::replay_card);
    }

    pub(in crate::app) fn copy_replay_card(self: &Rc<Self>) {
        self.copy_card(self.replay_card());
    }

    fn replay_card(self: &Rc<Self>) -> Option<Picture> {
        let ui = self.ui();
        let story = ui.global::<ReplayStory>();
        // Gone while the save dialog was open.
        if !story.get_open() {
            return None;
        }
        self.draw_card(ReplayCardWindow::new(), |card| {
            card.set_year(story.get_year());
            card.set_minutes(story.get_minutes());
            card.set_plays(story.get_plays());
            card.set_song(story.get_songs().row_data(0).unwrap_or_default());
            card.set_cover(story.get_cover());
            let artist = story.get_artists().row_data(0);
            card.set_artist(artist.map(|a| a.title).unwrap_or_default());
            card.set_backdrop(story.get_backdrop());
        })
    }

    /// Lets go of the story's lists and artwork once it has gone.
    pub(in crate::app) fn replay_story_closed(&self) {
        let ui = self.ui();
        let story = ui.global::<ReplayStory>();
        story.set_pages(ModelRc::default());
        story.set_songs(ModelRc::default());
        story.set_artists(ModelRc::default());
        story.set_albums(ModelRc::default());
        story.set_months(ModelRc::default());
        story.set_cover(Image::default());
        story.set_backdrop(Image::default());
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

    /// Handed over here, so Replay opened while it writes still counts them.
    fn save_replay(self: &Rc<Self>) {
        Replay::hand_over(std::mem::take(&mut self.state.borrow_mut().replay));
        let save = self.rt.spawn_blocking(Replay::save);
        self.spawn(save, |app, saved| {
            if let Ok(Err(e)) = saved {
                log::warn!("could not save Replay: {e}");
                // Kept for the next try.
                app.save_replay_soon();
            }
        });
    }

    /// Forgets every play, those still to be saved too, then shows Replay
    /// afresh should it still be open.
    pub(in crate::app) fn clear_replay(self: &Rc<Self>) {
        self.replay_timer.stop();
        let mut state = self.state.borrow_mut();
        state.replay = Default::default();
        state.replay_periods.clear();
        state.replay_story = None;
        state.playback.listening.forget_replay();
        drop(state);
        let clear = self.rt.spawn_blocking(Replay::clear);
        self.spawn(clear, |app, cleared| {
            if let Ok(Err(e)) = &cleared {
                log::warn!("could not clear Replay: {e}");
            }
            if !matches!(cleared, Ok(Ok(()))) {
                app.toast(tr!("Couldn't clear Replay"));
            }
            let route = app.state.borrow().route.clone();
            if matches!(route, Route::Replay(_)) {
                app.navigate(route, false);
            }
        });
    }

    /// Saves what waits as the window goes away, so a crash or kill while
    /// away loses none.
    pub(in crate::app) fn save_replay_on_hide(self: &Rc<Self>) {
        if self.replay_timer.running() {
            self.replay_timer.stop();
            self.save_replay();
        }
    }

    /// On exit, on the UI thread, after any save still running.
    pub(in crate::app) fn save_replay_now(&self) {
        Replay::hand_over(std::mem::take(&mut self.state.borrow_mut().replay));
        if let Err(e) = Replay::save() {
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

    #[test]
    fn story_tells_only_what_there_is() {
        let card = |id: &str| api::Card::bare(api::CardKind::Artist, id, id);
        let song = |id: &str| api::Track {
            id: id.into(),
            ..Default::default()
        };
        let mut summary = Summary {
            minutes: 3,
            plays: 1,
            songs: vec![song("a")],
            top_song_plays: 1,
            ..Default::default()
        };
        let mut months = [0; 12];
        months[4] = 3;
        assert_eq!(
            story_pages(&summary, &months),
            ["minutes", "top-song", "month", "summary"]
        );
        summary.songs.push(song("b"));
        summary.artists = vec![card("x"), card("y")];
        summary.albums = vec![card("z")];
        assert_eq!(
            story_pages(&summary, &months),
            [
                "minutes", "top-song", "songs", "artist", "artists", "albums", "month", "summary"
            ]
        );
        assert_eq!(story_pages(&Summary::default(), &[0; 12]), ["summary"]);
    }

    #[test]
    fn best_month_is_the_earliest_of_a_tie() {
        let mut months = [0; 12];
        assert_eq!(best_month(&months), (0, 0));
        months[2] = 40;
        months[7] = 40;
        months[9] = 12;
        assert_eq!(best_month(&months), (2, 40));
        assert_eq!(month_name(3), "March");
    }
}
