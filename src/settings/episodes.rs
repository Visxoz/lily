//! Where podcast episodes and long tracks were left, which episodes are
//! finished, and each show's speed.

use std::{collections::VecDeque, path::PathBuf};

use serde::{Deserialize, Serialize};

use super::{EPISODES_SAVES, data_dir, deserialize_each_vec, read_json_within};
use crate::{
    api::Track,
    audio::{MAX_SPEED, MIN_SPEED},
};

const PLACES_LIMIT: usize = 200;
const SPEEDS_LIMIT: usize = 100;
/// Well past a long show's back catalogue so Hide listened keeps it hidden.
const LISTENED_LIMIT: usize = 2000;
/// Left nearer the start than this, or nearer the end than `END_SECS`, an
/// episode starts over.
const START_SECS: f64 = 10.0;
const END_SECS: f64 = 30.0;
/// Tracks this long keep their place as episodes do.
const LONG_SECS: f64 = 20.0 * 60.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Kept<T> {
    id: String,
    value: T,
}

/// Saved episode playback position with optional total length for progress bars.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct PlaceEntry {
    id: String,
    value: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    length: Option<f64>,
}

/// Each newest first. Kept in memory until `save`, as History is.
#[derive(Debug, Default, Clone, Serialize)]
pub struct Episodes {
    /// By episode, in seconds, with episode length when known.
    places: VecDeque<PlaceEntry>,
    /// By show.
    speeds: VecDeque<Kept<f32>>,
    /// Episode IDs finished or marked listened, newest first.
    #[serde(skip_serializing_if = "VecDeque::is_empty")]
    listened: VecDeque<String>,
    #[serde(skip)]
    revision: u64,
    #[serde(skip)]
    saved: u64,
}

#[derive(Default, Deserialize)]
struct Stored {
    #[serde(default, deserialize_with = "deserialize_each_vec")]
    places: Vec<PlaceEntry>,
    #[serde(default, deserialize_with = "deserialize_each_vec")]
    speeds: Vec<Kept<f32>>,
    #[serde(default, deserialize_with = "deserialize_each_vec")]
    listened: Vec<String>,
}

fn episodes_path() -> PathBuf {
    data_dir().join("episodes.json")
}

/// Puts `id` first with `value`, or drops it for `None`, dropping oldest past `limit`.
fn set<T: PartialEq>(
    list: &mut VecDeque<Kept<T>>,
    id: &str,
    value: Option<T>,
    limit: usize,
) -> bool {
    let at = list.iter().position(|k| k.id == id);
    match (at, value) {
        (None, None) => false,
        (Some(0), Some(value)) => {
            let changed = list[0].value != value;
            list[0].value = value;
            changed
        }
        (at, value) => {
            if let Some(at) = at {
                list.remove(at);
            }
            if let Some(value) = value {
                list.push_front(Kept {
                    id: id.to_owned(),
                    value,
                });
                list.truncate(limit);
            }
            true
        }
    }
}

/// Updates or drops `id` in `places`, keeping newest first within `PLACES_LIMIT`.
fn set_place(list: &mut VecDeque<PlaceEntry>, id: &str, value: Option<(f64, Option<f64>)>) -> bool {
    let at = list.iter().position(|k| k.id == id);
    match (at, value) {
        (None, None) => false,
        // Already first, as each tick of the playing episode hits index 0.
        (Some(0), Some((pos, len))) => {
            let changed = list[0].value != pos || list[0].length != len;
            list[0].value = pos;
            list[0].length = len;
            changed
        }
        (at, value) => {
            if let Some(at) = at {
                list.remove(at);
            }
            if let Some((pos, len)) = value {
                list.push_front(PlaceEntry {
                    id: id.to_owned(),
                    value: pos,
                    length: len,
                });
                list.truncate(PLACES_LIMIT);
            }
            true
        }
    }
}

