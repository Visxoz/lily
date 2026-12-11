//! Reads tags, length, embedded lyrics and cover art via Symphonia.
//! Falls back to a raw MP4 `ilst` walk for QuickTime `meta` and `iTunSMPB` gapless tags.

use std::{
    fs::File,
    io::{self, BufReader, Read, Seek, SeekFrom},
    path::Path,
};

use symphonia::core::{
    codecs::{
        CodecParameters, CodecProfile,
        audio::well_known::{
            CODEC_ID_AAC, CODEC_ID_ALAC, CODEC_ID_FLAC,
            profiles::{CODEC_PROFILE_AAC_HE, CODEC_PROFILE_AAC_HE_V2},
        },
    },
    errors::Error,
    formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType, probe::Hint},
    io::MediaSourceStream,
    meta::{MetadataRevision, RawValue, StandardTag, StandardVisualKey, Tag, Visual},
    units::Timestamp,
};

use super::Song;
use crate::api::{ArtistRef, Lyrics, Rating, Track};

/// What the decoders built in play.
const EXTENSIONS: [&str; 9] = [
    "flac", "m4a", "mka", "mp3", "oga", "ogg", "opus", "wav", "webm",
];
/// Rejects embedded pictures larger than this before touching an image decoder.
pub(super) const MAX_COVER_BYTES: usize = 8 << 20;

pub(super) fn is_audio(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| EXTENSIONS.iter().any(|x| x.eq_ignore_ascii_case(e)))
}

pub(super) fn is_flac(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("flac"))
}

pub(super) fn is_m4a(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("m4a"))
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
    itunsmpb: Option<String>,
}

/// Strips any `namespace:` prefix on MP4 freeform keys such as `com.apple.iTunes:iTunSMPB`.
fn raw_key_name(key: &str) -> &str {
    key.rsplit_once(':').map_or(key, |(_, name)| name)
}

fn parse_gain(text: &str) -> Option<f32> {
    // As "-7.53 dB", or without the space.
    let unit = |c: char| c.is_alphabetic() || c.is_whitespace();
    text.trim_end_matches(unit)
        .trim()
        .parse::<f32>()
        .ok()
        .filter(|db| (-30.0..=30.0).contains(db))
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
                self.gain = parse_gain(text);
            }
            _ => {
                if let RawValue::String(text) = &tag.raw.value {
                    let key = raw_key_name(&tag.raw.key);
                    if self.gain.is_none() && key.eq_ignore_ascii_case("replaygain_track_gain") {
                        self.gain = parse_gain(text);
                    } else if self.itunsmpb.is_none() && key.eq_ignore_ascii_case("itunsmpb") {
                        self.itunsmpb = Some(text.to_string());
                    }
                }
            }
        }
    }
}

/// The file as a song. Its cover and lyrics are only read on demand.
pub(super) fn read_song(path: &Path) -> io::Result<Option<Song>> {
    let Some(mut format) = probe(path)? else {
        return Ok(None);
    };
    let audio_track = format.default_track(TrackType::Audio);
    // Matroska gives the length for the whole file only.
    let track_time = audio_track.and_then(|t| t.time_base?.calc_duration(t.duration?));
    let time_base_denom = audio_track.and_then(|t| t.time_base.map(|b| b.denom.get()));
    let (lossless, mp4_rate) = match audio_track.and_then(|t| t.codec_params.as_ref()) {
        Some(CodecParameters::Audio(audio)) => {
            let lossless = is_flac(path) || matches!(audio.codec, CODEC_ID_FLAC | CODEC_ID_ALAC);
            let rate = if audio.codec == CODEC_ID_AAC {
                mp4_rate_and_layers(
                    audio.sample_rate,
                    audio.profile,
                    audio.extra_data.as_deref(),
                    time_base_denom,
                )
            } else {
                audio.sample_rate.or(time_base_denom).map(|r| (r, 1))
            };
            (lossless, rate)
        }
        _ => (is_flac(path), time_base_denom.map(|r| (r, 1))),
    };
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
    let mut saw_metadata = false;
    revisions(format.as_mut(), |revision| {
        saw_metadata = true;
        tags(revision).for_each(|t| found.add(t));
        cover |= visuals(revision).next().is_some();
    });
    // QuickTime unversioned `meta` boxes bypass Symphonia's `ilst`, leaving no revision.
    if is_m4a(path)
        && !saw_metadata
        && let Some(ilst) = read_mp4_ilst(path, false)
    {
        if found.title.is_none() {
            found.title = ilst.title;
        }
        if found.artists.is_empty() {
            found.artists = ilst.artists;
        }
        if found.album_artist.is_none() {
            found.album_artist = ilst.album_artist;
        }
        if found.album.is_none() {
            found.album = ilst.album;
        }
        if found.track_nr.is_none() {
            found.track_nr = ilst.track_nr;
        }
        if found.disc.is_none() {
            found.disc = ilst.disc;
        }
        if found.gain.is_none() {
            found.gain = ilst.gain;
        }
        if found.itunsmpb.is_none() {
            found.itunsmpb = ilst.itunsmpb;
        }
        cover |= ilst.has_cover;
    }
    if is_m4a(path)
        && let (Some(note), Some((rate, layers))) = (found.itunsmpb.as_deref(), mp4_rate)
        && let Some(gapless) = gapless_secs(note, rate, layers)
    {
        time = Some(gapless);
    }
    Ok(song(path, found, cover, lossless, time))
}

/// Parses Apple's `iTunSMPB` hex note into playback seconds, scaling core
/// frames by `layers` (2 for HE-AAC SBR) against `output_rate`.
fn gapless_secs(note: &str, output_rate: u32, layers: u64) -> Option<f64> {
    if output_rate == 0 || layers == 0 {
        return None;
    }
    let mut fields = note
        .split_ascii_whitespace()
        .take(4)
        .map(|f| u64::from_str_radix(f, 16).ok());
    let _ = fields.next()??;
    let priming = fields.next()??.checked_mul(layers)?;
    let padding = fields.next()??.checked_mul(layers)?;
    let frames = fields.next()??.checked_mul(layers)?;
    let limit = u64::from(output_rate).checked_mul(86_400)?;
    if frames == 0 || priming > limit || padding > limit || frames > limit {
        return None;
    }
    Some(frames as f64 / f64::from(output_rate))
}

