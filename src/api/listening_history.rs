//! Listening history exports from Spotify, Google Takeout and Last.fm,
//! read into deduplicated songs and timestamped plays for Replay import.

use std::{collections::HashMap, path::Path};

use serde::{
    Deserialize, Serialize,
    de::{IgnoredAny, MapAccess, SeqAccess, Visitor},
};

use super::import::ImportRow;
use crate::i18n::tr;

/// Spotify counts a stream from 30 s; anything shorter is treated as a skip.
const COUNTED_SECS: f64 = 30.0;
/// Cap history export files at 64 MiB so a corrupt file can't exhaust RAM.
const MAX_FILE: u64 = 64 << 20;

/// Where another app's listening history came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistorySource {
    Spotify,
    Takeout,
    #[serde(alias = "lastFM")]
    LastFm,
}

impl HistorySource {
    /// Lily scrobbles to Last.fm and reports plays to YouTube, so those hold its own plays too.
    pub fn holds_lily_plays(self) -> bool {
        self != Self::Spotify
    }
}

/// Hashable key for a history song's `(title, artist, album)` metadata.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SongKey {
    pub title: String,
    pub artist: String,
    pub album: String,
}

impl SongKey {
    pub fn from_row(row: &ImportRow) -> Self {
        Self {
            title: row.title.clone(),
            artist: row.artist.clone(),
            album: row.album.clone(),
        }
    }
}

impl From<&ImportRow> for SongKey {
    fn from(row: &ImportRow) -> Self {
        Self::from_row(row)
    }
}

/// One historical play pointing into `ListeningHistory::songs`.
#[derive(Debug, Clone, PartialEq)]
pub struct HistoryPlay {
    /// Index in `ListeningHistory::songs`.
    pub song: usize,
    /// Start time in Unix seconds.
    pub at: i64,
    /// Duration heard in seconds, or `None` when the source omits play length.
    pub seconds: Option<f64>,
}

/// Another app's plays with each unique song stored once.
#[derive(Debug, Clone, Default)]
pub struct ListeningHistory {
    source: Option<HistorySource>,
    songs: Vec<ImportRow>,
    /// Leading songs worth searching on YouTube; the rest still add time to Replay.
    searched: usize,
    plays: Vec<HistoryPlay>,
    places: HashMap<SongKey, usize>,
    /// Spotify's yearly files repeat its extended history, so only the first kind is accepted.
    extended: Option<bool>,
}

