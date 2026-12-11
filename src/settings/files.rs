//! The data folder, and the writes that keep its files whole: each goes to
//! a temporary file renamed into place, and saves made off the UI thread are
//! numbered so a late one can't overwrite a newer.

use std::{
    fs::File,
    io::{self, BufRead, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use serde::{Serialize, de::DeserializeOwned};

static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();

fn app_data() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

/// `%APPDATA%\Lily`, where settings and caches live.
pub fn data_dir() -> PathBuf {
    DATA_DIR
        .get()
        .cloned()
        .unwrap_or_else(|| app_data().join("Lily"))
}

/// Moves the folder of the versions named ytm-native to `%APPDATA%\Lily`.
/// Run once from `main` while holding the single-instance lock, so no other
/// copy has files open; should the move fail, the old folder stays in use.
pub fn move_data_dir() {
    let (old, new) = (app_data().join("ytm-native"), app_data().join("Lily"));
    let dir = if !new.exists() && old.exists() {
        match std::fs::rename(&old, &new) {
            Ok(()) => new,
            Err(e) => {
                log::warn!("could not move {} to {}: {e}", old.display(), new.display());
                old
            }
        }
    } else {
        new
    };
    let _ = DATA_DIR.set(dir);
}

/// Renames a temporary file over `path`, so a failed write leaves the old file
/// whole. Not flushed, as most saves run on the UI thread. A temporary file
/// per write, as any worker may save.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_parts(path, |file| io::Write::write_all(file, bytes))
}

/// `write_atomic` for bytes `write` puts in the file in parts, as a stream's
/// blocks, which are then never joined in memory.
pub fn write_atomic_parts(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let partial = partial(path, "tmp");
    // The file is closed by then, as Windows renames no open file.
    let result = File::create(&partial)
        .and_then(|mut file| write(&mut file))
        .and_then(|()| std::fs::rename(&partial, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    result
}

// Builds a unique temp path next to `path` tagged with PID so other processes can't collide.
pub fn partial(path: &Path, extension: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    path.with_extension(format!("{}-{n}.{extension}", std::process::id()))
}

// Tells I/O failures apart from oversized or corrupt JSON so healthy files aren't moved aside.
#[derive(Debug)]
pub enum ReadJsonError {
    Io(io::Error),
    TooLarge,
    Invalid(serde_json::Error),
}

// Streams JSON from `path` up to `max` bytes without buffering the raw file twice.
pub fn try_read_json_within<T: DeserializeOwned>(
    path: &Path,
    max: u64,
) -> Result<T, ReadJsonError> {
    let file = File::open(path).map_err(ReadJsonError::Io)?;
    if file.metadata().map_err(ReadJsonError::Io)?.len() > max {
        return Err(ReadJsonError::TooLarge);
    }
    let mut reader = BufReader::new(file.take(max.saturating_add(1)));
    let buf = reader.fill_buf().map_err(ReadJsonError::Io)?;
    if buf.starts_with(b"\xEF\xBB\xBF") {
        reader.consume(3);
    }
    match serde_json::from_reader(&mut reader) {
        Ok(value) => {
            if reader.get_ref().limit() == 0 {
                Err(ReadJsonError::TooLarge)
            } else {
                Ok(value)
            }
        }
        Err(err) if err.is_io() => Err(ReadJsonError::Io(err.into())),
        Err(_) if reader.get_ref().limit() == 0 => Err(ReadJsonError::TooLarge),
        Err(err) => Err(ReadJsonError::Invalid(err)),
    }
}

pub(crate) fn read_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let file = File::open(path).ok()?;
    serde_json::from_reader(BufReader::new(file)).ok()
}

// Same as `read_json`, returning `None` for files larger than `max` bytes.
pub(crate) fn read_json_within<T: DeserializeOwned>(path: &Path, max: u64) -> Option<T> {
    try_read_json_within(path, max).ok()
}

pub(super) fn try_write_json<T: Serialize + ?Sized>(
    path: &Path,
    value: &T,
    pretty: bool,
) -> io::Result<()> {
    write_atomic_parts(path, |file| {
        let mut writer = BufWriter::new(file);
        let written = if pretty {
            serde_json::to_writer_pretty(&mut writer, value)
        } else {
            serde_json::to_writer(&mut writer, value)
        };
        written.map_err(io::Error::other)?;
        writer.flush()
    })
}

// Writes compact JSON atomically via a buffered temp file and logs a warning if it fails.
pub fn write_json<T: Serialize + ?Sized>(path: &Path, value: &T, what: &str) -> bool {
    let written = try_write_json(path, value, false);
    if let Err(e) = &written {
        log::warn!("could not save {what}: {e}");
    }
    written.is_ok()
}

// Writes pretty JSON atomically via a buffered temp file and logs a warning if it fails.
pub fn write_json_pretty<T: Serialize + ?Sized>(path: &Path, value: &T, what: &str) -> bool {
    let written = try_write_json(path, value, true);
    if let Err(e) = &written {
        log::warn!("could not save {what}: {e}");
    }
    written.is_ok()
}

/// Returns whether it was saved; `what` names it in the warning.
pub(crate) fn save_json(path: &Path, value: &impl Serialize, what: &str) -> bool {
    write_json(path, value, what)
}

/// Deletes through `remove` the files in `dir` that `counts` takes, first any
/// last changed over `max_age` ago, then the oldest until the rest fit
/// `budget`; one `remove` keeps, returning false, still counts toward it.
pub fn prune(
    dir: &Path,
    budget: u64,
    max_age: Option<Duration>,
    remove: impl Fn(&Path) -> bool,
    counts: impl Fn(&Path) -> bool,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(SystemTime, u64, PathBuf)> = entries
        .filter_map(|e| {
            let e = e.ok()?;
            let path = e.path();
            if !counts(&path) {
                return None;
            }
            let meta = e.metadata().ok()?;
            Some((meta.modified().ok()?, meta.len(), path))
        })
        .collect();
    files.sort_unstable_by_key(|(modified, ..)| *modified);
    let mut total: u64 = files.iter().map(|(_, size, _)| size).sum();
    let now = SystemTime::now();
    for (modified, size, path) in files {
        let old =
            max_age.is_some_and(|max| now.duration_since(modified).is_ok_and(|age| age > max));
        if !old && total <= budget {
            // Sorted oldest first, so none after is old either.
            break;
        }
        if remove(&path) {
            total -= size;
        }
    }
}

/// Marks a kept file as just used, for the prune's order; false when there
/// is none.
pub fn touch(path: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    // Attributes only, which a decoder's open of the same file shares.
    std::fs::File::options()
        .access_mode(windows_sys::Win32::Storage::FileSystem::FILE_WRITE_ATTRIBUTES)
        .open(path)
        .and_then(|file| file.set_modified(SystemTime::now()))
        .is_ok()
}

/// Numbers one file's saves, which run off the UI thread and can finish
/// out of order, so an older one finishing late can't overwrite a newer.
pub struct Saves {
    issued: AtomicU64,
    written: Mutex<u64>,
}

impl Saves {
    const fn new() -> Self {
        Self {
            issued: AtomicU64::new(0),
            written: Mutex::new(0),
        }
    }

    /// Taken on the UI thread, in the order the saves are asked for.
    pub fn ticket(&self) -> u64 {
        self.issued.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Saves `value` unless a later ticket's save has been written, which
    /// counts as saved. Returns whether it was saved.
    pub(crate) fn save(
        &self,
        ticket: u64,
        path: &Path,
        value: &impl Serialize,
        what: &str,
    ) -> bool {
        let mut written = self.written.lock().unwrap_or_else(PoisonError::into_inner);
        if ticket < *written {
            return true;
        }
        let saved = save_json(path, value, what);
        if saved {
            *written = ticket;
        }
        saved
    }
}

pub static SESSION_SAVES: Saves = Saves::new();
pub static HISTORY_SAVES: Saves = Saves::new();
pub static LYRICS_PICKS_SAVES: Saves = Saves::new();
pub static EPISODES_SAVES: Saves = Saves::new();
pub static LOCAL_MATCHES_SAVES: Saves = Saves::new();
pub static SEGMENTS_SAVES: Saves = Saves::new();
pub static AUTOMIX_SAVES: Saves = Saves::new();
pub static LOCAL_LIBRARY_SAVES: Saves = Saves::new();
pub static VERSIONS_SAVES: Saves = Saves::new();
pub static SONG_VERSIONS_SAVES: Saves = Saves::new();
pub static LIBRARY_ARTISTS_SAVES: Saves = Saves::new();

pub const MAX_ETAG_BYTES: usize = 4096;

/// Rejects control chars and oversized values so an ETag never injects HTTP headers.
pub fn etag_is_valid(etag: &str) -> bool {
    !etag.is_empty()
        && etag.len() <= MAX_ETAG_BYTES
        && !etag.bytes().any(|b| (b < 0x20 && b != 0x09) || b == 0x7F)
}

fn etag_sidecar_path(path: &Path) -> Option<PathBuf> {
    let mut name = path.file_name()?.to_os_string();
    name.push(".etag");
    Some(path.with_file_name(name))
}

/// Reads the cached HTTP ETag sidecar for `path`, if present and valid.
pub fn read_etag(path: &Path) -> Option<String> {
    let sidecar = etag_sidecar_path(path)?;
    let mut bytes = Vec::new();
    std::fs::File::open(&sidecar)
        .ok()?
        .take(MAX_ETAG_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    let etag = String::from_utf8(bytes).ok()?;
    etag_is_valid(&etag).then_some(etag)
}

/// Saves a valid HTTP ETag sidecar for `path`, or removes any stale sidecar on `None`.
pub fn write_etag(path: &Path, etag: Option<&str>) {
    let Some(sidecar) = etag_sidecar_path(path) else {
        return;
    };
    if let Some(tag) = etag.filter(|e| etag_is_valid(e)) {
        if let Err(e) = write_atomic(&sidecar, tag.as_bytes()) {
            log::warn!("could not save etag for {}: {e}", path.display());
        }
    } else {
        let _ = std::fs::remove_file(sidecar);
    }
}

/// Older versions kept a second copy of the session cookie for Premium,
/// which would go stale now that the cookie is renewed.
pub fn remove_old_cookie() {
    let dir = data_dir();
    let _ = std::fs::remove_file(dir.join("cookie.bin"));
    let _ = std::fs::remove_file(dir.join("cookie"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_late_older_save_does_not_overwrite_a_newer_one() {
        let saves = Saves::new();
        let path = std::env::temp_dir().join(format!("ytm-saves-{}.json", std::process::id()));
        let (older, newer) = (saves.ticket(), saves.ticket());
        assert!(saves.save(newer, &path, &"newer", "a test"));
        assert!(saves.save(older, &path, &"older", "a test"));
        assert_eq!(read_json::<String>(&path).as_deref(), Some("newer"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn replaces_files_whole() {
        let dir = std::env::temp_dir().join(format!("ytm-settings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.json");
        write_atomic(&path, b"[1]").unwrap();
        write_atomic(&path, b"[1,2]").unwrap();
        assert_eq!(read_json::<Vec<u8>>(&path), Some(vec![1, 2]));
        assert_eq!(read_json_within::<Vec<u8>>(&path, 5), Some(vec![1, 2]));
        assert_eq!(read_json_within::<Vec<u8>>(&path, 4), None, "too large");
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            1,
            "the partial files are renamed into place"
        );
        assert_eq!(read_json::<Vec<u8>>(&dir.join("missing.json")), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
