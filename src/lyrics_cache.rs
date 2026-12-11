//! Disk LRU cache for fetched song lyrics so replays skip network lookups.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::{api, settings};

const MAX_ENTRIES: usize = 500;
const HIT_TTL_SECS: u64 = 30 * 24 * 60 * 60;
const MISS_TTL_SECS: u64 = 7 * 24 * 60 * 60;
const MAX_FUTURE_SKEW_SECS: u64 = 3_600;
const MAX_FILE_BYTES: u64 = 4 << 20;
const PRUNE_EVERY: u64 = 20;

static GENERATION: AtomicU64 = AtomicU64::new(1);
/// Songs whose lyrics were dropped, with the generation they were dropped at.
static REMOVED: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());
static WRITES_SINCE_PRUNE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedLyrics {
    pub fetched_at: u64,
    pub whole: bool,
    pub lyrics: Vec<api::Lyrics>,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub fn dir() -> PathBuf {
    settings::data_dir().join("lyrics")
}

fn path_in(base: &Path, id: &str) -> Option<PathBuf> {
    api::is_video_id(id).then(|| base.join(format!("{id}.json")))
}

/// Snapshot generation before a lyrics fetch, so a write for a song `remove`d since is dropped.
pub fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

/// Loads valid, non-expired cached lyrics for `id`, bumping `mtime` for LRU order.
pub fn get(id: &str) -> Option<CachedLyrics> {
    get_in(&dir(), id, unix_now())
}

fn get_in(base: &Path, id: &str, now: u64) -> Option<CachedLyrics> {
    let path = path_in(base, id)?;
    let entry: CachedLyrics = match settings::read_json_within(&path, MAX_FILE_BYTES) {
        Some(entry) => entry,
        None => {
            if path.is_file() {
                let _ = std::fs::remove_file(&path);
            }
            return None;
        }
    };
    let valid_lines = entry.lyrics.iter().all(api::Lyrics::within_limits);
    let ttl = if entry.lyrics.is_empty() {
        MISS_TTL_SECS
    } else {
        HIT_TTL_SECS
    };
    let skew_ok = entry.fetched_at <= now.saturating_add(MAX_FUTURE_SKEW_SECS);
    let fresh = entry.fetched_at > 0 && skew_ok && now.saturating_sub(entry.fetched_at) < ttl;
    if !valid_lines || !fresh {
        let _ = std::fs::remove_file(&path);
        return None;
    }
    settings::touch(&path);
    Some(entry)
}

/// Persists `lyrics` for `id` unless it was removed after `expected_gen`, pruning
/// past `MAX_ENTRIES`.
pub fn put(id: &str, lyrics: &[api::Lyrics], whole: bool, expected_gen: u64) {
    put_unless_removed(&dir(), id, lyrics, whole, expected_gen);
}

fn put_unless_removed(
    base: &Path,
    id: &str,
    lyrics: &[api::Lyrics],
    whole: bool,
    expected_gen: u64,
) {
    // Held through the write so a `remove` can't land between the check and the file.
    let removed = REMOVED.lock().unwrap_or_else(PoisonError::into_inner);
    if removed.get(id).is_some_and(|&at| at > expected_gen) {
        return;
    }
    put_in(base, id, lyrics, whole, unix_now(), MAX_ENTRIES);
}

fn put_in(
    base: &Path,
    id: &str,
    lyrics: &[api::Lyrics],
    whole: bool,
    now: u64,
    max_entries: usize,
) {
    let Some(path) = path_in(base, id) else {
        return;
    };
    if !lyrics.iter().all(api::Lyrics::within_limits) {
        return;
    }
    if std::fs::create_dir_all(base).is_err() {
        return;
    }
    let entry = CachedLyrics {
        fetched_at: now,
        whole,
        lyrics: lyrics.to_vec(),
    };
    if !settings::save_json(&path, &entry, "the lyrics cache") {
        return;
    }
    let n = WRITES_SINCE_PRUNE.fetch_add(1, Ordering::Relaxed) + 1;
    if n.is_multiple_of(PRUNE_EVERY) || max_entries < PRUNE_EVERY as usize {
        prune_in(base, max_entries);
    }
}

/// Removes any cached lyrics file for `id`, dropping writes for it already in flight.
pub fn remove(id: &str) {
    remove_in(&dir(), id);
}

fn remove_in(base: &Path, id: &str) {
    let mut removed = REMOVED.lock().unwrap_or_else(PoisonError::into_inner);
    let at = GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    // Only a fetch still in flight needs its entry, so the last few hundred do.
    removed.retain(|_, &mut was| at - was < 256);
    removed.insert(id.to_owned(), at);
    if let Some(path) = path_in(base, id) {
        let _ = std::fs::remove_file(path);
    }
}

/// Removes stray `.tmp` files and trims cached files past `MAX_ENTRIES` at startup.
pub fn sweep() {
    sweep_in(&dir(), MAX_ENTRIES);
}

fn sweep_in(base: &Path, max_entries: usize) {
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "tmp") {
            let _ = std::fs::remove_file(path);
        }
    }
    prune_in(base, max_entries);
}

