//! The user's own music: the audio files in the folders they add, with the
//! title, artists, album and cover art their tags give.

use std::{
    collections::{HashMap, HashSet},
    mem::offset_of,
    num::NonZero,
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Component, Path, PathBuf, Prefix},
    sync::{
        OnceLock, PoisonError, RwLock,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, SystemTime},
};

use serde::{Deserialize, Serialize};
use windows_sys::Win32::System::{
    IO::DeviceIoControl,
    Ioctl::{
        DEVICE_SEEK_PENALTY_DESCRIPTOR, IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery,
        STORAGE_PROPERTY_QUERY, StorageDeviceSeekPenaltyProperty,
    },
};

use crate::{
    api::{ArtistRef, Track},
    logger::REQUEST_THREAD,
    platform::lower_thread_priority,
};

pub mod cache;
mod matches;
mod tags;
mod watcher;

pub use matches::Matches;
use tags::{Tags, is_audio, read_song, song};
pub use tags::{artwork, lyrics};
pub use watcher::{Watcher, watch};

/// `FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM`, both set on folders such
/// as `$RECYCLE.BIN` that hold no music of the user's. System alone is often
/// set on an album's folder to give it a picture.
const HIDDEN_AND_SYSTEM: u32 = 0x2 | 0x4;
/// `FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS`, on a file OneDrive keeps online
/// only, which reading would download.
const ONLINE_ONLY: u32 = 0x0040_0000;

static FOLDERS: RwLock<Vec<PathBuf>> = RwLock::new(Vec::new());
// Process-wide scan revision so reloading `Library` after an idle drop never resets it to 0.
static NEXT_REVISION: AtomicU64 = AtomicU64::new(1);

/// The folders `owns` allows, kept in step with the settings.
pub fn set_folders(folders: &[PathBuf]) {
    *FOLDERS.write().unwrap_or_else(PoisonError::into_inner) = folders.to_vec();
}

pub fn folders() -> Vec<PathBuf> {
    FOLDERS
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// Whether `path` is in a folder the user added. Paths anywhere else, as
/// YouTube's data might hold, are never read, so no share they didn't pick
/// is reached.
pub fn owns(path: &Path) -> bool {
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return false;
    }
    (FOLDERS.read().unwrap_or_else(PoisonError::into_inner))
        .iter()
        .any(|folder| path.starts_with(folder))
}

/// Which of the local tracks `paths` have lost their files: missing while
/// the folder they're in is there, so an unplugged drive or a sleeping share
/// loses nothing. Blocking.
pub fn gone(paths: HashSet<String>) -> HashSet<String> {
    if paths.is_empty() {
        return paths;
    }
    gone_from(paths, &folders())
}

fn gone_from(mut paths: HashSet<String>, folders: &[PathBuf]) -> HashSet<String> {
    let reachable: Vec<&PathBuf> = folders
        .iter()
        .filter(|f| matches!(f.try_exists(), Ok(true)))
        .collect();
    paths.retain(|path| {
        let path = Path::new(path);
        reachable.iter().any(|f| path.starts_with(f)) && matches!(path.try_exists(), Ok(false))
    });
    paths
}

/// The folders to list, without those inside another, which are listed with it.
fn roots(folders: &[PathBuf]) -> Vec<PathBuf> {
    let mut roots = folders.to_vec();
    roots.sort();
    roots.dedup_by(|inner, outer| inner.starts_with(outer));
    roots
}

/// How many files are read at once: half the CPU's threads, so what's playing
/// keeps the rest, and no more than a drive gains from.
fn readers() -> usize {
    (thread::available_parallelism().map_or(1, NonZero::get) / 2).clamp(1, 8)
}

/// Whether `folder` is on a drive that says it has no head to move, so files can be read at once.
/// shortcut: a drive mounted in a folder answers as the one around it; look the
/// volume up if its slower scans matter.
fn seekless(folder: &Path) -> bool {
    let Ok(real) = folder.canonicalize() else {
        return false;
    };
    let Some(Component::Prefix(prefix)) = real.components().next() else {
        return false;
    };
    let Prefix::VerbatimDisk(letter) = prefix.kind() else {
        return false;
    };
    // Opened for no access, which needs no administrator.
    let Ok(volume) = std::fs::OpenOptions::new()
        .access_mode(0)
        .open(format!(r"\\.\{}:", char::from(letter)))
    else {
        return false;
    };
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceSeekPenaltyProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    // Bytes, as a driver may answer what isn't a `bool`; all set, as a short
    // answer isn't a yes.
    let mut answer = [1u8; size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>()];
    let mut written = 0;
    // SAFETY: `volume` stays open and isn't overlapped, and both buffers are
    // as long as is said.
    let asked = unsafe {
        DeviceIoControl(
            volume.as_raw_handle(),
            IOCTL_STORAGE_QUERY_PROPERTY,
            (&raw const query).cast(),
            size_of_val(&query) as u32,
            answer.as_mut_ptr().cast(),
            size_of_val(&answer) as u32,
            &mut written,
            std::ptr::null_mut(),
        )
    };
    asked != 0 && answer[offset_of!(DEVICE_SEEK_PENALTY_DESCRIPTOR, IncursSeekPenalty)] == 0
}

