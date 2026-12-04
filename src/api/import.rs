//! Playlists from elsewhere: a CSV file (Google Takeout's YouTube Music
//! playlists, or Exportify's Spotify ones) read into rows, each a video ID or
//! a title and artist to search for.

use std::{collections::HashMap, fs::File, io::Read, path::Path};

use crate::i18n::tr;

use super::{
    ArtistRef, Result, Track, is_video_id,
    lyrics::matching::{all_artists, same_album, same_edition, same_name, same_song},
    parse::seconds,
};

/// YouTube's playlist limit.
pub const MAX_ROWS: usize = 5000;
/// Far above any real export.
const MAX_FILE: u64 = 10_000_000;
/// Longer is junk, kept out of searches.
const MAX_FIELD: usize = 500;
/// Wider is no table, and costs a string per comma.
const MAX_FIELDS: usize = 1000;
/// Older Takeout files put the playlist's details above the songs' header.
const HEADER_WITHIN: usize = 20;

/// A playlist's song, by video ID or a title and artist to search.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ImportRow {
    pub title: String,
    pub artist: String,
    /// Empty if none.
    pub album: String,
    /// Seconds, only from a column of known unit.
    pub duration: Option<f64>,
    pub video_id: Option<String>,
}

impl ImportRow {
    /// None without an ID or a title and artist, or with an overlong field.
    pub fn checked(
        title: String,
        artist: String,
        album: String,
        duration: Option<f64>,
        video_id: Option<String>,
    ) -> Option<Self> {
        let named = !title.is_empty() && !artist.is_empty();
        let short = [&title, &artist, &album]
            .iter()
            .all(|f| f.len() <= MAX_FIELD);
        ((video_id.is_some() || named) && short).then(|| Self {
            title,
            artist,
            album,
            // Under a day, so a junk length can't overflow.
            duration: duration.filter(|&d| d > 0.0 && d < 86_400.0),
            video_id,
        })
    }

    /// As the file has it, the ID empty without one.
    pub fn track(&self) -> Track {
        let id = self.video_id.clone().unwrap_or_default();
        Track {
            title: if self.title.is_empty() {
                id.clone()
            } else {
                self.title.clone()
            },
            id,
            artists: (!self.artist.is_empty())
                .then(|| ArtistRef {
                    id: None,
                    name: self.artist.clone(),
                })
                .into_iter()
                .collect(),
            duration: self.duration.map(|d| d.round() as u32),
            ..Default::default()
        }
    }

    pub fn query(&self) -> String {
        format!("{} {}", self.title, self.artist)
    }

    /// The same edition among `songs`: by length, the closest within 3 s,
    /// else the first on the same album or by every artist named.
    pub fn song<'a>(&self, songs: &'a [Track]) -> Option<&'a Track> {
        let (title, artist) = (self.title.as_str(), self.artist.as_str());
        let mut editions = songs.iter().filter(|s| same_edition(&s.title, title));
        if let Some(duration) = self.duration {
            let gap = |s: &Track| {
                s.duration
                    .map_or(f64::MAX, |d| (f64::from(d) - duration).abs())
            };
            // The first of equally close ones, as the search ranks them.
            return editions
                .filter(|s| same_song(s, title, artist, Some(duration)))
                .reduce(|best, s| if gap(s) < gap(best) { s } else { best });
        }
        let album = self.album.as_str();
        editions.find(|s| {
            let on_album = !album.is_empty() && !s.album_name().is_empty();
            same_name(s, title, artist)
                // Spotify often files songs under a single or compilation.
                && (on_album && same_album(s.album_name(), album) || all_artists(s, artist))
        })
    }
}

/// The file's rows, read whole only if within `MAX_FILE`; `true` with them
/// when the file held more than `MAX_ROWS`.
pub fn read(path: &Path) -> Result<(Vec<ImportRow>, bool)> {
    let mut data = Vec::new();
    File::open(path)
        .and_then(|file| file.take(MAX_FILE + 1).read_to_end(&mut data))
        .map_err(|e| tr!("Couldn't read the file: {}", e))?;
    if data.len() as u64 > MAX_FILE {
        return Err(tr!("The file is too big to be a playlist.").into());
    }
    Ok(rows(&data))
}

/// The rows under the first header naming a video ID or a title and artist,
/// with whether more than `MAX_ROWS` were left out.
fn rows(data: &[u8]) -> (Vec<ImportRow>, bool) {
    let mut columns = None;
    let mut before = 0;
    let mut rows = Vec::new();
    let mut cut = false;
    let whole = each_record(data, |record| {
        let Some(found) = &columns else {
            columns = Columns::new(record);
            before += 1;
            return columns.is_some() || before < HEADER_WITHIN;
        };
        let Some(row) = found.row(record) else {
            return true;
        };
        if rows.len() == MAX_ROWS {
            cut = true;
            return false;
        }
        rows.push(row);
        true
    });
    // A record too wide means it isn't a playlist.
    if whole {
        (rows, cut)
    } else {
        (Vec::new(), false)
    }
}

