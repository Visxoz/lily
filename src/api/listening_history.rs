//! Listening history exports from Spotify, Google Takeout and Last.fm,
//! read into deduplicated songs and timestamped plays for Replay import.

use std::{collections::HashMap, fs::File, io::Read, path::Path};

use serde::{Deserialize, Serialize};
use serde_json::Value;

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
        let mut data = Vec::new();
        File::open(path)
            .and_then(|file| file.take(MAX_FILE + 1).read_to_end(&mut data))
            .map_err(|e| tr!("Couldn't read the file: {}", e))?;
        if data.len() as u64 > MAX_FILE {
            return Err(tr!("That file is too large to read as listening history.").to_owned());
        }
        Ok(self.read(&data))
    }

    /// Adds a Spotify or Google Takeout JSON file's plays; false for any other file or mixed source.
    pub fn read(&mut self, data: &[u8]) -> bool {
        let data = data.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(data);
        let Ok(Value::Array(entries)) = serde_json::from_slice::<Value>(data) else {
            return false;
        };
        let Some(found) = entries.iter().find_map(detect_source) else {
            return false;
        };
        if self.source.is_some_and(|existing| existing != found) {
            return false;
        }
        let is_extended =
            found == HistorySource::Spotify && entries.iter().any(|e| e.get("ms_played").is_some());
        if self
            .extended
            .is_some_and(|existing| existing != is_extended)
        {
            return false;
        }
        self.source = Some(found);
        self.extended = Some(is_extended);

        if found == HistorySource::Spotify {
            for entry in &entries {
                if let Some((row, at, secs)) = spotify_play(entry) {
                    self.append_row(row, at, Some(secs));
                }
            }
            return true;
        }

        // Google Takeout: keep YouTube Music entries only, skipping regular YouTube videos.
        let watched: Vec<&Value> = entries
            .iter()
            .filter(|e| {
                e.get("header").and_then(Value::as_str) == Some("YouTube Music")
                    && e.get("titleUrl")
                        .and_then(Value::as_str)
                        .is_some_and(|u| u.contains("watch?v="))
            })
            .collect();
        let raw_titles: Vec<&str> = watched
            .iter()
            .filter_map(|e| e.get("title").and_then(Value::as_str))
            .collect();
        let (prefix_chars, suffix_chars) = Self::wording(&raw_titles);
        for entry in watched {
            let Some(title) = entry.get("title").and_then(Value::as_str) else {
                continue;
            };
            let Some(clean_title) = strip_chars(title, prefix_chars, suffix_chars) else {
                continue;
            };
            let Some(at) = entry
                .get("time")
                .and_then(Value::as_str)
                .and_then(parse_iso_timestamp)
            else {
                continue;
            };
            let channel = entry
                .get("subtitles")
                .and_then(Value::as_array)
                .and_then(|subs| subs.first())
                .and_then(|s| s.get("name"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let artist = channel.strip_suffix(" - Topic").unwrap_or(channel);
            self.append(clean_title, artist, "", at);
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

fn detect_source(entry: &Value) -> Option<HistorySource> {
    if entry.get("ms_played").is_some() || entry.get("msPlayed").is_some() {
        return Some(HistorySource::Spotify);
    }
    if entry.get("header").is_some() && entry.get("time").is_some() {
        return Some(HistorySource::Takeout);
    }
    None
}

fn spotify_play(entry: &Value) -> Option<(ImportRow, i64, f64)> {
    let extended = entry.get("ms_played").is_some();
    let title = entry
        .get(if extended {
            "master_metadata_track_name"
        } else {
            "trackName"
        })
        .and_then(Value::as_str)?
        .trim();
    let artist = entry
        .get(if extended {
            "master_metadata_album_artist_name"
        } else {
            "artistName"
        })
        .and_then(Value::as_str)?
        .trim();
    let album = if extended {
        entry
            .get("master_metadata_album_album_name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
    } else {
        ""
    };
    let ms = entry
        .get(if extended { "ms_played" } else { "msPlayed" })
        .and_then(Value::as_f64)?;
    let seconds = ms / 1000.0;
    if !(COUNTED_SECS..86_400.0).contains(&seconds) {
        return None;
    }
    let end = if extended {
        entry
            .get("ts")
            .and_then(Value::as_str)
            .and_then(parse_iso_timestamp)?
    } else {
        let raw = entry.get("endTime").and_then(Value::as_str)?;
        parse_spotify_yearly_time(raw)?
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
