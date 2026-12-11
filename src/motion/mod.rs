//! Animated artwork for the full player: a song's Spotify Canvas once signed
//! in to Spotify, else its album's Apple Music motion cover, else Tidal's,
//! kept on disk as MP4 clips that `video` decodes.

mod apple;
mod hls;
pub mod names;
mod spotify;
mod tidal;
pub mod video;

use std::{
    collections::HashMap,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub use spotify::SpotifyPlaylist;
use url::Url;

use crate::{
    api::{Track, import::ImportRow},
    lru::LruCache,
    settings::touch,
};

/// Answers kept for the run, at a few hundred bytes each.
const LOOKUP_LIMIT: usize = 500;
/// Confirmed misses kept across launches so artless tracks aren't re-queried.
const MISS_LIMIT: usize = 2_000;
const MISS_TTL_SECS: i64 = 14 * 24 * 60 * 60;
const MISS_CLOCK_SKEW_SECS: i64 = 3_600;
const MISS_SAVE_DELAY: Duration = Duration::from_secs(1);
const MISS_FILE_LIMIT: u64 = 1 << 20;
/// About 25 Apple covers at 8 MB, or 50 Canvases at 4 MB.
const DISK_BUDGET: u64 = 200 << 20;
/// Far past any clip, so a hostile answer can't fill the disk.
const CLIP_LIMIT: usize = 64 << 20;

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn is_fresh_miss(recorded: u64, now: u64) -> bool {
    let age = i128::from(now) - i128::from(recorded);
    age >= -i128::from(MISS_CLOCK_SKEW_SECS) && age < i128::from(MISS_TTL_SECS)
}

/// Persistent negative lookup cache stored oldest-to-newest to preserve LRU order.
struct MissStore {
    entries: LruCache<String, u64>,
    loaded: bool,
    generation: u64,
    saved_generation: u64,
    pending_save: bool,
}

impl MissStore {
    fn new() -> Self {
        Self {
            entries: LruCache::new(MISS_LIMIT),
            loaded: false,
            generation: 0,
            saved_generation: 0,
            pending_save: false,
        }
    }

    fn ensure_loaded(&mut self, path: &Path, now: u64) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        let Some(stored) =
            crate::settings::read_json_within::<Vec<(String, u64)>>(path, MISS_FILE_LIMIT)
        else {
            return;
        };
        for (key, ts) in stored {
            if is_fresh_miss(ts, now) && self.entries.peek(&key).is_none() {
                self.entries.set(key, ts);
            }
        }
    }

    /// Returns `(is_fresh_hit, dirty)` where `dirty` signals an expired entry was pruned.
    fn contains(&mut self, key: &str, path: &Path, now: u64) -> (bool, bool) {
        self.ensure_loaded(path, now);
        let Some(&recorded) = self.entries.peek(key) else {
            return (false, false);
        };
        if is_fresh_miss(recorded, now) {
            let _ = self.entries.get(key);
            (true, false)
        } else {
            self.entries.remove(key);
            self.generation += 1;
            (false, true)
        }
    }

    fn record(&mut self, key: String, path: &Path, now: u64) {
        self.ensure_loaded(path, now);
        // Prune expired misses before LRU eviction drops a fresh one.
        if self.entries.len() >= MISS_LIMIT && self.entries.peek(&key).is_none() {
            self.entries.retain(|_, &ts| is_fresh_miss(ts, now));
        }
        self.entries.set(key, now);
        self.generation += 1;
    }

    fn remove(&mut self, key: &str) -> bool {
        if self.entries.remove(key).is_some() {
            self.generation += 1;
            true
        } else {
            false
        }
    }

    fn remove_prefix(&mut self, prefix: &str, path: &Path, now: u64) -> bool {
        self.ensure_loaded(path, now);
        let before = self.entries.len();
        self.entries.retain(|k, _| !k.starts_with(prefix));
        if self.entries.len() != before {
            self.generation += 1;
            true
        } else {
            false
        }
    }

    fn snapshot(&self) -> Vec<(String, u64)> {
        self.entries
            .iter()
            .map(|(k, &ts)| (k.clone(), ts))
            .collect()
    }
}

fn write_misses_file(path: &Path, entries: &[(String, u64)]) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    crate::settings::save_json(path, &entries, "motion misses");
}

