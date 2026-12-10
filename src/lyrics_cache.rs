//! Disk LRU cache for fetched song lyrics so replays skip network lookups.

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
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

fn dir() -> PathBuf {
    settings::data_dir().join("lyrics")
}

fn path_in(base: &Path, id: &str) -> Option<PathBuf> {
    api::is_video_id(id).then(|| base.join(format!("{id}.json")))
}

/// Snapshot generation before a lyrics fetch so stale writes after `clear()` are dropped.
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

/// Persists `lyrics` for `id` if `expected_gen` still matches, pruning past `MAX_ENTRIES`.
pub fn put(id: &str, lyrics: &[api::Lyrics], whole: bool, expected_gen: u64) {
    if GENERATION.load(Ordering::Acquire) != expected_gen {
        return;
    }
    put_in(&dir(), id, lyrics, whole, unix_now(), MAX_ENTRIES);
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

/// Removes any cached lyrics file for `id` and bumps generation so stale writes drop.
pub fn remove(id: &str) {
    GENERATION.fetch_add(1, Ordering::AcqRel);
    if let Some(path) = path_in(&dir(), id) {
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
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    let mut files: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                return None;
            }
            let modified = e.metadata().ok()?.modified().ok()?;
            Some((modified, path))
        })
        .collect();
    if files.len() <= max_entries {
        return;
    }
    files.sort_unstable_by_key(|(modified, _)| *modified);
    let excess = files.len() - max_entries;
    for (_, path) in files.into_iter().take(excess) {
        let _ = std::fs::remove_file(path);
    }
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
