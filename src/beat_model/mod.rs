//! Native Beat This! (`final0` int8) downloader, verifier, and CPU runner.

mod infer;
mod weights;

use std::{
    fmt,
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use reqwest::Url;
use sha2::{Digest, Sha256};
use tokio::sync::{Notify, watch};

use crate::{http, settings};
use infer::Model;

/// Exact byte length of `BeatThis-final0-int8.weight.bin` in `models-v1`.
pub const DOWNLOAD_BYTES: u64 = 20_477_504;
/// Model window length in frames (30 s at 50 fps).
pub const WINDOW_FRAMES: usize = 1500;
/// Slaney mel bands expected per frame.
pub const BANDS: usize = 128;

const MODEL_URL: &str = "https://github.com/Visxoz/Lily-ios/releases/download/models-v1/BeatThis-final0-int8.weight.bin";
const MODEL_SHA256: &str = "87a46d36db06fd8e5ddac80a377af8e47eae5dbde637cedb405000ec95cf8767";
const MODEL_NAME: &str = "BeatThis-final0-int8-v1.weight.bin";

/// Why installing the beat model failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallError {
    Damaged,
    NoRoom,
    Network(String),
    Cancelled,
}

impl fmt::Display for InstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Damaged => f.write_str("the beat model download was damaged"),
            Self::NoRoom => f.write_str("there isn't enough disk space for the beat model"),
            Self::Network(msg) => f.write_str(msg),
            Self::Cancelled => f.write_str("the beat model download was cancelled"),
        }
    }
}

impl std::error::Error for InstallError {}

type InstallState = (f64, Option<Result<PathBuf, InstallError>>);

/// Shared cancellation flag + `Notify` woken as soon as the last caller drops.
struct CancelSignal {
    cancelled: AtomicBool,
    notify: Notify,
}