/// What `read` makes of each of `items`, in their order, on this thread and
/// `readers - 1` more.
fn in_parallel<I: Sync, T: Send + Sync>(
    readers: usize,
    items: &[I],
    read: impl Fn(&I) -> T + Sync,
) -> Vec<T> {
    let done: Vec<OnceLock<T>> = items.iter().map(|_| OnceLock::new()).collect();
    let next = AtomicUsize::new(0);
    let work = || {
        while let i = next.fetch_add(1, Ordering::Relaxed)
            && let Some(item) = items.get(i)
        {
            let _ = done[i].set(read(item));
        }
    };
    thread::scope(|scope| {
        for _ in 1..readers.min(items.len()) {
            // Named and sized as the runtime's own, so a broken file's panic
            // fails only the scan; `scope` passes it on to this thread.
            let helper = thread::Builder::new()
                .name(REQUEST_THREAD.into())
                .stack_size(8 << 20)
                .spawn_scoped(scope, || {
                    lower_thread_priority();
                    work();
                });
            // The threads there are read the rest.
            if helper.is_err() {
                break;
            }
        }
        work();
    });
    done.into_iter().filter_map(OnceLock::into_inner).collect()
}

fn library_path() -> PathBuf {
    crate::settings::data_dir().join("local.json")
}

/// Bumped when scans read new tags, forcing older entries to be re-read:
/// 1 adds FLAC play length/gain; 2 adds `.m4a` codec, gapless length and gain.
const VERSION: u32 = 2;

/// A file as read, with what its track sorts and shares a cover by.
struct Song {
    track: Track,
    /// The album artist, or else the track's own.
    by: String,
    disc: u16,
    cover: bool,
    /// Lossless codec (FLAC or ALAC), preferred over lossy AAC when matching.
    lossless: bool,
    /// Its ReplayGain track gain, in dB.
    gain: Option<f32>,
}

mod compact_files {
    use std::{
        collections::HashMap,
        fmt,
        path::{Path, PathBuf},
        time::Duration,
    };

    use serde::{
        Deserialize, Deserializer, Serialize, Serializer,
        de::{MapAccess, SeqAccess, Visitor},
        ser::SerializeMap,
    };

    use super::{ArtistRef, Song, Track};

    fn is_zero_u16(v: &u16) -> bool {
        *v == 0
    }

    struct CompactDuration(Duration);