/// Moves `id` to the front of `listened` or removes it; returns whether anything changed.
fn set_listened_entry(list: &mut VecDeque<String>, id: &str, on: bool) -> bool {
    let at = list.iter().position(|kept| kept == id);
    match (at, on) {
        (None, false) | (Some(0), true) => false,
        (Some(at), false) => {
            list.remove(at);
            true
        }
        (at, true) => {
            if let Some(at) = at {
                list.remove(at);
            }
            list.push_front(id.to_owned());
            list.truncate(LISTENED_LIMIT);
            true
        }
    }
}

impl Episodes {
    /// Reads each entry on its own oldest-first so hand edits bring in no
    /// duplicates, out-of-range speeds, or bad places.
    pub fn load() -> Self {
        let stored: Stored = read_json_within(&episodes_path(), 4 << 20).unwrap_or_default();
        Self::from_stored(stored)
    }

    fn from_stored(stored: Stored) -> Self {
        let mut episodes = Self::default();
        for PlaceEntry { id, value, length } in stored.places.into_iter().rev() {
            if value.is_finite() && value >= START_SECS {
                let len = length.filter(|l| l.is_finite() && *l > 0.0);
                set_place(&mut episodes.places, &id, Some((value, len)));
            }
        }
        for Kept { id, value } in stored.speeds.into_iter().rev() {
            if value.is_finite() {
                let speed = value.clamp(MIN_SPEED, MAX_SPEED);
                set(&mut episodes.speeds, &id, Some(speed), SPEEDS_LIMIT);
            }
        }
        for id in stored.listened.into_iter().rev() {
            if !id.is_empty() {
                set_listened_entry(&mut episodes.listened, &id, true);
            }
        }
        episodes
    }

    /// Whether `track`, `length` seconds long as far as the player knows, keeps its place.
    pub fn keeps(track: &Track, length: f64) -> bool {
        track.is_episode() || length.max(track.seconds()) >= LONG_SECS
    }

    pub fn place(&self, id: &str) -> Option<f64> {
        (self.places.iter()).find(|k| k.id == id).map(|k| k.value)
    }

    #[cfg(test)]
    pub fn length(&self, id: &str) -> Option<f64> {
        (self.places.iter())
            .find(|k| k.id == id)
            .and_then(|k| k.length)
    }

    /// Fraction through episode `id` (`0.0..=1.0`), or `None` without a saved place and length.
    #[cfg(test)]
    pub fn progress(&self, id: &str) -> Option<f32> {
        self.progress_with_duration(id, None)
    }

    /// Like `progress`, falling back to a row's `duration` for legacy entries lacking `length`.
    pub fn progress_with_duration(&self, id: &str, duration: Option<u32>) -> Option<f32> {
        let entry = self.places.iter().find(|k| k.id == id)?;
        let len = entry
            .length
            .or_else(|| duration.filter(|&d| d > 0).map(f64::from))?;
        (len > 0.0).then(|| (entry.value / len).clamp(0.0, 1.0) as f32)
    }

    pub fn is_listened(&self, id: &str) -> bool {
        self.listened.iter().any(|kept| kept == id)
    }

    /// Episode IDs marked listened, newest first.
    #[cfg(test)]
    pub fn listened(&self) -> &VecDeque<String> {
        &self.listened
    }

    /// Marks `id` listened or unlistened, forgetting any saved place either way.
    pub fn set_listened(&mut self, id: &str, on: bool) -> bool {
        let place_changed = set_place(&mut self.places, id, None);
        let mark_changed = set_listened_entry(&mut self.listened, id, on);
        let changed = place_changed || mark_changed;
        self.revision += u64::from(changed);
        changed
    }

    /// Keeps where `id` got to; reaching within `END_SECS` of a known
    /// `length > END_SECS` forgets its place and, for an episode, marks it listened.
    pub fn leave(&mut self, id: &str, position: f64, length: f64, episode: bool) -> bool {
        let ended = length > END_SECS && position >= START_SECS && position > length - END_SECS;
        let marked = if episode && ended && !self.is_listened(id) {
            set_listened_entry(&mut self.listened, id, true)
        } else {
            false
        };
        let kept = (position >= START_SECS && !ended).then(|| {
            let len = (length > 0.0 && length.is_finite()).then_some(length);
            (position, len)
        });
        let place_changed = set_place(&mut self.places, id, kept);
        let changed = place_changed || marked;
        self.revision += u64::from(changed);
        changed
    }

