//! The recent searches, and the songs played from their results, that the
//! search box offers before anything is typed.

use std::{collections::VecDeque, path::PathBuf};

use serde::{Deserialize, Serialize};

use super::{data_dir, read_json, save_json};
use crate::{api::Track, jam::is_private_text};

/// The last few searches, newest first. Saved as soon as they change, being
/// tiny, and again on exit should that write have failed.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Searches {
    queries: VecDeque<String>,
    /// Songs started from search results, newest first; missing from older files.
    #[serde(default)]
    played: VecDeque<Track>,
    #[serde(skip)]
    changed: bool,
}

const SEARCHES_LIMIT: usize = 5;
const PLAYED_LIMIT: usize = 8;

fn searches_path() -> PathBuf {
    data_dir().join("searches.json")
}

impl Searches {
    pub fn load() -> Self {
        read_json::<Self>(&searches_path())
            .unwrap_or_default()
            .cleaned()
    }

    /// Replays both lists oldest first through `record` and `record_play`, so a
    /// file edited by hand cannot bring in blanks, repeats or more than the limits.
    fn cleaned(self) -> Self {
        let mut searches = Self::default();
        for query in self.queries.iter().rev() {
            searches.record(query);
        }
        for track in self.played.iter().rev() {
            searches.record_play(track);
        }
        searches.changed = false;
        searches
    }

    /// Newest first.
    pub fn queries(&self) -> impl Iterator<Item = &str> {
        self.queries.iter().map(String::as_str)
    }

    /// Puts `query` first, dropping an earlier search for it whatever its
    /// capitals; never a Jam's invite. Returns whether the searches changed.
    pub fn record(&mut self, query: &str) -> bool {
        let query = query.trim();
        if query.is_empty()
            || self.queries.front().is_some_and(|newest| newest == query)
            || is_private_text(query)
        {
            return false;
        }
        self.remove(query);
        self.queries.push_front(query.to_owned());
        self.queries.truncate(SEARCHES_LIMIT);
        self.changed = true;
        true
    }

    /// Drops `query`, whatever its capitals, returning whether it was there.
    pub fn remove(&mut self, query: &str) -> bool {
        let before = self.queries.len();
        let query = query.trim().to_lowercase();
        self.queries.retain(|q| q.to_lowercase() != query);
        let removed = self.queries.len() != before;
        self.changed |= removed;
        removed
    }

    /// Newest first.
    pub fn played(&self) -> impl Iterator<Item = &Track> {
        self.played.iter()
    }

    /// Puts a song started from search results first, dropping an earlier play
    /// of it. Episodes are left to their shows. Returns whether the songs changed.
    pub fn record_play(&mut self, track: &Track) -> bool {
        let track = track.clone().unrated();
        if track.is_episode() || self.played.front() == Some(&track) {
            return false;
        }
        self.played.retain(|t| t.id != track.id);
        self.played.push_front(track);
        self.played.truncate(PLAYED_LIMIT);
        self.changed = true;
        true
    }

    /// Drops a song played from search, returning whether it was there.
    pub fn remove_play(&mut self, id: &str) -> bool {
        let before = self.played.len();
        self.played.retain(|t| t.id != id);
        let removed = self.played.len() != before;
        self.changed |= removed;
        removed
    }

    pub fn save(&mut self) {
        if self.changed && save_json(&searches_path(), self, "the recent searches") {
            self.changed = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn searches_keep_the_newest_five_once_each() {
        let mut searches = Searches::default();
        for q in ["a", "b", "c", "d", "e", "f"] {
            searches.record(q);
        }
        assert_eq!(
            searches.queries().collect::<Vec<_>>(),
            ["f", "e", "d", "c", "b"]
        );
        searches.record("  C ");
        assert_eq!(
            searches.queries().collect::<Vec<_>>(),
            ["C", "f", "e", "d", "b"]
        );
        assert!(!searches.record("C"), "searching again changes nothing");
        assert!(!searches.record("   "), "blank searches are not kept");
        assert!(!searches.record("join lily://jam/x"), "nor are invites");
        assert!(!searches.remove("missing"));
        assert!(searches.remove("f"));
        assert_eq!(searches.queries().collect::<Vec<_>>(), ["C", "e", "d", "b"]);
        let json = serde_json::to_vec(&searches).unwrap();
        let back: Searches = serde_json::from_slice(&json).unwrap();
        assert_eq!(back.queries().collect::<Vec<_>>(), ["C", "e", "d", "b"]);

        let edited: Searches =
            serde_json::from_str(r#"{"queries":["x","  ","X","y ","a","b","c","d"]}"#).unwrap();
        assert_eq!(
            edited.cleaned().queries().collect::<Vec<_>>(),
            ["x", "y", "a", "b", "c"],
            "trimmed, without blanks or repeats, the newest five"
        );
    }

    #[test]
    fn songs_played_from_search_keep_the_newest_eight_once_each() {
        let song = |id: &str| Track {
            id: id.into(),
            title: id.to_uppercase(),
            ..Track::default()
        };
        let ids = |searches: &Searches| {
            let ids = searches.played().map(|t| t.id.as_str());
            ids.collect::<Vec<_>>().join(" ")
        };
        let mut searches = Searches::default();
        for id in ["a", "b", "c", "d", "e", "f", "g", "h", "i"] {
            assert!(searches.record_play(&song(id)));
        }
        assert_eq!(ids(&searches), "i h g f e d c b");
        assert!(searches.record_play(&song("d")));
        assert_eq!(ids(&searches), "d i h g f e c b");
        assert!(!searches.record_play(&song("d")), "already the newest");
        let episode = Track {
            episode: Some(Box::default()),
            ..song("show")
        };
        assert!(!searches.record_play(&episode), "left to its show");
        assert!(searches.remove_play("e"));
        assert!(!searches.remove_play("e"), "already gone");

        let json = serde_json::to_vec(&searches).unwrap();
        let back: Searches = serde_json::from_slice(&json).unwrap();
        assert_eq!(ids(&back.cleaned()), "d i h g f c b");
        let old: Searches = serde_json::from_str(r#"{"queries":["x"]}"#).unwrap();
        assert_eq!(old.played().count(), 0, "saved before songs were kept");
    }
}
