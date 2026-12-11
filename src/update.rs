//! Updates from GitHub releases: finds a newer version, downloads the
//! installer or the portable exe, checks it against the release's SHA-256
//! sums, and hands over to it once the app has closed.

use std::{
    fs,
    future::Future,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    http::{ConditionalReply, conditional_get},
    settings::{data_dir, read_json_within, save_json},
};

const LATEST: &str = "https://api.github.com/repos/Visxoz/lily/releases/latest";
/// GitHub's API and the hosts its release downloads redirect to.
const DOMAINS: &[&str] = &["api.github.com", "github.com", "githubusercontent.com"];
const SUMS: &str = "SHA256SUMS";
pub const CURRENT: &str = env!("CARGO_PKG_VERSION");
/// Reuse cached release metadata for a day before revalidating with GitHub.
const CHECK_TTL_SECS: u64 = 24 * 60 * 60;
/// Reject timestamps more than an hour ahead of the current clock.
const CLOCK_SKEW_SECS: u64 = 3600;
/// Caps the release JSON response and its cached file on disk.
const RELEASE_LIMIT: usize = 1 << 20;
const MAX_CACHE_BYTES: u64 = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Installed,
    Portable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
    size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CachedRelease {
    etag: Option<String>,
    checked_at: u64,
    release: Option<Release>,
}

impl CachedRelease {
    fn is_fresh(&self, now: u64) -> bool {
        self.checked_at > 0
            && self.checked_at <= now.saturating_add(CLOCK_SKEW_SECS)
            && now.saturating_sub(self.checked_at) < CHECK_TTL_SECS
    }
}

#[derive(Debug, Clone)]
pub struct Update {
    pub version: String,
    kind: Kind,
    asset: Asset,
    sums: Asset,
}

/// The command that takes over once the app has closed.
static PENDING: Mutex<Option<Command>> = Mutex::new(None);

// Owned short-lived client so rare update checks don't pin an idle pool forever.
fn client() -> reqwest::Client {
    crate::http::pooled(crate::http::proxied(reqwest::Client::builder()))
        // GitHub's API refuses requests without one.
        .user_agent(format!("Lily/{CURRENT}"))
        // Stall limits rather than a total one, so a slow link can still fetch the ~40 MB exe.
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(30))
        .redirect(crate::http::redirects(DOMAINS))
        .build()
        .expect("HTTP client builds")
}

/// An installed copy has Inno Setup's uninstaller beside it.
pub fn kind() -> Kind {
    let installed = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.join("unins000.exe")))
        .is_some_and(|uninstaller| uninstaller.exists());
    if installed {
        Kind::Installed
    } else {
        Kind::Portable
    }
}

/// `x.y.z`, with or without a leading `v`; anything else, such as a
/// pre-release suffix, is no version to update to.
fn version(text: &str) -> Option<(u64, u64, u64)> {
    let mut parts = text.strip_prefix('v').unwrap_or(text).split('.');
    let mut next = || parts.next()?.parse().ok();
    let version = (next()?, next()?, next()?);
    parts.next().is_none().then_some(version)
}

fn cache_path() -> PathBuf {
    data_dir().join("app-release.json")
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn load_cached(path: &Path) -> Option<CachedRelease> {
    read_json_within(path, MAX_CACHE_BYTES)
}

fn save_cached(path: &Path, cached: &CachedRelease) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    save_json(path, cached, "the latest release");
}

fn eval_cached(
    release: Option<&Release>,
    current: &str,
    kind: Kind,
) -> Result<Option<Update>, String> {
    match release {
        Some(release) => newer(release.clone(), current, kind),
        None => Ok(None),
    }
}

fn apply_reply(
    cached: Option<CachedRelease>,
    reply: ConditionalReply,
    now: u64,
) -> Result<CachedRelease, String> {
    match reply {
        ConditionalReply::NotModified { etag } => {
            let old_etag = cached.as_ref().and_then(|c| c.etag.clone());
            let release = cached.and_then(|c| c.release);
            Ok(CachedRelease {
                etag: etag.or(old_etag),
                checked_at: now,
                release,
            })
        }
        ConditionalReply::Modified { bytes, etag } => {
            let release: Release = serde_json::from_slice(&bytes)
                .map_err(|e| format!("unexpected release data: {e}"))?;
            Ok(CachedRelease {
                etag,
                checked_at: now,
                release: Some(release),
            })
        }
    }
}

