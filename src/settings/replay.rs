//! Replay: what played most each month from this PC's plays and imported history.
//! Only unsaved plays stay in memory; the file loads on open and merges on save.

use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use serde::{Deserialize, Serialize};

use super::{
    data_dir,
    files::{read_or_set_aside, try_write_json},
};
use crate::api::{
    self, ArtistRef, Card, CardKind, ReplayMonth, ReplayPeriod, Track,
    import::MAX_ROWS,
    listening_history::{HistoryPlay, HistorySource, ListeningHistory, SongKey},
};

const MONTHS_KEPT: usize = 36;
const SONGS_PER_MONTH: usize = 300;
/// Earlier months offered beside this one, its year and all time.
const MONTHS_OFFERED: usize = 11;
/// Far past what the limits above let it grow to.
const MOST_BYTES: u64 = 32 << 20;
/// Silence that starts a new import span, so another file picked later can fill the gap.
const SPAN_GAP: i64 = 86_400;
/// Other apps time the same play slightly apart.
const SPAN_SLACK: i64 = 300;

const PLAY_STEPS: [u32; 9] = [10, 25, 50, 100, 250, 500, 1000, 2500, 5000];
const HOUR_STEPS: [u64; 9] = [10, 24, 50, 100, 250, 500, 1000, 2500, 5000];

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

fn hours_empty(hours: &[Tally; 24]) -> bool {
    hours.iter().all(|t| *t == Tally::default())
}

/// Reads either a JSON array (up to 24 tallies) or a sparse map `{"0": Tally, ...}`.
fn hours_array<'de, D: serde::Deserializer<'de>>(d: D) -> Result<[Tally; 24], D::Error> {
    struct HoursVisitor;

    impl<'de> serde::de::Visitor<'de> for HoursVisitor {
        type Value = [Tally; 24];

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an array or map of hourly tallies")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let mut out = [Tally::default(); 24];
            let mut idx = 0;
            while let Some(raw) = seq.next_element::<Box<serde_json::value::RawValue>>()? {
                if idx < 24
                    && let Ok(tally) = serde_json::from_str::<Tally>(raw.get())
                {
                    out[idx] = tally;
                }
                idx += 1;
            }
            Ok(out)
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut out = [Tally::default(); 24];
            while let Some((key, raw)) =
                map.next_entry::<String, Box<serde_json::value::RawValue>>()?
            {
                if let Ok(hour) = key.parse::<usize>()
                    && hour < 24
                    && let Ok(tally) = serde_json::from_str::<Tally>(raw.get())
                {
                    out[hour] = tally;
                }
            }
            Ok(out)
        }

        fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
            Ok([Tally::default(); 24])
        }

        fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
            Ok([Tally::default(); 24])
        }

        fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
            Ok([Tally::default(); 24])
        }

        fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
            Ok([Tally::default(); 24])
        }

        fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
            Ok([Tally::default(); 24])
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok([Tally::default(); 24])
        }
    }

    d.deserialize_any(HoursVisitor)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MonthPlays {
    month: ReplayMonth,
    songs: HashMap<String, Tally>,
    /// Songs since dropped included.
    total: Tally,
    /// Plays and time by day of the month (1..=31); empty in older files.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    days: HashMap<u8, Tally>,
    /// Plays and time by hour of the day (0..24); zeroed in older files.
    #[serde(
        default,
        deserialize_with = "hours_array",
        skip_serializing_if = "hours_empty"
    )]
    hours: [Tally; 24],
}

impl MonthPlays {
    fn new(month: ReplayMonth) -> Self {
        Self {
            month,
            songs: HashMap::new(),
            total: Tally::default(),
            days: HashMap::new(),
            hours: [Tally::default(); 24],
        }
    }

    fn add_day_hour(&mut self, day: Option<u8>, hour: Option<u8>, tally: Tally) {
        if tally == Tally::default() {
            return;
        }
        if let Some(day) = day.filter(|&d| (1..=31).contains(&d)) {
            self.days.entry(day).or_default().add(tally);
        }
        if let Some(hour) = hour.filter(|&h| h < 24) {
            self.hours[usize::from(hour)].add(tally);
        }
    }
}

/// A contiguous span of imported plays from one source, used to skip repeats.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportSpan {
    pub source: HistorySource,
    pub from: i64,
    pub to: i64,
}

/// Each month's plays of each song, newest month first, and those songs.
#[derive(Debug, Default, Serialize)]
pub struct Replay {
    months: Vec<MonthPlays>,
    tracks: HashMap<String, Track>,
    /// Earliest Unix timestamp of Lily's own plays; `None` before the first.
    #[serde(skip_serializing_if = "Option::is_none")]
    since: Option<i64>,
    /// Spans already imported, kept even when empty so pre-import files stay distinct.
    imports: Vec<ImportSpan>,
}

impl<'de> Deserialize<'de> for Replay {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Stored {
            months: Vec<MonthPlays>,
            tracks: HashMap<String, Track>,
            since: Option<i64>,
            imports: Option<Vec<ImportSpan>>,
        }
        let stored = Stored::deserialize(deserializer)?;
        // Files from before imports held only Lily's own plays, starting with the oldest month.
        let legacy_since = if stored.imports.is_none() {
            stored
                .months
                .last()
                .and_then(|m| month_start_ts(m.month, local_offset()))
        } else {
            None
        };
        Ok(Self {
            months: stored.months,
            tracks: stored.tracks,
            since: stored.since.or(legacy_since),
            imports: stored.imports.unwrap_or_default(),
        })
    }
}

