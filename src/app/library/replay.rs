//! Replay's page: what played most on this PC in a month, a year or ever,
//! read off the UI thread only as it opens. Its plays are saved a while
//! after the first since the last save, as the file runs to megabytes.

mod history_import;

use std::{rc::Rc, time::Duration};

use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, TimerMode, VecModel};

pub(in crate::app) use history_import::HistoryImportState;

use crate::app::{App, local_now, now_playing::lyric_card::Picture};
use crate::{
    Api as ApiGlobal, MilestoneTile, ReplayBar, ReplayCardWindow, ReplayDay, ReplayExtras,
    ReplayStory, RowItem, RowKind, StoryRow,
    api::{self, CardLayout, Header, Page, QueueMode, ReplayMonth, ReplayPeriod, Route, Section},
    i18n::{self, tr, trn},
    images,
    settings::{Milestones, Replay, Summary},
};

const SAVE_AFTER: Duration = Duration::from_secs(15 * 60);
/// Songs, artists and albums each.
const TOP: usize = 10;
/// Of each in the story.
const LISTED: usize = 5;
/// Top milestone songs shown as tiles.
const MILESTONE_SONGS: usize = 5;

struct ReplayData {
    periods: Vec<ReplayPeriod>,
    summary: Option<Summary>,
    year: Option<(i32, [u64; 12])>,
    days: Option<(ReplayMonth, Vec<u64>)>,
    clock: Option<[u64; 24]>,
    milestones: Milestones,
}

fn format_hour(hour: usize) -> String {
    format!("{hour:02}:00")
}

fn month_short_name(index: usize) -> &'static str {
    match index {
        0 => tr!("Jan"),
        1 => tr!("Feb"),
        2 => tr!("Mar"),
        3 => tr!("Apr"),
        4 => tr!("May"),
        5 => tr!("Jun"),
        6 => tr!("Jul"),
        7 => tr!("Aug"),
        8 => tr!("Sep"),
        9 => tr!("Oct"),
        10 => tr!("Nov"),
        _ => tr!("Dec"),
    }
}

/// Builds a Monday-first calendar grid padded to full 7-day rows, plus its peak day.
fn calendar_grid(
    month: ReplayMonth,
    minutes: &[u64],
) -> Option<(Vec<ReplayDay>, i32, String, u64)> {
    let m = time::Month::try_from(month.month).ok()?;
    let first = time::Date::from_calendar_date(month.year, m, 1).ok()?;
    let (best_idx, peak) = minutes
        .iter()
        .copied()
        .enumerate()
        .fold(
            (0, 0),
            |best, (i, mins)| if mins > best.1 { (i, mins) } else { best },
        );
    if peak == 0 {
        return None;
    }
    let blanks = usize::from(first.weekday().number_days_from_monday());
    let day_count = usize::from(m.length(month.year));
    let rows = (blanks + day_count).div_ceil(7);
    let mut cells = Vec::with_capacity(rows * 7);
    for slot in 0..rows * 7 {
        if slot < blanks || slot >= blanks + day_count {
            cells.push(ReplayDay {
                label: SharedString::new(),
                share: 0.0,
                active: false,
                blank: true,
            });
        } else {
            let day_idx = slot - blanks;
            let heard = minutes.get(day_idx).copied().unwrap_or(0);
            cells.push(ReplayDay {
                label: (day_idx + 1).to_string().into(),
                share: heard as f32 / peak as f32,
                active: heard > 0,
                blank: false,
            });
        }
    }
    let peak_day = time::Date::from_calendar_date(month.year, m, (best_idx + 1) as u8)
        .map(i18n::weekday_date)
        .unwrap_or_default();
    Some((cells, rows as i32, peak_day, peak))
}

fn month_bars(months: &[u64; 12]) -> Option<(Vec<ReplayBar>, String, u64)> {
    let (best_idx, peak) = best_month(months);
    if peak == 0 {
        return None;
    }
    let bars = months
        .iter()
        .enumerate()
        .map(|(i, &m)| ReplayBar {
            share: m as f32 / peak as f32,
            best: i == best_idx,
            label: month_short_name(i).into(),
        })
        .collect();
    Some((bars, month_name(best_idx as u8 + 1), peak))
}

