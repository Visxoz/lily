//! AutoEq's list of headphones, kept a week, and each one's correction.

use std::{
    collections::HashMap,
    fs::File,
    future::Future,
    io::{self, BufRead, BufReader, Read},
    path::{Path, PathBuf},
    sync::{
        LazyLock, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::sync::watch;
use url::Url;

use crate::{
    audio::eq::{BANDS, Gains},
    http::{ConditionalReply, conditional_get, github_client, github_file},
    lru::LruCache,
    motion::names::normalised,
    settings::{data_dir, read_etag, time_left, touch, write_atomic, write_etag},
};

const HOST: &str = "raw.githubusercontent.com";
/// Each model's best measurement lies under here.
const RESULTS: &str = "/jaakkopasanen/AutoEq/master/results/";
/// AutoEq adds models rarely.
const FRESH_FOR: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// About eight times the list today.
const LIST_LIMIT: usize = 4 << 20;
/// A correction is under 500 bytes.
const PROFILE_LIMIT: usize = 16 << 10;
/// Fewer is a cut-off or wrong answer, which never replaces a good copy.
const MIN_MODELS: usize = 1_000;
/// Results a search gives, few enough to show at once.
const SHOWN: usize = 50;
/// A pause in typing before a search runs.
const SETTLE: Duration = Duration::from_millis(150);
/// In bytes, longer than a list's name could need, so a hostile list can't
/// bloat the settings.
pub const MAX_NAME: usize = 200;
/// After a failed fetch, so searches offline don't each wait on the network.
const RETRY_AFTER: Duration = Duration::from_secs(10 * 60);
/// Cached headphone corrections kept in memory.
const GAINS_CACHE_CAP: usize = 64;
/// The last failed fetch, and why.
static FAILED: Mutex<Option<(Instant, String)>> = Mutex::new(None);
/// Held through a fetch, so searches waiting share it.
static FETCHING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

type GainsResult = Result<Gains, String>;

struct GainsState {
    cache: LruCache<String, Gains>,
    inflight: HashMap<String, (u64, watch::Receiver<Option<GainsResult>>)>,
}

static GAINS_STATE: LazyLock<Mutex<GainsState>> = LazyLock::new(|| {
    Mutex::new(GainsState {
        cache: LruCache::new(GAINS_CACHE_CAP),
        inflight: HashMap::new(),
    })
});
static NEXT_INFLIGHT_ID: AtomicU64 = AtomicU64::new(1);

struct InFlightGuard<'a> {
    state: &'a Mutex<GainsState>,
    key: Option<String>,
    id: u64,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state
                .inflight
                .get(&key)
                .is_some_and(|(id, _)| *id == self.id)
            {
                state.inflight.remove(&key);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Model {
    pub name: String,
    /// Under `RESULTS`, percent-encoded as the list has it.
    path: String,
}

fn path() -> PathBuf {
    data_dir().join("autoeq.md")
}

/// Models whose names hold `query`, ignoring case, accents, spaces and
/// symbols. Waits for typing to settle, so the next key's abort costs nothing.
pub async fn search(query: String) -> Result<Vec<Model>, String> {
    let query = normalised(&query);
    if query.is_empty() {
        return Ok(Vec::new());
    }
    tokio::time::sleep(SETTLE).await;
    // Its own task, so the next key's abort leaves a fetch running.
    let refreshed = tokio::spawn(refresh()).await.map_err(|e| e.to_string())?;
    let search = move || match refreshed {
        Ok(Some(list)) => Ok(found(&list, &query)),
        Ok(None) => found_in_file(&path(), &query).map_err(|e| e.to_string()),
        Err(e) => found_in_file(&path(), &query).map_err(|_| e),
    };
    (tokio::task::spawn_blocking(search).await).map_err(|e| e.to_string())?
}

/// A fresh list, once the copy kept is a week old or missing; a stale copy
/// serves a while after a failure.
async fn refresh() -> Result<Option<String>, String> {
    let _fetching = FETCHING.lock().await;
    let failed = FAILED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    // Searches queued behind a failed fetch, or soon after, share its error.
    if let Some((at, e)) = failed
        && at.elapsed() < RETRY_AFTER
    {
        return Err(e);
    }
    let (left, has_file, etag) = tokio::task::spawn_blocking(|| {
        let path = path();
        let has_file = std::fs::metadata(&path).is_ok_and(|m| m.len() > 0);
        let left = time_left(&path, FRESH_FOR);
        let etag = has_file.then(|| read_etag(&path)).flatten();
        (left, has_file, etag)
    })
    .await
    .unwrap_or((Duration::ZERO, false, None));
    if !left.is_zero() || (has_file && crate::platform::network::metered()) {
        return Ok(None);
    }
    let reply = fetch_list_conditional(etag.as_deref())
        .await
        .inspect_err(|e| {
            *FAILED.lock().unwrap_or_else(PoisonError::into_inner) =
                Some((Instant::now(), e.clone()));
        })?;
    let saved = tokio::task::spawn_blocking(move || apply_list_reply(&path(), reply))
        .await
        .map_err(|e| e.to_string())?;
    saved.inspect_err(|e| {
        *FAILED.lock().unwrap_or_else(PoisonError::into_inner) = Some((Instant::now(), e.clone()));
    })
}

async fn fetch_list_conditional(etag: Option<&str>) -> Result<ConditionalReply, String> {
    let target = url(&format!("{RESULTS}README.md")).ok_or("AutoEq's address was refused")?;
    conditional_get(github_client().get(target), etag, LIST_LIMIT)
        .await
        .map_err(|e| e.to_string())
}

fn apply_list_reply(path: &Path, reply: ConditionalReply) -> Result<Option<String>, String> {
    match reply {
        ConditionalReply::NotModified { etag } => {
            if !touch(path) {
                write_etag(path, None);
                return Err("AutoEq returned 304 without a cached list".to_owned());
            }
            if let Some(tag) = etag {
                write_etag(path, Some(&tag));
            }
            Ok(None)
        }
        ConditionalReply::Modified { bytes, etag } => {
            // Reject empty or cut-off lists before replacing the copy on disk.
            let list = String::from_utf8(bytes)
                .ok()
                .filter(|list| list.lines().filter_map(parse_model_line).count() >= MIN_MODELS)
                .ok_or_else(|| "it didn't read".to_owned())?;
            match write_atomic(path, list.as_bytes()) {
                Ok(()) => write_etag(path, etag.as_deref()),
                Err(e) => log::warn!("could not save AutoEq's list: {e}"),
            }
            Ok(Some(list))
        }
    }
}

/// The model's correction: a gain in dB for each band, cached in an LRU and
/// coalesced across concurrent requests for the same model.
pub async fn gains(model: &Model) -> Result<Gains, String> {
    let target = url(&fixed_band_path(model)).ok_or("AutoEq's address was refused")?;
    gains_with(&GAINS_STATE, model.path.clone(), || {
        let target = target.clone();
        async move {
            let text = github_file(target, PROFILE_LIMIT).await?;
            std::str::from_utf8(&text)
                .ok()
                .and_then(fixed_band)
                .ok_or_else(|| "it didn't read".to_owned())
        }
    })
    .await
}

async fn gains_with<F, Fut>(state: &Mutex<GainsState>, key: String, mut fetch: F) -> GainsResult
where
    F: FnMut() -> Fut,
    Fut: Future<Output = GainsResult>,
{
    loop {
        let wait_or_lead = {
            let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(&gains) = guard.cache.get(&key) {
                return Ok(gains);
            }
            if let Some((_, rx)) = guard.inflight.get(&key) {
                Err(rx.clone())
            } else {
                let id = NEXT_INFLIGHT_ID.fetch_add(1, Ordering::Relaxed);
                let (tx, rx) = watch::channel(None);
                guard.inflight.insert(key.clone(), (id, rx));
                Ok((id, tx))
            }
        };
        match wait_or_lead {
            Err(mut rx) => {
                // If the leader was cancelled before replying, loop and take over.
                if let Ok(found) = rx.wait_for(|v| v.is_some()).await
                    && let Some(result) = found.as_ref()
                {
                    return result.clone();
                }
            }
            Ok((id, tx)) => {
                let mut cleanup = InFlightGuard {
                    state,
                    key: Some(key.clone()),
                    id,
                };
                let result = fetch().await;
                {
                    let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
                    if guard.inflight.get(&key).is_some_and(|(cur, _)| *cur == id) {
                        guard.inflight.remove(&key);
                    }
                    if let Ok(gains) = result {
                        guard.cache.set(key.clone(), gains);
                    }
                }
                cleanup.key = None;
                let _ = tx.send(Some(result.clone()));
                return result;
            }
        }
    }
}

fn fixed_band_path(model: &Model) -> String {
    let folder = model.path.rsplit('/').next().unwrap_or_default();
    format!("{RESULTS}{}/{folder}%20FixedBandEQ.txt", model.path)
}

/// `path` on AutoEq's host, or none should the URL not keep it exactly, as
/// a path from the list could otherwise reach elsewhere.
fn url(path: &str) -> Option<Url> {
    let url = Url::parse(&format!("https://{HOST}{path}")).ok()?;
    (url.host_str() == Some(HOST) && url.path() == path && url.query().is_none()).then_some(url)
}

fn found(list: &str, query: &str) -> Vec<Model> {
    list.lines()
        .filter_map(parse_model_line)
        .filter(|(name, _)| normalised(name).contains(query))
        .take(SHOWN)
        .map(|(name, path)| Model {
            name: name.to_owned(),
            path: path.to_owned(),
        })
        .collect()
}

// Bounds reads at `LIST_LIMIT` so a corrupt or newline-free file can't blow up RAM.
fn found_in_file(path: &Path, query: &str) -> io::Result<Vec<Model>> {
    let file = File::open(path)?;
    if file.metadata()?.len() > LIST_LIMIT as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "AutoEq's list is too large",
        ));
    }
    let mut reader = BufReader::new(file.take(LIST_LIMIT as u64 + 1));
    let matches = found_in_reader(&mut reader, query)?;
    if reader.get_ref().limit() == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "AutoEq's list is too large",
        ));
    }
    Ok(matches)
}