/// Plays since the last save, held on the UI thread.
#[derive(Debug, Default)]
pub struct Plays {
    heard: HashMap<ReplayMonth, HashMap<String, Tally>>,
    days: HashMap<ReplayMonth, HashMap<u8, Tally>>,
    hours: HashMap<ReplayMonth, [Tally; 24]>,
    tracks: HashMap<String, Track>,
    since: Option<i64>,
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

/// A song that has crossed a play-count milestone.
#[derive(Debug, Clone, PartialEq)]
pub struct MilestoneSong {
    pub track: Track,
    /// The milestone step reached, not the raw play count.
    pub plays: u32,
}

/// One calendar year's most-played artist.
#[derive(Debug, Clone, PartialEq)]
pub struct MilestoneYear {
    pub year: i32,
    pub artist: Card,
}

/// Listening milestones across every month Replay keeps.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Milestones {
    /// Hours step reached, or `None` before the first step (10 h).
    pub hours: Option<u64>,
    /// Consecutive days listened up to today (or yesterday before today's first play).
    pub streak: u32,
    pub longest_streak: u32,
    /// Most played first.
    pub songs: Vec<MilestoneSong>,
    /// Each year's top artist, newest first.
    pub top_artists: Vec<MilestoneYear>,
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

fn local_offset() -> time::UtcOffset {
    time::OffsetDateTime::now_local()
        .map(time::OffsetDateTime::offset)
        .unwrap_or(time::UtcOffset::UTC)
}

/// The offset this PC's zone had at `dt`, so imported summer plays get summer time.
pub fn local_offset_at(dt: time::OffsetDateTime) -> time::UtcOffset {
    time::UtcOffset::local_offset_at(dt).unwrap_or_else(|_| local_offset())
}

// Gives the offset at each instant; tests pin it, the app passes `local_offset_at`.
type OffsetAt = fn(time::OffsetDateTime) -> time::UtcOffset;

fn local_time(at: i64, offset_at: OffsetAt) -> Option<time::OffsetDateTime> {
    let dt = time::OffsetDateTime::from_unix_timestamp(at).ok()?;
    Some(dt.to_offset(offset_at(dt)))
}

fn month_of(dt: time::OffsetDateTime) -> ReplayMonth {
    ReplayMonth {
        year: dt.year(),
        month: u8::from(dt.month()),
    }
}

fn month_start_ts(month: ReplayMonth, offset: time::UtcOffset) -> Option<i64> {
    let m = time::Month::try_from(month.month).ok()?;
    let date = time::Date::from_calendar_date(month.year, m, 1).ok()?;
    Some(date.midnight().assume_offset(offset).unix_timestamp())
}

fn step_u32(value: u32, steps: &[u32]) -> Option<u32> {
    steps.iter().copied().rfind(|&s| s <= value)
}

fn step_u64(value: u64, steps: &[u64]) -> Option<u64> {
    steps.iter().copied().rfind(|&s| s <= value)
}

impl Plays {
    pub fn is_empty(&self) -> bool {
        self.heard.is_empty()
    }

    /// A play once it counts, with what was heard of it by then.
    #[cfg(test)]
    pub fn count(&mut self, track: &Track, month: ReplayMonth, heard: Duration) {
        let tally = Tally {
            plays: 1,
            ms: millis(heard),
        };
        self.add(&track.id, month, tally, None, None);
        self.tracks.insert(track.id.clone(), track.clone());
    }

    /// Like `count`, also recording the day, hour and timestamp of `when`.
    pub fn count_at(&mut self, track: &Track, heard: Duration, when: time::OffsetDateTime) {
        let month = month_of(when);
        let tally = Tally {
            plays: 1,
            ms: millis(heard),
        };
        self.add(&track.id, month, tally, Some(when.day()), Some(when.hour()));
        self.tracks.insert(track.id.clone(), track.clone());
        let ts = when.unix_timestamp();
        self.since = Some(self.since.map_or(ts, |s| s.min(ts)));
    }

    /// Time heard of a play already counted.
    #[cfg(test)]
    pub fn heard(&mut self, id: &str, month: ReplayMonth, heard: Duration) {
        let tally = Tally {
            plays: 0,
            ms: millis(heard),
        };
        self.add(id, month, tally, None, None);
    }

    /// Like `heard`, also attributing the extra time to `when`'s day and hour.
    pub fn heard_at(&mut self, id: &str, heard: Duration, when: time::OffsetDateTime) {
        let month = month_of(when);
        let tally = Tally {
            plays: 0,
            ms: millis(heard),
        };
        self.add(id, month, tally, Some(when.day()), Some(when.hour()));
    }

    fn add(
        &mut self,
        id: &str,
        month: ReplayMonth,
        tally: Tally,
        day: Option<u8>,
        hour: Option<u8>,
    ) {
        let songs = self.heard.entry(month).or_default();
        match songs.get_mut(id) {
            Some(kept) => kept.add(tally),
            None => {
                songs.insert(id.to_owned(), tally);
            }
        }
        if let Some(day) = day.filter(|&d| (1..=31).contains(&d)) {
            self.days
                .entry(month)
                .or_default()
                .entry(day)
                .or_default()
                .add(tally);
        }
        if let Some(hour) = hour.filter(|&h| h < 24) {
            self.hours.entry(month).or_insert([Tally::default(); 24])[usize::from(hour)].add(tally);
        }
    }