/// The row indices of each search the rows need, in file order: one per
/// title and artist, rows with a video ID needing none.
pub fn searches(rows: &[ImportRow]) -> Vec<Vec<usize>> {
    let mut asking: HashMap<(&str, &str), usize> = HashMap::new();
    let mut searches: Vec<Vec<usize>> = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        if row.video_id.is_some() {
            continue;
        }
        let at = *asking.entry((&row.title, &row.artist)).or_insert_with(|| {
            searches.push(Vec::new());
            searches.len() - 1
        });
        searches[at].push(i);
    }
    searches
}

/// Each field's column, by name in any case.
struct Columns {
    video_id: Option<usize>,
    title: Option<usize>,
    artist: Option<usize>,
    album: Option<usize>,
    milliseconds: Option<usize>,
    clock: Option<usize>,
}

impl Columns {
    fn new(header: &[String]) -> Option<Self> {
        let keys: Vec<String> = header
            .iter()
            .map(|name| {
                (name.chars())
                    .filter(char::is_ascii_alphanumeric)
                    .map(|c| c.to_ascii_lowercase())
                    .collect()
            })
            .collect();
        let column = |names: &[&str]| keys.iter().position(|key| names.contains(&key.as_str()));
        let columns = Self {
            video_id: column(&["videoid"]),
            title: column(&[
                "trackname",
                "tracktitle",
                "title",
                "songtitle",
                "songname",
                "song",
                "name",
                "track",
            ]),
            artist: column(&[
                "artistnames",
                "artistname",
                "artistname1",
                "artist",
                "artists",
                "songartist",
            ]),
            album: column(&["albumname", "album", "albumtitle"]),
            milliseconds: column(&["trackdurationms", "durationms", "lengthms"]),
            clock: column(&["duration", "length", "time"]),
        };
        let named = columns.title.is_some() && columns.artist.is_some();
        (columns.video_id.is_some() || named).then_some(columns)
    }

    fn row(&self, record: &[String]) -> Option<ImportRow> {
        let field =
            |column: Option<usize>| column.and_then(|i| record.get(i)).map_or("", |f| f.trim());
        let video_id = Some(field(self.video_id))
            .filter(|id| is_video_id(id))
            .map(str::to_owned);
        let duration = (field(self.milliseconds).parse::<f64>().ok())
            .map(|ms| ms / 1000.0)
            .or_else(|| seconds(field(self.clock)).map(f64::from));
        ImportRow::checked(
            field(self.title).to_owned(),
            // Exportify escapes commas within names.
            field(self.artist).replace("\\,", ","),
            field(self.album).to_owned(),
            duration,
            video_id,
        )
    }
}