impl ListeningHistory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_source(source: HistorySource) -> Self {
        Self {
            source: Some(source),
            ..Self::default()
        }
    }

    /// Ranked output produced by `Replay::importable`, never appended to further.
    pub(crate) fn ranked(
        source: HistorySource,
        songs: Vec<ImportRow>,
        plays: Vec<HistoryPlay>,
        searched: usize,
    ) -> Self {
        Self {
            source: Some(source),
            songs,
            searched,
            plays,
            places: HashMap::new(),
            extended: None,
        }
    }

    pub fn source(&self) -> Option<HistorySource> {
        self.source
    }

    pub fn songs(&self) -> &[ImportRow] {
        &self.songs
    }

    pub fn plays(&self) -> &[HistoryPlay] {
        &self.plays
    }

    pub fn searched(&self) -> usize {
        self.searched
    }

    pub fn is_empty(&self) -> bool {
        self.plays.is_empty()
    }

    /// Reads a Spotify or Google Takeout JSON file from disk into this history.
    pub fn read_file(&mut self, path: &Path) -> crate::api::Result<bool> {
        let parsed: ParsedHistory = match crate::settings::try_read_json_within(path, MAX_FILE) {
            Ok(parsed) => parsed,
            Err(crate::settings::ReadJsonError::Io(e)) => {
                return Err(tr!("Couldn't read the file: {}", e));
            }
            Err(crate::settings::ReadJsonError::TooLarge) => {
                return Err(tr!("That file is too large to read as listening history.").to_owned());
            }
            Err(crate::settings::ReadJsonError::Invalid(_)) => return Ok(false),
        };
        Ok(self.apply_parsed(parsed))
    }

    #[cfg(test)]
    pub fn read(&mut self, mut data: &[u8]) -> bool {
        if let Some(rest) = data.strip_prefix(b"\xEF\xBB\xBF") {
            data = rest;
        }
        serde_json::from_slice::<ParsedHistory>(data).is_ok_and(|parsed| self.apply_parsed(parsed))
    }

    // Validates the streamed history's source and appends its parsed plays into this history.
    fn apply_parsed(&mut self, parsed: ParsedHistory) -> bool {
        let Some(found) = parsed.found else {
            return false;
        };
        if self.source.is_some_and(|existing| existing != found) {
            return false;
        }
        let is_extended = found == HistorySource::Spotify && parsed.any_extended;
        if self
            .extended
            .is_some_and(|existing| existing != is_extended)
        {
            return false;
        }
        self.source = Some(found);
        self.extended = Some(is_extended);

        if found == HistorySource::Spotify {
            for (row, at, secs) in parsed.spotify {
                self.append_row(row, at, Some(secs));
            }
            return true;
        }

        // Google Takeout: strip the localised wrapper wording and record valid plays.
        let raw_titles: Vec<&str> = parsed.takeout.iter().map(|e| e.title.as_str()).collect();
        let (prefix_chars, suffix_chars) = Self::wording(&raw_titles);
        for entry in &parsed.takeout {
            let Some(clean_title) = strip_chars(&entry.title, prefix_chars, suffix_chars) else {
                continue;
            };
            let Some((artist, at)) = &entry.details else {
                continue;
            };
            self.append(clean_title, artist, "", *at);
        }
        true
    }

    /// Appends one play with no known duration (Google Takeout or Last.fm).
    pub fn append(&mut self, title: &str, artist: &str, album: &str, at: i64) {
        let Some(row) = ImportRow::checked(
            title.trim().to_owned(),
            artist.trim().to_owned(),
            album.trim().to_owned(),
            None,
            None,
        ) else {
            return;
        };
        self.append_row(row, at, None);
    }

    /// Appends Last.fm `RecentTrack` records, tagging this history as `LastFm` if unset.
    pub fn append_lastfm(&mut self, tracks: &[crate::lastfm::RecentTrack]) -> bool {
        if self
            .source
            .is_some_and(|existing| existing != HistorySource::LastFm)
        {
            return false;
        }
        self.source = Some(HistorySource::LastFm);
        for track in tracks {
            self.append(&track.title, &track.artist, &track.album, track.timestamp);
        }
        true
    }

    fn append_row(&mut self, row: ImportRow, at: i64, seconds: Option<f64>) {
        let key = SongKey::from_row(&row);
        let song = match self.places.get(&key) {
            Some(&index) => index,
            None => {
                let index = self.songs.len();
                self.songs.push(row);
                self.places.insert(key, index);
                index
            }
        };
        self.plays.push(HistoryPlay { song, at, seconds });
    }

    /// Detects Takeout's localised wrapper wording ("Watched …", "… angesehen") in char counts.
    pub fn wording(titles: &[&str]) -> (usize, usize) {
        if titles.is_empty() {
            return (0, 0);
        }
        // English is fixed so a shared leading word in song titles isn't trimmed away.
        if titles.iter().all(|t| t.starts_with("Watched ")) {
            return (8, 0);
        }
        let first = titles[0];
        if titles.iter().all(|&t| t == first) {
            return (0, 0);
        }
        let first_chars: Vec<char> = first.chars().collect();
        let mut prefix = first_chars.len();
        let mut suffix = first_chars.len();
        for &title in &titles[1..] {
            if prefix == 0 && suffix == 0 {
                break;
            }
            let chars: Vec<char> = title.chars().collect();
            prefix = first_chars[..prefix]
                .iter()
                .zip(chars.iter())
                .take_while(|(a, b)| a == b)
                .count();
            suffix = first_chars[first_chars.len() - suffix..]
                .iter()
                .rev()
                .zip(chars.iter().rev())
                .take_while(|(a, b)| a == b)
                .count();
        }
        let head = &first_chars[..prefix];
        let tail = &first_chars[first_chars.len() - suffix..];
        let prefix_word = head
            .iter()
            .rposition(|&c| c == ' ')
            .map_or(0, |pos| pos + 1);
        let suffix_word = tail
            .iter()
            .position(|&c| c == ' ')
            .map_or(0, |pos| tail.len() - pos);
        (prefix_word, suffix_word)
    }
}