async fn check_in<F, Fut>(
    path: &Path,
    force: bool,
    metered: bool,
    now: u64,
    current: &str,
    kind: Kind,
    fetch: F,
) -> Result<Option<Update>, String>
where
    F: FnOnce(Option<String>) -> Fut,
    Fut: Future<Output = Result<ConditionalReply, String>>,
{
    let read_path = path.to_path_buf();
    let cached = tokio::task::spawn_blocking(move || load_cached(&read_path))
        .await
        .ok()
        .flatten();
    if !force && (metered || cached.as_ref().is_some_and(|c| c.is_fresh(now))) {
        return eval_cached(
            cached.as_ref().and_then(|c| c.release.as_ref()),
            current,
            kind,
        );
    }
    // Only send If-None-Match when we have a cached release body to reuse on 304.
    let etag = cached
        .as_ref()
        .filter(|c| c.release.is_some())
        .and_then(|c| c.etag.clone());
    let reply = fetch(etag).await?;
    let updated = apply_reply(cached, reply, now)?;
    let to_save = updated.clone();
    let write_path = path.to_path_buf();
    let _ = tokio::task::spawn_blocking(move || save_cached(&write_path, &to_save)).await;
    eval_cached(updated.release.as_ref(), current, kind)
}

/// The latest release, if newer than this build, using the 24-hour disk cache.
/// Fails while the repo is private, as GitHub then answers anonymous requests with not found.
pub async fn check() -> Result<Option<Update>, String> {
    check_with(false).await
}

/// Checks GitHub releases; when `force` is false, reuses fresh cached metadata
/// within 24 hours and skips network calls on metered connections.
pub async fn check_with(force: bool) -> Result<Option<Update>, String> {
    let path = cache_path();
    let metered = crate::platform::network::metered();
    check_in(
        &path,
        force,
        metered,
        unix_now(),
        CURRENT,
        kind(),
        |etag| async move {
            let request = client()
                .get(LATEST)
                .header(reqwest::header::ACCEPT, "application/vnd.github+json");
            conditional_get(request, etag.as_deref(), RELEASE_LIMIT)
                .await
                .map_err(|e| format!("could not check for updates: {e}"))
        },
    )
    .await
}

fn newer(release: Release, current: &str, kind: Kind) -> Result<Option<Update>, String> {
    if release.draft || release.prerelease {
        return Ok(None);
    }
    let (Some(latest), Some(current)) = (version(&release.tag_name), version(current)) else {
        return Ok(None);
    };
    if latest <= current {
        return Ok(None);
    }
    let suffix = match kind {
        Kind::Installed => "_x64-setup.exe",
        Kind::Portable => "_x64-portable.exe",
    };
    // The redirect policy checks only redirects, and the name becomes a path.
    let sound = |a: &Asset| {
        !a.name.contains(['/', '\\', ':'])
            && url::Url::parse(&a.browser_download_url)
                .is_ok_and(|url| crate::http::within(&url, DOMAINS))
    };
    let find = |matches: &dyn Fn(&str) -> bool| {
        release
            .assets
            .iter()
            .find(|a| matches(&a.name) && sound(a))
            .cloned()
    };
    let asset =
        find(&|name| name.ends_with(suffix)).ok_or("the release has no build for this copy")?;
    let sums = find(&|name| name == SUMS).ok_or("the release has no checksums")?;
    Ok(Some(Update {
        version: format!("{}.{}.{}", latest.0, latest.1, latest.2),
        kind,
        asset,
        sums,
    }))
}

/// Where the download goes: beside the exe for a portable copy, so it can
/// be renamed into place, or the temp folder for an installer.
fn download_path(update: &Update) -> Result<PathBuf, String> {
    match update.kind {
        Kind::Installed => Ok(std::env::temp_dir().join(&update.asset.name)),
        Kind::Portable => {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            Ok(exe.with_extension("exe.new"))
        }
    }
}

fn expected_hash(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (hash, file) = line.split_once(char::is_whitespace)?;
        (file.trim().trim_start_matches('*') == name).then(|| hash.to_ascii_lowercase())
    })
}