impl CancelSignal {
    fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            notify: Notify::new(),
        }
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    async fn cancelled(&self) {
        // Enable before re-checking the flag so a concurrent cancel can't be missed.
        let mut notified = std::pin::pin!(self.notify.notified());
        if notified.as_mut().enable() || self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

struct InFlight {
    id: u64,
    rx: watch::Receiver<InstallState>,
    callers: usize,
    cancel: Arc<CancelSignal>,
}

static IN_FLIGHT: Mutex<Option<InFlight>> = Mutex::new(None);
static NEXT_INSTALL_ID: AtomicU64 = AtomicU64::new(1);

struct ClearInFlight(u64);

impl Drop for ClearInFlight {
    fn drop(&mut self) {
        let mut guard = IN_FLIGHT.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.as_ref().is_some_and(|flight| flight.id == self.0) {
            *guard = None;
        }
    }
}

/// Tracks one external caller on `IN_FLIGHT` and cancels once the last caller drops.
struct CallerGuard(u64);

impl Drop for CallerGuard {
    fn drop(&mut self) {
        let cancel = {
            let mut guard = IN_FLIGHT.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(flight) = guard.as_mut().filter(|f| f.id == self.0) {
                flight.callers = flight.callers.saturating_sub(1);
                if flight.callers == 0 {
                    guard.take().map(|f| f.cancel)
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(cancel) = cancel {
            cancel.cancel();
        }
    }
}

/// `%APPDATA%\Lily\models`, where the versioned weights live.
fn folder() -> PathBuf {
    settings::data_dir().join("models")
}

/// Only ever moved in whole once verified, so one present is complete.
pub fn installed() -> Option<PathBuf> {
    installed_in(&folder())
}

fn installed_in(dir: &Path) -> Option<PathBuf> {
    let path = dir.join(MODEL_NAME);
    path.is_file().then_some(path)
}

/// Downloads and verifies the beat model, joining any install already in flight.
pub async fn install(
    progress: impl Fn(f64) + Send + Sync + 'static,
) -> Result<PathBuf, InstallError> {
    if let Some(path) = installed() {
        progress(1.0);
        return Ok(path);
    }
    let (mut rx, _caller) = {
        let mut guard = IN_FLIGHT.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(flight) = guard.as_mut() {
            flight.callers += 1;
            (flight.rx.clone(), CallerGuard(flight.id))
        } else {
            let id = NEXT_INSTALL_ID.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = watch::channel((0.0_f64, None));
            let cancel = Arc::new(CancelSignal::new());
            *guard = Some(InFlight {
                id,
                rx: rx.clone(),
                callers: 1,
                cancel: Arc::clone(&cancel),
            });
            let dir = folder();
            tokio::spawn(async move {
                let _clear = ClearInFlight(id);
                let result = download_into(&dir, &tx, &cancel).await;
                let final_pct = if result.is_ok() { 1.0 } else { tx.borrow().0 };
                let _ = tx.send((final_pct, Some(result)));
            });
            (rx, CallerGuard(id))
        }
    };

    let mut reported = -1.0_f64;
    loop {
        let (pct, done) = rx.borrow_and_update().clone();
        if pct > reported {
            reported = pct;
            progress(pct);
        }
        if let Some(result) = done {
            return result;
        }
        if rx.changed().await.is_err() {
            return Err(InstallError::Cancelled);
        }
    }
}

/// Removes the whole models folder, renaming it aside first so a cut-short delete
/// never leaves a half-gone file that looks installed.
pub fn remove() -> io::Result<()> {
    remove_in(&folder())
}

fn remove_in(dir: &Path) -> io::Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    let trash = settings::partial(dir, "removing");
    fs::rename(dir, &trash)?;
    // Already invisible once renamed; best-effort reclaim on disk.
    let _ = fs::remove_dir_all(&trash);
    Ok(())
}

/// Maps Windows disk-full errors so the UI can tell the user directly.
fn is_no_room(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::StorageFull || matches!(err.raw_os_error(), Some(39 | 112))
}

fn map_io_err(err: io::Error) -> InstallError {
    if is_no_room(&err) {
        InstallError::NoRoom
    } else {
        InstallError::Network(err.to_string())
    }
}

async fn download_into(
    dir: &Path,
    tx: &watch::Sender<InstallState>,
    cancel: &CancelSignal,
) -> Result<PathBuf, InstallError> {
    if cancel.is_cancelled() {
        return Err(InstallError::Cancelled);
    }
    let url = Url::parse(MODEL_URL).map_err(|e| InstallError::Network(e.to_string()))?;
    if !http::is_beat_model_release(&url) {
        return Err(InstallError::Network(
            "refused unexpected beat model URL".into(),
        ));
    }
    fs::create_dir_all(dir).map_err(map_io_err)?;

    let mut response = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(InstallError::Cancelled),
        res = http::beat_model_client().get(url).send() => res
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| InstallError::Network(e.without_url().to_string()))?,
    };

    if let Some(len) = response.content_length()
        && len != DOWNLOAD_BYTES
    {
        return Err(InstallError::Damaged);
    }
    if cancel.is_cancelled() {
        return Err(InstallError::Cancelled);
    }

    let staged = settings::partial(&dir.join(MODEL_NAME), "tmp");
    let mut file = File::create(&staged).map_err(map_io_err)?;
    let mut hasher = Sha256::new();
    let mut written: u64 = 0;
    let mut last_sent: f64 = 0.0;

    let stream_res: Result<(), InstallError> = async {
        loop {
            let chunk = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(InstallError::Cancelled),
                res = response.chunk() => res
                    .map_err(|e| InstallError::Network(e.without_url().to_string()))?,
            };
            let Some(chunk) = chunk else {
                break;
            };
            written = written.saturating_add(chunk.len() as u64);
            if written > DOWNLOAD_BYTES {
                return Err(InstallError::Damaged);
            }
            file.write_all(&chunk).map_err(map_io_err)?;
            hasher.update(&chunk);
            let pct = (written as f64 / DOWNLOAD_BYTES as f64).clamp(0.0, 1.0);
            if pct - last_sent >= 0.005 || written == DOWNLOAD_BYTES {
                last_sent = pct;
                let _ = tx.send((pct, None));
            }
        }
        file.flush().map_err(map_io_err)?;
        Ok(())
    }
    .await;

    // Close handle before renaming or deleting on Windows.
    drop(file);
    if let Err(err) = stream_res {
        let _ = fs::remove_file(&staged);
        return Err(err);
    }

    let digest = hex_lower(&hasher.finalize());
    if written != DOWNLOAD_BYTES || digest != MODEL_SHA256 {
        let _ = fs::remove_file(&staged);
        return Err(InstallError::Damaged);
    }
    if cancel.is_cancelled() {
        let _ = fs::remove_file(&staged);
        return Err(InstallError::Cancelled);
    }

    commit_staged(&staged, dir)
}