struct TakeoutEntry {
    title: String,
    details: Option<(String, i64)>,
}

// Holds only the extracted fields needed from a streamed listening history array.
#[derive(Default)]
struct ParsedHistory {
    found: Option<HistorySource>,
    any_extended: bool,
    spotify: Vec<(ImportRow, i64, f64)>,
    takeout: Vec<TakeoutEntry>,
}

impl<'de> Deserialize<'de> for ParsedHistory {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ArrayVisitor;

        impl<'de> Visitor<'de> for ArrayVisitor {
            type Value = ParsedHistory;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a listening history JSON array")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut out = ParsedHistory::default();
                while let Some(entry) = seq.next_element::<RawEntry>()? {
                    if out.found.is_none() {
                        out.found = detect_source(&entry);
                    }
                    if entry.has_ms_played {
                        out.any_extended = true;
                    }
                    if entry.has_ms_played || entry.has_ms_played_yearly {
                        if let Some(play) = spotify_play(&entry) {
                            out.spotify.push(play);
                        }
                    } else if entry.header.as_deref() == Some("YouTube Music")
                        && entry
                            .title_url
                            .as_deref()
                            .is_some_and(|u| u.contains("watch?v="))
                        && let Some(title) = entry.title
                    {
                        let details =
                            entry
                                .time
                                .as_deref()
                                .and_then(parse_iso_timestamp)
                                .map(|at| {
                                    let channel =
                                        entry.first_subtitle.as_deref().unwrap_or_default();
                                    let artist = channel
                                        .strip_suffix(" - Topic")
                                        .unwrap_or(channel)
                                        .to_owned();
                                    (artist, at)
                                });
                        out.takeout.push(TakeoutEntry { title, details });
                    }
                }
                Ok(out)
            }
        }

        deserializer.deserialize_seq(ArrayVisitor)
    }
}

// Skips mismatched JSON value kinds cleanly so tolerant streaming matches Value lookups.
macro_rules! ignore_json_kinds {
    ($de:lifetime, $default:expr; $($kind:ident),+ $(,)?) => {
        $(ignore_json_kinds!(@one $de, $default, $kind);)+
    };
    (@one $de:lifetime, $default:expr, bool) => {
        fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> { Ok($default) }
    };
    (@one $de:lifetime, $default:expr, nums) => {
        fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> { Ok($default) }
        fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> { Ok($default) }
        fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> { Ok($default) }
    };
    (@one $de:lifetime, $default:expr, str) => {
        fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> { Ok($default) }
    };
    (@one $de:lifetime, $default:expr, unit) => {
        fn visit_unit<E>(self) -> Result<Self::Value, E> { Ok($default) }
    };
    (@one $de:lifetime, $default:expr, seq) => {
        fn visit_seq<A: SeqAccess<$de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok($default)
        }
    };
    (@one $de:lifetime, $default:expr, map) => {
        fn visit_map<A: MapAccess<$de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok($default)
        }
    };
}

struct OptStr(Option<String>);

impl<'de> Deserialize<'de> for OptStr {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = OptStr;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(OptStr(Some(v.to_owned())))
            }
            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(OptStr(Some(v)))
            }
            ignore_json_kinds!('de, OptStr(None); bool, nums, unit, seq, map);
        }
        deserializer.deserialize_any(V)
    }
}

struct OptF64(Option<f64>);

impl<'de> Deserialize<'de> for OptF64 {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = OptF64;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
                Ok(OptF64(Some(v)))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(OptF64(Some(v as f64)))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                Ok(OptF64(Some(v as f64)))
            }
            ignore_json_kinds!('de, OptF64(None); bool, str, unit, seq, map);
        }
        deserializer.deserialize_any(V)
    }
}

struct SubtitleName(Option<String>);

