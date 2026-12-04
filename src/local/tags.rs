//! Reads a file's tags, length and cover art through Symphonia.

use std::{fs::File, io, path::Path};

use symphonia::core::{
    errors::Error,
    formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType, probe::Hint},
    io::MediaSourceStream,
    meta::{MetadataRevision, StandardTag, StandardVisualKey, Tag, Visual},
    units::Timestamp,
};

use super::Song;
use crate::api::{ArtistRef, Track};

/// What the decoders built in play.
const EXTENSIONS: [&str; 9] = [
    "flac", "m4a", "mka", "mp3", "oga", "ogg", "opus", "wav", "webm",
];

pub(super) fn is_audio(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| EXTENSIONS.iter().any(|x| x.eq_ignore_ascii_case(e)))
}

pub(super) fn is_flac(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("flac"))
}

/// The file's reader, or `None` should it not be audio. A file that can't be
/// read just now, as on a share that dropped, is an error.
fn probe(path: &Path) -> io::Result<Option<Box<dyn FormatReader>>> {
    let file = File::open(path)?;
    let mut hint = Hint::new();
    if let Some(extension) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(extension);
    }
    let stream = MediaSourceStream::new(Box::new(file), Default::default());
    let probe = symphonia::default::get_probe();
    match probe.probe(&hint, stream, FormatOptions::default(), Default::default()) {
        Ok(format) => Ok(Some(format)),
        // Running out is what a file that isn't audio does.
        Err(Error::IoError(e)) if e.kind() != io::ErrorKind::UnexpectedEof => Err(e),
        Err(e) => {
            log::debug!("unreadable audio file: {e}");
            Ok(None)
        }
    }
}

/// Every revision of the file's metadata, oldest first: tags found ahead of
/// the container, such as an MP3's ID3, then the container's own.
fn revisions(format: &mut dyn FormatReader, mut each: impl FnMut(&MetadataRevision)) {
    let mut metadata = format.metadata();
    loop {
        if let Some(revision) = metadata.current() {
            each(revision);
        }
        if metadata.pop().is_none() {
            break;
        }
    }
}

fn tags(revision: &MetadataRevision) -> impl Iterator<Item = &Tag> {
    let per_track = revision.per_track.iter().flat_map(|t| &t.metadata.tags);
    revision.media.tags.iter().chain(per_track)
}

fn visuals(revision: &MetadataRevision) -> impl Iterator<Item = &Visual> {
    let per_track = revision.per_track.iter().flat_map(|t| &t.metadata.visuals);
    revision.media.visuals.iter().chain(per_track)
}

#[derive(Default)]
pub(super) struct Tags {
    title: Option<String>,
    artists: Vec<String>,
    album_artist: Option<String>,
    album: Option<String>,
    track_nr: Option<u16>,
    disc: Option<u16>,
    gain: Option<f32>,
}

impl Tags {
    /// Keeps the first of each, as later revisions repeat earlier ones.
    fn add(&mut self, tag: &Tag) {
        match &tag.std {
            Some(StandardTag::TrackTitle(s)) => {
                self.title.get_or_insert_with(|| s.trim().to_owned());
            }
            Some(StandardTag::Artist(s)) => {
                let name = s.trim();
                if !name.is_empty() && !self.artists.iter().any(|a| a == name) {
                    self.artists.push(name.to_owned());
                }
            }
            Some(StandardTag::AlbumArtist(s)) => {
                self.album_artist.get_or_insert_with(|| s.trim().to_owned());
            }
            Some(StandardTag::Album(s)) => {
                self.album.get_or_insert_with(|| s.trim().to_owned());
            }
            Some(StandardTag::TrackNumber(n)) => {
                self.track_nr = self.track_nr.or(u16::try_from(*n).ok());
            }
            Some(StandardTag::DiscNumber(n)) => {
                self.disc = self.disc.or(u16::try_from(*n).ok());
            }
            Some(StandardTag::ReplayGainTrackGain(text)) if self.gain.is_none() => {
                // As "-7.53 dB", or without the space.
                let unit = |c: char| c.is_alphabetic() || c.is_whitespace();
                let db = text.trim_end_matches(unit).trim().parse().ok();
                self.gain = db.filter(|db: &f32| db.is_finite());
            }
            _ => {}
        }
    }
}

/// The file as a song. Its cover is only noted here, and read as it shows.
pub(super) fn read_song(path: &Path) -> io::Result<Option<Song>> {
    let Some(mut format) = probe(path)? else {
        return Ok(None);
    };
    // Matroska gives the length for the whole file only.
    let track_time = format
        .default_track(TrackType::Audio)
        .and_then(|t| t.time_base?.calc_duration(t.duration?));
    let media = format.media_info();
    let mut time = track_time
        .or_else(|| media.time_base?.calc_duration(media.duration?))
        .map(|t| t.as_secs_f64());
    if is_flac(path)
        && let Some(played) = played_secs(format.as_mut())
    {
        time = Some(played);
    }
    let mut found = Tags::default();
    let mut cover = false;
    revisions(format.as_mut(), |revision| {
        tags(revision).for_each(|t| found.add(t));
        cover |= visuals(revision).next().is_some();
    });
    Ok(song(path, found, cover, time))
}

