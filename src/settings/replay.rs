//! Replay: what played most each month, from this PC's own plays, so it
//! works offline and signed out. Only the plays since the last save are held
//! in memory; the file is read as Replay opens and as those are saved.

use std::{
    cmp::Reverse,
    collections::HashMap,
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
    time::Duration,
};

use serde::{Deserialize, Serialize};

use super::{data_dir, write_atomic};
use crate::api::{self, ArtistRef, Card, CardKind, ReplayMonth, ReplayPeriod, Track};

const MONTHS_KEPT: usize = 36;
const SONGS_PER_MONTH: usize = 300;
/// Earlier months offered beside this one, its year and all time.
const MONTHS_OFFERED: usize = 11;
/// Far past what the limits above let it grow to.
const MOST_BYTES: u64 = 32 << 20;

/// Saves, and reads that merge plays in, go one at a time.
static FILE: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Tally {
    plays: u32,
    ms: u64,
}

impl Tally {
    fn add(&mut self, other: Self) {
        self.plays = self.plays.saturating_add(other.plays);
        self.ms = self.ms.saturating_add(other.ms);
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct MonthPlays {
    month: ReplayMonth,
    songs: HashMap<String, Tally>,
    /// Songs since dropped included.
    total: Tally,
}

/// Each month's plays of each song, newest month first, and those songs.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Replay {
    months: Vec<MonthPlays>,
    tracks: HashMap<String, Track>,
}

/// Plays since the last save, held on the UI thread.
#[derive(Debug, Clone, Default)]
pub struct Plays {
    heard: HashMap<ReplayMonth, HashMap<String, Tally>>,
    tracks: HashMap<String, Track>,
}

/// Most played first, ties going to the longer heard.
#[derive(Debug, Clone, Default)]
pub struct Summary {
    pub minutes: u64,
    pub plays: u64,
    pub songs: Vec<Track>,
    /// Plays of the first of `songs`.
    pub top_song_plays: u32,
    /// Without art, as none is kept for artists.
    pub artists: Vec<Card>,
    pub albums: Vec<Card>,
}

fn path() -> PathBuf {
    data_dir().join("replay.json")
}

fn millis(heard: Duration) -> u64 {
    u64::try_from(heard.as_millis()).unwrap_or(u64::MAX)
}

/// Rounded, and never none once anything was heard.
fn minutes(ms: u64) -> u64 {
    if ms == 0 {
        0
    } else {
        (ms.saturating_add(30_000) / 60_000).max(1)
    }
}

impl Plays {
    pub fn is_empty(&self) -> bool {
        self.heard.is_empty()
    }

    /// A play once it counts, with what was heard of it by then.
    pub fn count(&mut self, track: &Track, month: ReplayMonth, heard: Duration) {
        let tally = Tally {
            plays: 1,
            ms: millis(heard),
        };
        self.add(&track.id, month, tally);
        self.tracks.insert(track.id.clone(), track.clone());
    }

    /// Time heard of a play already counted.
    pub fn heard(&mut self, id: &str, month: ReplayMonth, heard: Duration) {
        let tally = Tally {
            plays: 0,
            ms: millis(heard),
        };
        self.add(id, month, tally);
    }

    fn add(&mut self, id: &str, month: ReplayMonth, tally: Tally) {
        let songs = self.heard.entry(month).or_default();
        match songs.get_mut(id) {
            Some(kept) => kept.add(tally),
            None => {
                songs.insert(id.to_owned(), tally);
            }
        }
    }

    /// Plays a save failed to keep, which came before these.
    pub fn absorb(&mut self, earlier: Self) {
        for (month, songs) in earlier.heard {
            for (id, tally) in songs {
                self.add(&id, month, tally);
            }
        }
        for (id, track) in earlier.tracks {
            self.tracks.entry(id).or_insert(track);
        }
    }
}

impl Replay {
    /// As saved, with `plays` merged in.
    pub fn load(plays: &Plays) -> io::Result<Self> {
        merged(&path(), plays, false)
    }

    /// Merges `plays` into the file; an error leaves the file as it was.
    pub fn save(plays: &Plays) -> io::Result<()> {
        merged(&path(), plays, true).map(drop)
    }

    pub fn is_empty(&self) -> bool {
        self.months.is_empty()
    }

    /// The oldest month first, as a newer one could push it out.
    fn merge(&mut self, plays: &Plays) {
        let mut months: Vec<_> = plays.heard.iter().collect();
        months.sort_unstable_by_key(|(month, _)| **month);
        for (&month, songs) in months {
            for (id, &tally) in songs {
                self.add(id, plays.tracks.get(id), month, tally);
            }
        }
    }