/// Atomically moves a verified temp file into place and clears older model files.
fn commit_staged(staged: &Path, dir: &Path) -> Result<PathBuf, InstallError> {
    let target = dir.join(MODEL_NAME);
    if let Err(err) = fs::rename(staged, &target) {
        let _ = fs::remove_file(staged);
        return Err(map_io_err(err));
    }
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.file_name().and_then(|n| n.to_str()) == Some(MODEL_NAME) {
                continue;
            }
            if path.is_dir() {
                let _ = fs::remove_dir_all(&path);
            } else {
                let _ = fs::remove_file(&path);
            }
        }
    }
    Ok(target)
}

/// Checks exact byte length and SHA256, deleting the file on any mismatch.
#[cfg(test)]
fn verify(path: &Path, expected_size: u64, expected_sha256: &str) -> Result<(), InstallError> {
    use std::io::Read;
    let ok = (|| -> io::Result<bool> {
        let meta = fs::metadata(path)?;
        if meta.len() != expected_size {
            return Ok(false);
        }
        let mut file = File::open(path)?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(hex_lower(&hasher.finalize()) == expected_sha256)
    })()
    .unwrap_or(false);

    if !ok {
        let _ = fs::remove_file(path);
        return Err(InstallError::Damaged);
    }
    Ok(())
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}

/// Backoff and retry cap so a broken model won't burn CPU retrying on every song.
const MAX_LOAD_FAILURES: u32 = 3;
const RETRY_COOLDOWN: Duration = Duration::from_secs(30);

struct TrackerState {
    model: Option<Model>,
    load_failures: u32,
    retry_after: Option<Instant>,
    last_error: Option<String>,
}

/// Lazily loads the beat model on demand, retrying transient load failures with a cooldown.
pub struct Tracker {
    path: PathBuf,
    state: Mutex<TrackerState>,
}

impl Tracker {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            state: Mutex::new(TrackerState {
                model: None,
                load_failures: 0,
                retry_after: None,
                last_error: None,
            }),
        }
    }

    /// Loads the weights ahead of the first window; returns false if loading fails.
    #[cfg(test)]
    fn prepare(&self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        self.load_locked(&mut state, Instant::now()).is_ok()
    }

    /// Predicts `(beats, downbeats)` logits for a `[1500, 128]` mel spectrogram.
    pub fn predict(
        &self,
        mel: &[f32],
        cancel: &AtomicBool,
    ) -> Result<(Vec<f32>, Vec<f32>), String> {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".to_owned());
        }
        if mel.len() != WINDOW_FRAMES * BANDS {
            return Err(format!(
                "expected {} mel floats, got {}",
                WINDOW_FRAMES * BANDS,
                mel.len()
            ));
        }
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".to_owned());
        }
        let model = self.load_locked(&mut state, Instant::now())?;
        model.predict(mel, cancel)
    }

    fn load_locked<'a>(
        &self,
        state: &'a mut TrackerState,
        now: Instant,
    ) -> Result<&'a Model, String> {
        if state.model.is_none() {
            if state.load_failures >= MAX_LOAD_FAILURES {
                return Err(state
                    .last_error
                    .clone()
                    .unwrap_or_else(|| "beat model unavailable".to_owned()));
            }
            if state.retry_after.is_some_and(|at| now < at) {
                return Err("beat model load cooling down".to_owned());
            }
            if !self.path.is_file() {
                let err = format!("beat model missing at {}", self.path.display());
                state.load_failures = MAX_LOAD_FAILURES;
                state.retry_after = None;
                state.last_error = Some(err.clone());
                return Err(err);
            }
            match Model::load(&self.path) {
                Ok(model) => {
                    state.model = Some(model);
                    state.load_failures = 0;
                    state.retry_after = None;
                    state.last_error = None;
                }
                Err(err) => {
                    state.load_failures += 1;
                    state.retry_after = Some(now + RETRY_COOLDOWN);
                    log::warn!("beat model won't load: {err}");
                    state.last_error = Some(err.clone());
                    return Err(err);
                }
            }
        }
        state
            .model
            .as_ref()
            .ok_or_else(|| "beat model unavailable".to_owned())
    }
}