impl<'de> Deserialize<'de> for SubtitleName {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        enum SubField {
            Name,
            Ignore,
        }
        impl<'de> Deserialize<'de> for SubField {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                struct F;
                impl Visitor<'_> for F {
                    type Value = SubField;
                    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        f.write_str("a field name")
                    }
                    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                        Ok(if v == "name" {
                            SubField::Name
                        } else {
                            SubField::Ignore
                        })
                    }
                }
                d.deserialize_identifier(F)
            }
        }
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = SubtitleName;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut name = None;
                while let Some(field) = map.next_key::<SubField>()? {
                    match field {
                        SubField::Name => name = map.next_value::<OptStr>()?.0,
                        SubField::Ignore => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(SubtitleName(name))
            }
            ignore_json_kinds!('de, SubtitleName(None); bool, nums, str, unit, seq);
        }
        deserializer.deserialize_any(V)
    }
}

struct FirstSubtitleName(Option<String>);

impl<'de> Deserialize<'de> for FirstSubtitleName {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = FirstSubtitleName;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let Some(first) = seq.next_element::<SubtitleName>()? else {
                    return Ok(FirstSubtitleName(None));
                };
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(FirstSubtitleName(first.0))
            }
            ignore_json_kinds!('de, FirstSubtitleName(None); bool, nums, str, unit, map);
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Default)]
struct RawEntry {
    has_ms_played: bool,
    has_ms_played_yearly: bool,
    has_header: bool,
    has_time: bool,
    ms_played: Option<f64>,
    ts: Option<String>,
    track_name_ext: Option<String>,
    artist_name_ext: Option<String>,
    album_name_ext: Option<String>,
    ms_played_yearly: Option<f64>,
    end_time: Option<String>,
    track_name: Option<String>,
    artist_name: Option<String>,
    header: Option<String>,
    time: Option<String>,
    title: Option<String>,
    title_url: Option<String>,
    first_subtitle: Option<String>,
}

impl<'de> Deserialize<'de> for RawEntry {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        enum Field {
            MsPlayed,
            Ts,
            TrackNameExt,
            ArtistNameExt,
            AlbumNameExt,
            MsPlayedYearly,
            EndTime,
            TrackName,
            ArtistName,
            Header,
            Time,
            Title,
            TitleUrl,
            Subtitles,
            Ignore,
        }
        impl<'de> Deserialize<'de> for Field {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                struct F;
                impl Visitor<'_> for F {
                    type Value = Field;
                    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        f.write_str("a history field name")
                    }
                    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                        Ok(match v {
                            "ms_played" => Field::MsPlayed,
                            "ts" => Field::Ts,
                            "master_metadata_track_name" => Field::TrackNameExt,
                            "master_metadata_album_artist_name" => Field::ArtistNameExt,
                            "master_metadata_album_album_name" => Field::AlbumNameExt,
                            "msPlayed" => Field::MsPlayedYearly,
                            "endTime" => Field::EndTime,
                            "trackName" => Field::TrackName,
                            "artistName" => Field::ArtistName,
                            "header" => Field::Header,
                            "time" => Field::Time,
                            "title" => Field::Title,
                            "titleUrl" => Field::TitleUrl,
                            "subtitles" => Field::Subtitles,
                            _ => Field::Ignore,
                        })
                    }
                }
                d.deserialize_identifier(F)
            }
        }
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = RawEntry;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a history entry")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut e = RawEntry::default();
                while let Some(field) = map.next_key::<Field>()? {
                    match field {
                        Field::MsPlayed => {
                            e.has_ms_played = true;
                            e.ms_played = map.next_value::<OptF64>()?.0;
                        }
                        Field::Ts => e.ts = map.next_value::<OptStr>()?.0,
                        Field::TrackNameExt => e.track_name_ext = map.next_value::<OptStr>()?.0,
                        Field::ArtistNameExt => e.artist_name_ext = map.next_value::<OptStr>()?.0,
                        Field::AlbumNameExt => e.album_name_ext = map.next_value::<OptStr>()?.0,
                        Field::MsPlayedYearly => {
                            e.has_ms_played_yearly = true;
                            e.ms_played_yearly = map.next_value::<OptF64>()?.0;
                        }
                        Field::EndTime => e.end_time = map.next_value::<OptStr>()?.0,
                        Field::TrackName => e.track_name = map.next_value::<OptStr>()?.0,
                        Field::ArtistName => e.artist_name = map.next_value::<OptStr>()?.0,
                        Field::Header => {
                            e.has_header = true;
                            e.header = map.next_value::<OptStr>()?.0;
                        }
                        Field::Time => {
                            e.has_time = true;
                            e.time = map.next_value::<OptStr>()?.0;
                        }
                        Field::Title => e.title = map.next_value::<OptStr>()?.0,
                        Field::TitleUrl => e.title_url = map.next_value::<OptStr>()?.0,
                        Field::Subtitles => {
                            e.first_subtitle = map.next_value::<FirstSubtitleName>()?.0;
                        }
                        Field::Ignore => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(e)
            }
            ignore_json_kinds!('de, RawEntry::default(); bool, nums, str, unit, seq);
        }
        deserializer.deserialize_any(V)
    }
}