    /// Plays from before these, whose songs' details give way to these'.
    fn absorb(&mut self, earlier: Self) {
        if let Some(theirs) = earlier.since {
            self.since = Some(self.since.map_or(theirs, |s| s.min(theirs)));
        }
        for (month, songs) in earlier.heard {
            for (id, tally) in songs {
                self.add(&id, month, tally, None, None);
            }
        }
        for (month, days) in earlier.days {
            let entry = self.days.entry(month).or_default();
            for (day, tally) in days {
                entry.entry(day).or_default().add(tally);
            }
        }
        for (month, hours) in earlier.hours {
            let entry = self.hours.entry(month).or_insert([Tally::default(); 24]);
            for (dst, src) in entry.iter_mut().zip(hours) {
                dst.add(src);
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

    /// Merges an imported history into `replay.json` atomically; returns whether anything was new.
    pub fn save_import(
        history: &ListeningHistory,
        found: &HashMap<SongKey, Track>,
        offset_at: OffsetAt,
    ) -> io::Result<bool> {
        save_import(&path(), history, found, offset_at)
    }

    /// Forgets every play, those handed over too, once any save has written.
    pub fn clear() -> io::Result<()> {
        clear(&path())
    }

    pub fn is_empty(&self) -> bool {
        self.months.is_empty()
    }

    #[cfg(test)]
    pub fn since(&self) -> Option<i64> {
        self.since
    }

    /// Records one Lily play with its day, hour and `since` timestamp.
    #[cfg(test)]
    pub fn record(&mut self, track: &Track, heard: Duration, when: time::OffsetDateTime) -> bool {
        self.record_at(track, 1, heard, when)
    }

    /// Records `plays` (0 adds time to an already-counted month) with day, hour and `since`.
    #[cfg(test)]
    pub fn record_at(
        &mut self,
        track: &Track,
        plays: u32,
        heard: Duration,
        when: time::OffsetDateTime,
    ) -> bool {
        let tally = Tally {
            plays,
            ms: millis(heard),
        };
        let changed = self.add(
            &track.id,
            Some(track),
            month_of(when),
            tally,
            Some(when.day()),
            Some(when.hour()),
        );
        if changed {
            let ts = when.unix_timestamp();
            self.since = Some(self.since.map_or(ts, |s| s.min(ts)));
        }
        changed
    }

    /// The oldest month first, as a newer one could push it out.
    fn merge(&mut self, plays: &Plays) {
        if let Some(theirs) = plays.since {
            self.since = Some(self.since.map_or(theirs, |s| s.min(theirs)));
        }
        let mut months: Vec<_> = plays.heard.iter().collect();
        months.sort_unstable_by_key(|(month, _)| **month);
        for (&month, songs) in months {
            for (id, &tally) in songs {
                self.add(id, plays.tracks.get(id), month, tally, None, None);
            }
        }
        for (&month, days) in &plays.days {
            if let Some(entry) = self.months.iter_mut().find(|m| m.month == month) {
                for (&day, &tally) in days {
                    entry.add_day_hour(Some(day), None, tally);
                }
            }
        }
        for (&month, hours) in &plays.hours {
            if let Some(entry) = self.months.iter_mut().find(|m| m.month == month) {
                for (hour, &tally) in hours.iter().enumerate() {
                    entry.add_day_hour(None, Some(hour as u8), tally);
                }
            }
        }
    }

    /// Finds `month`, or inserts it if `making` and within `MONTHS_KEPT`.
    fn month_index(&mut self, month: ReplayMonth, making: bool) -> Option<usize> {
        if let Some(at) = self.months.iter().position(|m| m.month == month) {
            return Some(at);
        }
        if !making {
            return None;
        }
        // A clock set back can bring an earlier month.
        let at = (self.months.iter().position(|m| m.month < month)).unwrap_or(self.months.len());
        self.months.insert(at, MonthPlays::new(month));
        if self.months.len() > MONTHS_KEPT
            && let Some(oldest) = self.months.pop()
        {
            for id in oldest.songs.keys() {
                self.forget_unheld(id);
            }
        }
        (at < self.months.len()).then_some(at)
    }

    /// Time alone joins only a month already held; returns whether anything changed.
    fn add(
        &mut self,
        id: &str,
        track: Option<&Track>,
        month: ReplayMonth,
        tally: Tally,
        day: Option<u8>,
        hour: Option<u8>,
    ) -> bool {
        if tally == Tally::default() {
            return false;
        }
        let Some(at) = self.month_index(month, tally.plays > 0) else {
            return false;
        };
        let entry = &mut self.months[at];
        entry.total.add(tally);
        entry.add_day_hour(day, hour, tally);
        let mut dropped = None;
        match entry.songs.get_mut(id) {
            Some(kept) => kept.add(tally),
            // A dropped song's time counts in the total, day and hour alone.
            None if tally.plays == 0 => return true,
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
        true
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
            add_artists(&mut artists, track, tally);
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

    /// Twenty-four hours, midnight first; all zero for plays from before hours were tracked.
    pub fn minutes_by_hour(&self, period: ReplayPeriod) -> [u64; 24] {
        let mut ms = [0u64; 24];
        for month in self.months.iter().filter(|m| period.contains(m.month)) {
            for (dst, src) in ms.iter_mut().zip(&month.hours) {
                *dst = dst.saturating_add(src.ms);
            }
        }
        ms.map(minutes)
    }

    /// Day 1 at index 0 up to the last recorded day in `month`; empty if none recorded.
    pub fn minutes_by_day(&self, month: ReplayMonth) -> Vec<u64> {
        let Some(found) = self.months.iter().find(|m| m.month == month) else {
            return Vec::new();
        };
        let last = found
            .days
            .keys()
            .copied()
            .filter(|&d| (1..=31).contains(&d))
            .max()
            .unwrap_or(0);
        if last == 0 {
            return Vec::new();
        }
        (1..=last)
            .map(|day| minutes(found.days.get(&day).map_or(0, |t| t.ms)))
            .collect()
    }

    /// Top artist IDs across all time (for Release Radar's pool), most played first.
    pub fn top_artists(&self, limit: usize) -> Vec<String> {
        let mut artists: HashMap<String, (&ArtistRef, Tally)> = HashMap::new();
        for month in &self.months {
            for (id, &tally) in &month.songs {
                let Some(track) = self.tracks.get(id) else {
                    continue;
                };
                // Skip videos and podcast episodes whose channel IDs aren't music artists.
                if track.video || track.is_episode() {
                    continue;
                }
                add_artists(&mut artists, track, tally);
            }
        }
        let items: Vec<_> = artists
            .into_values()
            .filter(|(artist, _)| artist.id.is_some())
            .collect();
        ranked(items, limit, |a| (&a.name, a.id.as_deref().unwrap_or("")))
            .into_iter()
            .filter_map(|(a, _)| a.id.clone())
            .collect()
    }

    /// Milestones, streaks, top songs past the first step, and each year's top artist.
    pub fn milestones(&self, today: time::Date, top: usize) -> Milestones {
        let plays = self.plays_by_id();
        let mut total_ms: u64 = 0;
        let mut active_days: HashSet<i32> = HashSet::new();
        let mut years: Vec<i32> = Vec::new();
        for month in &self.months {
            total_ms = total_ms.saturating_add(month.total.ms);
            years.push(month.month.year);
            if let Ok(m) = time::Month::try_from(month.month.month) {
                for (&day, &tally) in &month.days {
                    if (tally.ms > 0 || tally.plays > 0)
                        && let Ok(date) = time::Date::from_calendar_date(month.month.year, m, day)
                    {
                        active_days.insert(date.to_julian_day());
                    }
                }
            }
        }

        let today_jd = today.to_julian_day();
        let mut back = if active_days.contains(&today_jd) {
            today_jd
        } else {
            today_jd - 1
        };
        let mut streak = 0u32;
        while active_days.contains(&back) {
            streak += 1;
            back -= 1;
        }
        let longest_streak = active_days
            .iter()
            .copied()
            .filter(|d| !active_days.contains(&(d - 1)))
            .map(|start| {
                let mut len = 0u32;
                let mut cur = start;
                while active_days.contains(&cur) {
                    len += 1;
                    cur += 1;
                }
                len
            })
            .max()
            .unwrap_or(0);

        let first_step = PLAY_STEPS[0];
        let mut milestone_songs: Vec<(&Track, u32)> = plays
            .into_iter()
            .filter(|&(_, count)| count >= first_step)
            .filter_map(|(id, count)| self.tracks.get(id).map(|t| (t, count)))
            .collect();
        milestone_songs
            .sort_unstable_by(|(a, pa), (b, pb)| pb.cmp(pa).then_with(|| a.title.cmp(&b.title)));
        milestone_songs.truncate(top);
        let songs = milestone_songs
            .into_iter()
            .filter_map(|(track, count)| {
                step_u32(count, &PLAY_STEPS).map(|plays| MilestoneSong {
                    track: track.clone(),
                    plays,
                })
            })
            .collect();

        years.sort_unstable_by(|a, b| b.cmp(a));
        years.dedup();
        let top_artists = years
            .into_iter()
            .filter_map(|year| {
                self.summary(ReplayPeriod::Year(year), 1)
                    .artists
                    .into_iter()
                    .next()
                    .map(|artist| MilestoneYear { year, artist })
            })
            .collect();

        Milestones {
            hours: step_u64(total_ms / 3_600_000, &HOUR_STEPS),
            streak,
            longest_streak,
            songs,
            top_artists,
        }
    }

    /// Unix `(from, to)` window worth asking Last.fm for, bounded by `MONTHS_KEPT` and `since`.
    pub fn scrobble_window(&self, now: time::OffsetDateTime) -> Option<(i64, i64)> {
        let total_months = now.year() * 12 + i32::from(u8::from(now.month()) - 1);
        let oldest_total = total_months - (MONTHS_KEPT as i32 - 1);
        let oldest_month = ReplayMonth {
            year: oldest_total.div_euclid(12),
            month: (oldest_total.rem_euclid(12) + 1) as u8,
        };
        let oldest = month_start_ts(oldest_month, now.offset()).unwrap_or(now.unix_timestamp());
        let from = self
            .imports
            .iter()
            .filter(|span| span.source == HistorySource::LastFm)
            .map(|span| span.to)
            .fold(oldest, i64::max);
        let to = self.since.unwrap_or_else(|| now.unix_timestamp());
        (to > from).then_some((from, to))
    }

    /// Filters and ranks `history` to plays Replay would keep, putting searchable top songs first.
    pub fn importable(&self, history: &ListeningHistory, offset_at: OffsetAt) -> ListeningHistory {
        let Some(source) = history.source() else {
            return history.clone();
        };
        // Spotify and other apps scrobble to Last.fm, so Last.fm overlaps every other source.
        let spans: Vec<&ImportSpan> = self
            .imports
            .iter()
            .filter(|s| {
                s.source == source
                    || s.source == HistorySource::LastFm
                    || source == HistorySource::LastFm
            })
            .collect();
        let cutoff = source.holds_lily_plays().then_some(self.since).flatten();

        let fresh: Vec<(&HistoryPlay, ReplayMonth)> = history
            .plays()
            .iter()
            .filter_map(|play| {
                if cutoff.is_some_and(|c| play.at >= c) {
                    return None;
                }
                if spans
                    .iter()
                    .any(|s| s.from - SPAN_SLACK <= play.at && play.at <= s.to + SPAN_SLACK)
                {
                    return None;
                }
                Some((play, month_of(local_time(play.at, offset_at)?)))
            })
            .collect();

        // Keep only the newest `MONTHS_KEPT` months across existing and incoming plays.
        let mut all_months: Vec<ReplayMonth> = self
            .months
            .iter()
            .map(|m| m.month)
            .chain(fresh.iter().map(|&(_, m)| m))
            .collect();
        all_months.sort_unstable_by(|a, b| b.cmp(a));
        all_months.dedup();
        let kept: HashSet<ReplayMonth> = all_months.into_iter().take(MONTHS_KEPT).collect();

        let taken: Vec<(&HistoryPlay, ReplayMonth)> = fresh
            .into_iter()
            .filter(|&(_, m)| kept.contains(&m))
            .collect();

        let mut counts: HashMap<ReplayMonth, HashMap<usize, u32>> = HashMap::new();
        for &(play, month) in &taken {
            *counts
                .entry(month)
                .or_default()
                .entry(play.song)
                .or_insert(0) += 1;
        }
        let mut totals: HashMap<usize, u32> = HashMap::new();
        let mut tops: HashSet<usize> = HashSet::new();
        for songs in counts.values() {
            for (&song, &plays) in songs {
                *totals.entry(song).or_insert(0) += plays;
            }
            let mut ranked_month: Vec<(usize, u32)> = songs.iter().map(|(&s, &p)| (s, p)).collect();
            ranked_month.sort_unstable_by(|(sa, pa), (sb, pb)| pb.cmp(pa).then_with(|| sa.cmp(sb)));
            tops.extend(
                ranked_month
                    .into_iter()
                    .take(SONGS_PER_MONTH)
                    .map(|(s, _)| s),
            );
        }

        let mut ranked_songs: Vec<usize> = totals.keys().copied().collect();
        ranked_songs.sort_unstable_by(|&a, &b| {
            let key = |s: usize| (tops.contains(&s), totals.get(&s).copied().unwrap_or(0));
            key(b).cmp(&key(a)).then_with(|| a.cmp(&b))
        });
        let places: HashMap<usize, usize> = ranked_songs
            .iter()
            .enumerate()
            .map(|(new_i, &old_i)| (old_i, new_i))
            .collect();

        let songs = ranked_songs
            .into_iter()
            .map(|old_i| history.songs()[old_i].clone())
            .collect();
        let plays = taken
            .into_iter()
            .filter_map(|(play, _)| {
                places.get(&play.song).map(|&song| HistoryPlay {
                    song,
                    at: play.at,
                    seconds: play.seconds,
                })
            })
            .collect();
        ListeningHistory::ranked(source, songs, plays, tops.len().min(MAX_ROWS))
    }

    /// Merges `history` using matched YouTube tracks in `found`; unmatched plays still count in totals.
    pub fn merge_imported(
        &mut self,
        history: &ListeningHistory,
        found: &HashMap<SongKey, Track>,
        offset_at: OffsetAt,
    ) -> bool {
        let filtered = self.importable(history, offset_at);
        let Some(source) = filtered.source() else {
            return false;
        };
        let mut times: Vec<i64> = filtered.plays().iter().map(|p| p.at).collect();
        times.sort_unstable();
        let Some(&first_time) = times.first() else {
            return false;
        };

        #[derive(Default)]
        struct HeardMonth {
            songs: HashMap<String, (Track, Tally)>,
            unmatched: Tally,
            days: HashMap<u8, Tally>,
            hours: [Tally; 24],
        }

        // Takeout and Last.fm omit duration, so unmatched plays borrow the matched ones' average.
        let (sum_dur, count_dur) = found
            .values()
            .filter_map(|t| t.duration)
            .fold((0u64, 0u64), |(s, c), d| (s + u64::from(d), c + 1));
        let average_secs = sum_dur.checked_div(count_dur).unwrap_or(0);

        let mut heard: HashMap<ReplayMonth, HeardMonth> = HashMap::new();
        for play in filtered.plays() {
            let Some(dt) = local_time(play.at, offset_at) else {
                continue;
            };
            let month = month_of(dt);
            let row = &filtered.songs()[play.song];
            let track = found.get(&SongKey::from_row(row));
            let ms = play
                .seconds
                .map(|s| (s * 1000.0).round() as u64)
                .or_else(|| track.and_then(|t| t.duration).map(|d| u64::from(d) * 1000))
                .unwrap_or(average_secs * 1000);
            let tally = Tally { plays: 1, ms };
            let bucket = heard.entry(month).or_default();
            if let Some(track) = track {
                match bucket.songs.get_mut(&track.id) {
                    Some((kept, sum)) => {
                        update(kept, track);
                        sum.add(tally);
                    }
                    None => {
                        bucket
                            .songs
                            .insert(track.id.clone(), (track.clone(), tally));
                    }
                }
            } else {
                bucket.unmatched.add(tally);
            }
            bucket.days.entry(dt.day()).or_default().add(tally);
            bucket.hours[usize::from(dt.hour())].add(tally);
        }

        // Newest month first so oldest go; least-played first so a full month spares top songs.
        let mut by_month: Vec<(ReplayMonth, HeardMonth)> = heard.into_iter().collect();
        by_month.sort_unstable_by(|(a, _), (b, _)| b.cmp(a));
        for (month, bucket) in by_month {
            let mut songs: Vec<(String, Track, Tally)> = bucket
                .songs
                .into_iter()
                .map(|(id, (track, tally))| (id, track, tally))
                .collect();
            songs.sort_unstable_by(|(ia, _, ta), (ib, _, tb)| ta.cmp(tb).then_with(|| ia.cmp(ib)));
            for (id, track, tally) in songs {
                self.add(&id, Some(&track), month, tally, None, None);
            }
            if let Some(at) = self.month_index(month, true) {
                let entry = &mut self.months[at];
                entry.total.add(bucket.unmatched);
                for (day, tally) in bucket.days {
                    entry.add_day_hour(Some(day), None, tally);
                }
                for (hour, tally) in bucket.hours.into_iter().enumerate() {
                    entry.add_day_hour(None, Some(hour as u8), tally);
                }
            }
        }

        let mut from = first_time;
        let mut to = first_time;
        for &at in &times[1..] {
            if at - to > SPAN_GAP {
                self.imports.push(ImportSpan { source, from, to });
                from = at;
            }
            to = at;
        }
        self.imports.push(ImportSpan { source, from, to });

        // Once full, spans before the oldest kept month can't block any importable play.
        if self.months.len() == MONTHS_KEPT
            && let Some(oldest) = self.months.last()
            && let Some(utc) = month_start_ts(oldest.month, time::UtcOffset::UTC)
            && let Some(at) = local_time(utc, offset_at)
            && let Some(start) = month_start_ts(oldest.month, at.offset())
        {
            self.imports.retain(|span| span.to + SPAN_SLACK >= start);
        }
        true
    }

    fn plays_by_id(&self) -> HashMap<&str, u32> {
        let mut plays = HashMap::new();
        for month in &self.months {
            for (id, tally) in &month.songs {
                let total = plays.entry(id.as_str()).or_insert(0u32);
                *total = total.saturating_add(tally.plays);
            }
        }
        plays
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

/// Merges `track`'s artists into `artists` by lower-cased name, filling in any ID seen.
fn add_artists<'a>(
    artists: &mut HashMap<String, (&'a ArtistRef, Tally)>,
    track: &'a Track,
    tally: Tally,
) {
    for artist in &track.artists {
        let (kept, sum) = artists
            .entry(artist.name.to_lowercase())
            .or_insert((artist, Tally::default()));
        sum.add(tally);
        if kept.id.is_none() {
            *kept = artist;
        }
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

// Streams Replay JSON straight to a temp file and renames it into place.
fn write(path: &Path, replay: &Replay) -> io::Result<()> {
    try_write_json(path, replay, false)
}

fn save(path: &Path) -> io::Result<()> {
    let _file = lock(&FILE);
    let plays = std::mem::take(&mut *lock(&UNSAVED));
    if plays.is_empty() {
        return Ok(());
    }
    let written = read(path).and_then(|mut replay| {
        replay.merge(&plays);
        write(path, &replay)
    });
    if written.is_err() {
        lock(&UNSAVED).absorb(plays);
    }
    written
}

fn save_import(
    path: &Path,
    history: &ListeningHistory,
    found: &HashMap<SongKey, Track>,
    offset_at: OffsetAt,
) -> io::Result<bool> {
    let _file = lock(&FILE);
    let plays = std::mem::take(&mut *lock(&UNSAVED));
    let mut replay = read(path)?;
    replay.merge(&plays);
    let added = replay.merge_imported(history, found, offset_at);
    if !added && plays.is_empty() {
        return Ok(false);
    }
    let written = write(path, &replay);
    if written.is_err() {
        lock(&UNSAVED).absorb(plays);
    }
    written.map(|()| added)
}

fn clear(path: &Path) -> io::Result<()> {
    let _file = lock(&FILE);
    *lock(&UNSAVED) = Plays::default();
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn read(path: &Path) -> io::Result<Replay> {
    Ok(read_or_set_aside(path, MOST_BYTES, "Replay's file")?.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOVEMBER: ReplayMonth = ReplayMonth {
        year: 2026,
        month: 11,
    };

    const UTC: OffsetAt = |_| time::UtcOffset::UTC;

    fn month(year: i32, month: u8) -> ReplayMonth {
        ReplayMonth { year, month }
    }

    fn moment(year: i32, month: u8, day: u8, hour: u8) -> time::OffsetDateTime {
        time::Date::from_calendar_date(year, time::Month::try_from(month).unwrap(), day)
            .unwrap()
            .with_hms(hour, 0, 0)
            .unwrap()
            .assume_utc()
    }

    fn date(year: i32, month: u8, day: u8) -> time::Date {
        time::Date::from_calendar_date(year, time::Month::try_from(month).unwrap(), day).unwrap()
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
            replay.add(&track.id, Some(track), at, tally, None, None);
        }
    }

    fn time_only(replay: &mut Replay, id: &str, secs: u64, at: ReplayMonth) {
        let tally = Tally {
            plays: 0,
            ms: secs * 1000,
        };
        replay.add(id, None, at, tally, None, None);
    }

    fn ids(tracks: &[Track]) -> Vec<&str> {
        tracks.iter().map(|t| t.id.as_str()).collect()
    }

    fn spotify_entry(title: &str, ms: u64, ending: &str) -> String {
        format!(
            r#"{{"ts": "{ending}", "ms_played": {ms}, "master_metadata_track_name": "{title}", "master_metadata_album_artist_name": "Band", "master_metadata_album_album_name": "Record"}}"#
        )
    }

    fn history_from(entries: &[String]) -> ListeningHistory {
        let mut h = ListeningHistory::new();
        assert!(h.read(format!("[{}]", entries.join(",")).as_bytes()));
        h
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
        time_only(&mut replay, "a", 30, NOVEMBER);
        assert!(replay.is_empty());
        play(&mut replay, &song("a", &[], None), 1, 20, NOVEMBER);
        let mins = |r: &Replay| r.summary(ReplayPeriod::AllTime, 5).minutes;
        assert_eq!(mins(&replay), 1, "never none once anything was heard");
        time_only(&mut replay, "a", 70, NOVEMBER);
        assert_eq!(mins(&replay), 2, "90 s to the nearest minute");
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
        time_only(&mut replay, "d", 60, month(2026, 3));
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
        assert_eq!(card_ids(&summary.artists), ["UCx", "UCy"]);
        assert_eq!(summary.artists[0].subtitle, "3 plays");
        assert_eq!(card_ids(&summary.albums), ["A"]);
        assert_eq!(summary.albums[0].title, "Album A");
        assert!(summary.albums[0].thumb.is_some());
        assert_eq!(replay.top_artists(5), ["UCx", "UCy"]);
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
        assert_eq!(summary.plays, 2 * SONGS_PER_MONTH as u64 + 1);
        time_only(&mut full, "s0", 60, NOVEMBER);
        assert_eq!(
            full.summary(ReplayPeriod::AllTime, 5).minutes,
            summary.minutes + 1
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
    fn tracks_days_hours_streaks_and_milestones() {
        let mut replay = Replay::default();
        let x = song("a", &[(Some("UCx"), "X")], None);
        replay.record(&x, Duration::from_secs(600), moment(2026, 11, 3, 21));
        replay.record_at(&x, 0, Duration::from_secs(60), moment(2026, 11, 3, 21));
        replay.record(
            &song("b", &[], None),
            Duration::from_secs(120),
            moment(2026, 11, 1, 0),
        );
        replay.record(
            &song("c", &[], None),
            Duration::from_secs(6000),
            moment(2026, 10, 3, 21),
        );
        assert_eq!(replay.minutes_by_day(NOVEMBER), [2, 0, 11]);
        let mut hours = [0; 24];
        hours[0] = 2;
        hours[21] = 11;
        assert_eq!(replay.minutes_by_hour(ReplayPeriod::Month(NOVEMBER)), hours);
        hours[21] = 111;
        assert_eq!(replay.minutes_by_hour(ReplayPeriod::AllTime), hours);

        // Round-trip preserves days, hours and since.
        let round: Replay = serde_json::from_str(&serde_json::to_string(&replay).unwrap()).unwrap();
        assert_eq!(round.minutes_by_day(NOVEMBER), [2, 0, 11]);
        assert_eq!(round.minutes_by_hour(ReplayPeriod::AllTime), hours);
        assert_eq!(
            round.since(),
            Some(moment(2026, 10, 3, 21).unix_timestamp())
        );

        // Legacy file lacking days/hours still reads cleanly.
        let legacy = r#"{"months":[{"month":{"year":2026,"month":11},"songs":{"a":{"plays":1,"ms":600000}},"total":{"plays":1,"ms":600000}}],"tracks":{}}"#;
        let old: Replay = serde_json::from_str(legacy).unwrap();
        assert!(old.minutes_by_day(NOVEMBER).is_empty());
        assert_eq!(old.minutes_by_hour(ReplayPeriod::AllTime), [0; 24]);
        assert!(
            old.since().is_some(),
            "legacy file infers since from oldest month"
        );

        let with_empty_imports = r#"{"months":[{"month":{"year":2026,"month":11},"songs":{},"total":{"plays":0,"ms":0}}],"tracks":{},"imports":[]}"#;
        let fresh: Replay = serde_json::from_str(with_empty_imports).unwrap();
        assert!(
            fresh.since().is_none(),
            "imports key means no legacy backfill"
        );

        // Streaks across month and year boundaries.
        let mut streaks = Replay::default();
        for dt in [
            moment(2025, 12, 30, 12),
            moment(2025, 12, 31, 12),
            moment(2026, 1, 1, 12),
            moment(2026, 1, 5, 12),
            moment(2026, 1, 6, 12),
        ] {
            streaks.record(&x, Duration::from_secs(60), dt);
        }
        let m_yesterday = streaks.milestones(date(2026, 1, 7), 5);
        assert_eq!(m_yesterday.streak, 2, "unbroken until today's first play");
        assert_eq!(m_yesterday.longest_streak, 3, "spans new year");
        assert_eq!(streaks.milestones(date(2026, 1, 8), 5).streak, 0);

        // Milestone steps (plays, hours, yearly top artists).
        let mut steps = Replay::default();
        for _ in 0..30 {
            steps.record(&x, Duration::from_secs(1200), moment(2026, 11, 10, 12));
            steps.record(&x, Duration::from_secs(1200), moment(2026, 10, 10, 12));
        }
        let y = song("b", &[(Some("UCy"), "Y")], None);
        for _ in 0..9 {
            steps.record(&y, Duration::from_secs(60), moment(2025, 3, 10, 12));
        }
        let m = steps.milestones(date(2026, 11, 10), 5);
        assert_eq!(m.songs.len(), 1, "9 plays reach no step");
        assert_eq!(m.songs[0].track.id, "a");
        assert_eq!(m.songs[0].plays, 50, "60 plays lands on the 50-play step");
        assert_eq!(m.hours, Some(10), "20 hours lands on the 10-hour step");
        assert_eq!(
            m.top_artists.iter().map(|y| y.year).collect::<Vec<_>>(),
            [2026, 2025]
        );
        assert_eq!(m.top_artists[0].artist.id, "UCx");
    }

    #[test]
    fn imported_plays_use_the_offset_of_their_own_season() {
        // A zone an hour ahead from April to October.
        let summer: OffsetAt = |dt| {
            let hours = i8::from((4..=10).contains(&u8::from(dt.month())));
            time::UtcOffset::from_hms(hours, 0, 0).unwrap()
        };
        let mut replay = Replay::default();
        let read = history_from(&[
            spotify_entry("A", 60_000, "2026-07-01T23:30:00Z"),
            spotify_entry("A", 60_000, "2026-01-15T12:01:00Z"),
        ]);
        assert!(replay.merge_imported(&read, &HashMap::new(), summer));
        let hours = replay.minutes_by_hour(ReplayPeriod::AllTime);
        assert_eq!((hours[0], hours[12], hours[23]), (1, 1, 0));
        assert_eq!(
            replay.minutes_by_day(month(2026, 7))[1],
            1,
            "the 2nd, not the 1st"
        );
    }

    #[test]
    fn imports_history_dedups_spans_and_keeps_unmatched_time() {
        let mut replay = Replay::default();
        let read = history_from(&[
            spotify_entry("A", 200_000, "2026-11-10T12:03:20Z"),
            spotify_entry("A", 200_000, "2026-11-11T12:03:20Z"),
            spotify_entry("B", 100_000, "2026-11-12T21:01:40Z"),
        ]);
        let ranked = replay.importable(&read, UTC);
        let titles: Vec<&str> = ranked.songs().iter().map(|s| s.title.as_str()).collect();
        assert_eq!(titles, ["A", "B"], "most played first");

        let a = song("a", &[(Some("UCb"), "Band")], None);
        let found = HashMap::from([(SongKey::from_row(&ranked.songs()[0]), a)]);
        assert!(replay.merge_imported(&read, &found, UTC));
        let summary = replay.summary(ReplayPeriod::AllTime, 5);
        assert_eq!(ids(&summary.songs), ["a"]);
        assert_eq!(summary.plays, 3, "unmatched play counts in total");
        assert_eq!(summary.minutes, 8);
        assert_eq!(
            replay.minutes_by_day(NOVEMBER),
            [0, 0, 0, 0, 0, 0, 0, 0, 0, 3, 3, 2]
        );
        assert_eq!(replay.minutes_by_hour(ReplayPeriod::AllTime)[21], 2);
        assert!(replay.since().is_none(), "imports don't set since");
        assert!(
            !replay.merge_imported(&read, &found, UTC),
            "re-importing the same file adds nothing"
        );

        // Last.fm overlaps Spotify spans.
        let mut scrobbles = ListeningHistory::with_source(HistorySource::LastFm);
        scrobbles.append("A", "Band", "", moment(2026, 11, 11, 12).unix_timestamp());
        scrobbles.append("C", "Band", "", moment(2026, 11, 20, 12).unix_timestamp());
        let imp = replay.importable(&scrobbles, UTC);
        assert_eq!(
            imp.plays().iter().map(|p| p.at).collect::<Vec<_>>(),
            [moment(2026, 11, 20, 12).unix_timestamp()]
        );

        // Lily's own plays cut off Takeout/Last.fm, but never Spotify.
        let mut own = Replay::default();
        own.record(
            &song("x", &[], None),
            Duration::from_secs(60),
            moment(2026, 11, 20, 12),
        );
        let takeout_json = br#"[
            {"header": "YouTube Music", "title": "Watched Song", "titleUrl": "https://music.youtube.com/watch?v=abc", "subtitles": [{"name": "Band"}], "time": "2026-11-10T12:00:00Z"},
            {"header": "YouTube Music", "title": "Watched Song", "titleUrl": "https://music.youtube.com/watch?v=abc", "subtitles": [{"name": "Band"}], "time": "2026-11-25T12:00:00Z"}
        ]"#;
        let mut takeout = ListeningHistory::new();
        assert!(takeout.read(takeout_json));
        assert_eq!(
            own.importable(&takeout, UTC).plays().len(),
            1,
            "play after since is skipped"
        );
        let spotify_after = history_from(&[spotify_entry("Song", 60_000, "2026-11-25T12:01:00Z")]);
        assert_eq!(
            own.importable(&spotify_after, UTC).plays().len(),
            1,
            "Lily never plays into Spotify"
        );
        assert_eq!(
            own.scrobble_window(moment(2026, 12, 1, 0))
                .map(|(_, to)| to),
            Some(moment(2026, 11, 20, 12).unix_timestamp())
        );

        // Gap between two distant plays allows a middle file later.
        let mut gapped = Replay::default();
        let two = history_from(&[
            spotify_entry("A", 60_000, "2026-01-10T12:01:00Z"),
            spotify_entry("A", 60_000, "2026-03-10T12:01:00Z"),
        ]);
        assert!(gapped.merge_imported(&two, &HashMap::new(), UTC));
        let middle = history_from(&[spotify_entry("A", 60_000, "2026-02-10T12:01:00Z")]);
        assert_eq!(gapped.importable(&middle, UTC).plays().len(), 1);

        // Takeout unmatched plays borrow the average length of matched songs.
        let mut avg_replay = Replay::default();
        let takeout_two = br#"[
            {"header": "YouTube Music", "title": "Watched A", "titleUrl": "https://music.youtube.com/watch?v=1", "subtitles": [{"name": "Band"}], "time": "2026-11-10T12:00:00Z"},
            {"header": "YouTube Music", "title": "Watched B", "titleUrl": "https://music.youtube.com/watch?v=2", "subtitles": [{"name": "Band"}], "time": "2026-11-10T12:05:00Z"}
        ]"#;
        let mut h_two = ListeningHistory::new();
        assert!(h_two.read(takeout_two));
        let found_a = HashMap::from([(
            SongKey::from_row(&h_two.songs()[0]),
            Track {
                duration: Some(240),
                ..song("a", &[], None)
            },
        )]);
        assert!(avg_replay.merge_imported(&h_two, &found_a, UTC));
        assert_eq!(
            avg_replay.summary(ReplayPeriod::AllTime, 5).minutes,
            8,
            "unmatched B borrows A's 4-minute length"
        );

        // Sparse-map hours JSON and `Plays::count_at` / `heard_at` preserve day & hour.
        let sparse = r#"{"months":[{"month":{"year":2026,"month":11},"songs":{},"total":{"plays":1,"ms":120000},"hours":{"9":{"plays":1,"ms":120000}}}],"tracks":{},"imports":[]}"#;
        let parsed: Replay = serde_json::from_str(sparse).unwrap();
        assert_eq!(parsed.minutes_by_hour(ReplayPeriod::AllTime)[9], 2);

        let mut buffered = Plays::default();
        buffered.count_at(
            &song("p", &[], None),
            Duration::from_secs(120),
            moment(2026, 11, 4, 8),
        );
        buffered.heard_at("p", Duration::from_secs(60), moment(2026, 11, 4, 8));
        let mut merged = Replay::default();
        merged.merge(&buffered);
        assert_eq!(merged.minutes_by_day(NOVEMBER), [0, 0, 0, 3]);
        assert_eq!(merged.minutes_by_hour(ReplayPeriod::Month(NOVEMBER))[8], 3);
        assert_eq!(
            merged.since(),
            Some(moment(2026, 11, 4, 8).unix_timestamp())
        );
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
