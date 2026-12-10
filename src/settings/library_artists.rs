//! 24-hour persisted cache of Library & liked-song artists for Explore's "Your artists" filter.

use std::{
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use super::{LIBRARY_ARTISTS_SAVES, data_dir, read_json_within};

const TTL_SECS: u64 = 24 * 60 * 60;
const MAX_BYTES: u64 = 2 << 20;

fn path() -> PathBuf {
    data_dir().join("library-artists.json")
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LibraryArtistsDisk {
    #[serde(default)]
    pub artists_fetched_at: u64,
    #[serde(default)]
    pub liked_fetched_at: u64,
    #[serde(default)]
    pub library_ids: Vec<String>,
    #[serde(default)]
    pub library_names: Vec<String>,
    #[serde(default)]
    pub liked_ids: Vec<String>,
    #[serde(default)]
    pub liked_names: Vec<String>,
}

impl LibraryArtistsDisk {
    pub fn load() -> Option<Self> {
        read_json_within(&path(), MAX_BYTES)
    }

    pub fn artists_fresh(&self) -> bool {
        is_fresh(self.artists_fetched_at, unix_now())
    }

    pub fn liked_fresh(&self) -> bool {
        is_fresh(self.liked_fetched_at, unix_now())
    }

    pub fn save(&self, ticket: u64) -> bool {
        LIBRARY_ARTISTS_SAVES.save(ticket, &path(), self, "library artists")
    }

    pub fn remove() {
        let _ = std::fs::remove_file(path());
    }

    #[cfg(test)]
    fn load_from(file: &std::path::Path) -> Option<Self> {
        read_json_within(file, MAX_BYTES)
    }
}

fn is_fresh(fetched_at: u64, now: u64) -> bool {
    fetched_at > 0 && now >= fetched_at && now - fetched_at < TTL_SECS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_24h_ttl_and_rejects_future_skew() {
        let now = 1_750_000_000;
        assert!(is_fresh(now - TTL_SECS + 1, now));
        assert!(!is_fresh(now - TTL_SECS, now));
        assert!(!is_fresh(0, now));
        assert!(!is_fresh(now + 60, now));

        let dir = std::env::temp_dir().join(format!("lily-lib-artists-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("library-artists.json");
        let saved = LibraryArtistsDisk {
            artists_fetched_at: now,
            liked_fetched_at: now - 10,
            library_ids: vec!["UC1".into()],
            library_names: vec!["artist".into()],
            liked_ids: vec!["UC2".into()],
            liked_names: vec!["liked".into()],
        };
        crate::settings::save_json(&file, &saved, "test library artists");
        assert_eq!(LibraryArtistsDisk::load_from(&file).as_ref(), Some(&saved));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