impl crate::audio::BeatTracking for Tracker {
    fn seed(&self, mel: &[f32], cancel: &AtomicBool) -> Result<Option<crate::audio::Seed>, String> {
        let (beats, downbeats) = self.predict(mel, cancel)?;
        Ok(crate::audio::automix_seed(&beats, &downbeats))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = settings::partial(
            &std::env::temp_dir().join(format!("lily-beat-{tag}")),
            "dir",
        );
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn verify_keeps_exact_match_and_deletes_damaged() {
        let dir = temp_dir("verify");
        let file = dir.join("part");
        let body = b"beats";
        let hash = hex_lower(&Sha256::digest(body));

        fs::write(&file, body).unwrap();
        assert_eq!(verify(&file, 5, &hash), Ok(()));
        assert!(file.exists());

        assert_eq!(verify(&file, 6, &hash), Err(InstallError::Damaged));
        assert!(!file.exists(), "wrong size deletes the file");

        fs::write(&file, body).unwrap();
        let other = hex_lower(&Sha256::digest(b"other"));
        assert_eq!(verify(&file, 5, &other), Err(InstallError::Damaged));
        assert!(!file.exists(), "wrong hash deletes the file");

        assert_eq!(verify(&file, 5, &hash), Err(InstallError::Damaged));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_commit_and_remove_stay_atomic() {
        let dir = temp_dir("atomic");
        assert!(installed_in(&dir).is_none());

        let old = dir.join("BeatThis-final0-int8-v0.weight.bin");
        fs::write(&old, b"stale").unwrap();
        let staged = settings::partial(&dir.join(MODEL_NAME), "tmp");
        fs::write(&staged, b"fresh").unwrap();

        let target = commit_staged(&staged, &dir).unwrap();
        assert_eq!(installed_in(&dir), Some(target));
        assert!(!old.exists(), "older model versions are pruned");

        remove_in(&dir).unwrap();
        assert!(installed_in(&dir).is_none());
        assert!(!dir.exists());
        // Removing an already-absent folder is a no-op.
        remove_in(&dir).unwrap();
    }

    #[test]
    fn maps_windows_disk_full_errors_to_no_room() {
        assert!(is_no_room(&io::Error::from_raw_os_error(112)));
        assert!(is_no_room(&io::Error::from_raw_os_error(39)));
        assert!(!is_no_room(&io::Error::from_raw_os_error(5)));
    }

    #[test]
    fn tracker_checks_cancel_and_input_shape() {
        let tracker = Tracker::new(PathBuf::from("nonexistent.weight.bin"));
        let cancel = AtomicBool::new(true);
        assert_eq!(tracker.predict(&[], &cancel).unwrap_err(), "cancelled");
        cancel.store(false, Ordering::Relaxed);
        assert!(
            tracker
                .predict(&[0.0; 10], &cancel)
                .unwrap_err()
                .contains("expected")
        );
        assert!(!tracker.prepare());
    }

    #[test]
    fn tracker_retries_transient_failures_up_to_cap_and_stops_on_missing_file() {
        let dir = temp_dir("retry");
        let missing = Tracker::new(dir.join("missing.weight.bin"));
        let t0 = Instant::now();
        {
            let mut state = missing.state.lock().unwrap();
            let err = missing.load_locked(&mut state, t0).err().expect("missing");
            assert!(err.contains("missing"), "{err}");
            assert_eq!(state.load_failures, MAX_LOAD_FAILURES);
            assert!(state.retry_after.is_none());
            // Missing file stops permanently rather than retrying after cooldown.
            let again = missing
                .load_locked(&mut state, t0 + RETRY_COOLDOWN + Duration::from_secs(1))
                .err()
                .expect("still missing");
            assert!(again.contains("missing"), "{again}");
        }

        let bad_path = dir.join("corrupt.weight.bin");
        fs::write(&bad_path, b"not-a-model").unwrap();
        let corrupt = Tracker::new(bad_path);
        {
            let mut state = corrupt.state.lock().unwrap();
            let first = corrupt.load_locked(&mut state, t0).err().expect("corrupt");
            assert_eq!(state.load_failures, 1);
            assert!(state.retry_after.is_some());

            // Inside the 30 s cooldown it bails without incrementing load_failures.
            let cool = corrupt
                .load_locked(&mut state, t0 + Duration::from_secs(10))
                .err()
                .expect("cooling down");
            assert!(cool.contains("cooling down"), "{cool}");
            assert_eq!(state.load_failures, 1);

            // Second and third attempts after each cooldown hit the retry cap.
            assert!(
                corrupt
                    .load_locked(&mut state, t0 + RETRY_COOLDOWN)
                    .is_err()
            );
            assert_eq!(state.load_failures, 2);
            assert!(
                corrupt
                    .load_locked(&mut state, t0 + RETRY_COOLDOWN * 2)
                    .is_err()
            );
            assert_eq!(state.load_failures, MAX_LOAD_FAILURES);

            // Past the cap it returns the cached failure even after cooldown expires.
            let capped = corrupt
                .load_locked(&mut state, t0 + RETRY_COOLDOWN * 4)
                .err()
                .expect("capped");
            assert_eq!(capped, first);
            assert_eq!(state.load_failures, MAX_LOAD_FAILURES);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancel_signal_wakes_waiters_and_handles_early_cancel() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            let early = CancelSignal::new();
            early.cancel();
            assert!(early.is_cancelled());
            early.cancelled().await;

            let live = Arc::new(CancelSignal::new());
            let waiter = tokio::spawn({
                let live = Arc::clone(&live);
                async move {
                    live.cancelled().await;
                }
            });
            tokio::task::yield_now().await;
            live.cancel();
            waiter.await.unwrap();
        });
    }

    #[test]
    fn beat_mel_feeds_tracker_into_120bpm_automix_seed() {
        let Some(path) = std::env::var_os("LILY_BEAT_MODEL_PATH")
            .map(PathBuf::from)
            .or_else(crate::beat_model::installed)
        else {
            return;
        };
        if !path.is_file() {
            return;
        }
        use crate::audio::{BeatMel, BeatTracking};
        let rate = 48_000.0;
        let pcm = infer::tests::synthetic_120bpm_audio(48_000);
        let mut mel = BeatMel::new(rate, BeatMel::SECONDS).unwrap();
        mel.add(&pcm, 1);
        mel.finish();
        let window = mel.window(0);
        let tracker = Tracker::new(path);
        let seed = tracker
            .seed(&window, &AtomicBool::new(false))
            .expect("tracker runs")
            .expect("120 BPM drum track seeds Automix");
        let grid = seed
            .beats(rate, 0.0, pcm.len())
            .expect("seed fits a steady 120 BPM grid");
        let bpm = 60.0 * rate / grid.period;
        assert!((bpm - 120.0).abs() < 1.0, "expected ~120 BPM, got {bpm:.2}");
        assert!(grid.downbeat.is_some(), "expected 4/4 downbeat phase");
    }
}