    impl Serialize for CompactDuration {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let nanos = self.0.subsec_nanos();
            if nanos == 0 {
                serializer.serialize_u64(self.0.as_secs())
            } else {
                (self.0.as_secs(), nanos).serialize(serializer)
            }
        }
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "lowercase")]
    enum DurationField {
        Secs,
        Nanos,
        #[serde(other)]
        Other,
    }

    impl<'de> Deserialize<'de> for CompactDuration {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct DurationVisitor;

            impl<'de> Visitor<'de> for DurationVisitor {
                type Value = CompactDuration;

                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a duration as seconds, [secs, nanos], or {secs, nanos}")
                }

                fn visit_u64<E: serde::de::Error>(self, secs: u64) -> Result<Self::Value, E> {
                    Ok(CompactDuration(Duration::from_secs(secs)))
                }

                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                    let secs = seq
                        .next_element::<u64>()?
                        .ok_or_else(|| serde::de::Error::invalid_length(0, &self))?;
                    let nanos = seq.next_element::<u32>()?.unwrap_or(0);
                    Ok(CompactDuration(Duration::new(secs, nanos)))
                }

                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    let mut secs = None;
                    let mut nanos = None;
                    while let Some(key) = map.next_key::<DurationField>()? {
                        match key {
                            DurationField::Secs => secs = Some(map.next_value::<u64>()?),
                            DurationField::Nanos => nanos = Some(map.next_value::<u32>()?),
                            DurationField::Other => {
                                let _ = map.next_value::<serde::de::IgnoredAny>()?;
                            }
                        }
                    }
                    let secs = secs.ok_or_else(|| serde::de::Error::missing_field("secs"))?;
                    Ok(CompactDuration(Duration::new(secs, nanos.unwrap_or(0))))
                }
            }

            deserializer.deserialize_any(DurationVisitor)
        }
    }

    #[derive(Serialize)]
    struct CompactSong<'a> {
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<&'a str>,
        t: &'a str,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        a: Vec<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        al: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        d: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        n: Option<u16>,
        #[serde(skip_serializing_if = "Option::is_none")]
        by: Option<&'a str>,
        #[serde(skip_serializing_if = "is_zero_u16")]
        dc: u16,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        c: bool,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        l: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        g: Option<f32>,
    }

    impl<'a> CompactSong<'a> {
        fn from_song(path: &Path, song: &'a Song) -> Self {
            let id =
                (path.to_str() != Some(song.track.id.as_str())).then_some(song.track.id.as_str());
            let by_matches_artists = match song.track.artists.as_slice() {
                [only] => song.by == only.name,
                _ => song.by == song.track.artist_names(),
            };
            let by = (!by_matches_artists).then_some(song.by.as_str());
            Self {
                id,
                t: song.track.title.as_str(),
                a: song.track.artists.iter().map(|a| a.name.as_str()).collect(),
                al: song.track.album.as_ref().map(|(_, name)| name.as_str()),
                d: song.track.duration,
                n: song.track.track_nr,
                by,
                dc: song.disc,
                c: song.cover,
                l: song.lossless,
                g: song.gain,
            }
        }
    }

    #[derive(Deserialize)]
    struct RawSong {
        // Legacy v2 format
        track: Option<Track>,
        #[serde(default)]
        disc: u16,
        #[serde(default)]
        cover: bool,
        #[serde(default)]
        lossless: bool,
        gain: Option<f32>,
        // Shared across legacy and compact formats
        by: Option<String>,
        // Compact format
        id: Option<String>,
        t: Option<String>,
        #[serde(default)]
        a: Vec<String>,
        al: Option<String>,
        d: Option<u32>,
        n: Option<u16>,
        #[serde(default)]
        dc: u16,
        #[serde(default)]
        c: bool,
        #[serde(default)]
        l: bool,
        g: Option<f32>,
    }

    impl RawSong {
        fn into_song(self, path: &Path) -> Song {
            if let Some(track) = self.track {
                let by = self.by.unwrap_or_else(|| track.artist_names());
                return Song {
                    track,
                    by,
                    disc: self.disc,
                    cover: self.cover,
                    lossless: self.lossless,
                    gain: self.gain,
                };
            }
            let id = self
                .id
                .unwrap_or_else(|| path.to_str().unwrap_or_default().to_owned());
            let track = Track {
                id,
                title: self.t.unwrap_or_default(),
                artists: self
                    .a
                    .into_iter()
                    .map(|name| ArtistRef { id: None, name })
                    .collect(),
                album: self.al.map(|name| (name.clone(), name)),
                duration: self.d,
                track_nr: self.n,
                ..Default::default()
            };
            let by = self.by.unwrap_or_else(|| track.artist_names());
            Song {
                track,
                by,
                disc: self.dc,
                cover: self.c,
                lossless: self.l,
                gain: self.g,
            }
        }
    }

    pub(super) fn serialize<S: Serializer>(
        files: &HashMap<PathBuf, (Duration, Option<Song>)>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(files.len()))?;
        for (path, (modified, song)) in files {
            let entry = (
                CompactDuration(*modified),
                song.as_ref().map(|s| CompactSong::from_song(path, s)),
            );
            map.serialize_entry(path, &entry)?;
        }
        map.end()
    }

    type FilesMap = HashMap<PathBuf, (Duration, Option<Song>)>;

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<FilesMap, D::Error> {
        struct FilesVisitor;

        impl<'de> Visitor<'de> for FilesVisitor {
            type Value = FilesMap;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a map of local file paths to cached songs")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut access: M) -> Result<Self::Value, M::Error> {
                let mut map = HashMap::with_capacity(access.size_hint().unwrap_or(0));
                while let Some((path, (CompactDuration(modified), raw))) =
                    access.next_entry::<PathBuf, (CompactDuration, Option<RawSong>)>()?
                {
                    let song = raw.map(|r| r.into_song(&path));
                    map.insert(path, (modified, song));
                }
                Ok(map)
            }
        }

        deserializer.deserialize_map(FilesVisitor)
    }
}

/// Each file's song by path, with its modified time since 1970 when read, so
/// a scan reads only new or changed files. One that won't open is kept as
/// `None`, so it isn't tried again until it changes.
#[derive(Default, Serialize, Deserialize)]
pub struct Library {
    #[serde(default)]
    version: u32,
    #[serde(with = "compact_files")]
    files: HashMap<PathBuf, (Duration, Option<Song>)>,
    /// The folders `files` covers, those inside another left out.
    #[serde(default)]
    scanned: HashSet<PathBuf>,
    /// The online-only files the last scan listed, which `files` leaves out.
    #[serde(default, skip_serializing_if = "HashSet::is_empty")]
    online: HashSet<String>,
    /// The folders the last scan couldn't list, whose files it left out.
    #[serde(default, skip_serializing_if = "HashSet::is_empty")]
    away: HashSet<PathBuf>,
    /// Counts the scans that found a change, so a list shown can tell it's old.
    #[serde(skip)]
    revision: u64,
}

/// What a look through the folders found, for `Library::apply`.
pub struct Found {
    /// The files read before and not changed since.
    surviving: HashSet<PathBuf>,
    scanned: HashSet<PathBuf>,
    read: Vec<(PathBuf, (Duration, Option<Song>))>,
    online: HashSet<String>,
    away: HashSet<PathBuf>,
}

impl Library {
    pub fn load() -> Self {
        Self::load_from(&library_path())
    }

    fn load_from(path: &Path) -> Self {
        let mut library = crate::settings::read_json::<Self>(path)
            .unwrap_or_default()
            .upgraded();
        library.revision = NEXT_REVISION.load(Ordering::Acquire);
        library
    }

