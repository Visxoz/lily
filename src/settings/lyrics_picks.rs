//! Each song's lyrics source and timing, as set by hand in the lyrics panel.

use std::{collections::VecDeque, path::PathBuf};

use serde::{Deserialize, Serialize};

use super::{LYRICS_PICKS_SAVES, data_dir, read_json_within};
use crate::api::lyrics::Source;

/// Five seconds either way, in tenths.
pub const MAX_TENTHS: i8 = 50;
const PICKS_LIMIT: usize = 300;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pick {
    /// `None` takes the lyrics chosen as they are found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
    /// Tenths of a second the lines move later, earlier below zero, so steps
    /// add up exactly.
    #[serde(default)]
    pub tenths: i8,
}

impl Pick {
    pub fn seconds(self) -> f64 {
        f64::from(self.tenths) / 10.0
    }

    /// As it applies to lyrics from `shown`: timing set for a source that
    /// wasn't found doesn't fit those shown instead.
    pub fn applied_to(self, shown: Source) -> Self {
        if self.source.is_some_and(|source| source != shown) {
            Self { tenths: 0, ..self }
        } else {
            self
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    id: String,
    #[serde(flatten)]
    pick: Pick,
}

/// The songs' picks, the most recently set first. Kept in memory until
/// `save`, as History is.
#[derive(Debug, Default)]
pub struct LyricsPicks {
    songs: VecDeque<Entry>,
    revision: u64,
    saved: u64,
}

fn picks_path() -> PathBuf {
    data_dir().join("lyrics-picks.json")
}

impl LyricsPicks {
    /// Each entry read on its own and set again oldest first, so a hand edit
    /// brings in no repeats, offsets out of range or more than the limit.
    pub fn load() -> Self {
        let stored: Vec<serde_json::Value> =
            read_json_within(&picks_path(), 1 << 20).unwrap_or_default();
        Self::from_entries(super::each_read(stored).collect())
    }

    fn from_entries(entries: Vec<Entry>) -> Self {
        let mut picks = Self::default();
        for Entry { id, pick } in entries.into_iter().rev() {
            let tenths = pick.tenths.clamp(-MAX_TENTHS, MAX_TENTHS);
            picks.set(&id, Pick { tenths, ..pick });
        }
        picks.saved = picks.revision;
        picks
    }

    pub fn get(&self, id: &str) -> Pick {
        (self.songs.iter())
            .find(|e| e.id == id)
            .map(|e| e.pick)
            .unwrap_or_default()
    }

    /// Puts `id` first, its tenths already within `MAX_TENTHS`; one back to
    /// as found and on time is dropped. Returns whether anything changed.
    pub fn set(&mut self, id: &str, pick: Pick) -> bool {
        let at = self.songs.iter().position(|e| e.id == id);
        let unchanged = match at {
            Some(at) => at == 0 && self.songs[0].pick == pick,
            None => pick == Pick::default(),
        };
        if unchanged {
            return false;
        }
        if let Some(at) = at {
            self.songs.remove(at);
        }
        if pick != Pick::default() {
            self.songs.push_front(Entry {
                id: id.to_owned(),
                pick,
            });
            self.songs.truncate(PICKS_LIMIT);
        }
        self.revision += 1;
        true
    }

    /// A copy to save and the revision it holds, if not yet known to be saved.
    pub fn unsaved(&self) -> Option<(Self, u64)> {
        (self.revision != self.saved).then(|| {
            let copy = Self {
                songs: self.songs.clone(),
                ..Self::default()
            };
            (copy, self.revision)
        })
    }

    /// Records that a copy from `unsaved` was written.
    pub fn saved_up_to(&mut self, revision: u64) {
        self.saved = self.saved.max(revision);
    }

    /// Returns whether it was saved.
    pub fn save(&self, ticket: u64) -> bool {
        LYRICS_PICKS_SAVES.save(ticket, &picks_path(), &self.songs, "the lyrics picks")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pick(source: Option<Source>, tenths: i8) -> Pick {
        Pick { source, tenths }
    }

    #[test]
    fn keeps_the_latest_picks_set_within_range() {
        let mut picks = LyricsPicks::default();
        assert!(picks.set("a", pick(Some(Source::KuGou), 3)));
        assert!(picks.set("b", pick(None, -5)));
        assert!(!picks.set("b", pick(None, -5)), "the same again");
        assert!(picks.set("a", pick(Some(Source::KuGou), 3)), "moved first");
        assert_eq!(picks.get("b"), pick(None, -5));
        assert_eq!(picks.get("c"), Pick::default());
        assert!(!picks.set("c", Pick::default()));
        picks.set("a", Pick::default());
        assert_eq!(picks.songs.len(), 1, "as found and on time is dropped");
        for i in 0..PICKS_LIMIT {
            picks.set(&i.to_string(), pick(None, 1));
        }
        assert_eq!(picks.songs.len(), PICKS_LIMIT);
        assert_eq!(picks.get("b"), Pick::default(), "the oldest went");

        let read = |json: &str| {
            let stored: Vec<serde_json::Value> = serde_json::from_str(json).unwrap();
            LyricsPicks::from_entries(crate::settings::each_read(stored).collect())
        };
        let saved = serde_json::to_string(&picks.songs).unwrap();
        assert_eq!(read(&saved).songs.len(), PICKS_LIMIT);
        let edited = read(
            r#"[{"id":"x","tenths":2},{"id":"y","source":"lrcred"},{"id":"x","tenths":9},{"id":"z","source":"newsite"},{"id":"w","tenths":-80}]"#,
        );
        assert_eq!(edited.get("x"), pick(None, 2), "the newer of a repeat");
        assert_eq!(edited.get("w"), pick(None, -MAX_TENTHS), "clamped");
        assert_eq!(edited.get("y"), pick(Some(Source::LrcRed), 0));
        assert_eq!(edited.get("z"), Pick::default(), "one that won't read");
        assert!(edited.unsaved().is_none(), "as saved");
        let (_, revision) = picks.unsaved().unwrap();
        picks.saved_up_to(revision);
        picks.set("b", Pick::default());
        assert!(picks.unsaved().is_none(), "nothing changed");
    }

    #[test]
    fn timing_applies_only_to_the_source_it_was_set_for() {
        let kugou = pick(Some(Source::KuGou), 3);
        assert_eq!(kugou.applied_to(Source::KuGou), kugou);
        assert_eq!(kugou.applied_to(Source::YouTube).tenths, 0, "not found");
        assert_eq!(pick(None, 3).applied_to(Source::LrcRed).tenths, 3);
    }
}
