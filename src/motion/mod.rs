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
};

pub use spotify::SpotifyPlaylist;
use url::Url;

use crate::{
    api::{Track, import::ImportRow},
    settings::touch,
};

/// Answers kept for the run, at a few hundred bytes each.
const LOOKUP_LIMIT: usize = 500;
/// About 25 Apple covers at 8 MB, or 50 Canvases at 4 MB.
const DISK_BUDGET: u64 = 200 << 20;
/// Far past any clip, so a hostile answer can't fill the disk.
const CLIP_LIMIT: usize = 64 << 20;

pub struct Motion {
    dir: PathBuf,
    apple: apple::Apple,
    spotify: spotify::Spotify,
    tidal: tidal::Tidal,
    /// The `sp_dc` cookie, while signed in to Spotify.
    cookie: Mutex<Option<String>>,
    /// By song (a Canvas, or Tidal's unless for the album) or album (Apple,
    /// Tidal), the clip's address or none; one that couldn't be asked isn't
    /// kept, so the next play asks again.
    lookups: Mutex<HashMap<String, Option<Url>>>,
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
        let dir = crate::settings::data_dir().join("motion");
        let storefront = apple::storefront();
        Self {
            tidal: tidal::Tidal::new(storefront.to_ascii_uppercase()),
            apple: apple::Apple::new(storefront, dir.join("apple-token.txt")),
            spotify: spotify::Spotify::new(dir.join("spotify.json")),
            cookie: Mutex::new(crate::platform::secret::read(&cookie_path())),
            lookups: Mutex::default(),
            finding: Mutex::default(),
            dir,
        }
    }

    pub fn spotify_signed_in(&self) -> bool {
        lock(&self.cookie).is_some()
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
    }

    /// The track's clip on disk, downloaded first should it need to be:
    /// `Ok(None)` when it has none.
    pub async fn clip(&self, track: &Track) -> Result<Option<PathBuf>, String> {
        // Their names stay off other sites.
        if track.is_local() || track.upload {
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
                self.download(&url, &path).await.map(|()| true)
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
                let url = apple::clip_url(client, &master).await?;
                return self.download(&url, &path).await.map(|()| true);
            }
            // Tidal's only where Apple surely has none.
            let Some(sharp) = self.tidal_cover(track, album, &artist.name).await? else {
                return Ok(false);
            };
            if let Err(e) = self.download(&sharp, &path).await {
                log::debug!("Tidal's sharper cover couldn't be had: {e}");
                let small = sharp.join(tidal::SMALL).map_err(|e| e.to_string())?;
                self.download(&small, &path).await?;
            }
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
            let lookups = lock(&self.lookups);
            if let Some(found) = lookups.get(&album_key).or_else(|| lookups.get(&song_key)) {
                return Ok(found.clone());
            }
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
            .ok_or_else(|| "Spotify isn't signed in".to_owned())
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
        if let Some(found) = lock(&self.lookups).get(&key) {
            return Ok(found.clone());
        }
        let found = ask.await?;
        self.remember(key, found.clone());
        Ok(found)
    }

    fn remember(&self, key: String, found: Option<Url>) {
        let mut lookups = lock(&self.lookups);
        // All at once, as asking again costs only a search.
        if lookups.len() >= LOOKUP_LIMIT {
            lookups.clear();
        }
        lookups.insert(key, found);
    }

    /// Streamed to a file of its own and renamed in, so the clip is never
    /// held in memory and one cut short is never kept.
    async fn download(&self, url: &Url, path: &Path) -> Result<(), String> {
        let response = get(crate::http::motion_client(), url.as_str())
            .await
            .map_err(|e| format!("could not download a clip: {e}"))?;
        let keep_failed = |e: std::io::Error| format!("could not keep a clip: {e}");
        std::fs::create_dir_all(&self.dir).map_err(keep_failed)?;
        let partial = crate::settings::partial(path, "part");
        let mut file = std::fs::File::create(&partial).map_err(keep_failed)?;
        let written = crate::http::each_chunk(response, CLIP_LIMIT, |chunk| {
            file.write_all(chunk).map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| format!("could not download a clip: {e}"));
        // Closed first, as Windows renames no open file.
        drop(file);
        let kept = written.and_then(|()| std::fs::rename(&partial, path).map_err(keep_failed));
        if kept.is_err() {
            let _ = std::fs::remove_file(&partial);
        }
        kept?;
        prune(&self.dir, path, DISK_BUDGET);
        Ok(())
    }
}

const CANVAS: &str = "canvas ";
const APPLE: &str = "apple ";
const TIDAL: &str = "tidal ";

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
        |path| path.extension().is_some_and(|x| x == "mp4" || x == "part"),
    );
}

/// From an allowed host only.
async fn get(client: &reqwest::Client, url: &str) -> Result<reqwest::Response, String> {
    let url = Url::parse(url)
        .ok()
        .filter(crate::http::motion_allowed)
        .ok_or("the address isn't allowed")?;
    let host = url.host_str().unwrap_or_default().to_owned();
    crate::http::send_unless_busy(client.get(url))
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
}