fn detect_source(entry: &RawEntry) -> Option<HistorySource> {
    if entry.has_ms_played || entry.has_ms_played_yearly {
        return Some(HistorySource::Spotify);
    }
    if entry.has_header && entry.has_time {
        return Some(HistorySource::Takeout);
    }
    None
}

fn spotify_play(entry: &RawEntry) -> Option<(ImportRow, i64, f64)> {
    let extended = entry.has_ms_played;
    let title = if extended {
        entry.track_name_ext.as_deref()?
    } else {
        entry.track_name.as_deref()?
    }
    .trim();
    let artist = if extended {
        entry.artist_name_ext.as_deref()?
    } else {
        entry.artist_name.as_deref()?
    }
    .trim();
    let album = if extended {
        entry.album_name_ext.as_deref().unwrap_or_default().trim()
    } else {
        ""
    };
    let ms = if extended {
        entry.ms_played?
    } else {
        entry.ms_played_yearly?
    };
    let seconds = ms / 1000.0;
    if !(COUNTED_SECS..86_400.0).contains(&seconds) {
        return None;
    }
    let end = if extended {
        parse_iso_timestamp(entry.ts.as_deref()?)?
    } else {
        parse_spotify_yearly_time(entry.end_time.as_deref()?)?
    };
    let row = ImportRow::checked(
        title.to_owned(),
        artist.to_owned(),
        album.to_owned(),
        None,
        None,
    )?;
    // Spotify timestamps the stream's end, so subtract what was heard for the start time.
    Some((row, end - seconds.round() as i64, seconds))
}

fn parse_iso_timestamp(text: &str) -> Option<i64> {
    time::OffsetDateTime::parse(
        text.trim(),
        &time::format_description::well_known::Iso8601::DEFAULT,
    )
    .ok()
    .map(time::OffsetDateTime::unix_timestamp)
}

/// Parses Spotify Account Data's `"YYYY-MM-DD HH:MM"` UTC timestamps.
fn parse_spotify_yearly_time(text: &str) -> Option<i64> {
    let text = text.trim();
    let iso = format!("{}:00Z", text.replacen(' ', "T", 1));
    parse_iso_timestamp(&iso)
}