pub struct Motion {
    dir: PathBuf,
    misses_path: PathBuf,
    apple: apple::Apple,
    spotify: spotify::Spotify,
    tidal: tidal::Tidal,
    /// The `sp_dc` cookie, while signed in to Spotify.
    cookie: Mutex<Option<String>>,
    /// By song (a Canvas, or Tidal's unless for the album) or album (Apple,
    /// Tidal), the clip's address or none; one that couldn't be asked isn't
    /// kept, so the next play asks again.
    lookups: Mutex<LruCache<String, Option<Url>>>,
    misses: Arc<Mutex<MissStore>>,
    finding: Finding,
}

/// Clips being found, by file, each answer shared by all waiting on it.
type Finding = Mutex<HashMap<PathBuf, Arc<tokio::sync::OnceCell<Result<bool, String>>>>>;

/// Whether the clip at `path` is on disk, else found by `find`; a caller
/// while another finds it shares that answer.
async fn once(
    finding: &Finding,
    path: &Path,
    find: impl Future<Output = Result<bool, String>>,
) -> Result<bool, String> {
    let cell = lock(finding).entry(path.to_owned()).or_default().clone();
    let found = cell
        .get_or_init(|| async move { if touch(path) { Ok(true) } else { find.await } })
        .await
        .clone();
    // Never a cache.
    let mut finding = lock(finding);
    if finding
        .get(path)
        .is_some_and(|kept| Arc::ptr_eq(kept, &cell))
    {
        finding.remove(path);
    }
    found
}

fn cookie_path() -> PathBuf {
    crate::settings::data_dir().join("spotify.bin")
}