fn prune_in(base: &Path, max_entries: usize) {
    settings::prune_count(base, max_entries, |path| {
        path.extension().is_some_and(|e| e == "json")
    });
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("lily-lyrics-cache-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn honours_hit_and_miss_ttls_and_rejects_future_clock_skew() {
        let dir = temp_dir("ttl");
        let hit = vec![api::Lyrics::plain("Hello world", "Source: YouTube".into())];
        let now = 1_750_000_000;

        put_in(&dir, "dQw4w9WgXcQ", &hit, true, now, 10);
        assert!(get_in(&dir, "dQw4w9WgXcQ", now + HIT_TTL_SECS - 1).is_some());
        assert!(get_in(&dir, "dQw4w9WgXcQ", now + HIT_TTL_SECS).is_none());

        // Miss entries expire after 7 days instead of 30.
        put_in(&dir, "kJQP7kiw5Fk", &[], true, now, 10);
        assert!(get_in(&dir, "kJQP7kiw5Fk", now + MISS_TTL_SECS - 1).is_some());
        assert!(get_in(&dir, "kJQP7kiw5Fk", now + MISS_TTL_SECS).is_none());

        // Far-future timestamps are treated as stale and cleaned up.
        put_in(
            &dir,
            "9bZkp7q19f0",
            &hit,
            true,
            now + MAX_FUTURE_SKEW_SECS + 10,
            10,
        );
        assert!(get_in(&dir, "9bZkp7q19f0", now).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn removing_one_song_drops_only_its_writes_in_flight() {
        let dir = temp_dir("remove");
        let hit = vec![api::Lyrics::plain("Hello", "Source: YouTube".into())];
        let before = generation();
        remove_in(&dir, "rmvdsongaaa");
        put_unless_removed(&dir, "rmvdsongaaa", &hit, true, before);
        put_unless_removed(&dir, "keptsongbbb", &hit, true, before);
        assert!(!dir.join("rmvdsongaaa.json").exists());
        assert!(dir.join("keptsongbbb.json").exists());
        // A fetch started after the report still saves.
        put_unless_removed(&dir, "rmvdsongaaa", &hit, true, generation());
        assert!(dir.join("rmvdsongaaa.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prunes_oldest_entries_past_cap_and_sweeps_tmp_files() {
        let dir = temp_dir("prune");
        let now = 1_750_000_000;
        let ids = ["aaaaaaaaaaa", "bbbbbbbbbbb", "ccccccccccc", "ddddddddddd"];
        for (i, id) in ids.iter().enumerate() {
            put_in(&dir, id, &[], true, now, 10);
            let p = dir.join(format!("{id}.json"));
            let t = UNIX_EPOCH + Duration::from_secs(now + i as u64 * 10);
            let _ = std::fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(t);
        }
        std::fs::write(dir.join("stray.tmp"), b"x").unwrap();
        sweep_in(&dir, 2);
        assert!(!dir.join("stray.tmp").exists());
        assert!(!dir.join("aaaaaaaaaaa.json").exists());
        assert!(!dir.join("bbbbbbbbbbb.json").exists());
        assert!(dir.join("ccccccccccc.json").exists());
        assert!(dir.join("ddddddddddd.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