/// Hands `take` each record of comma-separated `data`, read tolerantly, until
/// it answers false; false should a record be wider than `MAX_FIELDS`.
fn each_record(data: &[u8], mut take: impl FnMut(&[String]) -> bool) -> bool {
    // Spreadsheets save UTF-16.
    let utf16 = match data {
        [0xFF, 0xFE, rest @ ..] => Some((rest, u16::from_le_bytes as fn([u8; 2]) -> u16)),
        [0xFE, 0xFF, rest @ ..] => Some((rest, u16::from_be_bytes as fn([u8; 2]) -> u16)),
        _ => None,
    };
    if let Some((rest, unit)) = utf16 {
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| unit(pair))
            .collect();
        return each_record(String::from_utf16_lossy(&units).as_bytes(), take);
    }
    let data = data.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(data);
    let mut record: Vec<String> = Vec::new();
    let mut field = Vec::new();
    let mut quoted = false;
    let end_field = |record: &mut Vec<String>, field: &mut Vec<u8>| {
        record.push(String::from_utf8_lossy(field).into_owned());
        field.clear();
    };
    let mut bytes = data.iter().copied().peekable();
    while let Some(byte) = bytes.next() {
        if quoted {
            if byte != b'"' {
                field.push(byte);
            } else if bytes.next_if_eq(&b'"').is_some() {
                field.push(b'"');
            } else {
                quoted = false;
            }
            continue;
        }
        match byte {
            b'"' if field.is_empty() => quoted = true,
            b',' => {
                if record.len() + 1 >= MAX_FIELDS {
                    return false;
                }
                end_field(&mut record, &mut field);
            }
            b'\r' | b'\n' => {
                if byte == b'\r' {
                    bytes.next_if_eq(&b'\n');
                }
                end_field(&mut record, &mut field);
                // Blank lines are passed over.
                if record != [""] && !take(&record) {
                    return true;
                }
                record.clear();
            }
            // A quote within a field is kept.
            _ => field.push(byte),
        }
    }
    end_field(&mut record, &mut field);
    if record != [""] {
        take(&record);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn records(text: &[u8]) -> Vec<Vec<String>> {
        let mut found = Vec::new();
        each_record(text, |r| {
            found.push(r.to_vec());
            true
        });
        found
    }

    #[test]
    fn reads_quoted_fields_and_any_line_ending() {
        let text = b"\xEF\xBB\xBFa,\"b, \"\"c\"\"\",d\r\n\r\n\"multi\nline\",e\"f\rlast,";
        assert_eq!(
            records(text),
            [
                vec!["a", "b, \"c\"", "d"],
                vec!["multi\nline", "e\"f"],
                vec!["last", ""],
            ]
        );
        assert!(records(b"").is_empty());
    }

    #[test]
    fn reads_utf16_and_refuses_what_is_too_wide() {
        let mut utf16 = vec![0xFF, 0xFE];
        utf16.extend("é,b\n".encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(records(&utf16), [vec!["é", "b"]]);
        let wide = ",".repeat(MAX_FIELDS);
        assert!(!each_record(wide.as_bytes(), |_| true));
    }

    #[test]
    fn reads_exportify_and_takeout_files() {
        let exportify = "Track URI,Track Name,Artist Name(s),Album Name,Track Duration (ms)\n\
            spotify:track:1,Get Lucky,\"Daft Punk,Pharrell Williams\",Random Access Memories,369626\n\
            spotify:track:2,\"Comma\\, Song\",\"Me\\, Myself\",,abc\n\
            spotify:track:3,,Nobody,,1000\n";
        let (rows, cut) = rows(exportify.as_bytes());
        assert!(!cut);
        assert_eq!(rows.len(), 2, "a row without a title is passed over");
        assert_eq!(rows[0].artist, "Daft Punk,Pharrell Williams");
        assert_eq!(rows[0].duration, Some(369.626));
        assert_eq!(rows[1].title, "Comma\\, Song", "only artists are escaped");
        assert_eq!(rows[1].artist, "Me, Myself");
        assert_eq!(rows[1].duration, None);

        let takeout = "Playlist Id,Channel Id,Time Created,Title\n\
            PLx,UCx,2020,Mine\n\
            \n\
            Video Id,Time Added\n\
            dQw4w9WgXcQ ,2020\n\
            not-an-id,2020\n";
        let (rows, _) = super::rows(takeout.as_bytes());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].video_id.as_deref(), Some("dQw4w9WgXcQ"));
        assert_eq!(rows[0].track().title, "dQw4w9WgXcQ");

        let clock = "Title,Artist,Duration\nSong,Band,3:21\n";
        assert_eq!(super::rows(clock.as_bytes()).0[0].duration, Some(201.0));
        assert!(super::rows(b"just,some\nwords,here\n").0.is_empty());
    }

    #[test]
    fn cuts_at_a_playlists_length() {
        let mut text = String::from("Title,Artist\n");
        for i in 0..=MAX_ROWS {
            text.push_str(&format!("Song {i},Band\n"));
        }
        let (rows, cut) = rows(text.as_bytes());
        assert_eq!(rows.len(), MAX_ROWS);
        assert!(cut);
    }

    #[test]
    fn searches_once_per_title_and_artist() {
        let row = |title: &str, album: &str| ImportRow {
            title: title.into(),
            artist: "Band".into(),
            album: album.into(),
            ..Default::default()
        };
        let id = ImportRow {
            video_id: Some("dQw4w9WgXcQ".into()),
            ..Default::default()
        };
        let rows = [row("A", ""), id, row("B", ""), row("A", "Hits")];
        assert_eq!(searches(&rows), [vec![0, 3], vec![2]]);
    }

    fn song(id: &str, title: &str, artists: &[&str], album: &str, seconds: u32) -> Track {
        Track {
            id: id.into(),
            title: title.into(),
            artists: (artists.iter())
                .map(|name| ArtistRef {
                    id: None,
                    name: (*name).into(),
                })
                .collect(),
            album: Some(("MPREb".into(), album.into())),
            duration: Some(seconds),
            ..Default::default()
        }
    }

    #[test]
    fn matches_the_closest_length_then_album_or_every_artist() {
        let songs = [
            song("8d", "Song (8D Audio)", &["Band"], "Hits", 200),
            song("far", "Song", &["Band"], "Hits", 202),
            song("near", "Song", &["Band"], "Hits", 200),
            song("guest", "Song", &["Band", "Guest"], "Single", 180),
        ];
        let row = |artist: &str, album: &str, duration| ImportRow {
            title: "Song".into(),
            artist: artist.into(),
            album: album.into(),
            duration,
            ..Default::default()
        };
        let id = |row: ImportRow| row.song(&songs).map(|s| s.id.as_str());
        assert_eq!(id(row("Band", "", Some(200.4))), Some("near"));
        assert_eq!(id(row("Band", "", Some(190.0))), None, "too far");
        assert_eq!(id(row("Band", "Hits (Deluxe)", None)), Some("far"));
        assert_eq!(id(row("Band, Guest", "Other", None)), Some("guest"));
        assert_eq!(id(row("Other", "", None)), None);
    }
}