/// `progress` gets the fraction done.
pub async fn download(update: &Update, progress: impl Fn(f32)) -> Result<PathBuf, String> {
    let fail = |e: reqwest::Error| format!("the download failed: {e}");
    let http = client();
    let sums = crate::http::text(
        http.get(&update.sums.browser_download_url),
        "the download failed",
    )
    .await?;
    let expected =
        expected_hash(&sums, &update.asset.name).ok_or("the release has no checksum for it")?;

    let path = download_path(update)?;
    let mut response = http
        .get(&update.asset.browser_download_url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(fail)?;
    // Disk work on a blocking thread, so a slow disk never stalls a runtime worker.
    let (chunks, mut rx) = tokio::sync::mpsc::channel::<bytes::Bytes>(16);
    let writer = tokio::task::spawn_blocking({
        let path = path.clone();
        move || -> std::io::Result<String> {
            let mut file = fs::File::create(&path)?;
            let mut hasher = Sha256::new();
            while let Some(chunk) = rx.blocking_recv() {
                hasher.update(&chunk);
                file.write_all(&chunk)?;
            }
            Ok(format!("{:x}", hasher.finalize()))
        }
    });
    let size = update.asset.size;
    let mismatch = || "the download did not match its checksum".to_owned();
    // Owns `chunks`, so its end closes the channel and the writer closes the file.
    let streamed = async move {
        let mut done = 0u64;
        while let Some(chunk) = response.chunk().await.map_err(fail)? {
            done += chunk.len() as u64;
            if done > size {
                return Err(mismatch());
            }
            // Fails only once the writer has quit, and its join below says why.
            if chunks.send(chunk).await.is_err() {
                break;
            }
            progress((done as f32 / size.max(1) as f32).min(1.0));
        }
        Ok(done)
    }
    .await;
    let written = writer
        .await
        .unwrap_or_else(|e| Err(e.into()))
        .map_err(|e| format!("could not save the update: {e}"));
    let checked = streamed.and_then(|done| {
        (written? == expected && done == size)
            .then_some(())
            .ok_or_else(mismatch)
    });
    if let Err(e) = checked {
        let _ = fs::remove_file(&path);
        return Err(e);
    }
    Ok(path)
}

pub fn stage(update: &Update, downloaded: PathBuf) -> Result<(), String> {
    let command = match update.kind {
        Kind::Installed => {
            let mut command = Command::new(&downloaded);
            command.args([
                "/VERYSILENT",
                "/SUPPRESSMSGBOXES",
                "/NORESTART",
                "/relaunch=1",
            ]);
            command
        }
        Kind::Portable => {
            // A running exe can be renamed, though not overwritten.
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let old = exe.with_extension("exe.old");
            let _ = fs::remove_file(&old);
            fs::rename(&exe, &old).map_err(|e| format!("could not replace the app: {e}"))?;
            if let Err(e) = fs::rename(&downloaded, &exe) {
                let _ = fs::rename(&old, &exe);
                return Err(format!("could not replace the app: {e}"));
            }
            Command::new(&exe)
        }
    };
    *PENDING.lock().unwrap() = Some(command);
    Ok(())
}

/// Starts a staged update. Called as the app exits, after it has let go of
/// its single-instance lock, which the new copy needs.
pub fn launch_pending() {
    if let Some(mut command) = PENDING.lock().unwrap().take()
        && let Err(e) = command.spawn()
    {
        log::warn!("could not start the update: {e}");
    }
}

/// Removes the exe a portable update replaced.
pub fn clean_up() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = fs::remove_file(exe.with_extension("exe.old"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str, names: &[&str]) -> Release {
        Release {
            tag_name: tag.into(),
            draft: false,
            prerelease: false,
            assets: names
                .iter()
                .map(|name| Asset {
                    name: (*name).into(),
                    browser_download_url: format!("https://github.com/x/{name}"),
                    size: 1,
                })
                .collect(),
        }
    }

    const ASSETS: &[&str] = &[
        "lily_0.2.0_x64-portable.exe",
        "lily_0.2.0_x64-setup.exe",
        "SHA256SUMS",
    ];

    #[test]
    fn reads_versions() {
        assert_eq!(version("v0.1.2"), Some((0, 1, 2)));
        assert_eq!(version("1.10.0"), Some((1, 10, 0)));
        assert_eq!(version("v1.3.0-rc.8"), None);
        assert_eq!(version("v1.2"), None);
        assert_eq!(version("v1.2.3.4"), None);
    }

    #[test]
    fn offers_only_newer_releases() {
        assert!(
            newer(release("v0.1.2", ASSETS), "0.1.2", Kind::Portable)
                .unwrap()
                .is_none()
        );
        assert!(
            newer(release("v0.1.1", ASSETS), "0.1.2", Kind::Portable)
                .unwrap()
                .is_none()
        );
        let update = newer(release("v0.2.0", ASSETS), "0.1.2", Kind::Portable)
            .unwrap()
            .unwrap();
        assert_eq!(update.version, "0.2.0");
        assert_eq!(update.asset.name, "lily_0.2.0_x64-portable.exe");
        let mut draft = release("v0.2.0", ASSETS);
        draft.prerelease = true;
        assert!(newer(draft, "0.1.2", Kind::Portable).unwrap().is_none());
    }

    #[test]
    fn picks_the_build_for_this_copy() {
        let update = newer(release("v0.2.0", ASSETS), "0.1.2", Kind::Installed)
            .unwrap()
            .unwrap();
        assert_eq!(update.asset.name, "lily_0.2.0_x64-setup.exe");
        assert!(
            newer(release("v0.2.0", &ASSETS[..2]), "0.1.2", Kind::Installed).is_err(),
            "no checksums, no update"
        );
        let mut elsewhere = release("v0.2.0", ASSETS);
        elsewhere.assets[1].browser_download_url = "https://example.com/setup.exe".into();
        assert!(newer(elsewhere, "0.1.2", Kind::Installed).is_err());
        let mut escaping = release("v0.2.0", ASSETS);
        escaping.assets[1].name = r"..\lily_0.2.0_x64-setup.exe".into();
        assert!(newer(escaping, "0.1.2", Kind::Installed).is_err());
    }

    #[test]
    fn finds_the_checksum() {
        let sums = "ABC123  lily_0.2.0_x64-setup.exe\ndef456 *lily_0.2.0_x64-portable.exe\n";
        assert_eq!(
            expected_hash(sums, "lily_0.2.0_x64-setup.exe").as_deref(),
            Some("abc123")
        );
        assert_eq!(
            expected_hash(sums, "lily_0.2.0_x64-portable.exe").as_deref(),
            Some("def456")
        );
        assert_eq!(expected_hash(sums, "other.exe"), None);
    }

    #[test]
    fn only_talks_to_github() {
        let allowed = |url: &str| crate::http::within(&url::Url::parse(url).unwrap(), DOMAINS);
        assert!(allowed(LATEST));
        assert!(allowed(
            "https://github.com/Visxoz/lily/releases/download/v1/a.exe"
        ));
        assert!(allowed("https://release-assets.githubusercontent.com/x"));
        assert!(!allowed("https://github.com.evil.com/"));
        assert!(!allowed("https://www.youtube.com/"));
        assert!(!allowed("http://github.com/"));
    }

    #[tokio::test]
    async fn cached_release_skips_network_within_24h() {
        let dir = std::env::temp_dir().join(format!("lily-upd-fresh-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("app-release.json");
        let now = 1_700_000_000u64;
        save_cached(
            &path,
            &CachedRelease {
                etag: Some("\"r1\"".into()),
                checked_at: now - (CHECK_TTL_SECS - 60),
                release: Some(release("v0.2.0", ASSETS)),
            },
        );
        let found = check_in(
            &path,
            false,
            false,
            now,
            "0.1.2",
            Kind::Portable,
            |_| async { panic!("fresh cache must not hit the network") },
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(found.version, "0.2.0");

        // Stale cache on a metered connection returns cached release without network.
        let metered = check_in(
            &path,
            false,
            true,
            now + CHECK_TTL_SECS,
            "0.1.2",
            Kind::Portable,
            |_| async { panic!("metered automatic check must not hit the network") },
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(metered.version, "0.2.0");

        // Force check bypasses both TTL and metered skip.
        let mut called = false;
        let forced = check_in(&path, true, true, now, "0.1.2", Kind::Portable, |etag| {
            called = true;
            async move {
                assert_eq!(etag.as_deref(), Some("\"r1\""));
                Ok(ConditionalReply::NotModified { etag: None })
            }
        })
        .await
        .unwrap()
        .unwrap();
        assert!(called);
        assert_eq!(forced.version, "0.2.0");

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn handles_304_preserving_or_updating_etag() {
        let dir = std::env::temp_dir().join(format!("lily-upd-304-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("app-release.json");
        let base = 1_700_000_000u64;
        save_cached(
            &path,
            &CachedRelease {
                etag: Some("\"v1\"".into()),
                checked_at: base,
                release: Some(release("v0.2.0", ASSETS)),
            },
        );

        // 304 with no ETag preserves the old ETag and refreshes checked_at.
        let t1 = base + CHECK_TTL_SECS + 10;
        let _ = check_in(
            &path,
            false,
            false,
            t1,
            "0.1.2",
            Kind::Portable,
            |etag| async move {
                assert_eq!(etag.as_deref(), Some("\"v1\""));
                Ok(ConditionalReply::NotModified { etag: None })
            },
        )
        .await
        .unwrap();
        let saved = load_cached(&path).unwrap();
        assert_eq!(saved.etag.as_deref(), Some("\"v1\""));
        assert_eq!(saved.checked_at, t1);

        // 304 with a new ETag updates the stored ETag.
        let t2 = t1 + CHECK_TTL_SECS + 10;
        let _ = check_in(
            &path,
            false,
            false,
            t2,
            "0.1.2",
            Kind::Portable,
            |etag| async move {
                assert_eq!(etag.as_deref(), Some("\"v1\""));
                Ok(ConditionalReply::NotModified {
                    etag: Some("\"v2\"".into()),
                })
            },
        )
        .await
        .unwrap();
        let saved = load_cached(&path).unwrap();
        assert_eq!(saved.etag.as_deref(), Some("\"v2\""));
        assert_eq!(saved.checked_at, t2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn handles_200_clearing_omitted_etag() {
        let dir = std::env::temp_dir().join(format!("lily-upd-200-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("app-release.json");
        let base = 1_700_000_000u64;
        save_cached(
            &path,
            &CachedRelease {
                etag: Some("\"stale\"".into()),
                checked_at: base,
                release: Some(release("v0.1.5", ASSETS)),
            },
        );
        let bytes = serde_json::to_vec(&release("v0.2.0", ASSETS)).unwrap();
        let t1 = base + CHECK_TTL_SECS + 5;
        let found = check_in(
            &path,
            false,
            false,
            t1,
            "0.1.2",
            Kind::Portable,
            |etag| async move {
                assert_eq!(etag.as_deref(), Some("\"stale\""));
                Ok(ConditionalReply::Modified { bytes, etag: None })
            },
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(found.version, "0.2.0");
        let saved = load_cached(&path).unwrap();
        assert_eq!(saved.etag, None, "200 without ETag clears stale ETag");
        assert_eq!(saved.checked_at, t1);
        assert_eq!(saved.release.unwrap().tag_name, "v0.2.0");

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn clock_skew_future_timestamp_revalidates() {
        let dir = std::env::temp_dir().join(format!("lily-upd-skew-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("app-release.json");
        let now = 1_700_000_000u64;
        let cached = CachedRelease {
            etag: Some("\"fut\"".into()),
            checked_at: now + CLOCK_SKEW_SECS + 1,
            release: Some(release("v0.2.0", ASSETS)),
        };
        assert!(!cached.is_fresh(now));
        save_cached(&path, &cached);

        let mut revalidated = false;
        let _ = check_in(&path, false, false, now, "0.1.2", Kind::Portable, |_| {
            revalidated = true;
            async { Ok(ConditionalReply::NotModified { etag: None }) }
        })
        .await
        .unwrap();
        assert!(
            revalidated,
            "future timestamp past skew guard must revalidate"
        );
        assert_eq!(load_cached(&path).unwrap().checked_at, now);

        let _ = fs::remove_dir_all(&dir);
    }
}