    /// Without the files an older version read, so they're read again.
    fn upgraded(mut self) -> Self {
        if self.version < 1 {
            self.files.retain(|path, _| !tags::is_flac(path));
        }
        if self.version < VERSION {
            self.files.retain(|path, _| !tags::is_m4a(path));
            // Part of the music is out until it is scanned again.
            self.scanned.clear();
            self.version = VERSION;
        }
        self
    }

    pub fn save(&self) {
        if let Err(e) = crate::settings::try_write_json_gz(&library_path(), self) {
            log::warn!("could not save the local files: {e}");
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The files in `folders` and below, reading those new or changed, for
    /// `apply`. Blocking.
    pub fn look(&self, folders: &[PathBuf]) -> Found {
        let mut surviving = HashSet::with_capacity(self.files.len());
        let mut to_read = Vec::new();
        let mut away = HashSet::new();
        // Listed by name and not kept, so they're read once downloaded.
        let mut online = HashSet::new();
        let roots = roots(folders);
        let mut dirs = roots.clone();
        while let Some(dir) = dirs.pop() {
            let entries = match std::fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(e) => {
                    log::debug!("could not list a music folder: {e}");
                    // An unplugged drive or a sleeping share keeps what was
                    // read of it, so it isn't all read again once it's back.
                    if roots.contains(&dir) {
                        away.insert(dir);
                    }
                    continue;
                }
            };
            for entry in entries.flatten() {
                // Links aren't followed, so a loop of them can't trap the scan.
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if kind.is_dir() {
                    if entry
                        .metadata()
                        .is_ok_and(|m| m.file_attributes() & HIDDEN_AND_SYSTEM != HIDDEN_AND_SYSTEM)
                    {
                        dirs.push(entry.path());
                    }
                    continue;
                }
                if !kind.is_file() {
                    continue;
                }
                let file_name = entry.file_name();
                if !is_audio(Path::new(&file_name)) {
                    continue;
                }
                let Ok(metadata) = entry.metadata() else {
                    continue;
                };
                let path = entry.path();
                // Paths that aren't Unicode can't be a track's ID.
                let Some(id) = path.to_str() else {
                    continue;
                };
                let Ok(modified) = metadata.modified() else {
                    continue;
                };
                // A file dated before 1970 reads as 1970.
                let modified =
                    (modified.duration_since(SystemTime::UNIX_EPOCH)).unwrap_or_default();
                if let Some((at, _)) = self.files.get(&path)
                    && *at == modified
                {
                    surviving.insert(path);
                    continue;
                }
                if metadata.file_attributes() & ONLINE_ONLY != 0 {
                    online.insert(id.to_owned());
                    continue;
                }
                to_read.push((path, modified));
            }
        }

        let at_once = roots
            .iter()
            .all(|root| !to_read.iter().any(|(p, _)| p.starts_with(root)) || seekless(root));
        let readers = if at_once { readers() } else { 1 };
        let songs = in_parallel(readers, &to_read, |(path, _)| read_song(path));
        let mut read = Vec::with_capacity(to_read.len());
        for ((path, modified), song) in to_read.into_iter().zip(songs) {
            match song {
                Ok(song) => read.push((path, (modified, song))),
                // Not kept, so it's tried again next time.
                Err(e) => log::debug!("could not read an audio file: {e}"),
            }
        }

        // One lost partway through is away too, or its files not reached would be forgotten.
        let lost = |root: &&PathBuf| !away.contains(*root) && std::fs::read_dir(root).is_err();
        let lost: Vec<_> = roots.iter().filter(lost).cloned().collect();
        away.extend(lost);
        online.retain(|id| !away.iter().any(|dir| Path::new(id).starts_with(dir)));

        Found {
            surviving,
            scanned: roots.into_iter().collect(),
            read,
            online,
            away,
        }
    }

    /// Takes in what `look` found, and whether any file was new, changed or gone.
    pub fn apply(&mut self, found: Found) -> bool {
        // Update `self.files` in-place: drop gone/replaced entries, then insert newly read ones.
        let before_len = self.files.len();
        self.files.retain(|path, _| {
            found.surviving.contains(path) || found.away.iter().any(|dir| path.starts_with(dir))
        });
        // Songs away aren't listed, nor are online-only ones kept in `files`.
        let changed = self.files.len() != before_len
            || !found.read.is_empty()
            || found.scanned != self.scanned
            || found.online != self.online
            || found.away != self.away;
        self.files.extend(found.read);
        self.scanned = found.scanned;
        self.online = found.online;
        self.away = found.away;
        if changed {
            self.revision = NEXT_REVISION.fetch_add(1, Ordering::AcqRel) + 1;
        }
        changed
    }

    /// The tracks last found, by album artist, album, disc and track number.
    pub fn tracks(&self) -> Vec<Track> {
        let online = self.online_songs();
        let songs = self.files.iter().filter_map(|(path, (_, s))| {
            if !self.away.is_empty() && self.away.iter().any(|dir| path.starts_with(dir)) {
                return None;
            }
            s.as_ref()
        });
        tracks(songs.chain(&online))
    }

    /// The online-only files, named by their paths alone.
    fn online_songs(&self) -> Vec<Song> {
        (self.online.iter())
            .filter_map(|id| song(Path::new(id), Tags::default(), false, false, None))
            .collect()
    }

    /// The tracks as last scanned in the `folders` that answer now, and the revision
    /// if that is all of it. `None` with none, or a folder not yet scanned. Blocking.
    pub fn known(&self, folders: &[PathBuf]) -> Option<(Vec<Track>, Option<u64>)> {
        let roots = roots(folders);
        if !(roots.iter()).all(|root| self.scanned.iter().any(|s| root.starts_with(s))) {
            return None;
        }
        let (here, away): (HashSet<_>, HashSet<_>) =
            (roots.into_iter()).partition(|root| std::fs::read_dir(root).is_ok());
        let listed = |path: &Path| here.iter().any(|root| path.starts_with(root));
        let mut online = self.online_songs();
        online.retain(|s| listed(Path::new(&s.track.id)));
        let songs = (self.files.iter())
            .filter(|(path, _)| listed(path))
            .filter_map(|(_, (_, s))| s.as_ref());
        let tracks = tracks(songs.chain(&online));
        (!tracks.is_empty()).then(|| (tracks, (away == self.away).then_some(self.revision)))
    }
}

/// `songs` in order as tracks.
fn tracks<'a>(songs: impl Iterator<Item = &'a Song>) -> Vec<Track> {
    let mut songs: Vec<&Song> = songs.collect();
    songs.sort_by_cached_key(|&s| {
        (
            s.by.to_lowercase(),
            s.track.album_name().to_lowercase(),
            s.disc,
            s.track.track_nr,
            s.track.title.to_lowercase(),
            // So files alike keep their places from one scan to the next.
            s.track.id.as_str(),
        )
    });
    let mut tracks = Vec::with_capacity(songs.len());
    let same_album = |a: &&Song, b: &&Song| {
        a.track.album.is_some() && a.by == b.by && a.track.album == b.track.album
    };
    for album in songs.chunk_by(same_album) {
        // One file's cover for the whole album, so it is read and decoded once.
        let cover = album.iter().find(|s| s.cover).map(|s| s.track.id.clone());
        tracks.extend(album.iter().map(|s| Track {
            thumb: cover.clone(),
            ..s.track.clone()
        }));
    }
    tracks
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    impl Library {
        fn scan(&mut self, folders: &[PathBuf]) -> (Vec<Track>, bool) {
            let found = self.look(folders);
            let changed = self.apply(found);
            (self.tracks(), changed)
        }
    }

    /// A 16-bit WAV of interleaved `samples`.
    pub(crate) fn write_wav(path: &Path, samples: &[f32], rate: u32, channels: u16) {
        let data: Vec<u8> = samples
            .iter()
            .flat_map(|s| ((s * 32_767.0) as i16).to_le_bytes())
            .collect();
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + data.len() as u32).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend(1u16.to_le_bytes()); // PCM
        wav.extend(channels.to_le_bytes());
        wav.extend(rate.to_le_bytes());
        wav.extend((rate * 2 * u32::from(channels)).to_le_bytes());
        wav.extend((2 * channels).to_le_bytes());
        wav.extend(16u16.to_le_bytes());
        wav.extend(b"data");
        wav.extend((data.len() as u32).to_le_bytes());
        wav.extend(data);
        std::fs::write(path, wav).unwrap();
    }

    /// Samples per frame of `flac`.
    pub(crate) const FLAC_BLOCK: usize = 4096;
    /// Bytes before the first frame of `flac` without comments, and in each frame.
    pub(crate) const FLAC_HEAD: usize = 42;
    pub(crate) const FLAC_FRAME: usize = 6 + 1 + 2 * FLAC_BLOCK + 2;

    /// An 8 kHz, 16-bit mono FLAC of `samples`, a whole number of frames of
    /// them stored verbatim, with no MD5, tagged with any `comments`.
    pub(crate) fn flac(samples: &[i16], comments: &[&str]) -> Vec<u8> {
        fn crc(bytes: &[u8], width: u32, poly: u32) -> u32 {
            let top = 1 << (width - 1);
            bytes.iter().fold(0, |mut crc, &b| {
                crc ^= u32::from(b) << (width - 8);
                for _ in 0..8 {
                    crc = crc << 1 ^ if crc & top != 0 { poly } else { 0 };
                }
                crc & ((1 << width) - 1)
            })
        }
        let mut out = b"fLaC".to_vec();
        // STREAMINFO, 34 bytes, last without comments: fixed block sizes, frame sizes unknown.
        out.extend([u8::from(comments.is_empty()) << 7, 0, 0, 34]);
        out.extend((FLAC_BLOCK as u16).to_be_bytes().repeat(2));
        out.extend([0; 6]);
        let info = 8_000u64 << 44 | 15 << 36 | samples.len() as u64;
        out.extend(info.to_be_bytes());
        out.extend([0; 16]);
        if !comments.is_empty() {
            // A Vorbis comment block with no vendor.
            let mut block = [0; 4].to_vec();
            block.extend((comments.len() as u32).to_le_bytes());
            for comment in comments {
                block.extend((comment.len() as u32).to_le_bytes());
                block.extend(comment.as_bytes());
            }
            out.push(0x84);
            out.extend(&(block.len() as u32).to_be_bytes()[1..]);
            out.extend(block);
        }
        for (n, block) in samples.chunks(FLAC_BLOCK).enumerate() {
            assert!(block.len() == FLAC_BLOCK && n < 128);
            let start = out.len();
            // 4096 samples at 8 kHz, mono, 16-bit, then the frame's number.
            out.extend([0xFF, 0xF8, 0xC4, 0x08, n as u8]);
            out.push(crc(&out[start..], 8, 0x07) as u8);
            out.push(0x02);
            out.extend(block.iter().flat_map(|s| s.to_be_bytes()));
            out.extend((crc(&out[start..], 16, 0x8005) as u16).to_be_bytes());
        }
        out
    }

    pub(crate) fn tiny_png(color: [u8; 3]) -> Vec<u8> {
        let image = image::RgbImage::from_pixel(4, 4, image::Rgb(color));
        let mut out = std::io::Cursor::new(Vec::new());
        image.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    pub(super) fn flac_with_pictures(pictures: &[(u32, &[u8])]) -> Vec<u8> {
        let mut bytes = flac(&[0; FLAC_BLOCK], &[]);
        bytes[4] &= 0x7f; // STREAMINFO is no longer the last block.
        let mut blocks = Vec::new();
        for (i, &(kind, data)) in pictures.iter().enumerate() {
            let mut body = kind.to_be_bytes().to_vec();
            body.extend(9u32.to_be_bytes());
            body.extend(b"image/png");
            body.extend([0; 20]); // Empty description and unspecified dimensions.
            body.extend((data.len() as u32).to_be_bytes());
            body.extend(data);
            blocks.push(if i + 1 == pictures.len() { 0x86 } else { 6 });
            blocks.extend(&(body.len() as u32).to_be_bytes()[1..]);
            blocks.extend(body);
        }
        bytes.splice(FLAC_HEAD..FLAC_HEAD, blocks);
        bytes
    }

    /// The file's length to the second, as its tags are read.
    pub(crate) fn secs(path: &Path) -> Option<u32> {
        read_song(path).ok()??.track.duration
    }

    #[test]
    fn reads_an_untagged_file_by_its_name() {
        let dir = std::env::temp_dir().join(format!("lily-untagged-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("Some Song.wav");
        write_wav(&path, &[0.0; 16_000], 8_000, 1);
        let (tracks, _) = Library::default().scan(std::slice::from_ref(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
        let [track] = tracks.as_slice() else {
            panic!("one track, found {}", tracks.len());
        };
        assert_eq!(track.id, path.to_str().unwrap());
        assert_eq!(track.title, "Some Song");
        assert_eq!(track.duration, Some(2));
        assert!(track.artists.is_empty() && track.album.is_none());
        assert_eq!(track.thumb, None, "no cover to read");
    }

    fn tagged(id: &str, by: &str, album: Option<&str>, disc: u16, nr: u16, cover: bool) -> Song {
        Song {
            track: Track {
                id: id.into(),
                album: album.map(|a| (a.into(), a.into())),
                track_nr: Some(nr),
                ..Default::default()
            },
            by: by.into(),
            disc,
            cover,
            lossless: false,
            gain: None,
        }
    }

    #[test]
    fn orders_albums_by_disc_and_shares_their_cover() {
        let songs = [
            tagged("2-1", "Band", Some("Album"), 2, 1, true),
            tagged("1-2", "Band", Some("Album"), 1, 2, false),
            tagged("1-1", "band", Some("Album"), 1, 1, false),
            tagged("loose", "Band", None, 0, 1, true),
            tagged("plain", "Band", None, 0, 2, false),
        ];
        let tracks = tracks(songs.iter());
        let order: Vec<_> = tracks
            .iter()
            .map(|t| (t.id.as_str(), t.thumb.as_deref()))
            .collect();
        assert_eq!(
            order,
            [
                ("loose", Some("loose")),
                ("plain", None),
                // Named differently, so not the same album's cover.
                ("1-1", None),
                ("1-2", Some("2-1")),
                ("2-1", Some("2-1")),
            ]
        );
    }

    #[test]
    fn owns_only_the_folders_added() {
        set_folders(&[PathBuf::from(r"C:\Music")]);
        assert!(owns(Path::new(r"C:\Music\Band\a.mp3")));
        assert!(!owns(Path::new(r"C:\Music\..\Windows\win.ini")));
        assert!(!owns(Path::new(r"C:\Musicals\a.mp3")));
        assert!(!owns(Path::new(r"\\host\share\a.jpg")));
        assert!(!owns(Path::new("//yt3.ggpht.com/a")));
    }

    #[test]
    fn a_file_is_gone_only_from_a_folder_still_there() {
        let dir = std::env::temp_dir().join(format!("lily-gone-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("here.wav"), b"").unwrap();
        let unplugged = dir.with_extension("unplugged");
        let path = |p: &Path| p.to_str().unwrap().to_owned();
        let paths = HashSet::from([
            path(&dir.join("here.wav")),
            path(&dir.join("deleted.wav")),
            path(&unplugged.join("away.wav")),
        ]);
        let gone = gone_from(paths, &[dir.clone(), unplugged]);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(gone, HashSet::from([path(&dir.join("deleted.wav"))]));
    }

    #[test]
    fn a_local_track_never_passes_for_a_youtube_one() {
        let track = Track {
            id: r"C:\Music\ab.mp3".into(),
            album: Some(("Album".into(), "Album".into())),
            ..Default::default()
        };
        assert!(track.is_local());
        assert!(!crate::api::is_video_id(&track.id));
        assert_eq!(track.album_id(), None, "no YouTube album to open");
        let youtube = Track {
            id: "dQw4w9WgXcQ".into(),
            ..Default::default()
        };
        assert!(!youtube.is_local());
        assert!(crate::api::is_video_id(&youtube.id));
    }

    #[test]
    fn an_older_versions_flacs_and_m4as_are_read_again() {
        let file = |name: &str| (PathBuf::from(name), (Duration::ZERO, None));
        let old = Library {
            files: HashMap::from([
                file(r"C:\M\a.FLAC"),
                file(r"C:\M\b.mp3"),
                file(r"C:\M\c.m4a"),
            ]),
            ..Default::default()
        };
        let library = old.upgraded();
        assert_eq!(library.version, VERSION);
        assert_eq!(
            library.files.keys().collect::<Vec<_>>(),
            [Path::new(r"C:\M\b.mp3")]
        );
        // Upgrading from v1 keeps already-scanned FLACs and only re-reads .m4a files.
        let v1 = Library {
            version: 1,
            scanned: HashSet::from([PathBuf::from(r"C:\M")]),
            files: HashMap::from([file(r"C:\M\a.flac"), file(r"C:\M\c.M4A")]),
            ..Default::default()
        }
        .upgraded();
        assert_eq!(
            v1.files.keys().collect::<Vec<_>>(),
            [Path::new(r"C:\M\a.flac")]
        );
        assert!(v1.scanned.is_empty(), "not all of the folder's music");
        let again = Library {
            files: HashMap::from([file(r"C:\M\a.flac"), file(r"C:\M\c.m4a")]),
            ..library
        };
        assert_eq!(again.upgraded().files.len(), 2, "read once");
    }

    #[test]
    fn reads_at_once_in_order_and_passes_a_panic_on() {
        // Each waits for four to be reading, and gives up if they never are.
        let reading = AtomicUsize::new(0);
        let all_in = || {
            reading.fetch_add(1, Ordering::Relaxed);
            let since = std::time::Instant::now();
            while reading.load(Ordering::Relaxed) < 4 {
                assert!(since.elapsed() < Duration::from_secs(10), "read in turn");
                thread::sleep(Duration::from_millis(1));
            }
        };
        let here = thread::current().id();
        let read = in_parallel(4, &[0, 1, 2, 3], |&i| {
            all_in();
            let on = thread::current();
            // The panic hook ends the app for a thread of any other name.
            assert!(on.id() == here || on.name() == Some(REQUEST_THREAD));
            i * 10
        });
        assert_eq!(read, [0, 10, 20, 30]);
        reading.store(0, Ordering::Relaxed);
        let broken = std::panic::catch_unwind(|| {
            in_parallel(4, &[0, 1, 2, 3], |_| {
                all_in();
                assert!(thread::current().id() == here, "a test panic");
            })
        });
        assert!(broken.is_err(), "a panic on another thread fails the scan");
    }

    #[test]
    fn a_folder_that_is_not_there_is_not_called_seekless() {
        assert!(!seekless(&std::env::temp_dir().join("lily-no-such-folder")));
    }

    #[test]
    fn each_file_keeps_its_own_tags() {
        let dir = std::env::temp_dir().join(format!("lily-many-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for secs in 1..=30 {
            let path = dir.join(format!("{secs:02}.wav"));
            write_wav(&path, &vec![0.0; secs * 100], 100, 1);
        }
        std::fs::write(dir.join("broken.mp3"), b"not audio").unwrap();
        let mut library = Library::default();
        let (tracks, _) = library.scan(std::slice::from_ref(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(library.files.len(), 31, "one that isn't audio is kept too");
        let read: Vec<_> = tracks
            .iter()
            .map(|t| (t.title.clone(), t.duration))
            .collect();
        let written: Vec<_> = (1..=30).map(|s| (format!("{s:02}"), Some(s))).collect();
        assert_eq!(read, written);
    }

    #[test]
    fn rescans_only_what_changed() {
        let dir = std::env::temp_dir().join(format!("lily-local-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("inner")).unwrap();
        // Not audio, so it reads as nothing and is kept as such.
        std::fs::write(dir.join("inner").join("broken.mp3"), b"not audio").unwrap();
        std::fs::write(dir.join("cover.jpg"), b"jpeg").unwrap();
        let mut library = Library::default();
        let folders = [dir.clone(), dir.join("inner")];
        assert_eq!(library.scan(&folders), (Vec::new(), true));
        assert_eq!(library.files.len(), 1, "found once, though in two folders");
        assert_eq!(library.scan(&folders), (Vec::new(), false), "nothing new");
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            library.scan(&folders),
            (Vec::new(), true),
            "its songs aren't listed while it's away"
        );
        assert_eq!(
            library.files.len(),
            1,
            "a folder that is away keeps its files"
        );
        std::fs::create_dir_all(dir.join("inner")).unwrap();
        assert_eq!(library.scan(&folders), (Vec::new(), true));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(library.files.is_empty(), "a file gone is forgotten");
    }

    #[test]
    fn known_songs_show_only_from_folders_that_answer() {
        let dir = std::env::temp_dir().join(format!("lily-known-{}", std::process::id()));
        let [a, b, c] = ["a", "b", "c"].map(|name| dir.join(name));
        for folder in [&a, &b] {
            std::fs::create_dir_all(folder).unwrap();
            write_wav(&folder.join("song.wav"), &[0.0; 8_000], 8_000, 1);
        }
        let both = [a.clone(), b.clone()];
        let mut library = Library::default().upgraded();
        assert_eq!(library.known(&both), None, "nothing scanned yet");
        let (all, _) = library.scan(&both);
        assert_eq!(
            library.known(&both),
            Some((all.clone(), Some(library.revision())))
        );

        let only = |known: Option<(Vec<Track>, Option<u64>)>, folder: &Path| {
            let (tracks, revision) = known.unwrap();
            assert_eq!(tracks.len(), 1);
            assert!(Path::new(&tracks[0].id).starts_with(folder));
            revision
        };
        only(library.known(std::slice::from_ref(&a)), &a);

        // Unplugged since the scan: left out, and shown again whatever the next scan finds.
        let hidden = dir.join("hidden");
        std::fs::rename(&b, &hidden).unwrap();
        assert_eq!(only(library.known(&both), &a), None);
        library.scan(&both);
        assert_eq!(only(library.known(&both), &a), Some(library.revision()));
        std::fs::rename(&hidden, &b).unwrap();
        assert_eq!(library.known(&both), Some((all, None)), "back again");

        std::fs::create_dir_all(&c).unwrap();
        let added = [a, b, c];
        assert_eq!(library.known(&added), None, "a folder just added");
        let parent = std::slice::from_ref(&dir);
        assert_eq!(library.known(parent), None, "or the one they are in");
        library.scan(&added);
        assert!(library.known(&added).is_some(), "one may hold nothing");
        std::fs::remove_dir(&added[2]).unwrap();
        library.scan(&added);
        let json = dir.join("local.json");
        crate::settings::save_json(&json, &library, "test local files");
        let mut reloaded = Library::load_from(&json);
        let (_, revision) = reloaded.known(&added).expect("nor answer");
        assert_eq!(revision, Some(reloaded.revision()));
        assert!(!reloaded.scan(&added).1, "nothing to save or show again");
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(library.known(&added), None, "none answer");
    }

    #[test]
    fn online_only_songs_are_known_by_name() {
        let dir = std::env::temp_dir().join(format!("lily-online-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let library = Library {
            scanned: HashSet::from([dir.clone()]),
            online: HashSet::from([dir.join("Some Song.mp3").to_str().unwrap().to_owned()]),
            ..Default::default()
        };
        let json = dir.join("local.json");
        crate::settings::save_json(&json, &library, "test local files");
        let known = library.known(std::slice::from_ref(&dir));
        let reloaded = Library::load_from(&json);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(reloaded.online, library.online, "nor lost by a restart");
        let (tracks, revision) = known.unwrap();
        assert_eq!(tracks, library.tracks());
        assert_eq!((tracks[0].title.as_str(), revision), ("Some Song", Some(0)));
    }

    #[test]
    fn reloaded_library_keeps_monotonic_revision() {
        let dir = std::env::temp_dir().join(format!("lily-rev-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let json = dir.join("local.json");
        let wav = dir.join("one.wav");
        write_wav(&wav, &[0.0; 8_000], 8_000, 1);

        let mut first = Library::load_from(&json);
        let initial = first.revision();
        assert!(initial >= 1);
        let (_, changed) = first.scan(std::slice::from_ref(&dir));
        assert!(changed);
        let after_first = first.revision();
        assert!(after_first > initial);
        crate::settings::save_json(&json, &first, "test local files");
        drop(first);

        let mut reloaded = Library::load_from(&json);
        assert!(reloaded.revision() >= after_first);
        let rev_before = reloaded.revision();
        let (_, changed_again) = reloaded.scan(std::slice::from_ref(&dir));
        assert!(!changed_again);
        assert_eq!(reloaded.revision(), rev_before);

        write_wav(&dir.join("two.wav"), &[0.0; 8_000], 8_000, 1);
        let (_, changed_new) = reloaded.scan(std::slice::from_ref(&dir));
        assert!(changed_new);
        assert!(reloaded.revision() > rev_before);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
