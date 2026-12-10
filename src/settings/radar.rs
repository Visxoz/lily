//! Release Radar: releases dated by track publish times (or when first seen),
//! rotating through up to 100 followed and top artists at 30 a day.

use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
    path::PathBuf,
};

use serde::{Deserialize, Serialize};

use super::{data_dir, read_json_within, save_json};
use crate::api::{Card, CardLayout, Header, Page, Section, Track};

const DAY: u64 = 24 * 60 * 60;
const ARTISTS_PER_DAY: usize = 30;
const KEPT_FOR: u64 = 60 * DAY;
const KNOWN_PER_ARTIST: usize = 50;
const ARTISTS_KEPT: usize = 100;
/// Far past what the limits above let it grow to.
const MOST_BYTES: u64 = 4 << 20;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Radar {
    /// Newest first.
    releases: Vec<Release>,
    /// When each artist's page was last read, or failed, in Unix seconds.
    checked: HashMap<String, u64>,
    /// Release IDs each artist's page showed, newest first.
    known: HashMap<String, Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Release {
    card: Card,
    /// Unix seconds when published; legacy files stored `seen` and migrate cleanly.
    #[serde(alias = "seen")]
    published: u64,
}

fn path() -> PathBuf {
    data_dir().join("release-radar.json")
}

pub fn remove_radar() {
    let _ = std::fs::remove_file(path());
}

/// Within the last day; not a time ahead of `now`, as the clock may have
/// been set back.
fn recent(at: u64, now: u64) -> bool {
    now.checked_sub(at).is_some_and(|age| age < DAY)
}

impl Radar {
    /// As last saved, trimmed, as it shows before any read.
    pub fn load(now: u64) -> Self {
        let mut radar: Self = read_json_within(&path(), MOST_BYTES).unwrap_or_default();
        radar.trim(now);
        radar
    }

    pub fn save(&self) {
        save_json(&path(), self, "the release radar");
    }

    /// True when `published` is older than the 60-day release window relative to `now`.
    pub fn is_before_window(published: u64, now: u64) -> bool {
        now.saturating_sub(published) > KEPT_FOR
    }

    /// Subscriptions, then Replay top artists, then most-heard history artists, capped at 100.
    pub fn artists<'a>(
        subscribed: impl Iterator<Item = &'a str>,
        replay_top: impl Iterator<Item = &'a str>,
        heard: impl Iterator<Item = &'a Track>,
    ) -> Vec<String> {
        let mut plays: HashMap<&str, (usize, usize)> = HashMap::new();
        // A video's artist may be its uploader and an episode's is its show.
        let ids = heard
            .filter(|t| !t.video && !t.is_episode())
            .filter_map(Track::first_artist_id);
        for (i, id) in ids.enumerate() {
            plays.entry(id).or_insert((0, i)).0 += 1;
        }
        let mut ranked: Vec<_> = plays.into_iter().collect();
        ranked.sort_unstable_by_key(|&(_, (n, first))| (Reverse(n), first));
        let mut listed = HashSet::new();
        subscribed
            .chain(replay_top)
            .chain(ranked.into_iter().map(|(id, _)| id))
            .filter(|id| !id.is_empty() && listed.insert(*id))
            .take(ARTISTS_KEPT)
            .map(str::to_owned)
            .collect()
    }

    /// How many artist reads remain in the rolling 24-hour budget.
    pub fn reads_left(&self, now: u64) -> usize {
        let read = self.checked.values().filter(|&&at| recent(at, now)).count();
        ARTISTS_PER_DAY.saturating_sub(read)
    }

    /// Unread for a day, ordered never-read first then longest-ago so reads rotate through all 100.
    pub fn due(&self, artists: &[String], now: u64) -> Vec<String> {
        let mut pending: Vec<(Option<u64>, usize, &String)> = artists
            .iter()
            .enumerate()
            .filter(|(_, a)| !self.checked.get(*a).is_some_and(|&at| recent(at, now)))
            .map(|(i, a)| (self.checked.get(a).copied(), i, a))
            .collect();
        pending.sort_unstable_by_key(|&(at, i, _)| (at, i));
        pending
            .into_iter()
            .take(self.reads_left(now))
            .map(|(_, _, a)| a.clone())
            .collect()
    }

    /// True if we haven't recorded any release list for `artist` yet.
    pub fn is_first_read(&self, artist: &str) -> bool {
        !self.known.contains_key(artist)
    }

    /// New cards on `artist`'s page from within the window's years, worth fetching dates for.
    pub fn unseen(&self, cards: &[Card], artist: &str, now: u64) -> Vec<Card> {
        let seen = self.known.get(artist);
        let window_start = now.saturating_sub(KEPT_FOR);
        let from_year = time::OffsetDateTime::from_unix_timestamp(
            i64::try_from(window_start).unwrap_or(i64::MAX),
        )
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH)
        .year();
        let mut taken: HashSet<&str> = self.releases.iter().map(|r| r.card.id.as_str()).collect();
        cards
            .iter()
            .filter(|card| {
                !seen.is_some_and(|s| s.contains(&card.id))
                    && taken.insert(&card.id)
                    // One without a year may be upcoming.
                    && card.year().map_or(seen.is_some(), |year| year >= from_year)
            })
            .cloned()
            .collect()
    }

    /// `None` for a failed read. A first read keeps releases dated within 60 days;
    /// later reads keep anything new to the page, falling back to `now` if undated/older.
    pub fn note(
        &mut self,
        artist: &str,
        cards: Option<Vec<Card>>,
        published: &HashMap<String, u64>,
        now: u64,
    ) {
        self.checked.insert(artist.to_owned(), now);
        // Some channels give empty pages, so the first read waits.
        let Some(cards) = cards.filter(|c| !c.is_empty()) else {
            return;
        };
        let first_read = self.is_first_read(artist);
        let fresh: Vec<Release> = self
            .unseen(&cards, artist, now)
            .into_iter()
            .filter_map(|card| {
                if let Some(&date) = published.get(&card.id)
                    && !Self::is_before_window(date, now)
                {
                    // One uploaded ahead of its release counts from now.
                    return Some(Release {
                        card,
                        published: date.min(now),
                    });
                }
                (!first_read).then_some(Release {
                    card,
                    published: now,
                })
            })
            .collect();
        if !fresh.is_empty() {
            self.releases.splice(0..0, fresh);
            self.releases.sort_by_key(|r| Reverse(r.published));
        }
        let seen = self.known.remove(artist);
        let ids: Vec<String> = cards.into_iter().map(|c| c.id).collect();
        let older = seen.into_iter().flatten().filter(|id| !ids.contains(id));
        let known = ids.iter().cloned().chain(older).take(KNOWN_PER_ARTIST);
        self.known.insert(artist.to_owned(), known.collect());
    }

    /// Drops releases older than 60 days from `published` (or ahead of `now`) and trims artists.
    pub fn trim(&mut self, now: u64) {
        self.releases.retain(|r| {
            now.checked_sub(r.published)
                .is_some_and(|age| age <= KEPT_FOR)
        });
        if self.checked.len() > ARTISTS_KEPT {
            let mut by_time: Vec<_> = self.checked.iter().map(|(id, &at)| (at, id)).collect();
            by_time.sort_unstable_by_key(|&(at, _)| Reverse(at));
            let kept: HashSet<String> = (by_time.into_iter())
                .take(ARTISTS_KEPT)
                .map(|(_, id)| id.clone())
                .collect();
            self.checked.retain(|id, _| kept.contains(id));
        }
        let checked = &self.checked;
        self.known.retain(|id, _| checked.contains_key(id));
    }

    /// Release cards newest first, also used by Explore's "Your artists" shelf.
    pub fn releases_cards(&self) -> Vec<Card> {
        self.releases.iter().map(|r| r.card.clone()).collect()
    }

    /// The releases as a grid, or `None` without any.
    pub fn page(&self) -> Option<Page> {
        (!self.releases.is_empty()).then(|| Page {
            header: Some(Header {
                label: crate::i18n::tr!("New releases").to_owned(),
                title: crate::i18n::tr!("Release Radar").to_owned(),
                ..Default::default()
            }),
            sections: vec![Section::Cards {
                title: String::new(),
                cards: self.releases_cards(),
                layout: CardLayout::Grid,
            }],
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{ArtistRef, CardKind, Episode};

    /// Noon 15 June 2026 UTC.
    const START: u64 = 1_781_524_800;

    fn release(id: &str, year: Option<u32>) -> Card {
        let mut card = Card::bare(CardKind::Album, id, id);
        card.subtitle = match year {
            Some(year) => format!("Single \u{2022} Artist \u{2022} {year}"),
            None => "Single \u{2022} Artist".to_owned(),
        };
        card
    }

    fn days(n: f64) -> u64 {
        (START as f64 + n * DAY as f64) as u64
    }

    fn ids(radar: &Radar) -> Vec<&str> {
        radar.releases.iter().map(|r| r.card.id.as_str()).collect()
    }

    #[test]
    fn first_read_keeps_recent_publish_dates_and_later_reads_keep_new() {
        let mut radar = Radar::default();
        let first = vec![
            release("a", Some(2026)),
            release("old", Some(2026)),
            release("undated", Some(2026)),
            release("b", Some(2025)),
            release("soon", None),
        ];
        let unseen: Vec<String> = radar
            .unseen(&first, "UC1", START)
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert_eq!(unseen, ["a", "old", "undated"]);

        let dates = HashMap::from([("a".into(), days(-3.0)), ("old".into(), days(-90.0))]);
        radar.note("UC1", Some(first.clone()), &dates, START);
        assert_eq!(ids(&radar), ["a"], "old or undated dropped on first read");

        let mut later = vec![
            release("c", Some(2026)),
            release("d", None),
            release("single", Some(2026)),
            release("2019", Some(2019)),
        ];
        later.extend(first);
        let later_dates = HashMap::from([("c".into(), days(0.5)), ("single".into(), days(-200.0))]);
        radar.note("UC1", Some(later), &later_dates, days(1.0));
        assert_eq!(ids(&radar)[2..], ["c", "a"]);
        assert_eq!(
            ids(&radar)[..2].iter().copied().collect::<HashSet<_>>(),
            HashSet::from(["d", "single"]),
            "later reads fall back to now when undated or older"
        );
        assert_eq!(radar.releases[0].published, days(1.0));
        assert_eq!(radar.releases[2].published, days(0.5));

        radar.note(
            "UC2",
            Some(vec![release("c", Some(2026))]),
            &HashMap::new(),
            days(1.0),
        );
        assert_eq!(ids(&radar).len(), 4, "a release by two artists shows once");
        let known = &radar.known["UC1"];
        assert_eq!(&known[..2], ["c", "d"]);
        assert!(known.contains(&"b".to_owned()), "seen ones stay noted");
    }

    #[test]
    fn first_read_in_january_dates_last_years_within_sixty_days() {
        let mut radar = Radar::default();
        let january = 1_768_046_400; // 10 Jan 2026 UTC
        let cards = vec![release("last", Some(2025)), release("older", Some(2024))];
        let unseen: Vec<String> = radar
            .unseen(&cards, "UC1", january)
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert_eq!(unseen, ["last"]);
        let dates = HashMap::from([("last".into(), january - 20 * DAY)]);
        radar.note("UC1", Some(cards), &dates, january);
        assert_eq!(ids(&radar), ["last"]);
    }

    #[test]
    fn failed_or_empty_read_counts_toward_budget_and_seeds_nothing() {
        let mut radar = Radar::default();
        radar.note("UC1", None, &HashMap::new(), START);
        radar.note("UC2", Some(Vec::new()), &HashMap::new(), START);
        let both = ["UC1".to_owned(), "UC2".to_owned()];
        assert!(radar.known.is_empty() && radar.due(&both, days(0.5)).is_empty());
        assert_eq!(radar.due(&both[..1], days(1.0)), ["UC1"]);
        radar.note(
            "UC2",
            Some(vec![release("a", Some(2026))]),
            &HashMap::new(),
            days(1.0),
        );
        assert!(radar.releases.is_empty(), "still the first read");
    }

    #[test]
    fn rotates_through_hundred_artists_at_thirty_a_day() {
        let mut radar = Radar::default();
        for n in 0..29 {
            radar.note(&format!("UC{n}"), None, &HashMap::new(), days(0.5));
        }
        let asked = ["UC0", "UCa", "UCb"].map(str::to_owned);
        assert_eq!(radar.due(&asked, days(1.0)), ["UCa"], "one read left");
        assert_eq!(
            radar.due(&["UC0".into(), "UCa".into()], days(1.6)),
            ["UCa", "UC0"],
            "never read goes before older read"
        );
        radar.note("UCz", None, &HashMap::new(), days(1.6));
        assert_eq!(
            radar.due(&["UCz".into(), "UC0".into(), "UC2".into()], days(2.7)),
            ["UC0", "UC2", "UCz"],
            "longest ago checked first"
        );
        radar.note("UCa", None, &HashMap::new(), days(0.5));
        assert_eq!(radar.reads_left(days(1.0)), 0);
    }

    #[test]
    fn clock_set_back_neither_stalls_reads_nor_keeps_future_releases() {
        let mut radar = Radar::default();
        let dates = HashMap::from([("a".into(), days(2.0))]);
        radar.note(
            "UC1",
            Some(vec![release("a", Some(2026))]),
            &dates,
            days(2.0),
        );
        let asked = ["UC1", "UC2"].map(str::to_owned);
        assert_eq!(radar.due(&asked, START), ["UC2", "UC1"]);
        radar.trim(START);
        assert!(radar.releases.is_empty());
    }

    #[test]
    fn keeps_releases_sixty_days_from_published_and_migrates_legacy_seen() {
        let mut radar = Radar::default();
        let dates = HashMap::from([("a".into(), days(-10.0))]);
        radar.note("UC1", Some(vec![release("a", Some(2026))]), &dates, START);
        radar.trim(days(50.0));
        assert_eq!(ids(&radar), ["a"]);
        radar.trim(days(51.0));
        assert!(radar.releases.is_empty());

        // Ahead-of-release upload clamps to now.
        let future = HashMap::from([("soon".into(), days(3.0))]);
        radar.note(
            "UC2",
            Some(vec![release("soon", Some(2026))]),
            &future,
            START,
        );
        assert_eq!(radar.releases[0].published, START);
        assert!(Radar::is_before_window(days(-61.0), START));
        assert!(!Radar::is_before_window(days(-59.0), START));

        // Legacy JSON using `seen` deserialises into `published` seamlessly.
        let legacy = serde_json::json!({
            "releases": [{"card": release("legacy", Some(2026)), "seen": START}],
            "checked": {},
            "known": {}
        });
        let migrated: Radar = serde_json::from_value(legacy).unwrap();
        assert_eq!(ids(&migrated), ["legacy"]);
        assert_eq!(migrated.releases[0].published, START);
        assert_eq!(migrated.releases_cards()[0].id, "legacy");
    }

    #[test]
    fn artists_pool_combines_subscribed_replay_and_history_up_to_hundred() {
        let song = |id: &str, artist: &str, video: bool, episode: bool| Track {
            id: id.into(),
            artists: vec![ArtistRef {
                id: Some(artist.into()),
                name: artist.into(),
            }],
            video,
            episode: episode.then(|| Box::new(Episode::default())),
            ..Default::default()
        };
        let heard = [
            song("1", "UCc", false, false),
            song("2", "UCb", false, false),
            song("3", "UCb", false, false),
            song("4", "UCsub", false, false),
            song("5", "UCv", true, false),
            song("6", "UCep", false, true),
        ];
        let followed = Radar::artists(
            ["UCsub"].into_iter(),
            ["UCreplay", "UCsub"].into_iter(),
            heard.iter(),
        );
        assert_eq!(followed, ["UCsub", "UCreplay", "UCb", "UCc"]);

        let many: Vec<String> = (0..150).map(|i| format!("UC{i}")).collect();
        let capped = Radar::artists(
            many.iter().map(String::as_str),
            std::iter::empty(),
            std::iter::empty(),
        );
        assert_eq!(capped.len(), ARTISTS_KEPT);
    }

    #[test]
    fn shows_nothing_until_a_release_is_found() {
        let mut radar = Radar::default();
        assert!(radar.page().is_none());
        let dates = HashMap::from([("a".into(), START)]);
        radar.note("UC1", Some(vec![release("a", Some(2026))]), &dates, START);
        let page = radar.page().unwrap();
        assert_eq!(page.sections[0].cards()[0].id, "a");
        assert_eq!(radar.releases_cards()[0].id, "a");
    }
}
