//! Each song's lyrics source and timing, as set by hand in the lyrics panel.

use std::{
    collections::{HashSet, VecDeque},
    path::PathBuf,
};

use serde::{Deserialize, Serialize};

use super::{LYRICS_PICKS_SAVES, data_dir, read_json_within};
use crate::api::lyrics::Source;

/// Five seconds either way, in tenths.
pub const MAX_TENTHS: i8 = 50;
const PICKS_LIMIT: usize = 300;

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pick {
    /// `None` takes the lyrics chosen as they are found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
    /// Tenths of a second the lines move later, earlier below zero, so steps
    /// add up exactly.
    #[serde(default)]
    pub tenths: i8,
    /// Sources reported wrong for the song, skipped by Automatic.
    #[serde(default, skip_serializing_if = "HashSet::is_empty")]
    pub wrong: HashSet<Source>,
}

impl Pick {
    pub fn is_default(&self) -> bool {
        self.source.is_none() && self.tenths == 0 && self.wrong.is_empty()
    }

    pub fn seconds(&self) -> f64 {
        f64::from(self.tenths) / 10.0
    }

    /// As it applies to lyrics from `shown`: timing set for a source that
    /// wasn't found doesn't fit those shown instead.
    pub fn applied_to(&self, shown: impl Into<Option<Source>>) -> Self {
        let shown = shown.into();
        if self.source.is_some_and(|source| Some(source) != shown) {
            Self {
                tenths: 0,
                ..self.clone()
            }
        } else {
            self.clone()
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
            .map(|e| e.pick.clone())
            .unwrap_or_default()
    }

    /// Puts `id` first, its tenths already within `MAX_TENTHS`; picking a
    /// source clears it from `wrong`, and a default pick is dropped.
    pub fn set(&mut self, id: &str, mut pick: Pick) -> bool {
        if let Some(source) = pick.source {
            pick.wrong.remove(&source);
        }
        let at = self.songs.iter().position(|e| e.id == id);
        let unchanged = match at {
            Some(at) => at == 0 && self.songs[0].pick == pick,
            None => pick.is_default(),
        };
        if unchanged {
            return false;
        }
        if let Some(at) = at {
            self.songs.remove(at);
        }
        if !pick.is_default() {
            self.songs.push_front(Entry {
                id: id.to_owned(),
                pick,
            });
            self.songs.truncate(PICKS_LIMIT);
        }
        self.revision += 1;
        true
    }

    /// Marks `source` wrong for `id`, dropping any chosen source and timing.
    pub fn report_wrong(&mut self, id: &str, source: Source) -> bool {
        let mut wrong = self.get(id).wrong;
        wrong.insert(source);
        self.set(
            id,
            Pick {
                source: None,
                tenths: 0,
                wrong,
            },
        )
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
        Pick {
            source,
            tenths,
            wrong: HashSet::new(),
        }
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
        assert_eq!(kugou.applied_to(None).tenths, 0, "local file's own");
        assert_eq!(pick(None, 3).applied_to(Source::LrcRed).tenths, 3);
        assert_eq!(pick(None, 3).applied_to(None).tenths, 3);
    }

    #[test]
    fn wrong_reports_persist_and_clear_when_source_is_picked() {
        let mut picks = LyricsPicks::default();
        assert!(picks.report_wrong("a", Source::YouTube));
        assert!(!picks.get("a").is_default());
        assert_eq!(picks.get("a").wrong, HashSet::from([Source::YouTube]));
        assert!(picks.report_wrong("a", Source::KuGou));
        assert_eq!(
            picks.get("a").wrong,
            HashSet::from([Source::YouTube, Source::KuGou])
        );

        let json = serde_json::to_string(&picks.songs).unwrap();
        let stored: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap();
        let reloaded = LyricsPicks::from_entries(crate::settings::each_read(stored).collect());
        assert_eq!(reloaded.get("a"), picks.get("a"));

        // Picking YouTube by hand takes its wrong report back while keeping KuGou's.
        let mut manual = picks.get("a");
        manual.source = Some(Source::YouTube);
        assert!(picks.set("a", manual));
        assert_eq!(picks.get("a").source, Some(Source::YouTube));
        assert_eq!(picks.get("a").wrong, HashSet::from([Source::KuGou]));

        // Old JSON without `wrong` still loads cleanly.
        let old = r#"[{"id":"old","source":"kugou","tenths":3}]"#;
        let stored: Vec<serde_json::Value> = serde_json::from_str(old).unwrap();
        let loaded = LyricsPicks::from_entries(crate::settings::each_read(stored).collect());
        assert_eq!(loaded.get("old"), pick(Some(Source::KuGou), 3));
    }
}