/// Output sample rate and SBR layer count (`2` for HE-AAC, `1` otherwise) for `iTunSMPB`.
fn mp4_rate_and_layers(
    sample_rate: Option<u32>,
    profile: Option<CodecProfile>,
    extra_data: Option<&[u8]>,
    time_base_denom: Option<u32>,
) -> Option<(u32, u64)> {
    let sbr = matches!(
        profile,
        Some(CODEC_PROFILE_AAC_HE | CODEC_PROFILE_AAC_HE_V2)
    );
    if let Some((core, ext)) = extra_data.and_then(aac_rates) {
        if let Some(ext) = ext.filter(|&e| e > core) {
            return Some((ext, u64::from((ext / core).max(1))));
        }
        if sbr {
            return Some((core.saturating_mul(2), 2));
        }
        return Some((core, 1));
    }
    let rate = sample_rate.or(time_base_denom)?;
    if sbr {
        // Nominal core rates double under SBR; rates already at output stay as is.
        let output = if rate <= 24_000 { rate * 2 } else { rate };
        Some((output, 2))
    } else {
        Some((rate, 1))
    }
}

/// Core and optional explicit SBR output rates from an MPEG-4 `AudioSpecificConfig`.
fn aac_rates(data: &[u8]) -> Option<(u32, Option<u32>)> {
    const RATES: [u32; 13] = [
        96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025,
        8_000, 7_350,
    ];
    let mut bit = 0usize;
    let mut read = |n: usize| -> Option<u32> {
        if bit.checked_add(n)? > data.len().saturating_mul(8) {
            return None;
        }
        let mut val = 0u32;
        for _ in 0..n {
            let b = (data[bit / 8] >> (7 - (bit % 8))) & 1;
            val = (val << 1) | u32::from(b);
            bit += 1;
        }
        Some(val)
    };
    let read_obj = |read: &mut dyn FnMut(usize) -> Option<u32>| -> Option<u32> {
        match read(5)? {
            31 => Some(32 + read(6)?),
            obj => Some(obj),
        }
    };
    let read_rate = |read: &mut dyn FnMut(usize) -> Option<u32>| -> Option<u32> {
        match read(4)? {
            15 => read(24).filter(|&r| r > 0),
            i => RATES.get(i as usize).copied(),
        }
    };
    let obj = read_obj(&mut read)?;
    let core = read_rate(&mut read)?;
    let channels = read(4)?;
    let ext = if obj == 5 || obj == 29 {
        read_rate(&mut read)
    } else if matches!(obj, 1..=4) && channels != 0 {
        // Skip GASpecificConfig, then look for a backward-compatible 0x2B7 SBR extension.
        let mut ext = None;
        if read(1).is_some()
            && let Some(depends) = read(1)
            && (depends == 0 || read(14).is_some())
            && let Some(ext_flag) = read(1)
            && (ext_flag == 0 || read(1) == Some(0))
            && read(11) == Some(0x2B7)
            && matches!(read_obj(&mut read), Some(5 | 29))
            && read(1) == Some(1)
        {
            ext = read_rate(&mut read);
        }
        ext
    } else {
        None
    };
    Some((core, ext))
}

const MP4_MAX_BOXES: usize = 256;
const MP4_MAX_TEXT: u64 = 512 * 1024;

#[derive(Default)]
struct Mp4Ilst {
    title: Option<String>,
    artists: Vec<String>,
    album_artist: Option<String>,
    album: Option<String>,
    track_nr: Option<u16>,
    disc: Option<u16>,
    has_cover: bool,
    gain: Option<f32>,
    itunsmpb: Option<String>,
    lyrics: [Vec<String>; 3],
}

fn mp4_next_box<R: Read + Seek>(
    file: &mut R,
    offset: u64,
    limit: u64,
) -> Option<([u8; 4], u64, u64)> {
    if offset.checked_add(8)? > limit {
        return None;
    }
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut head = [0u8; 8];
    file.read_exact(&mut head).ok()?;
    let size32 = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
    let kind = [head[4], head[5], head[6], head[7]];
    let (body, end) = match size32 {
        0 => (offset + 8, limit),
        1 => {
            if offset.checked_add(16)? > limit {
                return None;
            }
            let mut ext = [0u8; 8];
            file.read_exact(&mut ext).ok()?;
            let size64 = u64::from_be_bytes(ext);
            if size64 < 16 {
                return None;
            }
            (offset + 16, offset.checked_add(size64)?)
        }
        n if n >= 8 => (offset + 8, offset.checked_add(u64::from(n))?),
        _ => return None,
    };
    (end <= limit && body <= end).then_some((kind, body, end))
}

fn mp4_find_child<R: Read + Seek>(
    file: &mut R,
    start: u64,
    end: u64,
    target: [u8; 4],
) -> Option<(u64, u64)> {
    let mut offset = start;
    for _ in 0..MP4_MAX_BOXES {
        let (kind, body, next) = mp4_next_box(file, offset, end)?;
        if kind == target {
            return Some((body, next));
        }
        if next <= offset {
            return None;
        }
        offset = next;
    }
    None
}

fn mp4_data_head<R: Read + Seek>(file: &mut R, body: u64, end: u64) -> Option<(u32, u64)> {
    if body.checked_add(8)? > end {
        return None;
    }
    file.seek(SeekFrom::Start(body)).ok()?;
    let mut head = [0u8; 8];
    file.read_exact(&mut head).ok()?;
    let data_type = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
    Some((data_type, body + 8))
}

fn mp4_read_text<R: Read + Seek>(
    file: &mut R,
    data_type: u32,
    start: u64,
    end: u64,
) -> Option<String> {
    let len = end.checked_sub(start)?;
    if len == 0 || len > MP4_MAX_TEXT {
        return None;
    }
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = vec![0u8; len as usize];
    file.read_exact(&mut buf).ok()?;
    match data_type {
        1 => Some(String::from_utf8_lossy(&buf).into_owned()),
        2 => {
            if !buf.len().is_multiple_of(2) {
                return None;
            }
            let units: Vec<u16> = buf
                .as_chunks::<2>()
                .0
                .iter()
                .copied()
                .map(u16::from_be_bytes)
                .collect();
            let text = String::from_utf16_lossy(&units);
            Some(text.strip_prefix('\u{FEFF}').unwrap_or(&text).to_owned())
        }
        _ => None,
    }
}

fn mp4_item_text<R: Read + Seek>(file: &mut R, start: u64, end: u64) -> Option<String> {
    let mut offset = start;
    for _ in 0..MP4_MAX_BOXES {
        let (kind, body, next) = mp4_next_box(file, offset, end)?;
        if kind == *b"data"
            && let Some((data_type, payload)) = mp4_data_head(file, body, next)
            && matches!(data_type, 1 | 2)
            && let Some(text) = mp4_read_text(file, data_type, payload, next)
            && !text.is_empty()
        {
            return Some(text);
        }
        if next <= offset {
            break;
        }
        offset = next;
    }
    None
}

fn mp4_item_texts<R: Read + Seek>(
    file: &mut R,
    start: u64,
    end: u64,
    mut each: impl FnMut(String),
) {
    let mut offset = start;
    for _ in 0..MP4_MAX_BOXES {
        let Some((kind, body, next)) = mp4_next_box(file, offset, end) else {
            break;
        };
        if kind == *b"data"
            && let Some((data_type, payload)) = mp4_data_head(file, body, next)
            && matches!(data_type, 1 | 2)
            && let Some(text) = mp4_read_text(file, data_type, payload, next)
            && !text.is_empty()
        {
            each(text);
        }
        if next <= offset {
            break;
        }
        offset = next;
    }
}