/// A FLAC cut short still lists its whole length, but plays only to its last
/// whole frame, which is then its length. A whole one's last frame is found
/// by a seek, so only a cut one is read through. One that can't be read just
/// now keeps the length it lists.
fn played_secs(format: &mut dyn FormatReader) -> Option<f64> {
    let track = format.default_track(TrackType::Audio)?;
    let (track_id, base, frames) = (track.id, track.time_base?, track.num_frames?);
    let last = Timestamp::new(i64::try_from(frames.checked_sub(1)?).ok()?);
    let seek = |format: &mut dyn FormatReader, ts| {
        format.seek(SeekMode::Coarse, SeekTo::Timestamp { ts, track_id })
    };
    // Running out is a cut; any other read error, as a share dropping, isn't.
    // A seek's search landing inside a whole file's long last frame runs out
    // too, so that file is read through, once, for its right length.
    let failed =
        |e: &Error| matches!(e, Error::IoError(e) if e.kind() != io::ErrorKind::UnexpectedEof);
    match seek(format, last) {
        Err(e) if !failed(&e) => {}
        _ => return None,
    }
    seek(format, Timestamp::new(0)).ok()?;
    let mut end = 0;
    loop {
        match format.next_packet() {
            Ok(Some(packet)) => {
                end = end.max(packet.pts.get().saturating_add_unsigned(packet.dur.get()));
            }
            Err(e) if failed(&e) => return None,
            _ => break,
        }
    }
    Some(base.calc_time(Timestamp::new(end))?.as_secs_f64())
}

/// The song `found` tells of: its path is its ID, and an untagged file goes
/// by its name.
pub(super) fn song(path: &Path, found: Tags, cover: bool, seconds: Option<f64>) -> Option<Song> {
    let id = path.to_str()?.to_owned();
    let present = |s: Option<String>| s.filter(|s| !s.is_empty());
    let title =
        present(found.title).or_else(|| Some(path.file_stem()?.to_string_lossy().into_owned()))?;
    let album_artist = present(found.album_artist);
    let mut artists = found.artists;
    if artists.is_empty() {
        artists.extend(album_artist.clone());
    }
    let track = Track {
        title,
        artists: artists
            .into_iter()
            .map(|name| ArtistRef { id: None, name })
            .collect(),
        // Named for itself, so tracks of one album follow on gaplessly.
        album: present(found.album).map(|name| (name.clone(), name)),
        duration: seconds.map(|s| s.round() as u32),
        thumb: None,
        track_nr: found.track_nr,
        id,
        video: false,
        upload: false,
        episode: None,
        set_video_id: None,
    };
    Some(Song {
        by: album_artist.unwrap_or_else(|| track.artist_names()),
        disc: found.disc.unwrap_or(0),
        cover,
        gain: found.gain,
        track,
    })
}

/// A picture, or the front cover inside an audio file. Blocking.
pub fn artwork(path: &Path) -> Option<Vec<u8>> {
    if !is_audio(path) {
        return std::fs::read(path).ok();
    }
    let mut format = probe(path).ok().flatten()?;
    let mut cover: Option<Vec<u8>> = None;
    let mut front = false;
    revisions(format.as_mut(), |revision| {
        for visual in visuals(revision) {
            let is_front = visual.usage == Some(StandardVisualKey::FrontCover);
            if cover.is_none() || (is_front && !front) {
                cover = Some(visual.data.to_vec());
                front = is_front;
            }
        }
    });
    cover
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_audio_by_its_extension() {
        assert!(is_audio(Path::new(r"C:\Music\a.FLAC")));
        assert!(is_audio(Path::new(r"C:\Music\b.mp3")));
        assert!(!is_audio(Path::new(r"C:\Music\cover.jpg")));
        assert!(!is_audio(Path::new(r"C:\Music\notes")));
    }

    #[test]
    fn a_cut_flac_is_as_long_as_it_plays() {
        use crate::local::tests::{FLAC_BLOCK, FLAC_FRAME, FLAC_HEAD, flac, secs};
        // 20 frames of 0.512 s; a value under 256 never makes a sync code.
        let samples: Vec<i16> = (0..20 * FLAC_BLOCK).map(|i| (i % 200) as i16).collect();
        let mut bytes = flac(&samples, &[]);
        // A seek table, as flac writes, whose last point, at frame 16, the cut loses.
        bytes[4] &= 0x7F;
        let mut table = vec![0x83, 0, 0, 18];
        table.extend((16 * FLAC_BLOCK as u64).to_be_bytes());
        table.extend((16 * FLAC_FRAME as u64).to_be_bytes());
        table.extend((FLAC_BLOCK as u16).to_be_bytes());
        let head = FLAC_HEAD + table.len();
        bytes.splice(FLAC_HEAD..FLAC_HEAD, table);
        let dir = std::env::temp_dir().join(format!("lily-cut-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (whole, cut) = (dir.join("whole.flac"), dir.join("cut.flac"));
        std::fs::write(&whole, &bytes).unwrap();
        std::fs::write(&cut, &bytes[..head + FLAC_FRAME * 21 / 2]).unwrap();
        let lengths = (secs(&whole), secs(&cut));
        std::fs::remove_dir_all(&dir).unwrap();
        // 10 whole frames of the cut one play.
        assert_eq!(lengths, (Some(10), Some(5)));
    }

    #[test]
    fn reads_replaygain() {
        use crate::local::tests::{FLAC_BLOCK, flac};
        let samples = [0; FLAC_BLOCK];
        let path = std::env::temp_dir().join(format!("lily-gain-{}.flac", std::process::id()));
        let read = |comments: &[&str]| {
            std::fs::write(&path, flac(&samples, comments)).unwrap();
            read_song(&path).unwrap().unwrap().gain
        };
        let found = [
            read(&["REPLAYGAIN_TRACK_GAIN=-7.5 dB"]),
            read(&["REPLAYGAIN_TRACK_GAIN=+1.5dB"]),
            read(&[]),
        ];
        std::fs::remove_file(&path).unwrap();
        assert_eq!(found, [Some(-7.5), Some(1.5), None]);
    }
}