/// Nothing done under these locks can leave their data invalid, so a panic
/// elsewhere needn't lose it.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Motion {
    pub fn new() -> Self {
        let dir = dir();
        let storefront = apple::storefront();
        Self {
            tidal: tidal::Tidal::new(storefront.to_ascii_uppercase()),
            apple: apple::Apple::new(storefront, dir.join("apple-token.txt")),
            spotify: spotify::Spotify::new(dir.join("spotify.json")),
            cookie: Mutex::new(crate::platform::secret::read(&cookie_path())),
            lookups: Mutex::new(LruCache::new(LOOKUP_LIMIT)),
            misses: Arc::new(Mutex::new(MissStore::new())),
            misses_path: dir.join("misses.json"),
            finding: Mutex::default(),
            dir,
        }
    }

    pub fn spotify_signed_in(&self) -> bool {
        lock(&self.cookie).is_some()
    }

    /// Metadata-only probe for an already-downloaded clip without touching mtime or network.
    pub fn cached_clip(&self, track: &Track) -> Option<PathBuf> {
        cached_clip_in(&self.dir, track, self.spotify_signed_in())
    }

    /// Checks the cookie with Spotify, then keeps it, encrypted.
    pub async fn sign_in_to_spotify(&self, text: &str) -> Result<(), String> {
        let cookie = spotify::cookie_value(text).ok_or("that isn't Spotify's session")?;
        // Before the check, so the token it mints serves the first Canvas.
        self.spotify.forget();
        self.spotify
            .check(crate::http::motion_client(), &cookie)
            .await
            .map_err(|e| match e {
                spotify::CanvasError::SignedOut => "Spotify didn't sign you in".to_owned(),
                spotify::CanvasError::Failed(e) => e,
            })?;
        crate::platform::secret::write(&cookie_path(), &cookie)
            .map_err(|_| "couldn't save the sign-in")?;
        self.set_cookie(Some(cookie));
        Ok(())
    }

    pub fn sign_out_of_spotify(&self) {
        if let Err(e) = std::fs::remove_file(cookie_path())
            && e.kind() != std::io::ErrorKind::NotFound
        {
            log::warn!("could not delete the Spotify sign-in: {e}");
        }
        self.set_cookie(None);
    }

    /// Answers had under another session aren't this one's.
    fn set_cookie(&self, cookie: Option<String>) {
        if cookie.is_none() {
            self.spotify.forget();
        }
        *lock(&self.cookie) = cookie;
        lock(&self.lookups).retain(|key, _| !key.starts_with(CANVAS));
        let cleared = lock(&self.misses).remove_prefix(CANVAS, &self.misses_path, unix_secs());
        if cleared {
            self.schedule_miss_save();
        }
    }

    /// The track's clip on disk, downloaded first should it need to be:
    /// `Ok(None)` when it has none.
    pub async fn clip(&self, track: &Track) -> Result<Option<PathBuf>, String> {
        // Local files, private uploads and podcast episodes never query third-party art.
        if track.is_local() || track.upload || track.is_episode() {
            return Ok(None);
        }
        let cookie = lock(&self.cookie).clone();
        if let Some(cookie) = cookie
            && let Some(name) = file_name(&track.id, "canvas")
        {
            let path = self.dir.join(name);
            let find = async {
                let key = format!("{CANVAS}{}", track.id);
                let Some(url) = self.lookup(key, self.canvas(&cookie, track)).await? else {
                    return Ok(false);
                };
                self.download(&url, &path, None).await.map(|()| true)
            };
            // Spotify failing still leaves Apple's cover.
            match once(&self.finding, &path, find).await {
                Ok(true) => return Ok(Some(path)),
                Ok(false) => {}
                Err(e) => log::warn!("Spotify's Canvas couldn't be had: {e}"),
            }
        }
        let (Some(album), Some(artist)) = (track.album_id(), track.artists.first()) else {
            return Ok(None);
        };
        let Some(name) = file_name(album, "square") else {
            return Ok(None);
        };
        let path = self.dir.join(name);
        let find = async {
            let client = crate::http::motion_client();
            let search = self
                .apple
                .square_cover(client, track.album_name(), &artist.name);
            if let Some(master) = self.lookup(format!("{APPLE}{album}"), search).await? {
                let media = apple::clip_media(client, &master).await?;
                return self
                    .download(&media.url, &path, media.byte_end)
                    .await
                    .map(|()| true);
            }
            // Tidal's only where Apple surely has none.
            let Some(clip) = self.tidal_cover(track, album, &artist.name).await? else {
                return Ok(false);
            };
            self.download(&clip, &path, None).await?;
            Ok(true)
        };
        Ok(once(&self.finding, &path, find).await?.then_some(path))
    }

    /// Kept by album once Tidal named an edition of it, else by song, as a
    /// song it missed says nothing of the next.
    async fn tidal_cover(
        &self,
        track: &Track,
        album_id: &str,
        artist: &str,
    ) -> Result<Option<Url>, String> {
        let album_key = format!("{TIDAL}{album_id}");
        let song_key = format!("{TIDAL}{}", track.id);
        {
            let mut lookups = lock(&self.lookups);
            if let Some(found) = lookups.get(&album_key).cloned() {
                return Ok(found);
            }
            if let Some(found) = lookups.get(&song_key).cloned() {
                return Ok(found);
            }
        }
        if self.is_missed(&album_key) {
            lock(&self.lookups).set(album_key, None);
            return Ok(None);
        }
        if self.is_missed(&song_key) {
            lock(&self.lookups).set(song_key, None);
            return Ok(None);
        }
        let found = self
            .tidal
            .square_cover(
                crate::http::motion_client(),
                &track.title,
                artist,
                track.album_name(),
                track.duration,
            )
            .await?;
        let key = if found.for_album { album_key } else { song_key };
        self.remember(key, found.clip.clone());
        Ok(found.clip)
    }

    async fn canvas(&self, cookie: &str, track: &Track) -> Result<Option<Url>, String> {
        let artists: Vec<String> = track.artists.iter().map(|a| a.name.clone()).collect();
        let album = Some(track.album_name()).filter(|a| !a.is_empty());
        let found = self
            .spotify
            .canvas(
                crate::http::motion_client(),
                cookie,
                &track.title,
                &artists,
                album,
                track.duration,
            )
            .await;
        self.unless_signed_out(cookie, found)
    }

    /// The library's playlists, Liked Songs among them, for an import.
    pub async fn spotify_playlists(&self) -> Result<Vec<SpotifyPlaylist>, String> {
        let cookie = self.spotify_cookie()?;
        let found = (self.spotify)
            .playlists(crate::http::motion_client(), &cookie)
            .await;
        self.unless_signed_out(&cookie, found)
    }

    /// A playlist's songs to import, and whether there were more than a
    /// playlist holds.
    pub async fn spotify_rows(&self, uri: &str) -> Result<(Vec<ImportRow>, bool), String> {
        let cookie = self.spotify_cookie()?;
        let found = (self.spotify)
            .rows(crate::http::motion_client(), &cookie, uri)
            .await;
        self.unless_signed_out(&cookie, found)
    }

    fn spotify_cookie(&self) -> Result<String, String> {
        lock(&self.cookie)
            .clone()
            .ok_or_else(|| crate::i18n::tr_noop!("Spotify isn't signed in").to_owned())
    }

    /// Forgets a sign-in Spotify took as signed out.
    fn unless_signed_out<T>(
        &self,
        cookie: &str,
        found: Result<T, spotify::CanvasError>,
    ) -> Result<T, String> {
        found.map_err(|e| match e {
            spotify::CanvasError::SignedOut => {
                // Unless signed in again meanwhile.
                if lock(&self.cookie).as_deref() == Some(cookie) {
                    log::warn!("Spotify's sign-in no longer works, so it was forgotten");
                    self.sign_out_of_spotify();
                }
                // An error, so the memo never keeps this session's answer for the next.
                "Spotify took its sign-in as signed out".to_owned()
            }
            spotify::CanvasError::Failed(e) => e,
        })
    }

    /// `ask`'s answer, kept for the run once it has one.
    async fn lookup(
        &self,
        key: String,
        ask: impl Future<Output = Result<Option<Url>, String>>,
    ) -> Result<Option<Url>, String> {
        if let Some(found) = lock(&self.lookups).get(&key).cloned() {
            return Ok(found);
        }
        if self.is_missed(&key) {
            lock(&self.lookups).set(key, None);
            return Ok(None);
        }
        let found = ask.await?;
        self.remember(key, found.clone());
        Ok(found)
    }

    fn remember(&self, key: String, found: Option<Url>) {
        lock(&self.lookups).set(key.clone(), found.clone());
        if found.is_none() {
            lock(&self.misses).record(key, &self.misses_path, unix_secs());
            self.schedule_miss_save();
        } else if lock(&self.misses).remove(&key) {
            self.schedule_miss_save();
        }
    }

    fn is_missed(&self, key: &str) -> bool {
        let (hit, dirty) = lock(&self.misses).contains(key, &self.misses_path, unix_secs());
        if dirty {
            self.schedule_miss_save();
        }
        hit
    }

    /// Debounces writes to `misses.json` by 1 s when running inside Tokio.
    fn schedule_miss_save(&self) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            let (generation, snapshot) = {
                let store = lock(&self.misses);
                if store.saved_generation == store.generation {
                    return;
                }
                (store.generation, store.snapshot())
            };
            write_misses_file(&self.misses_path, &snapshot);
            let mut store = lock(&self.misses);
            store.saved_generation = store.saved_generation.max(generation);
            return;
        };
        {
            let mut store = lock(&self.misses);
            if store.pending_save {
                return;
            }
            store.pending_save = true;
        }
        let misses = Arc::clone(&self.misses);
        let path = self.misses_path.clone();
        handle.spawn(async move {
            loop {
                tokio::time::sleep(MISS_SAVE_DELAY).await;
                let (generation, snapshot) = {
                    let mut store = lock(&misses);
                    if store.saved_generation == store.generation {
                        store.pending_save = false;
                        return;
                    }
                    (store.generation, store.snapshot())
                };
                let write_path = path.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    write_misses_file(&write_path, &snapshot);
                })
                .await;
                let mut store = lock(&misses);
                store.saved_generation = store.saved_generation.max(generation);
                if store.saved_generation == store.generation {
                    store.pending_save = false;
                    return;
                }
            }
        });
    }

    /// Streamed to a file of its own and renamed in, so the clip is never
    /// held in memory and one cut short is never kept.
    async fn download(&self, url: &Url, path: &Path, byte_end: Option<u64>) -> Result<(), String> {
        let ranged = byte_end.filter(|&end| end > 0 && end <= CLIP_LIMIT as u64);
        let mut response = get_range(crate::http::motion_client(), url.as_str(), ranged)
            .await
            .map_err(|e| format!("could not download a clip: {e}"))?;
        let keep_failed = |e: std::io::Error| format!("could not keep a clip: {e}");
        let partial = crate::settings::partial(path, "part");
        let (dir, open) = (self.dir.clone(), partial.clone());
        let mut file = tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&dir)?;
            std::fs::File::create(&open)
        })
        .await
        .unwrap_or_else(|e| Err(std::io::Error::other(e)))
        .map_err(keep_failed)?;
        // If a server ignored `Range` and answered 200 OK, stop after `end` bytes.
        let written = if response.status() == reqwest::StatusCode::OK
            && let Some(end) = ranged
        {
            let cap = end as usize;
            let mut total = 0usize;
            let mut result = Ok(());
            while total < cap {
                match response.chunk().await {
                    Ok(Some(chunk)) => {
                        let take = chunk.len().min(cap - total);
                        if let Err(e) = file.write_all(&chunk[..take]) {
                            result = Err(e.to_string());
                            break;
                        }
                        total += take;
                    }
                    Ok(None) => break,
                    Err(e) => {
                        result = Err(e.without_url().to_string());
                        break;
                    }
                }
            }
            result
        } else {
            let limit = ranged.map_or(CLIP_LIMIT, |end| end as usize);
            crate::http::each_chunk(response, limit, |chunk| {
                file.write_all(chunk).map_err(|e| e.to_string())
            })
            .await
        }
        .map_err(|e| format!("could not download a clip: {e}"));
        let (dir, path) = (self.dir.clone(), path.to_path_buf());
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            // Closed first, as Windows renames no open file.
            drop(file);
            let kept = written.and_then(|()| std::fs::rename(&partial, &path).map_err(keep_failed));
            if kept.is_err() {
                let _ = std::fs::remove_file(&partial);
            }
            kept?;
            prune(&dir, &path, DISK_BUDGET);
            Ok(())
        })
        .await
        .unwrap_or_else(|e| Err(keep_failed(std::io::Error::other(e))))
    }
}