fn mp4_item_u16<R: Read + Seek>(file: &mut R, start: u64, end: u64) -> Option<u16> {
    let mut offset = start;
    for _ in 0..MP4_MAX_BOXES {
        let (kind, body, next) = mp4_next_box(file, offset, end)?;
        if kind == *b"data"
            && let Some((0, payload)) = mp4_data_head(file, body, next)
            && payload.checked_add(4)? <= next
        {
            file.seek(SeekFrom::Start(payload + 2)).ok()?;
            let mut bytes = [0u8; 2];
            file.read_exact(&mut bytes).ok()?;
            let value = u16::from_be_bytes(bytes);
            if value > 0 {
                return Some(value);
            }
        }
        if next <= offset {
            break;
        }
        offset = next;
    }
    None
}

fn mp4_has_data<R: Read + Seek>(file: &mut R, start: u64, end: u64) -> bool {
    let mut offset = start;
    for _ in 0..MP4_MAX_BOXES {
        let Some((kind, body, next)) = mp4_next_box(file, offset, end) else {
            break;
        };
        if kind == *b"data" && body.checked_add(8).is_some_and(|p| p < next) {
            return true;
        }
        if next <= offset {
            break;
        }
        offset = next;
    }
    false
}

/// Opens a buffered reader positioned for `moov/udta/meta/ilst`, handling both
/// ISO full-box `meta` and QuickTime unversioned `meta`.
fn open_mp4_ilst(path: &Path) -> Option<(BufReader<File>, u64, u64)> {
    let file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let mut file = BufReader::new(file);
    let (moov_body, moov_end) = mp4_find_child(&mut file, 0, len, *b"moov")?;
    let (meta_body, meta_end) = mp4_find_child(&mut file, moov_body, moov_end, *b"udta")
        .and_then(|(b, e)| mp4_find_child(&mut file, b, e, *b"meta"))
        .or_else(|| mp4_find_child(&mut file, moov_body, moov_end, *b"meta"))?;
    if meta_body.checked_add(8)? > meta_end {
        return None;
    }
    file.seek(SeekFrom::Start(meta_body + 4)).ok()?;
    let mut peek = [0u8; 4];
    file.read_exact(&mut peek).ok()?;
    // QuickTime's `meta` omits ISO's 4-byte version and flags before `hdlr`/`ilst`.
    let meta_children = if peek == *b"hdlr" || peek == *b"ilst" {
        meta_body
    } else {
        meta_body + 4
    };
    let (ilst_body, ilst_end) = mp4_find_child(&mut file, meta_children, meta_end, *b"ilst")?;
    Some((file, ilst_body, ilst_end))
}

