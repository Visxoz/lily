//! Replay: what played most each month, from this PC's own plays, counted
//! offline and signed out too. Only the plays since the last save are held
//! in memory; the file is read as Replay opens and as those are saved.

use std::{
    cmp::Reverse,
    collections::HashMap,
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex, MutexGuard, PoisonError},
    time::{Duration, SystemTime},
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

/// Saves and reads go one at a time.
static FILE: Mutex<()> = Mutex::new(());
/// Plays handed over to be saved and not yet in the file, which reads take
/// in too; taken and put back only under `FILE`, never held across a write,
/// so the UI thread hands over without waiting on the disk.
static UNSAVED: LazyLock<Mutex<Plays>> = LazyLock::new(Default::default);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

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
#[derive(Debug, Default)]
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

    /// Plays from before these, whose songs' details give way to these'.
    fn absorb(&mut self, earlier: Self) {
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
    /// As saved, with the plays handed over merged in.
    pub fn load() -> io::Result<Self> {
        load(&path())
    }

    /// Hands `plays` over for `save`; reads count them from now on.
    pub fn hand_over(plays: Plays) {
        let mut unsaved = lock(&UNSAVED);
        let mut plays = plays;
        plays.absorb(std::mem::take(&mut *unsaved));
        *unsaved = plays;
    }

    /// Writes the plays handed over into the file; an error leaves the file
    /// as it was and keeps them for the next save.
    pub fn save() -> io::Result<()> {
        save(&path())
    }

    /// Forgets every play, those handed over too, once any save has written.
    pub fn clear() -> io::Result<()> {
        clear(&path())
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
            match self.tracks.get_mut(id) {
                Some(kept) => update(kept, track),
                None => {
                    self.tracks.insert(id.to_owned(), track.clone());
                }
            }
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

/// The song as last played, keeping what an earlier play knew and this one
/// lacks, as rows from some places carry no album, artist IDs or artwork.
fn update(kept: &mut Track, played: &Track) {
    let earlier = std::mem::replace(kept, played.clone());
    let ided = |track: &Track| track.artists.iter().any(|a| a.id.is_some());
    if !ided(kept) && ided(&earlier) {
        kept.artists = earlier.artists;
    }
    if kept.album.is_none() {
        kept.album = earlier.album;
    }
    if kept.thumb.is_none() {
        kept.thumb = earlier.thumb;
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

fn load(path: &Path) -> io::Result<Replay> {
    let _file = lock(&FILE);
    let mut replay = read(path)?;
    replay.merge(&lock(&UNSAVED));
    Ok(replay)
}

fn save(path: &Path) -> io::Result<()> {
    let _file = lock(&FILE);
    let plays = std::mem::take(&mut *lock(&UNSAVED));
    if plays.is_empty() {
        return Ok(());
    }
    let written = read(path).and_then(|mut replay| {
        replay.merge(&plays);
        let json = serde_json::to_vec(&replay).map_err(io::Error::other)?;
        write_atomic(path, &json)
    });
    if written.is_err() {
        lock(&UNSAVED).absorb(plays);
    }
    written
}

fn clear(path: &Path) -> io::Result<()> {
    let _file = lock(&FILE);
    *lock(&UNSAVED) = Plays::default();
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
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
    // Named by the time, so a later one never replaces it.
    let secs =
        (SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)).map_or(0, |t| t.as_secs());
    std::fs::rename(path, path.with_extension(format!("unreadable-{secs}.json")))?;
    log::warn!("Replay's file wouldn't read, so it was set aside");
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
    fn a_later_play_keeps_what_an_earlier_one_knew() {
        let mut replay = Replay::default();
        let full = song("a", &[(Some("UCa"), "A")], Some("MPa"));
        play(&mut replay, &full, 1, 60, NOVEMBER);
        let bare = Track {
            title: "Renamed".into(),
            thumb: None,
            ..song("a", &[(None, "A")], None)
        };
        play(&mut replay, &bare, 1, 60, NOVEMBER);
        let kept = &replay.tracks["a"];
        assert_eq!(kept.title, "Renamed");
        assert_eq!(kept.album_id(), Some("MPa"));
        assert_eq!(kept.artists[0].id.as_deref(), Some("UCa"));
        assert_eq!(kept.thumb, full.thumb);
    }

    #[test]
    fn plays_since_the_last_save_join_the_file() {
        let dir = std::env::temp_dir().join(format!("lily-replay-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("replay.json");
        let saved = || {
            let replay = load(&file).unwrap();
            replay.summary(ReplayPeriod::AllTime, 5).plays
        };
        let a = || {
            let mut plays = Plays::default();
            plays.count(&song("a", &[], None), NOVEMBER, Duration::from_secs(30));
            plays
        };
        Replay::hand_over(a());
        assert_eq!(saved(), 1, "handed over and on its way");
        save(&file).unwrap();
        assert_eq!(saved(), 1, "in the file once");

        let mut later = Plays::default();
        later.heard("a", NOVEMBER, Duration::from_secs(90));
        later.count(&song("b", &[], None), NOVEMBER, Duration::ZERO);
        Replay::hand_over(later);
        let summary = load(&file).unwrap().summary(ReplayPeriod::AllTime, 5);
        assert_eq!((ids(&summary.songs), summary.plays), (vec!["a", "b"], 2));
        assert_eq!(summary.minutes, 2);

        assert!(save(&dir.join("missing").join("replay.json")).is_err());
        assert_eq!(saved(), 2, "a failed save keeps them");
        save(&file).unwrap();
        assert_eq!(saved(), 2);

        std::fs::write(&file, "{").unwrap();
        Replay::hand_over(a());
        save(&file).unwrap();
        let set_aside: Vec<_> = (std::fs::read_dir(&dir).unwrap().flatten())
            .filter(|entry| {
                let name = entry.file_name();
                name.to_string_lossy().starts_with("replay.unreadable-")
            })
            .map(|entry| std::fs::read(entry.path()).unwrap())
            .collect();
        assert_eq!(set_aside, [b"{"], "set aside rather than saved over");
        assert_eq!(saved(), 1);

        Replay::hand_over(a());
        clear(&file).unwrap();
        assert!(!file.exists());
        assert_eq!(saved(), 0, "those waiting go too");
        save(&file).unwrap();
        assert!(!file.exists(), "and aren't written back");
        clear(&file).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