fn strip_chars(text: &str, prefix_chars: usize, suffix_chars: usize) -> Option<&str> {
    let total = text.chars().count();
    if total <= prefix_chars + suffix_chars {
        return None;
    }
    let start = text
        .char_indices()
        .nth(prefix_chars)
        .map_or(text.len(), |(i, _)| i);
    let end = text
        .char_indices()
        .nth(total - suffix_chars)
        .map_or(text.len(), |(i, _)| i);
    (start < end).then_some(&text[start..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lastfm::RecentTrack;

    fn utc(year: i32, month: u8, day: u8, hour: u8) -> i64 {
        time::Date::from_calendar_date(year, time::Month::try_from(month).unwrap(), day)
            .unwrap()
            .with_hms(hour, 0, 0)
            .unwrap()
            .assume_utc()
            .unix_timestamp()
    }

    #[test]
    fn reads_spotify_extended_history_skipping_short_plays_and_podcasts() {
        let json = br#"[
            {"ts": "2026-11-10T12:03:20Z", "ms_played": 200000, "master_metadata_track_name": "Song", "master_metadata_album_artist_name": "Band", "master_metadata_album_album_name": "Record"},
            {"ts": "2026-11-10T12:05:00Z", "ms_played": 5000, "master_metadata_track_name": "Skipped", "master_metadata_album_artist_name": "Band", "master_metadata_album_album_name": "Record"},
            {"ts": "2026-11-10T13:00:00Z", "ms_played": 600000, "master_metadata_track_name": null, "master_metadata_album_artist_name": null}
        ]"#;
        let mut h = ListeningHistory::new();
        assert!(h.read(json));
        assert_eq!(h.source(), Some(HistorySource::Spotify));
        assert_eq!(h.songs().len(), 1);
        assert_eq!(h.songs()[0].title, "Song");
        assert_eq!(h.songs()[0].album, "Record");
        assert_eq!(h.plays().len(), 1);
        assert_eq!(h.plays()[0].at, utc(2026, 11, 10, 12));
        assert_eq!(h.plays()[0].seconds, Some(200.0));
    }

    #[test]
    fn reads_spotify_yearly_history_and_refuses_mixing_with_extended() {
        let yearly = br#"[{"endTime": "2026-11-10 12:01", "artistName": "Band", "trackName": "Song", "msPlayed": 60000}]"#;
        let extended = br#"[{"ts": "2026-11-10T12:01:00Z", "ms_played": 60000, "master_metadata_track_name": "Song", "master_metadata_album_artist_name": "Band"}]"#;

        let mut h = ListeningHistory::new();
        assert!(h.read(yearly));
        assert_eq!(h.plays()[0].at, utc(2026, 11, 10, 12));
        assert!(!h.read(extended), "yearly files overlap extended history");

        let mut ext = ListeningHistory::new();
        assert!(ext.read(extended));
        assert!(!ext.read(yearly));
    }

    #[test]
    fn reads_google_takeout_in_any_language_and_skips_youtube_videos() {
        let en = br#"[
            {"header": "YouTube Music", "title": "Watched Song", "titleUrl": "https://music.youtube.com/watch?v=abc", "subtitles": [{"name": "Band - Topic"}], "time": "2026-11-10T12:00:00.250Z"},
            {"header": "YouTube", "title": "Watched Clip", "titleUrl": "https://www.youtube.com/watch?v=def", "time": "2026-11-10T12:00:00Z"}
        ]"#;
        let mut h = ListeningHistory::new();
        assert!(h.read(en));
        assert_eq!(h.source(), Some(HistorySource::Takeout));
        assert_eq!(h.songs().len(), 1);
        assert_eq!(h.songs()[0].title, "Song");
        assert_eq!(h.songs()[0].artist, "Band");
        assert_eq!(h.plays()[0].seconds, None);
        assert!(!h.read(br#"[{"msPlayed": 60000, "trackName": "X", "artistName": "Y", "endTime": "2026-11-10 12:01"}]"#), "refuses mixing sources");

        let fr = br#"[
            {"header": "YouTube Music", "title": "Vous avez regard\u00e9 Song", "titleUrl": "https://music.youtube.com/watch?v=a", "subtitles": [{"name": "Band"}], "time": "2026-11-10T12:00:00Z"},
            {"header": "YouTube Music", "title": "Vous avez regard\u00e9 Other", "titleUrl": "https://music.youtube.com/watch?v=b", "subtitles": [{"name": "Band"}], "time": "2026-11-10T12:05:00Z"}
        ]"#;
        let mut french = ListeningHistory::new();
        assert!(french.read(fr));
        let titles: Vec<&str> = french.songs().iter().map(|s| s.title.as_str()).collect();
        assert_eq!(titles, ["Song", "Other"]);

        assert_eq!(
            ListeningHistory::wording(&["Song angesehen", "Other angesehen"]),
            (0, 10)
        );
        assert_eq!(
            ListeningHistory::wording(&["Watched Love Song", "Watched Love Story"]),
            (8, 0),
            "shared first song word stays intact in English"
        );
    }

    #[test]
    fn appends_lastfm_recent_tracks() {
        let mut h = ListeningHistory::new();
        assert!(h.append_lastfm(&[
            RecentTrack {
                title: "A".into(),
                artist: "Band".into(),
                album: "LP".into(),
                timestamp: 1_762_776_000,
            },
            RecentTrack {
                title: "A".into(),
                artist: "Band".into(),
                album: "LP".into(),
                timestamp: 1_762_776_300,
            },
        ]));
        assert_eq!(h.source(), Some(HistorySource::LastFm));
        assert_eq!(h.songs().len(), 1, "deduplicated into one song entry");
        assert_eq!(h.plays().len(), 2);
    }
}