/// Walks `ilst` atoms directly; skips reading lyrics payloads unless `want_lyrics`.
fn read_mp4_ilst(path: &Path, want_lyrics: bool) -> Option<Mp4Ilst> {
    let (mut file, ilst_body, ilst_end) = open_mp4_ilst(path)?;
    let mut out = Mp4Ilst::default();
    let mut offset = ilst_body;
    for _ in 0..MP4_MAX_BOXES {
        let Some((kind, body, next)) = mp4_next_box(&mut file, offset, ilst_end) else {
            break;
        };
        match &kind {
            b"\xa9nam" if out.title.is_none() => {
                out.title = mp4_item_text(&mut file, body, next).map(|s| s.trim().to_owned());
            }
            b"\xa9ART" => {
                mp4_item_texts(&mut file, body, next, |s| {
                    let name = s.trim();
                    if !name.is_empty() && !out.artists.iter().any(|a| a == name) {
                        out.artists.push(name.to_owned());
                    }
                });
            }
            b"aART" if out.album_artist.is_none() => {
                out.album_artist =
                    mp4_item_text(&mut file, body, next).map(|s| s.trim().to_owned());
            }
            b"\xa9alb" if out.album.is_none() => {
                out.album = mp4_item_text(&mut file, body, next).map(|s| s.trim().to_owned());
            }
            b"trkn" if out.track_nr.is_none() => {
                out.track_nr = mp4_item_u16(&mut file, body, next);
            }
            b"disk" if out.disc.is_none() => {
                out.disc = mp4_item_u16(&mut file, body, next);
            }
            b"covr" if !out.has_cover => {
                out.has_cover = mp4_has_data(&mut file, body, next);
            }
            b"\xa9lyr" if want_lyrics => {
                if let Some(text) = mp4_item_text(&mut file, body, next)
                    && !text.trim().is_empty()
                {
                    out.lyrics[0].push(text);
                }
            }
            b"----" => {
                // Single pass over freeform children; payload is read only for names we use.
                let (mut name_span, mut data_span) = (None, None);
                let mut child = body;
                for _ in 0..MP4_MAX_BOXES {
                    let Some((ckind, cbody, cnext)) = mp4_next_box(&mut file, child, next) else {
                        break;
                    };
                    if ckind == *b"name" && name_span.is_none() {
                        name_span = cbody
                            .checked_add(4)
                            .filter(|&s| s < cnext)
                            .map(|s| (s, cnext));
                    } else if ckind == *b"data"
                        && data_span.is_none()
                        && let Some((dtype, payload)) = mp4_data_head(&mut file, cbody, cnext)
                        && matches!(dtype, 1 | 2)
                        && payload < cnext
                    {
                        data_span = Some((dtype, payload, cnext));
                    }
                    if name_span.is_some() && data_span.is_some() || cnext <= child {
                        break;
                    }
                    child = cnext;
                }
                if let (Some((ns, ne)), Some((dtype, ds, de))) = (name_span, data_span)
                    && let Some(name) = mp4_read_text(&mut file, 1, ns, ne)
                {
                    let wanted = (out.itunsmpb.is_none() && name.eq_ignore_ascii_case("iTunSMPB"))
                        || (out.gain.is_none()
                            && name.eq_ignore_ascii_case("REPLAYGAIN_TRACK_GAIN"))
                        || (want_lyrics
                            && (name.eq_ignore_ascii_case("LYRICS")
                                || name.eq_ignore_ascii_case("UNSYNCEDLYRICS")
                                || name.eq_ignore_ascii_case("UNSYNCED LYRICS")));
                    if wanted && let Some(text) = mp4_read_text(&mut file, dtype, ds, de) {
                        if out.itunsmpb.is_none() && name.eq_ignore_ascii_case("iTunSMPB") {
                            out.itunsmpb = Some(text);
                        } else if out.gain.is_none()
                            && name.eq_ignore_ascii_case("REPLAYGAIN_TRACK_GAIN")
                        {
                            out.gain = parse_gain(&text);
                        } else if !text.trim().is_empty() {
                            if name.eq_ignore_ascii_case("LYRICS") {
                                out.lyrics[0].push(text);
                            } else if name.eq_ignore_ascii_case("UNSYNCEDLYRICS") {
                                out.lyrics[1].push(text);
                            } else if name.eq_ignore_ascii_case("UNSYNCED LYRICS") {
                                out.lyrics[2].push(text);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        if next <= offset {
            break;
        }
        offset = next;
    }
    Some(out)
}

/// Reads the first valid embedded cover directly from an MP4 `ilst/covr` box.
fn read_mp4_cover(path: &Path) -> Option<Vec<u8>> {
    let (mut file, ilst_body, ilst_end) = open_mp4_ilst(path)?;
    let mut offset = ilst_body;
    for _ in 0..MP4_MAX_BOXES {
        let (kind, body, next) = mp4_next_box(&mut file, offset, ilst_end)?;
        if kind == *b"covr" {
            let mut child = body;
            for _ in 0..MP4_MAX_BOXES {
                let Some((ckind, cbody, cnext)) = mp4_next_box(&mut file, child, next) else {
                    break;
                };
                if ckind == *b"data"
                    && let Some((_, payload)) = mp4_data_head(&mut file, cbody, cnext)
                    && let Some(len) = cnext.checked_sub(payload)
                    && len > 0
                    && len <= MAX_COVER_BYTES as u64
                {
                    file.seek(SeekFrom::Start(payload)).ok()?;
                    let mut buf = vec![0u8; len as usize];
                    if file.read_exact(&mut buf).is_ok()
                        && crate::images::valid_image_dimensions(&buf).is_some()
                    {
                        return Some(buf);
                    }
                }
                if cnext <= child {
                    break;
                }
                child = cnext;
            }
        }
        if next <= offset {
            break;
        }
        offset = next;
    }
    None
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
pub(super) fn song(
    path: &Path,
    found: Tags,
    cover: bool,
    lossless: bool,
    seconds: Option<f64>,
) -> Option<Song> {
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
        explicit: false,
        episode: None,
        set_video_id: None,
        rating: Rating::None,
    };
    Some(Song {
        by: album_artist.unwrap_or_else(|| track.artist_names()),
        disc: found.disc.unwrap_or(0),
        cover,
        lossless,
        gain: found.gain,
        track,
    })
}

/// A picture, or the front cover inside an audio file. Blocking.
pub fn artwork(path: &Path) -> Option<Vec<u8>> {
    if !is_audio(path) {
        return picture(path);
    }
    cover(path)
}

/// A picture file, held to the same size and dimension limits as an embedded cover.
pub(super) fn picture(path: &Path) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(MAX_COVER_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= MAX_COVER_BYTES && crate::images::valid_image_dimensions(&bytes).is_some())
        .then_some(bytes)
}

/// The embedded front cover (or first valid cover) inside an audio file,
/// rejecting oversized or bomb-dimensioned images before decoding. Blocking.
pub fn cover(path: &Path) -> Option<Vec<u8>> {
    let mut format = probe(path).ok().flatten()?;
    let mut found: Option<Vec<u8>> = None;
    let mut front = false;
    revisions(format.as_mut(), |revision| {
        for visual in visuals(revision) {
            if visual.data.len() > MAX_COVER_BYTES
                || crate::images::valid_image_dimensions(&visual.data).is_none()
            {
                continue;
            }
            let is_front = visual.usage == Some(StandardVisualKey::FrontCover);
            if found.is_none() || (is_front && !front) {
                found = Some(visual.data.to_vec());
                front = is_front;
            }
        }
    });
    if found.is_none() && is_m4a(path) {
        return read_mp4_cover(path);
    }
    found
}

/// Reads a null-terminated ID3v2 string in encoding 0..=3, advancing `pos` past the terminator.
fn read_id3_str(data: &[u8], pos: &mut usize, encoding: u8) -> Option<String> {
    let start = *pos;
    if start > data.len() {
        return None;
    }
    match encoding {
        0 | 3 => {
            let rel = data[start..].iter().position(|&b| b == 0)?;
            let slice = &data[start..start + rel];
            *pos = start + rel + 1;
            if encoding == 0 {
                Some(slice.iter().map(|&b| char::from(b)).collect())
            } else {
                Some(String::from_utf8_lossy(slice).into_owned())
            }
        }
        1 | 2 => {
            let mut end = start;
            while end + 1 < data.len() {
                if data[end] == 0 && data[end + 1] == 0 {
                    let slice = &data[start..end];
                    *pos = end + 2;
                    let (le, body) = match (encoding, slice) {
                        (1, [0xFF, 0xFE, rest @ ..]) => (true, rest),
                        (1, [0xFE, 0xFF, rest @ ..]) => (false, rest),
                        _ => (false, slice),
                    };
                    let units: Vec<u16> = body
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .copied()
                        .map(if le {
                            u16::from_le_bytes
                        } else {
                            u16::from_be_bytes
                        })
                        .collect();
                    return Some(String::from_utf16_lossy(&units));
                }
                end += 2;
            }
            None
        }
        _ => None,
    }
}

/// Decodes an ID3v2 `SYLT` binary frame (millisecond lyric timestamps) into timed `Lyrics`.
fn parse_sylt(data: &[u8]) -> Option<Lyrics> {
    if data.len() < 6 {
        return None;
    }
    let (encoding, time_fmt, content_type) = (data[0], data[4], data[5]);
    if encoding > 3 || time_fmt != 2 || content_type != 1 {
        return None;
    }
    let mut pos = 6;
    let _desc = read_id3_str(data, &mut pos, encoding)?;
    let mut entries: Vec<(u32, String)> = Vec::new();
    while pos < data.len() {
        let Some(text) = read_id3_str(data, &mut pos, encoding) else {
            break;
        };
        if pos + 4 > data.len() {
            break;
        }
        let ms = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
        pos += 4;
        let line = text.trim_matches(['\r', '\n']).trim();
        if !line.is_empty() {
            entries.push((ms, line.to_owned()));
            if entries.len() > 4096 {
                return None;
            }
        }
    }
    if entries.is_empty() {
        return None;
    }
    entries.sort_by_key(|&(ms, _)| ms);
    let (mut starts, mut lines) = (
        Vec::with_capacity(entries.len()),
        Vec::with_capacity(entries.len()),
    );
    for (ms, line) in entries {
        starts.push(f64::from(ms) / 1000.0);
        lines.push(line);
    }
    let lyrics = Lyrics {
        lines,
        starts,
        source: crate::api::lyrics::FROM_FILE.to_owned(),
        ..Lyrics::default()
    };
    lyrics.within_limits().then_some(lyrics)
}

/// Embedded lyrics read on demand from a local audio file's tags across all
/// Symphonia formats, preferring timed SYLT/LRC over plain text. Blocking.
pub fn lyrics(path: &Path) -> Option<Lyrics> {
    let mut sylt: Option<Lyrics> = None;
    let mut buckets: [Vec<String>; 4] = Default::default();
    if let Ok(Some(mut format)) = probe(path) {
        revisions(format.as_mut(), |revision| {
            for tag in tags(revision) {
                if tag.raw.key.eq_ignore_ascii_case("SYLT") {
                    if sylt.is_none()
                        && let RawValue::Binary(data) = &tag.raw.value
                    {
                        sylt = parse_sylt(data);
                    }
                    continue;
                }
                let txxx_desc = tag
                    .raw
                    .key
                    .eq_ignore_ascii_case("TXXX")
                    .then(|| {
                        tag.raw.sub_fields.as_deref()?.iter().find_map(|sf| {
                            if sf.field.eq_ignore_ascii_case("DESCRIPTION")
                                && let RawValue::String(desc) = &sf.value
                            {
                                Some(desc.as_str())
                            } else {
                                None
                            }
                        })
                    })
                    .flatten();
                let key = txxx_desc.unwrap_or_else(|| raw_key_name(&tag.raw.key));
                let bucket = if key.eq_ignore_ascii_case("unsyncedlyrics") {
                    1
                } else if key.eq_ignore_ascii_case("unsynced lyrics") {
                    2
                } else if key.eq_ignore_ascii_case("uslt") {
                    3
                } else if key.eq_ignore_ascii_case("lyrics")
                    || key == "\u{a9}lyr"
                    || matches!(tag.std, Some(StandardTag::Lyrics(_)))
                {
                    0
                } else {
                    continue;
                };
                match (&tag.std, &tag.raw.value) {
                    (Some(StandardTag::Lyrics(s)), _) | (_, RawValue::String(s)) => {
                        if !s.trim().is_empty() {
                            buckets[bucket].push(s.as_str().to_owned());
                        }
                    }
                    (_, RawValue::StringList(list)) => {
                        for s in list.iter() {
                            if !s.trim().is_empty() {
                                buckets[bucket].push(s.clone());
                            }
                        }
                    }
                    _ => {}
                }
            }
        });
    }
    if let Some(timed) = sylt {
        return Some(timed);
    }
    if is_m4a(path)
        && buckets.iter().all(Vec::is_empty)
        && let Some(ilst) = read_mp4_ilst(path, true)
    {
        for (dst, src) in buckets.iter_mut().zip(ilst.lyrics) {
            dst.extend(src);
        }
    }
    let mut texts = Vec::new();
    for bucket in buckets {
        for text in bucket {
            if !texts.contains(&text) {
                texts.push(text);
            }
        }
    }
    Lyrics::from_embedded(&texts)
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
            read(&["REPLAYGAIN_TRACK_GAIN=-30.0 dB"]),
            read(&["REPLAYGAIN_TRACK_GAIN=+30.0 dB"]),
            read(&["REPLAYGAIN_TRACK_GAIN=+500 dB"]),
            read(&["REPLAYGAIN_TRACK_GAIN=-30.5 dB"]),
            read(&[]),
        ];
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            found,
            [
                Some(-7.5),
                Some(1.5),
                Some(-30.0),
                Some(30.0),
                None,
                None,
                None
            ]
        );
    }

    fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    fn mp4_item(kind: &[u8; 4], text: &str) -> Vec<u8> {
        let mut data = 1u32.to_be_bytes().to_vec(); // UTF-8
        data.extend(0u32.to_be_bytes());
        data.extend(text.as_bytes());
        mp4_box(kind, &mp4_box(b"data", &data))
    }

    fn mp4_item_u16_pair(kind: &[u8; 4], num: u16, total: u16) -> Vec<u8> {
        let mut data = 0u32.to_be_bytes().to_vec();
        data.extend(0u32.to_be_bytes());
        data.extend([0, 0]);
        data.extend(num.to_be_bytes());
        data.extend(total.to_be_bytes());
        data.extend([0, 0]);
        mp4_box(kind, &mp4_box(b"data", &data))
    }

    fn mp4_cover_item(png: &[u8]) -> Vec<u8> {
        let mut data = 14u32.to_be_bytes().to_vec(); // PNG
        data.extend(0u32.to_be_bytes());
        data.extend_from_slice(png);
        mp4_box(b"covr", &mp4_box(b"data", &data))
    }

    fn tiny_png() -> Vec<u8> {
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            4,
            4,
            image::Rgb([40, 120, 200]),
        ));
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    fn mp4_freeform(mean: &str, name: &str, value: &str) -> Vec<u8> {
        let mut mean_body = vec![0u8; 4];
        mean_body.extend(mean.as_bytes());
        let mut name_body = vec![0u8; 4];
        name_body.extend(name.as_bytes());
        let mut data_body = 1u32.to_be_bytes().to_vec();
        data_body.extend(0u32.to_be_bytes());
        data_body.extend(value.as_bytes());
        let mut body = mp4_box(b"mean", &mean_body);
        body.extend(mp4_box(b"name", &name_body));
        body.extend(mp4_box(b"data", &data_body));
        mp4_box(b"----", &body)
    }

    fn synthetic_m4a(
        alac: bool,
        asc: &[u8],
        stsd_rate: u32,
        total_ticks: u32,
        items: &[Vec<u8>],
        versioned_meta: bool,
        moov_last: bool,
    ) -> Vec<u8> {
        let sample_entry = if alac {
            let mut body = vec![0u8; 6];
            body.extend(1u16.to_be_bytes());
            body.extend([0u8; 8]);
            body.extend(2u16.to_be_bytes());
            body.extend(16u16.to_be_bytes());
            body.extend([0u8; 4]);
            body.extend((stsd_rate << 16).to_be_bytes());
            let mut cookie = vec![0u8; 4];
            cookie.extend(4096u32.to_be_bytes());
            cookie.extend([0, 16, 40, 10, 14, 2]);
            cookie.extend(255u16.to_be_bytes());
            cookie.extend([0u8; 8]);
            cookie.extend(stsd_rate.to_be_bytes());
            body.extend(mp4_box(b"alac", &cookie));
            mp4_box(b"alac", &body)
        } else {
            let mut body = vec![0u8; 6];
            body.extend(1u16.to_be_bytes());
            body.extend([0u8; 8]);
            body.extend(2u16.to_be_bytes());
            body.extend(16u16.to_be_bytes());
            body.extend([0u8; 4]);
            body.extend((stsd_rate << 16).to_be_bytes());
            let mut dec_spec = vec![0x05, asc.len() as u8];
            dec_spec.extend_from_slice(asc);
            let mut dec_cfg = vec![0x04, (13 + dec_spec.len()) as u8, 0x40, 0x15, 0, 0, 0];
            dec_cfg.extend(128_000u32.to_be_bytes());
            dec_cfg.extend(128_000u32.to_be_bytes());
            dec_cfg.extend(dec_spec);
            let sl_cfg = [0x06u8, 0x01, 0x02];
            let mut esds = vec![
                0,
                0,
                0,
                0,
                0x03,
                (3 + dec_cfg.len() + sl_cfg.len()) as u8,
                0,
                1,
                0,
            ];
            esds.extend(dec_cfg);
            esds.extend(sl_cfg);
            body.extend(mp4_box(b"esds", &esds));
            mp4_box(b"mp4a", &body)
        };

        let mut stsd = vec![0u8; 4];
        stsd.extend(1u32.to_be_bytes());
        stsd.extend(sample_entry);
        let mut stts = vec![0u8; 4];
        stts.extend(1u32.to_be_bytes());
        stts.extend(1u32.to_be_bytes());
        stts.extend(total_ticks.to_be_bytes());
        let mut stsc = vec![0u8; 4];
        stsc.extend(1u32.to_be_bytes());
        stsc.extend(1u32.to_be_bytes());
        stsc.extend(1u32.to_be_bytes());
        stsc.extend(1u32.to_be_bytes());
        let mut stsz = vec![0u8; 4];
        stsz.extend(4u32.to_be_bytes());
        stsz.extend(1u32.to_be_bytes());
        let mut stco = vec![0u8; 4];
        stco.extend(1u32.to_be_bytes());
        stco.extend(0u32.to_be_bytes());

        let mut stbl = mp4_box(b"stsd", &stsd);
        stbl.extend(mp4_box(b"stts", &stts));
        stbl.extend(mp4_box(b"stsc", &stsc));
        stbl.extend(mp4_box(b"stsz", &stsz));
        stbl.extend(mp4_box(b"stco", &stco));

        let mut mdhd = vec![0u8; 12];
        mdhd.extend(stsd_rate.to_be_bytes());
        mdhd.extend(total_ticks.to_be_bytes());
        mdhd.extend([0u8; 4]);
        let mut hdlr = vec![0u8; 8];
        hdlr.extend_from_slice(b"soun");
        hdlr.extend([0u8; 13]);
        let mut mdia = mp4_box(b"mdhd", &mdhd);
        mdia.extend(mp4_box(b"hdlr", &hdlr));
        mdia.extend(mp4_box(b"minf", &mp4_box(b"stbl", &stbl)));

        let mut tkhd = vec![0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 0];
        tkhd.extend(1u32.to_be_bytes());
        tkhd.extend([0u8; 64]);
        let mut trak = mp4_box(b"tkhd", &tkhd);
        trak.extend(mp4_box(b"mdia", &mdia));

        let mut mvhd = vec![0u8; 12];
        mvhd.extend(stsd_rate.to_be_bytes());
        mvhd.extend(total_ticks.to_be_bytes());
        mvhd.extend([0u8; 80]);

        let mut moov = mp4_box(b"mvhd", &mvhd);
        moov.extend(mp4_box(b"trak", &trak));
        if !items.is_empty() {
            let mut ilst_body = Vec::new();
            for item in items {
                ilst_body.extend_from_slice(item);
            }
            let mut meta_hdlr = vec![0u8; 8];
            meta_hdlr.extend_from_slice(b"mdirappl");
            meta_hdlr.extend([0u8; 9]);
            let mut meta = if versioned_meta {
                vec![0u8; 4]
            } else {
                Vec::new()
            };
            meta.extend(mp4_box(b"hdlr", &meta_hdlr));
            meta.extend(mp4_box(b"ilst", &ilst_body));
            moov.extend(mp4_box(b"udta", &mp4_box(b"meta", &meta)));
        }

        let mut ftyp = b"M4A ".to_vec();
        ftyp.extend([0u8; 4]);
        ftyp.extend_from_slice(b"M4A mp42isom");
        let mut out = mp4_box(b"ftyp", &ftyp);
        let moov_box = mp4_box(b"moov", &moov);
        let mdat_box = mp4_box(b"mdat", &[0u8; 4]);
        if moov_last {
            out.extend(mdat_box);
            out.extend(moov_box);
        } else {
            out.extend(moov_box);
            out.extend(mdat_box);
        }
        out
    }

    #[test]
    fn reads_mp4_itunsmpb_he_aac_sbr_alac_and_replaygain() {
        // AAC-LC 44.1 kHz: 441,000 music frames = 10 s (even when stts lists 12 s).
        let aac_note = format!(
            " 00000000 {:08X} {:08X} {:016X} 00000000",
            2112, 800, 441_000
        );
        assert_eq!(gapless_secs(&aac_note, 44_100, 1), Some(10.0));
        // HE-AAC SBR (layers = 2): 220,500 core frames at 44.1 kHz output = 10 s.
        let sbr_note = format!(
            " 00000000 {:08X} {:08X} {:016X} 00000000",
            1056, 400, 220_500
        );
        assert_eq!(gapless_secs(&sbr_note, 44_100, 2), Some(10.0));
        assert_eq!(gapless_secs("00000000 0 0 0", 44_100, 1), None);
        assert_eq!(gapless_secs("bad hex", 44_100, 1), None);

        let dir = std::env::temp_dir().join(format!("lily-m4a-tags-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // 1. AAC-LC with ISO meta + moov after mdat + freeform gain & iTunSMPB.
        let aac_path = dir.join("aac.m4a");
        let aac_bytes = synthetic_m4a(
            false,
            &[0x12, 0x10],
            44_100,
            44_100 * 12,
            &[
                mp4_item(b"\xa9nam", "AAC Song"),
                mp4_item(b"\xa9ART", "Artist"),
                mp4_freeform("com.apple.iTunes", "REPLAYGAIN_TRACK_GAIN", "-7.89 dB"),
                mp4_freeform("com.apple.iTunes", "iTunSMPB", &aac_note),
                mp4_item(b"\xa9lyr", "[00:02.00]ISO line"),
            ],
            true,
            true,
        );
        std::fs::write(&aac_path, aac_bytes).unwrap();
        let aac_song = read_song(&aac_path).unwrap().unwrap();
        assert!(!aac_song.lossless);
        assert_eq!(aac_song.track.title, "AAC Song");
        assert_eq!(
            aac_song.track.duration,
            Some(10),
            "gapless note overrides stts"
        );
        assert_eq!(aac_song.gain, Some(-7.89));
        let aac_lyrics = lyrics(&aac_path).unwrap();
        assert!(aac_lyrics.is_synced());
        assert_eq!(aac_lyrics.lines, ["ISO line"]);
        assert_eq!(aac_lyrics.source, crate::api::lyrics::FROM_FILE);

        // 1b. QuickTime unversioned `meta` works end-to-end through `read_song`, `cover` and `lyrics`.
        let png = tiny_png();
        // UTF-16BE lyrics preceded by an empty UTF-8 `data` atom to exercise item_text fallback.
        let mut empty_data = 1u32.to_be_bytes().to_vec();
        empty_data.extend(0u32.to_be_bytes());
        let mut utf16_data = 2u32.to_be_bytes().to_vec();
        utf16_data.extend(0u32.to_be_bytes());
        for unit in "[00:02.00]QuickTime line".encode_utf16() {
            utf16_data.extend(unit.to_be_bytes());
        }
        let mut qt_lyr = mp4_box(b"data", &empty_data);
        qt_lyr.extend(mp4_box(b"data", &utf16_data));
        let qt_path = dir.join("qt.m4a");
        let qt_bytes = synthetic_m4a(
            false,
            &[0x12, 0x10],
            44_100,
            44_100 * 12,
            &[
                mp4_item(b"\xa9nam", "QT Song"),
                mp4_item(b"\xa9ART", "Artist One"),
                mp4_item(b"\xa9ART", "Artist Two"),
                mp4_item(b"aART", "Album Artist"),
                mp4_item(b"\xa9alb", "QT Album"),
                mp4_item_u16_pair(b"trkn", 3, 10),
                mp4_item_u16_pair(b"disk", 2, 2),
                mp4_cover_item(&png),
                mp4_freeform("com.apple.iTunes", "REPLAYGAIN_TRACK_GAIN", "-5.5 dB"),
                mp4_freeform("com.apple.iTunes", "iTunSMPB", &aac_note),
                mp4_freeform("com.apple.iTunes", "LYRICS", "   "),
                mp4_box(b"\xa9lyr", &qt_lyr),
            ],
            false,
            true,
        );
        std::fs::write(&qt_path, qt_bytes).unwrap();
        let qt_song = read_song(&qt_path).unwrap().unwrap();
        assert_eq!(qt_song.track.title, "QT Song");
        let qt_artists: Vec<&str> = qt_song
            .track
            .artists
            .iter()
            .map(|a| a.name.as_str())
            .collect();
        assert_eq!(qt_artists, ["Artist One", "Artist Two"]);
        assert_eq!(qt_song.by, "Album Artist");
        assert_eq!(qt_song.track.album_name(), "QT Album");
        assert_eq!(qt_song.track.track_nr, Some(3));
        assert_eq!(qt_song.disc, 2);
        assert!(qt_song.cover, "QuickTime covr detected during scan");
        assert_eq!(qt_song.gain, Some(-5.5));
        assert_eq!(qt_song.track.duration, Some(10));
        assert_eq!(cover(&qt_path).as_deref(), Some(png.as_slice()));
        // Scanning with want_lyrics = false skips reading lyrics payloads.
        assert!(
            read_mp4_ilst(&qt_path, false)
                .unwrap()
                .lyrics
                .iter()
                .all(Vec::is_empty)
        );
        let qt_lyrics = lyrics(&qt_path).unwrap();
        assert!(qt_lyrics.is_synced());
        assert_eq!(qt_lyrics.lines, ["QuickTime line"]);

        // 2. HE-AAC SBR (hierarchical 0x2B920800 and backward-compatible 0x2B7 explicit SBR).
        let he_path = dir.join("he.m4a");
        let he_bytes = synthetic_m4a(
            false,
            &[0x2B, 0x92, 0x08, 0x00],
            22_050,
            22_050 * 14,
            &[mp4_freeform("com.apple.iTunes", "iTunSMPB", &sbr_note)],
            true,
            false,
        );
        std::fs::write(&he_path, he_bytes).unwrap();
        let he_song = read_song(&he_path).unwrap().unwrap();
        assert!(!he_song.lossless);
        assert_eq!(he_song.track.duration, Some(10));

        // Backward-compatible explicit SBR (obj=2, core=22.05 kHz, 0x2B7 -> ext=44.1 kHz, stsd=44.1 kHz).
        let he_bc_asc = [0x13, 0x90, 0x56, 0xE5, 0xA0];
        assert_eq!(aac_rates(&he_bc_asc), Some((22_050, Some(44_100))));
        let he_bc_path = dir.join("he_bc.m4a");
        let he_bc_bytes = synthetic_m4a(
            false,
            &he_bc_asc,
            44_100,
            44_100 * 14,
            &[mp4_freeform("com.apple.iTunes", "iTunSMPB", &sbr_note)],
            true,
            false,
        );
        std::fs::write(&he_bc_path, he_bc_bytes).unwrap();
        let he_bc_song = read_song(&he_bc_path).unwrap().unwrap();
        assert_eq!(
            he_bc_song.track.duration,
            Some(10),
            "0x2B7 HE-AAC must not report half duration"
        );
        // >65.5 kHz AAC-LC keeps core rate from ASC instead of truncated 16.16 stsd rate.
        assert_eq!(
            mp4_rate_and_layers(Some(30_464), None, Some(&[0x10, 0x10]), Some(30_464)),
            Some((96_000, 1))
        );

        // 3. ALAC .m4a is recognised as lossless and never parses ALAC cookie as AAC ASC.
        let alac_path = dir.join("lossless.m4a");
        let alac_bytes = synthetic_m4a(
            true,
            &[],
            44_100,
            44_100 * 12,
            &[
                mp4_item(b"\xa9nam", "ALAC Song"),
                mp4_freeform("custom.tagger", "replaygain_track_gain", "-4.25 dB"),
                mp4_freeform("com.apple.iTunes", "iTunSMPB", &aac_note),
            ],
            true,
            false,
        );
        std::fs::write(&alac_path, alac_bytes).unwrap();
        let alac_song = read_song(&alac_path).unwrap().unwrap();
        assert!(alac_song.lossless, "ALAC is lossless");
        assert_eq!(
            alac_song.track.duration,
            Some(10),
            "ALAC extra_data is never misparsed as AAC"
        );
        assert_eq!(alac_song.gain, Some(-4.25));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn id3v23_frame(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut frame = Vec::with_capacity(10 + body.len());
        frame.extend_from_slice(id);
        frame.extend((body.len() as u32).to_be_bytes());
        frame.extend([0, 0]);
        frame.extend_from_slice(body);
        frame
    }

    fn synthetic_mp3_with_id3(frames: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = frames.iter().flat_map(|f| f.iter().copied()).collect();
        let len = body.len() as u32;
        let syncsafe = [
            ((len >> 21) & 0x7F) as u8,
            ((len >> 14) & 0x7F) as u8,
            ((len >> 7) & 0x7F) as u8,
            (len & 0x7F) as u8,
        ];
        let mut out = Vec::new();
        out.extend_from_slice(b"ID3");
        out.extend([3, 0, 0]);
        out.extend(syncsafe);
        out.extend(body);
        // Two valid silent MPEG-1 Layer III frames (128 kbps, 44.1 kHz, 417 bytes each).
        for _ in 0..2 {
            out.extend([0xFF, 0xFB, 0x90, 0x00]);
            out.extend(std::iter::repeat_n(0u8, 413));
        }
        out
    }

    #[test]
    fn reads_id3v2_sylt_and_txxx_lyrics_from_mp3() {
        let dir = std::env::temp_dir().join(format!("lily-id3-lyrics-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // SYLT (UTF-8, ms, lyrics) takes priority over plain USLT.
        let mut sylt_body = vec![3, b'e', b'n', b'g', 2, 1, 0];
        sylt_body.extend_from_slice(b"Second line\0");
        sylt_body.extend(4_250u32.to_be_bytes());
        sylt_body.extend_from_slice(b"\nFirst line\0");
        sylt_body.extend(1_500u32.to_be_bytes());
        let mut uslt_body = vec![3, b'e', b'n', b'g', 0];
        uslt_body.extend_from_slice(b"Plain fallback");
        let sylt_path = dir.join("sylt.mp3");
        std::fs::write(
            &sylt_path,
            synthetic_mp3_with_id3(&[
                id3v23_frame(b"USLT", &uslt_body),
                id3v23_frame(b"SYLT", &sylt_body),
            ]),
        )
        .unwrap();
        let timed = lyrics(&sylt_path).unwrap();
        assert!(timed.is_synced());
        assert_eq!(timed.lines, ["First line", "Second line"]);
        assert_eq!(timed.starts, [1.5, 4.25]);
        assert_eq!(timed.source, crate::api::lyrics::FROM_FILE);

        // Non-ms or non-lyrics SYLT is rejected.
        assert_eq!(
            parse_sylt(&[3, b'e', b'n', b'g', 1, 1, 0, b'a', 0, 0, 0, 0, 1]),
            None
        );
        assert_eq!(
            parse_sylt(&[3, b'e', b'n', b'g', 2, 3, 0, b'a', 0, 0, 0, 0, 1]),
            None
        );

        // UTF-16LE with BOM SYLT decodes cleanly.
        let mut sylt16 = vec![1, b'e', b'n', b'g', 2, 1, 0, 0];
        sylt16.extend([0xFF, 0xFE]);
        for u in "Hello".encode_utf16() {
            sylt16.extend(u.to_le_bytes());
        }
        sylt16.extend([0, 0]);
        sylt16.extend(2_000u32.to_be_bytes());
        let parsed16 = parse_sylt(&sylt16).unwrap();
        assert_eq!(parsed16.lines, ["Hello"]);
        assert_eq!(parsed16.starts, [2.0]);

        // TXXX with DESCRIPTION = "LYRICS" (timed LRC) and "UNSYNCEDLYRICS" (plain).
        let mut txxx_lrc = vec![3];
        txxx_lrc.extend_from_slice(b"LYRICS\0[00:03.00]From TXXX");
        let txxx_path = dir.join("txxx.mp3");
        std::fs::write(
            &txxx_path,
            synthetic_mp3_with_id3(&[id3v23_frame(b"TXXX", &txxx_lrc)]),
        )
        .unwrap();
        let from_txxx = lyrics(&txxx_path).unwrap();
        assert!(from_txxx.is_synced());
        assert_eq!(from_txxx.lines, ["From TXXX"]);
        assert_eq!(from_txxx.starts, [3.0]);

        let mut txxx_plain = vec![3];
        txxx_plain.extend_from_slice(b"UNSYNCEDLYRICS\0Plain TXXX line");
        let txxx_plain_path = dir.join("txxx_plain.mp3");
        std::fs::write(
            &txxx_plain_path,
            synthetic_mp3_with_id3(&[id3v23_frame(b"TXXX", &txxx_plain)]),
        )
        .unwrap();
        let from_txxx_plain = lyrics(&txxx_plain_path).unwrap();
        assert!(!from_txxx_plain.is_synced());
        assert_eq!(from_txxx_plain.lines, ["Plain TXXX line"]);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reads_embedded_lrc_and_plain_lyrics_from_flac() {
        use crate::local::tests::{FLAC_BLOCK, flac};
        let samples = [0; FLAC_BLOCK];
        let dir = std::env::temp_dir().join(format!("lily-emb-lyrics-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let timed_path = dir.join("timed.flac");
        std::fs::write(
            &timed_path,
            flac(
                &samples,
                &[
                    "UNSYNCEDLYRICS=Plain line",
                    "LYRICS=[00:01.50]Timed line\n[00:04.00]Second",
                ],
            ),
        )
        .unwrap();
        let timed = lyrics(&timed_path).unwrap();
        assert!(timed.is_synced());
        assert_eq!(timed.lines, ["Timed line", "Second"]);
        assert_eq!(timed.starts, [1.5, 4.0]);
        assert_eq!(timed.source, crate::api::lyrics::FROM_FILE);
        assert_eq!(crate::api::lyrics::Source::of(&timed), None);

        let plain_path = dir.join("plain.flac");
        std::fs::write(
            &plain_path,
            flac(&samples, &["UNSYNCEDLYRICS=First\rSecond\r\n\nThird"]),
        )
        .unwrap();
        let plain = lyrics(&plain_path).unwrap();
        assert!(!plain.is_synced());
        assert_eq!(plain.lines, ["First", "Second", "", "Third"]);
        assert_eq!(plain.source, crate::api::lyrics::FROM_FILE);

        let none_path = dir.join("none.flac");
        std::fs::write(&none_path, flac(&samples, &["TITLE=Quiet"])).unwrap();
        assert_eq!(lyrics(&none_path), None);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cover_rejects_bomb_dimensions_before_decoding() {
        use crate::local::tests::{FLAC_BLOCK, FLAC_HEAD, flac};

        let mut bomb_png = vec![137, 80, 78, 71, 13, 10, 26, 10];
        bomb_png.extend(13u32.to_be_bytes());
        bomb_png.extend(b"IHDR");
        bomb_png.extend(10_000u32.to_be_bytes());
        bomb_png.extend(10_000u32.to_be_bytes());
        bomb_png.extend([8, 2, 0, 0, 0, 0, 0, 0, 0]);

        let mut bytes = flac(&[0; FLAC_BLOCK], &[]);
        bytes[4] &= 0x7F;
        let mime = b"image/png";
        let mut body = Vec::new();
        body.extend(3u32.to_be_bytes());
        body.extend((mime.len() as u32).to_be_bytes());
        body.extend(mime);
        body.extend(0u32.to_be_bytes());
        body.extend([0u8; 16]);
        body.extend((bomb_png.len() as u32).to_be_bytes());
        body.extend(&bomb_png);
        let mut block = vec![0x86];
        block.extend(&(body.len() as u32).to_be_bytes()[1..]);
        block.extend(body);
        bytes.splice(FLAC_HEAD..FLAC_HEAD, block);

        let path =
            std::env::temp_dir().join(format!("lily-bomb-cover-{}.flac", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        assert_eq!(cover(&path), None, "100M-pixel embedded cover is rejected");
        std::fs::remove_file(&path).unwrap();
    }
}
