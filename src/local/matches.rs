//! The user's own FLAC files by the YouTube song each holds, so the song plays
//! from its file. Built from the folders' scan, so no name leaves the PC.

use std::{
    collections::{HashMap, HashSet},
    sync::{Mutex, PoisonError},
};

use super::{Library, Song, tags};
use crate::api::{Track, lyrics::matching};

struct File {
    path: String,
    title: String,
    artists: String,
    /// The album's name as `matching::parts` has it, empty for none.
    album: String,
    secs: u32,
    /// How much louder than YouTube's reference it is, by YouTube's measure,
    /// from its ReplayGain track gain, which aims 4 dB under that.
    loudness: Option<f32>,
}

/// Each FLAC by its title's name and versions, as `matching::parts` has them,
/// so a song looks up only files that may hold it.
pub struct Matches {
    files: HashMap<(String, u32), Vec<File>>,
    /// Files that didn't answer in time, as on a share gone to sleep since
    /// it was read, passed over until the folders are read again.
    stalled: Mutex<HashSet<String>>,
}

impl Matches {
    /// The FLAC files `library` lists that have a length, without which one
    /// recording can't be told from another.
    pub fn new(library: &Library) -> Self {
        let mut files: HashMap<_, Vec<File>> = HashMap::new();
        for (path, (_, song)) in &library.files {
            if let Some(Song { track, gain, .. }) = song
                && let Some(secs) = track.duration
                && tags::is_flac(path)
                // Those in a folder that is away aren't listed, nor played.
                && !library.away.iter().any(|dir| path.starts_with(dir))
            {
                files
                    .entry(matching::parts(&track.title))
                    .or_default()
                    .push(File {
                        path: track.id.clone(),
                        title: track.title.clone(),
                        artists: track.artist_names(),
                        album: album(track),
                        secs,
                        loudness: gain.map(|db| -(db + 4.0)),
                    });
            }
        }
        Self {
            files,
            stalled: Mutex::default(),
        }
    }

    /// The file of `song`, with its loudness: the same name, version and
    /// edition, a shared artist and within 3 s, on its album first, then the
    /// nearest in length.
    pub fn find(&self, song: &Track) -> Option<(&str, Option<f32>)> {
        // A video's sound is its own.
        if song.video {
            return None;
        }
        let (album, secs) = (album(song), song.duration?);
        let stalled = self.stalled.lock().unwrap_or_else(PoisonError::into_inner);
        self.files
            .get(&matching::parts(&song.title))?
            .iter()
            .filter(|f| {
                !stalled.contains(&f.path)
                    && matching::same_song(song, &f.title, &f.artists, Some(f64::from(f.secs)))
            })
            .min_by_key(|f| (f.album != album, f.secs.abs_diff(secs)))
            .map(|f| (f.path.as_str(), f.loudness))
    }

    /// Passes over the file at `path` from now on.
    pub fn stall(&self, path: &str) {
        (self.stalled.lock().unwrap_or_else(PoisonError::into_inner)).insert(path.to_owned());
    }
}

fn album(track: &Track) -> String {
    matching::parts(track.album_name()).0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::ArtistRef;

    fn track(id: &str, title: &str, artist: &str, album: &str, secs: u32) -> Track {
        Track {
            id: id.into(),
            title: title.into(),
            artists: vec![ArtistRef {
                id: None,
                name: artist.into(),
            }],
            album: Some((album.into(), album.into())),
            duration: Some(secs),
            ..Default::default()
        }
    }

    #[test]
    fn finds_the_song_on_its_album_first() {
        let mut library = Library {
            away: [r"C:\Away".into()].into(),
            ..Default::default()
        };
        for track in [
            track(r"C:\M\hits.flac", "Song", "The Band", "Greatest Hits", 200),
            track(r"C:\M\album.flac", "Song", "The Band", "Album", 203),
            track(r"C:\M\album.mp3", "Song", "The Band", "Album", 200),
            track(r"C:\Away\album.flac", "Song", "The Band", "Album", 201),
            track(r"C:\M\other.flac", "Song", "Other Band", "Album", 200),
            track(r"C:\M\live.flac", "Song (Live)", "The Band", "Album", 200),
            track(r"C:\M\clean.flac", "Song (Clean)", "The Band", "Album", 200),
        ] {
            let song = Song {
                by: String::new(),
                disc: 0,
                cover: false,
                gain: (track.id == r"C:\M\album.flac").then_some(-7.5),
                track,
            };
            let path = song.track.id.clone().into();
            library.files.insert(path, (Default::default(), Some(song)));
        }
        let files = Matches::new(&library);
        let song = |title: &str, artist: &str, album: &str, secs| Track {
            id: "dQw4w9WgXcQ".into(),
            ..track("", title, artist, album, secs)
        };
        let find = |song: Track| files.find(&song).map(|(path, db)| (path.to_owned(), db));
        assert_eq!(
            find(song("Song", "The Band - Topic", "Album", 201)),
            Some((r"C:\M\album.flac".into(), Some(3.5))),
            "not the one away, and as loud as its ReplayGain says"
        );
        assert_eq!(
            find(song("Song", "The Band", "Single", 201)),
            Some((r"C:\M\hits.flac".into(), None)),
            "off its album, the nearest in length"
        );
        assert_eq!(
            find(song("Song (Clean)", "The Band", "Album", 200)),
            Some((r"C:\M\clean.flac".into(), None))
        );
        // Too long, then by someone else.
        assert_eq!(find(song("Song", "The Band", "Album", 210)), None);
        assert_eq!(find(song("Song", "Someone", "Album", 200)), None);
        let video = Track {
            video: true,
            ..song("Song", "The Band", "Album", 200)
        };
        assert_eq!(find(video), None);
        files.stall(r"C:\M\album.flac");
        assert_eq!(
            find(song("Song", "The Band", "Album", 201)),
            Some((r"C:\M\hits.flac".into(), None)),
            "one that stalled is passed over"
        );
    }
}