// Streams the list one line at a time so non-matching models never allocate.
fn found_in_reader(mut reader: impl BufRead, query: &str) -> io::Result<Vec<Model>> {
    let mut out = Vec::new();
    let mut line = String::new();
    while out.len() < SHOWN {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        if let Some((name, path)) = parse_model_line(&line)
            && normalised(name).contains(query)
        {
            out.push(Model {
                name: name.to_owned(),
                path: path.to_owned(),
            });
        }
    }
    Ok(out)
}

// Case-insensitive check for `%2e`, `%2f`, or `%5c` without allocating a lowercased copy.
fn has_encoded_escape(path: &str) -> bool {
    let bytes = path.as_bytes();
    for i in 0..bytes.len().saturating_sub(2) {
        if bytes[i] == b'%' {
            let hi = bytes[i + 1].to_ascii_lowercase();
            let lo = bytes[i + 2].to_ascii_lowercase();
            if matches!((hi, lo), (b'2', b'e' | b'f') | (b'5', b'c')) {
                return true;
            }
        }
    }
    false
}

// Validates a `- [Name](./source/rig/Name)` line in place with zero allocations.
fn parse_model_line(line: &str) -> Option<(&str, &str)> {
    let line = line.trim_end_matches(['\r', '\n']);
    let (name, path) = line.strip_prefix("- [")?.split_once("](./")?;
    let path = path.strip_suffix(')')?;
    if name.is_empty() || name.len() > MAX_NAME {
        return None;
    }
    let mut parts = path.split('/');
    let (Some(a), Some(b), Some(c), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    let bad = |p: &str| p.is_empty() || p == "." || p == "..";
    let sound = !bad(a)
        && !bad(b)
        && !bad(c)
        && !path.contains([' ', '?', '#', '\\'])
        && !has_encoded_escape(path);
    sound.then_some((name, path))
}

#[cfg(test)]
fn models(list: &str) -> impl Iterator<Item = Model> {
    list.lines()
        .filter_map(parse_model_line)
        .map(|(name, path)| Model {
            name: name.to_owned(),
            path: path.to_owned(),
        })
}

/// The equaliser's ten bands, in order, from AutoEq's fixed-band file; its
/// preamp is left to the equaliser's own.
fn fixed_band(text: &str) -> Option<Gains> {
    let mut gains = Gains::default();
    let mut bands = 0;
    for line in text.lines().filter(|l| l.starts_with("Filter")) {
        let words: Vec<&str> = line.split_whitespace().collect();
        let &[_, _, "ON", "PK", "Fc", hz, "Hz", "Gain", db, "dB", "Q", q] = words.as_slice() else {
            return None;
        };
        let hz: f64 = hz.parse().ok()?;
        let db: f32 = db.parse().ok().filter(|db: &f32| db.is_finite())?;
        let q: f64 = q.parse().ok()?;
        if *BANDS.get(bands)? != hz || (q - std::f64::consts::SQRT_2).abs() > 0.01 {
            return None;
        }
        gains[bands] = db;
        bands += 1;
    }
    (bands == BANDS.len()).then_some(gains)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Cut from `results/README.md`, with hostile lines added.
    const LIST: &str = "# Recommended Results
[Headphone Ranking](./RANKING.md).

- [1MORE Aero (ANC Off)](./HypetheSonics/GRAS%20RA0045%20in-ear/1MORE%20Aero%20(ANC%20Off))
- [Sennheiser HD 650](./oratory1990/over-ear/Sennheiser%20HD%20650)
- [Gaudio Tödi](./ToneDeafMonk/in-ear/Gaudio%20T%C3%B6di)
- [Broken](./has space/Broken)
- [Elsewhere](./crinacle/%2E%2E/%2E%2E)
- [Up](./crinacle/../x)
- [Deeper](./crinacle/in-ear%2Fmore/Deeper)
- [Asking](./crinacle/in-ear/Asking?x=1)
- [Marked](./crinacle/in-ear/Marked#top)
- [Short](./crinacle/Short)
";

    /// Sennheiser HD 650's, by oratory1990.
    const FIXED_BAND: &str = "Preamp: -7.4 dB
Filter 1: ON PK Fc 31 Hz Gain 7.0 dB Q 1.41
Filter 2: ON PK Fc 62 Hz Gain 2.6 dB Q 1.41
Filter 3: ON PK Fc 125 Hz Gain -1.2 dB Q 1.41
Filter 4: ON PK Fc 250 Hz Gain -2.2 dB Q 1.41
Filter 5: ON PK Fc 500 Hz Gain 0.5 dB Q 1.41
Filter 6: ON PK Fc 1000 Hz Gain -1.0 dB Q 1.41
Filter 7: ON PK Fc 2000 Hz Gain 0.7 dB Q 1.41
Filter 8: ON PK Fc 4000 Hz Gain -1.2 dB Q 1.41
Filter 9: ON PK Fc 8000 Hz Gain 5.1 dB Q 1.41
Filter 10: ON PK Fc 16000 Hz Gain -3.6 dB Q 1.41
";

    #[test]
    fn reads_the_models_and_their_paths() {
        let models: Vec<Model> = models(LIST).collect();
        let names: Vec<&str> = models.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(
            names,
            ["1MORE Aero (ANC Off)", "Sennheiser HD 650", "Gaudio Tödi"]
        );
        assert_eq!(
            models[0].path, "HypetheSonics/GRAS%20RA0045%20in-ear/1MORE%20Aero%20(ANC%20Off)",
            "its own brackets kept"
        );
    }

    #[test]
    fn searches_whatever_the_case_accents_and_spaces() {
        let names = |query: &str| -> Vec<String> {
            found(LIST, &normalised(query))
                .into_iter()
                .map(|m| m.name)
                .collect()
        };
        assert_eq!(names("hd650"), ["Sennheiser HD 650"]);
        assert_eq!(names("TODI"), ["Gaudio Tödi"]);
        assert!(names("nothing like it").is_empty());
        assert_eq!(
            found_in_reader(LIST.as_bytes(), &normalised("hd650")).unwrap(),
            found(LIST, &normalised("hd650"))
        );
    }

    #[test]
    fn reads_the_ten_bands_leaving_the_preamp() {
        assert_eq!(
            fixed_band(FIXED_BAND),
            Some([7.0, 2.6, -1.2, -2.2, 0.5, -1.0, 0.7, -1.2, 5.1, -3.6])
        );
        let elsewhere = FIXED_BAND.replace("Fc 62 Hz", "Fc 64 Hz");
        let narrower = FIXED_BAND.replace("Q 1.41\nFilter 2", "Q 2.00\nFilter 2");
        let short = FIXED_BAND.replace("Filter 10: ON PK Fc 16000 Hz Gain -3.6 dB Q 1.41\n", "");
        let unsound = FIXED_BAND.replace("Gain 7.0", "Gain NaN");
        let off = FIXED_BAND.replace("Filter 3: ON", "Filter 3: OFF");
        for text in [elsewhere, narrower, short, unsound, off] {
            assert_eq!(fixed_band(&text), None, "never mapped loosely: {text}");
        }
    }

    #[tokio::test]
    async fn a_failed_fetch_is_not_tried_again_soon() {
        *FAILED.lock().unwrap() = Some((Instant::now(), "offline".into()));
        assert_eq!(refresh().await, Err("offline".to_owned()));
        *FAILED.lock().unwrap() = None;
    }

    #[tokio::test]
    async fn never_fetches_outside_the_results() {
        let model = Model {
            name: "Out".into(),
            path: "../../../x".into(),
        };
        assert_eq!(
            gains(&model).await,
            Err("AutoEq's address was refused".to_owned())
        );
    }

    #[test]
    fn conditional_list_reply_handles_304_and_validates_200() {
        use std::time::UNIX_EPOCH;

        let dir = std::env::temp_dir().join(format!("lily-autoeq-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("autoeq.md");

        let valid: String = (0..MIN_MODELS)
            .map(|i| format!("- [Model {i}](./src/rig/Model%20{i})\n"))
            .collect();

        // 200 writes the validated list and saves its ETag sidecar.
        let saved = apply_list_reply(
            &path,
            ConditionalReply::Modified {
                bytes: valid.clone().into_bytes(),
                etag: Some("\"e1\"".into()),
            },
        )
        .unwrap();
        assert_eq!(saved.as_deref(), Some(valid.as_str()));
        assert_eq!(read_etag(&path).as_deref(), Some("\"e1\""));

        // Empty or cut-off 200 is rejected without disturbing disk or ETag.
        assert!(
            apply_list_reply(
                &path,
                ConditionalReply::Modified {
                    bytes: Vec::new(),
                    etag: Some("\"bad\"".into()),
                },
            )
            .is_err()
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), valid);
        assert_eq!(read_etag(&path).as_deref(), Some("\"e1\""));

        // 304 touches mtime and updates the ETag when provided.
        let old = UNIX_EPOCH + Duration::from_secs(1_000);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert_eq!(
            apply_list_reply(
                &path,
                ConditionalReply::NotModified {
                    etag: Some("\"e2\"".into()),
                },
            )
            .unwrap(),
            None
        );
        assert!(std::fs::metadata(&path).unwrap().modified().unwrap() > old);
        assert_eq!(read_etag(&path).as_deref(), Some("\"e2\""));

        // 200 without an ETag clears any stale sidecar.
        assert!(
            apply_list_reply(
                &path,
                ConditionalReply::Modified {
                    bytes: valid.into_bytes(),
                    etag: None,
                },
            )
            .unwrap()
            .is_some()
        );
        assert_eq!(read_etag(&path), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn gains_lru_caches_up_to_64_and_coalesces() {
        use std::sync::{Arc, atomic::AtomicUsize};
        use tokio::sync::Notify;

        let state = Arc::new(Mutex::new(GainsState {
            cache: LruCache::new(GAINS_CACHE_CAP),
            inflight: HashMap::new(),
        }));
        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let g0: Gains = [1.0; 10];

        let s1 = Arc::clone(&state);
        let c1 = Arc::clone(&calls);
        let st1 = Arc::clone(&started);
        let r1 = Arc::clone(&release);
        let t1 = tokio::spawn(async move {
            gains_with(&s1, "m0".into(), || {
                let c = Arc::clone(&c1);
                let st = Arc::clone(&st1);
                let r = Arc::clone(&r1);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    st.notify_one();
                    r.notified().await;
                    Ok(g0)
                }
            })
            .await
        });

        started.notified().await;
        let s2 = Arc::clone(&state);
        let c2 = Arc::clone(&calls);
        let t2 = tokio::spawn(async move {
            gains_with(&s2, "m0".into(), || {
                let c = Arc::clone(&c2);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    Ok([9.0; 10])
                }
            })
            .await
        });
        tokio::task::yield_now().await;
        release.notify_one();

        assert_eq!(t1.await.unwrap(), Ok(g0));
        assert_eq!(t2.await.unwrap(), Ok(g0));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "concurrent fetches share one request"
        );

        // Cache hit costs zero fetches.
        let hit = gains_with(&state, "m0".into(), || {
            let c = Arc::clone(&calls);
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                Ok([2.0; 10])
            }
        })
        .await;
        assert_eq!(hit, Ok(g0));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Fill remaining 63 slots (m1..m63), promote m0, then insert m64 to evict m1.
        for i in 1..GAINS_CACHE_CAP {
            let g = [i as f32; 10];
            assert_eq!(
                gains_with(&state, format!("m{i}"), || async move { Ok(g) }).await,
                Ok(g)
            );
        }
        let _ = gains_with(&state, "m0".into(), || async { Err("should hit".into()) }).await;
        assert_eq!(
            gains_with(&state, "m64".into(), || async { Ok([64.0; 10]) }).await,
            Ok([64.0; 10])
        );
        // m0 stayed hot; m1 was the oldest and got evicted.
        assert_eq!(
            gains_with(&state, "m0".into(), || async {
                Err("should stay cached".into())
            })
            .await,
            Ok(g0)
        );
        let refetched = gains_with(&state, "m1".into(), || {
            let c = Arc::clone(&calls);
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                Ok([11.0; 10])
            }
        })
        .await;
        assert_eq!(refetched, Ok([11.0; 10]));
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Errors are never cached.
        assert!(
            gains_with(&state, "fail".into(), || async { Err("boom".into()) })
                .await
                .is_err()
        );
        assert_eq!(
            gains_with(&state, "fail".into(), || async { Ok([3.0; 10]) }).await,
            Ok([3.0; 10])
        );
    }

    /// `cargo test --locked live_autoeq_still_reads -- --ignored`
    #[tokio::test]
    #[ignore = "fetches AutoEq's list and a correction from GitHub"]
    async fn live_autoeq_still_reads() {
        let ConditionalReply::Modified { bytes, .. } = fetch_list_conditional(None).await.unwrap()
        else {
            panic!("unexpected 304 without an ETag");
        };
        let list = String::from_utf8(bytes).unwrap();
        let listed = list.lines().filter(|l| l.starts_with("- [")).count();
        let models: Vec<Model> = models(&list).collect();
        assert_eq!(models.len(), listed, "every model's path reads");
        let refused: Vec<&Model> = (models.iter())
            .filter(|m| url(&fixed_band_path(m)).is_none())
            .collect();
        assert!(refused.is_empty(), "{refused:?}");
        let model = found(&list, &normalised("Sennheiser HD 650")).remove(0);
        assert!(gains(&model).await.is_ok(), "{model:?}");
    }
}