const CANVAS: &str = "canvas ";
const APPLE: &str = "apple ";
const TIDAL: &str = "tidal ";

/// Metadata-only probe in `dir` for a cached Canvas (when signed in to Spotify) or album clip.
fn cached_clip_in(dir: &Path, track: &Track, spotify_signed_in: bool) -> Option<PathBuf> {
    if track.is_local() || track.upload || track.is_episode() {
        return None;
    }
    if spotify_signed_in && let Some(name) = file_name(&track.id, "canvas") {
        let path = dir.join(name);
        if path.is_file() {
            return Some(path);
        }
    }
    let album = track.album_id()?;
    let name = file_name(album, "square")?;
    let path = dir.join(name);
    path.is_file().then_some(path)
}

/// A Canvas's by song, Apple's and Tidal's by album, so songs sharing their
/// album's cover play it on; only the ID's safe characters, as YouTube
/// supplied it.
fn file_name(id: &str, kind: &str) -> Option<String> {
    let id: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .collect();
    (!id.is_empty()).then(|| format!("{id}-{kind}.mp4"))
}

/// Deletes the clips used longest ago until the rest fit `budget`, never the
/// one just kept. A `.part` counts too, so one a crash left behind goes in
/// turn; one being written is the newest, so it never does.
fn prune(dir: &Path, kept: &Path, budget: u64) {
    crate::settings::prune(
        dir,
        budget,
        None,
        |path| path != kept && std::fs::remove_file(path).is_ok(),
        is_clip,
    );
}

