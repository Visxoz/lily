//! Where podcast episodes were left, and each show's own speed.

use std::{collections::VecDeque, path::PathBuf};

use serde::{Deserialize, Serialize};

use super::{EPISODES_SAVES, data_dir, each_read, read_json_within};
use crate::audio::{MAX_SPEED, MIN_SPEED};

const PLACES_LIMIT: usize = 200;
const SPEEDS_LIMIT: usize = 100;
/// Left nearer the start than this, or nearer the end than `END_SECS`, an
/// episode starts over.
const START_SECS: f64 = 10.0;
const END_SECS: f64 = 30.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Kept<T> {
    id: String,
    value: T,
}

/// Each newest first. Kept in memory until `save`, as History is.
#[derive(Debug, Default, Clone, Serialize)]
pub struct Episodes {
    /// By episode, in seconds.
    places: VecDeque<Kept<f64>>,
    /// By show.
    speeds: VecDeque<Kept<f32>>,
    #[serde(skip)]
    revision: u64,
    #[serde(skip)]
    saved: u64,
}

#[derive(Default, Deserialize)]
struct Stored {
    #[serde(default)]
    places: Vec<serde_json::Value>,
    #[serde(default)]
    speeds: Vec<serde_json::Value>,
}

fn episodes_path() -> PathBuf {
    data_dir().join("episodes.json")
}

/// Puts `id` first with `value`, or drops it for `None`, the oldest going
/// past `limit`. Returns whether anything changed.
fn set<T: PartialEq>(
    list: &mut VecDeque<Kept<T>>,
    id: &str,
    value: Option<T>,
    limit: usize,
) -> bool {
    let at = list.iter().position(|k| k.id == id);
    match (at, value) {
        (None, None) => false,
        // Already first, as each tick of the episode playing finds it.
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

impl Episodes {
    /// Each entry read on its own and set again oldest first, so a hand edit
    /// brings in no repeats, places too near the start or speeds out of range.
    pub fn load() -> Self {
        let stored: Stored = read_json_within(&episodes_path(), 1 << 20).unwrap_or_default();
        Self::from_stored(stored)
    }

    fn from_stored(stored: Stored) -> Self {
        let mut episodes = Self::default();
        let places: Vec<Kept<f64>> = each_read(stored.places).collect();
        for Kept { id, value } in places.into_iter().rev() {
            if value.is_finite() && value >= START_SECS {
                set(&mut episodes.places, &id, Some(value), PLACES_LIMIT);
            }
        }
        let speeds: Vec<Kept<f32>> = each_read(stored.speeds).collect();
        for Kept { id, value } in speeds.into_iter().rev() {
            if value.is_finite() {
                let speed = value.clamp(MIN_SPEED, MAX_SPEED);
                set(&mut episodes.speeds, &id, Some(speed), SPEEDS_LIMIT);
            }
        }
        episodes
    }

    pub fn place(&self, id: &str) -> Option<f64> {
        (self.places.iter()).find(|k| k.id == id).map(|k| k.value)
    }

    /// Keeps where episode `id` got to; one barely begun or all but over,
    /// of a `length` known above 0, is forgotten. Returns whether it changed.
    pub fn leave(&mut self, id: &str, position: f64, length: f64) -> bool {
        let ended = length > 0.0 && position > length - END_SECS;
        let place = (position >= START_SECS && !ended).then_some(position);
        let changed = set(&mut self.places, id, place, PLACES_LIMIT);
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
        episodes.leave("a", 95.0, 600.0);
        assert_eq!(episodes.place("a"), Some(95.0));
        episodes.leave("a", 4.0, 600.0);
        assert_eq!(episodes.place("a"), None, "barely begun");
        episodes.leave("a", 580.0, 600.0);
        assert_eq!(episodes.place("a"), None, "all but over");
        episodes.leave("a", 580.0, 0.0);
        assert_eq!(episodes.place("a"), Some(580.0), "its length unknown");
        let revision = episodes.revision;
        assert!(!episodes.leave("a", 580.0, 0.0), "the same place again");
        assert_eq!(episodes.revision, revision);
        assert!(episodes.unsaved().is_some());
        episodes.saved_up_to(revision);
        assert!(episodes.unsaved().is_none());
    }

    #[test]
    fn keeps_the_newest_within_their_limits() {
        let mut episodes = Episodes::default();
        for n in 0..=PLACES_LIMIT {
            episodes.leave(&format!("e{n}"), 60.0, 0.0);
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
    }

    #[test]
    fn reads_back_what_it_saved_and_drops_what_wont_read() {
        let mut episodes = Episodes::default();
        episodes.leave("old", 30.0, 0.0);
        episodes.leave("new", 40.0, 0.0);
        episodes.set_speed("PLshow", Some(1.3));
        let json = serde_json::to_value(&episodes).unwrap();
        let read = Episodes::from_stored(serde_json::from_value(json).unwrap());
        assert_eq!(read.places, episodes.places, "newest first still");
        assert_eq!(read.speeds, episodes.speeds);
        assert!(read.unsaved().is_none(), "nothing new to save");

        let stored = serde_json::from_value(serde_json::json!({
            "places": [{"id": "a", "value": 3.0}, {"id": "b"}, {"id": "c", "value": 70.0}],
            "speeds": [{"id": "PLfast", "value": 9.0}],
        }))
        .unwrap();
        let read = Episodes::from_stored(stored);
        assert_eq!((read.place("a"), read.place("c")), (None, Some(70.0)));
        assert_eq!(read.speed("PLfast"), Some(MAX_SPEED));
    }
}