    /// Time alone joins only a month and song already held.
    fn add(&mut self, id: &str, track: Option<&Track>, month: ReplayMonth, tally: Tally) {
        if tally == Tally::default() {
            return;
        }
        let at = match self.months.iter().position(|m| m.month == month) {
            Some(at) => at,
            None if tally.plays > 0 => {
                // A clock set back can bring an earlier month.
                let at =
                    (self.months.iter().position(|m| m.month < month)).unwrap_or(self.months.len());
                self.months.insert(
                    at,
                    MonthPlays {
                        month,
                        songs: HashMap::new(),
                        total: Tally::default(),
                    },
                );
                at
            }
            None => return,
        };
        let entry = &mut self.months[at];
        entry.total.add(tally);
        let mut dropped = None;
        match entry.songs.get_mut(id) {
            Some(kept) => kept.add(tally),
            // A dropped song's time counts in the total alone.
            None if tally.plays == 0 => return,
            None => {
                entry.songs.insert(id.to_owned(), tally);
                // Sparing the new song, or a full month would take none.
                if entry.songs.len() > SONGS_PER_MONTH {
                    dropped = (entry.songs.iter())
                        .filter(|(kept, _)| kept.as_str() != id)
                        .min_by_key(|(kept, tally)| (**tally, Reverse(*kept)))
                        .map(|(kept, _)| kept.clone());
                    if let Some(least) = &dropped {
                        entry.songs.remove(least);
                    }
                }
            }
        }
        if let Some(track) = track {
            self.tracks.insert(id.to_owned(), track.clone());
        }
        if let Some(least) = dropped {
            self.forget_unheld(&least);
        }
        if self.months.len() > MONTHS_KEPT
            && let Some(oldest) = self.months.pop()
        {
            for id in oldest.songs.keys() {
                self.forget_unheld(id);
            }
        }
    }

    fn forget_unheld(&mut self, id: &str) {
        if !self.months.iter().any(|m| m.songs.contains_key(id)) {
            self.tracks.remove(id);
        }
    }

    /// This month, its year and all time, then earlier months and years
    /// with plays, newest first.
    pub fn periods(&self, now: ReplayMonth) -> Vec<ReplayPeriod> {
        let mut earlier: Vec<ReplayMonth> = (self.months.iter().map(|m| m.month))
            .filter(|&m| m != now)
            .collect();
        earlier.sort_unstable_by(|a, b| b.cmp(a));
        let mut years: Vec<i32> = (earlier.iter().map(|m| m.year))
            .filter(|&y| y != now.year)
            .collect();
        years.dedup();
        let current = [
            ReplayPeriod::Month(now),
            ReplayPeriod::Year(now.year),
            ReplayPeriod::AllTime,
        ];
        let earlier = earlier.into_iter().take(MONTHS_OFFERED);
        (current.into_iter())
            .chain(earlier.map(ReplayPeriod::Month))
            .chain(years.into_iter().map(ReplayPeriod::Year))
            .collect()
    }

    /// Each list holds `top` at most.
    pub fn summary(&self, period: ReplayPeriod, top: usize) -> Summary {
        let mut songs: HashMap<&str, Tally> = HashMap::new();
        let mut total = Tally::default();
        for month in self.months.iter().filter(|m| period.contains(m.month)) {
            total.add(month.total);
            for (id, tally) in &month.songs {
                songs.entry(id).or_default().add(*tally);
            }
        }
        let mut heard = Vec::new();
        // By name, as some rows lack an ID, taking any song's ID.
        let mut artists: HashMap<String, (&ArtistRef, Tally)> = HashMap::new();
        let mut albums: HashMap<&str, (&Track, Tally)> = HashMap::new();
        for (id, tally) in songs {
            let Some(track) = self.tracks.get(id) else {
                continue;
            };
            heard.push((track, tally));
            for artist in &track.artists {
                let (kept, sum) = (artists.entry(artist.name.to_lowercase()))
                    .or_insert((artist, Tally::default()));
                sum.add(tally);
                if kept.id.is_none() {
                    *kept = artist;
                }
            }
            if let Some(album) = track.album_id() {
                let (_, sum) = albums.entry(album).or_insert((track, Tally::default()));
                sum.add(tally);
            }
        }
        let songs = ranked(heard, top, |t| (&t.title, &t.id));
        let artists = (artists.into_values())
            .filter(|(artist, _)| artist.id.is_some())
            .collect();
        let artists = ranked(artists, top, |a| (&a.name, a.id.as_deref().unwrap_or("")));
        let albums = ranked(albums.into_values().collect(), top, |t| {
            (t.album_name(), t.album_id().unwrap_or(""))
        });
        Summary {
            minutes: minutes(total.ms),
            plays: total.plays.into(),
            top_song_plays: songs.first().map_or(0, |(_, tally)| tally.plays),
            songs: songs.into_iter().map(|(t, _)| t.clone()).collect(),
            artists: (artists.into_iter())
                .map(|(artist, tally)| Card {
                    subtitle: api::plays(tally.plays.into()),
                    ..Card::bare(
                        CardKind::Artist,
                        artist.id.clone().unwrap_or_default(),
                        &artist.name,
                    )
                })
                .collect(),
            albums: (albums.into_iter())
                .map(|(track, tally)| Card {
                    subtitle: api::plays(tally.plays.into()),
                    thumb: (track.thumb.as_deref())
                        .map(|url| api::resize_thumb(url, api::CARD_THUMB)),
                    ..Card::bare(
                        CardKind::Album,
                        track.album_id().unwrap_or_default(),
                        track.album_name(),
                    )
                })
                .collect(),
        }
    }