fn clock_bars(hours: &[u64; 24]) -> Option<(Vec<ReplayBar>, String, u64)> {
    let (best_idx, peak) = hours
        .iter()
        .copied()
        .enumerate()
        .fold(
            (0, 0),
            |best, (i, mins)| if mins > best.1 { (i, mins) } else { best },
        );
    if peak == 0 {
        return None;
    }
    let bars = hours
        .iter()
        .enumerate()
        .map(|(i, &m)| ReplayBar {
            share: m as f32 / peak as f32,
            best: i == best_idx,
            label: SharedString::new(),
        })
        .collect();
    Some((bars, tr!("Most around {}", format_hour(best_idx)), peak))
}

fn milestone_tiles(milestones: &Milestones) -> Vec<MilestoneTile> {
    let mut tiles = Vec::new();
    if let Some(hours) = milestones.hours {
        tiles.push(MilestoneTile {
            value: trn!("{n} hour", "{n} hours", hours).into(),
            label: tr!("Listened").into(),
        });
    }
    if milestones.streak > 1 {
        tiles.push(MilestoneTile {
            value: trn!("{n} day", "{n} days", u64::from(milestones.streak)).into(),
            label: tr!("In a row so far").into(),
        });
    }
    if milestones.longest_streak > milestones.streak.max(1) {
        tiles.push(MilestoneTile {
            value: trn!("{n} day", "{n} days", u64::from(milestones.longest_streak)).into(),
            label: tr!("Your longest run").into(),
        });
    }
    for song in &milestones.songs {
        tiles.push(MilestoneTile {
            value: api::plays(u64::from(song.plays)).into(),
            label: song.track.title.as_str().into(),
        });
    }
    for top in &milestones.top_artists {
        tiles.push(MilestoneTile {
            value: top.artist.title.as_str().into(),
            label: tr!("Top artist of {}", top.year).into(),
        });
    }
    tiles
}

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
        let now_dt = local_now();
        let now = ReplayMonth {
            year: now_dt.year(),
            month: now_dt.month().into(),
        };
        let today = now_dt.date();
        let read = self.rt.spawn_blocking(move || {
            let replay = Replay::load().map_err(|e| e.to_string())?;
            let empty = replay.is_empty();
            let summary = (!empty).then(|| replay.summary(period, TOP));
            let year = match period {
                ReplayPeriod::Year(year) if !empty => Some((year, replay.minutes_by_month(year))),
                _ => None,
            };
            let days = match period {
                ReplayPeriod::Month(month) if !empty => {
                    let mins = replay.minutes_by_day(month);
                    mins.iter().any(|&m| m > 0).then_some((month, mins))
                }
                _ => None,
            };
            let clock = (!empty)
                .then(|| replay.minutes_by_hour(period))
                .filter(|h| h.iter().any(|&m| m > 0));
            let milestones = if empty {
                Milestones::default()
            } else {
                replay.milestones(today, MILESTONE_SONGS)
            };
            api::Result::Ok(ReplayData {
                periods: replay.periods(now),
                summary,
                year,
                days,
                clock,
                milestones,
            })
        });
        self.spawn(read, move |app, read| {
            if app.state.borrow().page_generation != generation {
                return;
            }
            let data = match read.map_err(|e| e.to_string()).flatten() {
                Ok(read) => read,
                Err(e) => {
                    log::warn!("could not read Replay: {e}");
                    app.ui().set_page_loading(false);
                    return app.show_error(tr!("Couldn't read Replay: {}", e).into());
                }
            };
            let empty = data.summary.is_none();
            let story =
                (data.year.zip(data.summary.as_ref())).map(|((year, months), summary)| Story {
                    year,
                    summary: summary.clone(),
                    months,
                });
            let mut state = app.state.borrow_mut();
            state.replay_periods = if empty { Vec::new() } else { data.periods };
            state.replay_story = story;
            drop(state);
            app.show_replay_periods(period);
            app.apply_replay_extras(
                empty,
                data.days,
                data.year.map(|(_, months)| months),
                data.clock,
                &data.milestones,
            );
            let shown = data
                .summary
                .map(|summary| page(period, now, summary))
                .unwrap_or_default();
            app.show_or_empty(Some(shown), "");
            app.rows().push(RowItem {
                kind: RowKind::ReplayStats,
                section: -1,
                ..Default::default()
            });
        });
    }

    fn apply_replay_extras(
        &self,
        empty: bool,
        days: Option<(ReplayMonth, Vec<u64>)>,
        months: Option<[u64; 12]>,
        clock: Option<[u64; 24]>,
        milestones: &Milestones,
    ) {
        let ui = self.ui();
        let extras = ui.global::<ReplayExtras>();
        extras.set_empty(empty);
        extras.set_empty_message(tr!("Play some music and your Replay builds here.").into());

        if let Some((cells, rows, peak, peak_mins)) =
            days.and_then(|(month, mins)| calendar_grid(month, &mins))
        {
            extras.set_has_calendar(true);
            extras.set_calendar_peak(peak.into());
            extras.set_calendar_peak_minutes(
                trn!("{n} minute listened", "{n} minutes listened", peak_mins).into(),
            );
            extras.set_days(ModelRc::new(VecModel::from(cells)));
            extras.set_calendar_rows(rows);
        } else {
            extras.set_has_calendar(false);
            extras.set_calendar_peak(SharedString::new());
            extras.set_calendar_peak_minutes(SharedString::new());
            extras.set_days(ModelRc::default());
            extras.set_calendar_rows(0);
        }

        if let Some((bars, peak, peak_mins)) = months.and_then(|m| month_bars(&m)) {
            extras.set_has_months(true);
            extras.set_months_peak(peak.into());
            extras.set_months_peak_minutes(
                trn!("{n} minute listened", "{n} minutes listened", peak_mins).into(),
            );
            extras.set_months(ModelRc::new(VecModel::from(bars)));
        } else {
            extras.set_has_months(false);
            extras.set_months_peak(SharedString::new());
            extras.set_months_peak_minutes(SharedString::new());
            extras.set_months(ModelRc::default());
        }

        if let Some((bars, peak, peak_mins)) = clock.and_then(|h| clock_bars(&h)) {
            extras.set_has_clock(true);
            extras.set_clock_peak(peak.into());
            extras.set_clock_peak_minutes(
                trn!("{n} minute listened", "{n} minutes listened", peak_mins).into(),
            );
            extras.set_clock_hours(ModelRc::new(VecModel::from(bars)));
        } else {
            extras.set_has_clock(false);
            extras.set_clock_peak(SharedString::new());
            extras.set_clock_peak_minutes(SharedString::new());
            extras.set_clock_hours(ModelRc::default());
        }

        let tiles = milestone_tiles(milestones);
        extras.set_milestones(ModelRc::new(VecModel::from(tiles)));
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

    #[test]
    fn builds_calendar_grid_clock_bars_and_milestone_tiles() {
        let nov = ReplayMonth {
            year: 2026,
            month: 11,
        };
        // 1 Nov 2026 is a Sunday -> 6 leading blanks, 30 days -> 36 cells -> 6 rows = 42 cells.
        let (cells, rows, peak_day, peak) = calendar_grid(nov, &[10, 0, 40]).unwrap();
        assert_eq!(rows, 6);
        assert_eq!(cells.len(), 42);
        assert!(cells[..6].iter().all(|c| c.blank));
        assert_eq!(cells[6].label, "1");
        assert!(cells[6].active);
        assert!((cells[6].share - 0.25).abs() < 1e-6);
        assert!(!cells[7].active);
        assert_eq!(cells[8].label, "3");
        assert!((cells[8].share - 1.0).abs() < 1e-6);
        assert_eq!(peak, 40);
        assert!(peak_day.contains("3 November"), "{peak_day}");

        let mut hours = [0; 24];
        hours[21] = 60;
        hours[8] = 30;
        let (bars, label, peak) = clock_bars(&hours).unwrap();
        assert_eq!(bars.len(), 24);
        assert!(bars[21].best && !bars[8].best);
        assert!((bars[8].share - 0.5).abs() < 1e-6);
        assert_eq!(peak, 60);
        assert_eq!(label, "Most around 21:00");

        let milestones = Milestones {
            hours: Some(50),
            streak: 4,
            longest_streak: 10,
            songs: vec![crate::settings::MilestoneSong {
                track: api::Track {
                    title: "Let It Happen".into(),
                    ..Default::default()
                },
                plays: 100,
            }],
            top_artists: vec![crate::settings::MilestoneYear {
                year: 2026,
                artist: api::Card::bare(api::CardKind::Artist, "UC1", "Tame Impala"),
            }],
        };
        let tiles = milestone_tiles(&milestones);
        assert_eq!(tiles.len(), 5);
        assert_eq!(tiles[0].value, "50 hours");
        assert_eq!(tiles[1].value, "4 days");
        assert_eq!(tiles[2].value, "10 days");
        assert_eq!(tiles[3].label, "Let It Happen");
        assert_eq!(tiles[4].value, "Tame Impala");
    }
}