/// A clip or one still downloading, never the tokens and misses kept beside them.
pub fn is_clip(path: &Path) -> bool {
    path.extension().is_some_and(|x| x == "mp4" || x == "part")
}

pub fn dir() -> PathBuf {
    crate::settings::data_dir().join("motion")
}

fn range_header(byte_end: Option<u64>) -> Option<String> {
    let end = byte_end.filter(|&n| n > 0 && n <= CLIP_LIMIT as u64)?;
    Some(format!("bytes=0-{}", end - 1))
}

/// From an allowed host only.
async fn get(client: &reqwest::Client, url: &str) -> Result<reqwest::Response, String> {
    get_range(client, url, None).await
}

async fn get_range(
    client: &reqwest::Client,
    url: &str,
    byte_end: Option<u64>,
) -> Result<reqwest::Response, String> {
    let url = Url::parse(url)
        .ok()
        .filter(crate::http::motion_allowed)
        .ok_or("the address isn't allowed")?;
    let host = url.host_str().unwrap_or_default().to_owned();
    let mut request = client.get(url);
    if let Some(range) = range_header(byte_end) {
        request = request.header(reqwest::header::RANGE, range);
    }
    crate::http::send_unless_busy(request)
        .await
        .and_then(|r| {
            r.error_for_status()
                .map_err(|e| e.without_url().to_string())
        })
        .map_err(|e| format!("{host} failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_clips_by_the_ids_safe_characters() {
        assert_eq!(
            file_name("MPREb_a-1", "square").as_deref(),
            Some("MPREb_a-1-square.mp4")
        );
        assert_eq!(
            file_name("..\\x/y", "canvas").as_deref(),
            Some("xy-canvas.mp4")
        );
        assert_eq!(file_name("../", "canvas"), None);
    }

    #[tokio::test]
    async fn callers_at_once_share_one_find() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let finding = Finding::default();
        let path = std::env::temp_dir().join("lily-motion-once-none.mp4");
        let runs = AtomicUsize::new(0);
        let find = || async {
            runs.fetch_add(1, Ordering::Relaxed);
            tokio::task::yield_now().await;
            Err::<bool, _>("busy".to_owned())
        };
        let (a, b) = tokio::join!(once(&finding, &path, find()), once(&finding, &path, find()));
        assert_eq!((a, b), (Err("busy".into()), Err("busy".into())));
        assert_eq!(runs.load(Ordering::Relaxed), 1, "the second waited");
        assert!(lock(&finding).is_empty(), "never a cache");
        assert!(once(&finding, &path, find()).await.is_err());
        assert_eq!(runs.load(Ordering::Relaxed), 2, "asked again once done");
    }

    #[test]
    fn prunes_the_oldest_clips_past_the_budget() {
        let dir = std::env::temp_dir().join(format!("lily-motion-prune-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        for (name, age) in [("a.mp4", 4), ("z.0.part", 3), ("b.mp4", 2), ("c.mp4", 1)] {
            let path = dir.join(name);
            std::fs::write(&path, [0; 10]).unwrap();
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(old - std::time::Duration::from_secs(age))
                .unwrap();
        }
        std::fs::write(dir.join("token.txt"), [0; 100]).unwrap();
        // The oldest go, but never the one just kept.
        prune(&dir, &dir.join("a.mp4"), 20);
        assert!(dir.join("a.mp4").exists());
        assert!(!dir.join("z.0.part").exists(), "a crash's leftover counts");
        assert!(!dir.join("b.mp4").exists());
        assert!(dir.join("c.mp4").exists());
        assert!(dir.join("token.txt").exists(), "only clips count");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn misses_cache_persists_respects_14d_ttl_clock_skew_cap_2000_and_clears_canvas_on_spotify_auth()
     {
        let dir = std::env::temp_dir().join(format!("lily-motion-misses-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("misses.json");
        let now = 1_800_000_000u64;

        let mut store = MissStore::new();
        store.record(format!("{CANVAS}song1"), &file, now);
        store.record(format!("{APPLE}album1"), &file, now);
        store.record(format!("{TIDAL}album2"), &file, now);
        write_misses_file(&file, &store.snapshot());

        // Reloads from disk and respects 14-day TTL and 1-hour future clock-skew guard.
        let mut reloaded = MissStore::new();
        assert_eq!(
            reloaded.contains(&format!("{APPLE}album1"), &file, now),
            (true, false)
        );
        assert_eq!(
            reloaded.contains(
                &format!("{APPLE}album1"),
                &file,
                now + MISS_TTL_SECS as u64 - 1
            ),
            (true, false)
        );
        assert_eq!(
            reloaded.contains(&format!("{TIDAL}album2"), &file, now + MISS_TTL_SECS as u64),
            (false, true),
            "expired at exact 14d boundary"
        );
        assert!(is_fresh_miss(now + MISS_CLOCK_SKEW_SECS as u64, now));
        assert!(!is_fresh_miss(now + MISS_CLOCK_SKEW_SECS as u64 + 1, now));
        assert!(!is_fresh_miss(u64::MAX, now));

        // Spotify auth changes clear only `canvas ` entries.
        assert!(reloaded.remove_prefix(CANVAS, &file, now));
        assert_eq!(
            reloaded.contains(&format!("{CANVAS}song1"), &file, now),
            (false, false)
        );
        assert_eq!(
            reloaded.contains(&format!("{APPLE}album1"), &file, now),
            (true, false)
        );

        // Capacity cap of 2000 evicts oldest fresh entries and prunes expired first.
        let mut capped = MissStore::new();
        capped.loaded = true;
        for i in 0..MISS_LIMIT {
            let ts = if i < 10 {
                now - MISS_TTL_SECS as u64 - 10
            } else {
                now
            };
            capped.entries.set(format!("k{i}"), ts);
        }
        capped.record("fresh-new".to_owned(), &file, now);
        assert_eq!(capped.entries.len(), MISS_LIMIT - 10 + 1);
        assert!(
            capped.entries.peek("k10").is_some(),
            "expired pruned before fresh"
        );
        for i in 0..20 {
            capped.record(format!("extra-{i}"), &file, now);
        }
        assert_eq!(capped.entries.len(), MISS_LIMIT);
        assert!(
            capped.entries.peek("k10").is_none(),
            "oldest fresh evicted past 2000"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn skips_episodes_immediately() {
        let motion = Motion::new();
        let episode = Track {
            id: "dQw4w9WgXcQ".into(),
            title: "Episode 1".into(),
            episode: Some(Box::default()),
            ..Default::default()
        };
        assert_eq!(motion.clip(&episode).await, Ok(None));
    }

    #[test]
    fn formats_byterange_header_within_clip_limit() {
        assert_eq!(range_header(None), None);
        assert_eq!(range_header(Some(0)), None);
        assert_eq!(range_header(Some(1024)).as_deref(), Some("bytes=0-1023"));
        assert_eq!(range_header(Some(CLIP_LIMIT as u64 + 1)), None);
    }

    #[test]
    fn cached_clip_probes_disk_only_by_auth_and_skips_local_uploads_and_episodes() {
        let dir = std::env::temp_dir().join(format!("lily-motion-cached-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let track = Track {
            id: "dQw4w9WgXcQ".into(),
            title: "Song".into(),
            album: Some(("MPREb_album1".into(), "Album".into())),
            ..Default::default()
        };
        let canvas = dir.join("dQw4w9WgXcQ-canvas.mp4");
        let square = dir.join("MPREb_album1-square.mp4");

        // Nothing on disk returns None without creating files.
        assert_eq!(cached_clip_in(&dir, &track, true), None);
        assert_eq!(cached_clip_in(&dir, &track, false), None);

        std::fs::write(&square, b"sq").unwrap();
        let old = UNIX_EPOCH + Duration::from_secs(1_000);
        std::fs::File::options()
            .write(true)
            .open(&square)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert_eq!(
            cached_clip_in(&dir, &track, false).as_deref(),
            Some(square.as_path())
        );
        assert_eq!(
            std::fs::metadata(&square).unwrap().modified().unwrap(),
            old,
            "probing stays metadata-only without touching mtime"
        );
        // Signed in without a Canvas still reuses the cached album cover.
        assert_eq!(
            cached_clip_in(&dir, &track, true).as_deref(),
            Some(square.as_path())
        );

        std::fs::write(&canvas, b"cv").unwrap();
        assert_eq!(
            cached_clip_in(&dir, &track, true).as_deref(),
            Some(canvas.as_path()),
            "signed in prefers Canvas"
        );
        assert_eq!(
            cached_clip_in(&dir, &track, false).as_deref(),
            Some(square.as_path()),
            "signed out ignores Canvas"
        );

        let upload = Track {
            upload: true,
            ..track.clone()
        };
        let episode = Track {
            episode: Some(Box::default()),
            ..track.clone()
        };
        let local = Track {
            id: "C:\\Music\\track.flac".into(),
            ..track
        };
        assert_eq!(cached_clip_in(&dir, &upload, true), None);
        assert_eq!(cached_clip_in(&dir, &episode, true), None);
        assert_eq!(cached_clip_in(&dir, &local, true), None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