    pub fn speed(&self, show: &str) -> Option<f32> {
        (self.speeds.iter()).find(|k| k.id == show).map(|k| k.value)
    }

    /// `None` leaves the show to Settings' speed. Returns whether it changed.
    pub fn set_speed(&mut self, show: &str, speed: Option<f32>) -> bool {
        let changed = set(&mut self.speeds, show, speed, SPEEDS_LIMIT);
        self.revision += u64::from(changed);
        changed
    }

    /// A copy to save and the revision it holds, if not yet known to be saved.
    pub fn unsaved(&self) -> Option<(Self, u64)> {
        (self.revision != self.saved).then(|| (self.clone(), self.revision))
    }

    /// Records that a copy from `unsaved` was written.
    pub fn saved_up_to(&mut self, revision: u64) {
        self.saved = self.saved.max(revision);
    }

    /// Returns whether it was saved.
    pub fn save(&self, ticket: u64) -> bool {
        EPISODES_SAVES.save(ticket, &episodes_path(), self, "the episodes' places")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_places_only_between_the_start_and_the_end() {
        let mut episodes = Episodes::default();
        episodes.leave("a", 95.0, 600.0, true);
        assert_eq!(episodes.place("a"), Some(95.0));
        assert_eq!(episodes.length("a"), Some(600.0));
        assert!((episodes.progress("a").unwrap() - 95.0 / 600.0).abs() < 1e-6);

        episodes.leave("a", 4.0, 600.0, true);
        assert_eq!(episodes.place("a"), None, "barely begun");
        assert!(!episodes.is_listened("a"));

        episodes.leave("a", 580.0, 600.0, true);
        assert_eq!(episodes.place("a"), None, "all but over");
        assert!(episodes.is_listened("a"), "reaching the end marks listened");

        episodes.leave("a", 580.0, 0.0, true);
        assert_eq!(episodes.place("a"), Some(580.0), "its length unknown");
        assert_eq!(episodes.progress("a"), None);
        assert!(
            episodes.is_listened("a"),
            "replaying keeps the listened mark"
        );

        let revision = episodes.revision;
        assert!(
            !episodes.leave("a", 580.0, 0.0, true),
            "the same place again"
        );
        assert_eq!(episodes.revision, revision);
        assert!(episodes.unsaved().is_some());
        episodes.saved_up_to(revision);
        assert!(episodes.unsaved().is_none());
    }

    #[test]
    fn short_trailer_is_not_marked_listened_on_first_tick() {
        let mut episodes = Episodes::default();
        assert!(!episodes.leave("trailer", 0.5, 20.0, true));
        assert!(!episodes.is_listened("trailer"));
        assert_eq!(episodes.place("trailer"), None);

        assert!(episodes.leave("trailer", 15.0, 20.0, true));
        assert!(!episodes.is_listened("trailer"));
        assert_eq!(episodes.place("trailer"), Some(15.0));

        // Past `length - END_SECS` but still under `START_SECS`.
        assert!(!episodes.leave("short", 6.0, 35.0, true));
        assert!(!episodes.is_listened("short"));

        // A full-length episode near its end still marks listened.
        assert!(episodes.leave("full", 580.0, 600.0, true));
        assert!(episodes.is_listened("full"));
        assert_eq!(episodes.place("full"), None);
    }

    #[test]
    fn long_tracks_keep_their_place_but_are_never_marked_listened() {
        let song = |secs| Track {
            duration: Some(secs),
            ..Default::default()
        };
        assert!(!Episodes::keeps(&song(1199), 0.0));
        assert!(Episodes::keeps(&song(1200), 0.0));
        assert!(Episodes::keeps(&song(0), 1500.0), "the player's length");
        assert!(!Episodes::keeps(&song(0), 0.0));

        let mut places = Episodes::default();
        assert!(places.leave("mix", 900.0, 3600.0, false));
        assert_eq!(places.place("mix"), Some(900.0));
        assert!(places.leave("mix", 3590.0, 3600.0, false));
        assert_eq!(places.place("mix"), None, "all but over");
        assert!(!places.is_listened("mix"), "only episodes are");
    }

    #[test]
    fn set_listened_clears_place_and_tracks_revision() {
        let mut episodes = Episodes::default();
        episodes.leave("ep", 900.0, 1800.0, true);
        assert_eq!(episodes.progress("ep"), Some(0.5));
        assert!(episodes.set_listened("ep", true));
        assert!(episodes.is_listened("ep"));
        assert_eq!(episodes.place("ep"), None, "marking listened clears place");
        assert!(!episodes.set_listened("ep", true), "already listened first");

        episodes.leave("ep", 300.0, 1800.0, true);
        assert!(episodes.set_listened("ep", false));
        assert!(!episodes.is_listened("ep"));
        assert_eq!(episodes.place("ep"), None, "unmarking also resets place");
        assert!(!episodes.set_listened("ep", false));
    }

    #[test]
    fn keeps_the_newest_within_their_limits() {
        let mut episodes = Episodes::default();
        for n in 0..=PLACES_LIMIT {
            episodes.leave(&format!("e{n}"), 60.0, 0.0, true);
        }
        assert_eq!(episodes.place("e0"), None, "the oldest went");
        assert_eq!(episodes.place("e1"), Some(60.0));
        for n in 0..=SPEEDS_LIMIT {
            episodes.set_speed(&format!("PL{n}"), Some(1.2));
        }
        assert_eq!(episodes.speed("PL0"), None);
        assert_eq!(episodes.speed("PL1"), Some(1.2));
        assert!(!episodes.set_speed(&format!("PL{SPEEDS_LIMIT}"), Some(1.2)));
        assert!(episodes.set_speed("PL1", Some(1.2)), "moved first");
        assert!(episodes.set_speed("PL1", None));
        assert_eq!(episodes.speed("PL1"), None, "Settings' again");

        for n in 0..=LISTENED_LIMIT {
            episodes.set_listened(&format!("l{n}"), true);
        }
        assert_eq!(episodes.listened().len(), LISTENED_LIMIT);
        assert!(!episodes.is_listened("l0"), "oldest listened evicted");
        assert!(episodes.is_listened("l1"));
        assert!(episodes.is_listened(&format!("l{LISTENED_LIMIT}")));
    }

    #[test]
    fn reads_back_what_it_saved_and_migrates_legacy_bare_f64_entries() {
        let mut episodes = Episodes::default();
        episodes.leave("old", 30.0, 0.0, true);
        episodes.leave("new", 40.0, 400.0, true);
        episodes.set_speed("PLshow", Some(1.3));
        episodes.set_listened("done", true);
        let json = serde_json::to_value(&episodes).unwrap();
        let read = Episodes::from_stored(serde_json::from_value(json).unwrap());
        assert_eq!(read.places, episodes.places, "newest first still");
        assert_eq!(read.speeds, episodes.speeds);
        assert_eq!(read.listened, episodes.listened);
        assert_eq!(read.progress("new"), Some(0.1));
        assert!(read.unsaved().is_none(), "nothing new to save");

        // Legacy episodes.json without `length` or `listened`.
        let stored = serde_json::from_value(serde_json::json!({
            "places": [{"id": "a", "value": 3.0}, {"id": "b"}, {"id": "c", "value": 70.0}],
            "speeds": [{"id": "PLfast", "value": 9.0}],
        }))
        .unwrap();
        let read = Episodes::from_stored(stored);
        assert_eq!((read.place("a"), read.place("c")), (None, Some(70.0)));
        assert_eq!(read.progress("c"), None);
        assert_eq!(read.progress_with_duration("c", Some(140)), Some(0.5));
        assert!(!read.is_listened("c"));
        assert_eq!(read.speed("PLfast"), Some(MAX_SPEED));
    }
}