    /// Twelve, January first, with the time of songs since dropped.
    pub fn minutes_by_month(&self, year: i32) -> [u64; 12] {
        let mut ms = [0; 12];
        for month in self.months.iter().filter(|m| m.month.year == year) {
            // A file can hold a thirteenth.
            if let Some(kept) = ms.get_mut(usize::from(month.month.month).wrapping_sub(1)) {
                *kept += month.total.ms;
            }
        }
        ms.map(minutes)
    }
}

/// The `top` most played, ties by the longer heard, then by name and ID, so
/// the order holds between opens.
fn ranked<'a, T: ?Sized>(
    mut items: Vec<(&'a T, Tally)>,
    top: usize,
    name: impl Fn(&'a T) -> (&'a str, &'a str),
) -> Vec<(&'a T, Tally)> {
    items.sort_unstable_by(|(a, x), (b, y)| y.cmp(x).then_with(|| name(*a).cmp(&name(*b))));
    items.truncate(top);
    items
}

/// The file at `path` with `plays` merged in, written back if `save`.
fn merged(path: &Path, plays: &Plays, save: bool) -> io::Result<Replay> {
    let _held = FILE.lock().unwrap_or_else(PoisonError::into_inner);
    let mut replay = read(path)?;
    replay.merge(plays);
    if save && !plays.is_empty() {
        let json = serde_json::to_vec(&replay).map_err(io::Error::other)?;
        write_atomic(path, &json)?;
    }
    Ok(replay)
}

/// Empty without a file; one that won't read is set aside rather than saved
/// over, as it may hold years of plays.
fn read(path: &Path) -> io::Result<Replay> {
    let mut json = Vec::new();
    match File::open(path) {
        Ok(file) => file.take(MOST_BYTES + 1).read_to_end(&mut json).map(drop)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Replay::default()),
        Err(e) => return Err(e),
    }
    let replay = (json.len() as u64 <= MOST_BYTES)
        .then(|| serde_json::from_slice(&json).ok())
        .flatten();
    if let Some(replay) = replay {
        return Ok(replay);
    }
    log::warn!("Replay's file wouldn't read, so it was set aside");
    std::fs::rename(path, path.with_extension("unreadable.json"))?;
    Ok(Replay::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOVEMBER: ReplayMonth = ReplayMonth {
        year: 2026,
        month: 11,
    };

    fn month(year: i32, month: u8) -> ReplayMonth {
        ReplayMonth { year, month }
    }

    fn song(id: &str, artists: &[(Option<&str>, &str)], album: Option<&str>) -> Track {
        Track {
            id: id.into(),
            title: format!("Song {id}"),
            artists: (artists.iter())
                .map(|&(id, name)| ArtistRef {
                    id: id.map(Into::into),
                    name: name.into(),
                })
                .collect(),
            album: album.map(|a| (a.into(), format!("Album {a}"))),
            thumb: Some(format!("https://i.ytimg.com/{id}.jpg")),
            ..Default::default()
        }
    }

    fn play(replay: &mut Replay, track: &Track, times: u32, secs: u64, at: ReplayMonth) {
        for _ in 0..times {
            let tally = Tally {
                plays: 1,
                ms: secs * 1000,
            };
            replay.add(&track.id, Some(track), at, tally);
        }
    }

    fn time(replay: &mut Replay, id: &str, secs: u64, at: ReplayMonth) {
        let tally = Tally {
            plays: 0,
            ms: secs * 1000,
        };
        replay.add(id, None, at, tally);
    }

    fn ids(tracks: &[Track]) -> Vec<&str> {
        tracks.iter().map(|t| t.id.as_str()).collect()
    }

    #[test]
    fn ranks_by_plays_then_time() {
        let mut replay = Replay::default();
        play(&mut replay, &song("a", &[], None), 3, 60, NOVEMBER);
        play(&mut replay, &song("b", &[], None), 3, 100, NOVEMBER);
        play(&mut replay, &song("c", &[], None), 1, 600, NOVEMBER);
        play(&mut replay, &song("d", &[], None), 3, 100, NOVEMBER);
        let summary = replay.summary(ReplayPeriod::AllTime, 3);
        assert_eq!(ids(&summary.songs), ["b", "d", "a"], "by time, then name");
        assert_eq!(summary.plays, 10);
        assert_eq!(summary.minutes, (180 + 300 + 600 + 300) / 60);
        assert_eq!(summary.top_song_plays, 3);
    }

    #[test]
    fn time_alone_joins_a_play_already_counted() {
        let mut replay = Replay::default();
        time(&mut replay, "a", 30, NOVEMBER);
        assert!(replay.is_empty());
        play(&mut replay, &song("a", &[], None), 1, 20, NOVEMBER);
        let minutes = |r: &Replay| r.summary(ReplayPeriod::AllTime, 5).minutes;
        assert_eq!(minutes(&replay), 1, "never none once anything was heard");
        time(&mut replay, "a", 70, NOVEMBER);
        assert_eq!(minutes(&replay), 2, "90 s to the nearest minute");
        assert_eq!(replay.summary(ReplayPeriod::AllTime, 5).plays, 1);
    }

    #[test]
    fn periods_go_by_the_calendar_month_and_year() {
        let mut replay = Replay::default();
        play(&mut replay, &song("a", &[], None), 1, 0, NOVEMBER);
        play(&mut replay, &song("b", &[], None), 1, 0, month(2026, 10));
        play(&mut replay, &song("c", &[], None), 1, 0, month(2025, 12));
        let top = |period| replay.summary(period, 5).songs;
        assert_eq!(ids(&top(ReplayPeriod::Month(NOVEMBER))), ["a"]);
        assert_eq!(ids(&top(ReplayPeriod::Year(2026))), ["a", "b"]);
        assert_eq!(replay.summary(ReplayPeriod::AllTime, 5).plays, 3);
        assert_eq!(
            replay.periods(NOVEMBER),
            [
                ReplayPeriod::Month(NOVEMBER),
                ReplayPeriod::Year(2026),
                ReplayPeriod::AllTime,
                ReplayPeriod::Month(month(2026, 10)),
                ReplayPeriod::Month(month(2025, 12)),
                ReplayPeriod::Year(2025),
            ]
        );
        assert_eq!(
            replay.periods(month(2027, 1))[..4],
            [
                ReplayPeriod::Month(month(2027, 1)),
                ReplayPeriod::Year(2027),
                ReplayPeriod::AllTime,
                ReplayPeriod::Month(NOVEMBER),
            ],
            "an empty month still leads"
        );
    }

    #[test]
    fn minutes_by_month_keep_to_the_year_and_dropped_songs_time() {
        let mut replay = Replay::default();
        play(&mut replay, &song("a", &[], None), 1, 600, month(2026, 3));
        play(&mut replay, &song("b", &[], None), 2, 50, NOVEMBER);
        play(&mut replay, &song("c", &[], None), 1, 6000, month(2025, 3));
        // Time alone for a song the month doesn't hold, as once dropped.
        time(&mut replay, "d", 60, month(2026, 3));
        let mut expected = [0; 12];
        expected[2] = 11;
        expected[10] = 2;
        assert_eq!(replay.minutes_by_month(2026), expected);
        assert_eq!(replay.minutes_by_month(2024), [0; 12]);
        let march = replay.summary(ReplayPeriod::Month(month(2026, 3)), 5);
        assert_eq!(ids(&march.songs), ["a"], "d isn't held");

        let json = r#"{"months":[{"month":{"year":2026,"month":13},"songs":{},"total":{"plays":1,"ms":600000}}]}"#;
        let thirteenth: Replay = serde_json::from_str(json).unwrap();
        assert_eq!(thirteenth.minutes_by_month(2026), [0; 12]);
    }

    #[test]
    fn artists_and_albums_come_from_the_songs() {
        let mut replay = Replay::default();
        let a = song("a", &[(Some("UCx"), "X")], Some("A"));
        let b = song("b", &[(None, "x")], Some("A"));
        let c = song("c", &[(Some("UCy"), "Y")], None);
        let d = song("d", &[(None, "Nobody")], None);
        for (track, times) in [(&a, 2), (&b, 1), (&c, 2), (&d, 5)] {
            play(&mut replay, track, times, 0, NOVEMBER);
        }
        let summary = replay.summary(ReplayPeriod::AllTime, 5);
        assert_eq!(summary.top_song_plays, 5, "d's, played the most");
        let card_ids = |cards: &[Card]| cards.iter().map(|c| c.id.clone()).collect::<Vec<_>>();
        assert_eq!(
            card_ids(&summary.artists),
            ["UCx", "UCy"],
            "by name, those with no ID anywhere left out as they open no page"
        );
        assert_eq!(summary.artists[0].subtitle, "3 plays");
        assert_eq!(card_ids(&summary.albums), ["A"]);
        assert_eq!(summary.albums[0].title, "Album A");
        assert!(summary.albums[0].thumb.is_some());
    }

    #[test]
    fn keeps_three_years_and_each_months_most_played() {
        let mut replay = Replay::default();
        for n in 0..=MONTHS_KEPT {
            let at = month(2020 + n as i32 / 12, (n % 12) as u8 + 1);
            play(&mut replay, &song(&format!("m{n}"), &[], None), 1, 0, at);
        }
        assert_eq!(replay.months.len(), MONTHS_KEPT);
        assert!(!replay.tracks.contains_key("m0"), "the oldest month's go");
        assert!(replay.tracks.contains_key(&format!("m{MONTHS_KEPT}")));

        let mut full = Replay::default();
        for n in 0..SONGS_PER_MONTH as u64 {
            let track = song(&format!("s{n}"), &[], None);
            play(&mut full, &track, 2, n + 1, NOVEMBER);
        }
        play(&mut full, &song("new", &[], None), 1, 0, NOVEMBER);
        let songs = &full.months[0].songs;
        assert_eq!(songs.len(), SONGS_PER_MONTH);
        assert!(songs.contains_key("new"), "the song just played is spared");
        assert!(!songs.contains_key("s0") && !full.tracks.contains_key("s0"));
        let summary = full.summary(ReplayPeriod::AllTime, 5);
        assert_eq!(
            summary.plays,
            2 * SONGS_PER_MONTH as u64 + 1,
            "a dropped song's plays stay in the month's total"
        );
        time(&mut full, "s0", 60, NOVEMBER);
        assert_eq!(
            full.summary(ReplayPeriod::AllTime, 5).minutes,
            summary.minutes + 1,
            "and so does its time"
        );
    }

    #[test]
    fn plays_since_the_last_save_join_the_file() {
        let dir = std::env::temp_dir().join(format!("lily-replay-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("replay.json");
        let a = song("a", &[], None);
        let mut plays = Plays::default();
        plays.count(&a, NOVEMBER, Duration::from_secs(30));
        merged(&file, &plays, true).unwrap();

        let mut later = Plays::default();
        later.heard("a", NOVEMBER, Duration::from_secs(90));
        later.count(&song("b", &[], None), NOVEMBER, Duration::ZERO);
        let mut failed = Plays::default();
        failed.count(&a, NOVEMBER, Duration::ZERO);
        later.absorb(failed);
        let shown = merged(&file, &later, false).unwrap();
        let summary = shown.summary(ReplayPeriod::AllTime, 5);
        assert_eq!((ids(&summary.songs), summary.plays), (vec!["a", "b"], 3));
        assert_eq!(summary.minutes, 2);
        let saved = merged(&file, &Plays::default(), false).unwrap();
        let plays_saved = saved.summary(ReplayPeriod::AllTime, 5).plays;
        assert_eq!(plays_saved, 1, "shown, not saved");

        std::fs::write(&file, "{").unwrap();
        merged(&file, &plays, true).unwrap();
        assert_eq!(
            std::fs::read(dir.join("replay.unreadable.json")).unwrap(),
            b"{",
            "set aside rather than saved over"
        );
        let saved = merged(&file, &Plays::default(), false).unwrap();
        assert_eq!(saved.summary(ReplayPeriod::AllTime, 5).plays, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
