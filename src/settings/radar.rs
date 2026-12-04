//! Release Radar: releases by when first seen, as YouTube gives years alone,
//! from the artists the account follows and plays most, each page read
//! daily at most. It belongs to the account signed in.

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
    seen: u64,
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

    /// Subscriptions first, then the artists of the most songs heard, as
    /// history holds each song once; ties go to the latest played.
    pub fn artists<'a>(
        subscribed: impl Iterator<Item = &'a str>,
        heard: impl Iterator<Item = &'a Track>,
    ) -> Vec<String> {
        let mut plays: HashMap<&str, (usize, usize)> = HashMap::new();
        // A video's artist may be its uploader's channel.
        let ids = heard
            .filter(|t| !t.video)
            .filter_map(Track::first_artist_id);
        for (i, id) in ids.enumerate() {
            plays.entry(id).or_insert((0, i)).0 += 1;
        }
        let mut ranked: Vec<_> = plays.into_iter().collect();
        ranked.sort_unstable_by_key(|&(_, (n, first))| (Reverse(n), first));
        let mut listed = HashSet::new();
        subscribed
            .chain(ranked.into_iter().map(|(id, _)| id))
            .filter(|id| listed.insert(*id))
            .take(ARTISTS_PER_DAY)
            .map(str::to_owned)
            .collect()
    }

    /// Those unread for a day, within the day's reads left.
    pub fn due(&self, artists: &[String], now: u64) -> Vec<String> {
        let read = self.checked.values().filter(|&&at| recent(at, now)).count();
        (artists.iter())
            .filter(|a| !self.checked.get(*a).is_some_and(|&at| recent(at, now)))
            .take(ARTISTS_PER_DAY.saturating_sub(read))
            .cloned()
            .collect()
    }

    /// `None` for a failed read. A first read keeps this year's releases (and
    /// last year's in January), later ones anything new from last year on.
    pub fn note(&mut self, artist: &str, cards: Option<Vec<Card>>, now: u64) {
        self.checked.insert(artist.to_owned(), now);
        // Some channels give empty pages, so the first read waits.
        let Some(cards) = cards.filter(|c| !c.is_empty()) else {
            return;
        };
        let date = time::OffsetDateTime::from_unix_timestamp(now.try_into().unwrap_or(i64::MAX))
            .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
        let this_year = date.year();
        let seen = self.known.remove(artist);
        let from = match (&seen, date.month()) {
            (Some(_), _) => this_year - 1,
            (None, time::Month::January) => this_year - 1,
            (None, _) => this_year,
        };
        let mut taken: HashSet<&str> = self.releases.iter().map(|r| r.card.id.as_str()).collect();
        let fresh: Vec<Release> = (cards.iter())
            .filter(|card| {
                !seen.as_ref().is_some_and(|s| s.contains(&card.id))
                    && taken.insert(&card.id)
                    // One without a year may be upcoming.
                    && card.year().map_or(seen.is_some(), |year| year >= from)
            })
            .map(|card| Release {
                card: card.clone(),
                seen: now,
            })
            .collect();
        self.releases.splice(0..0, fresh);
        let ids: Vec<String> = cards.into_iter().map(|c| c.id).collect();
        let older = seen.into_iter().flatten().filter(|id| !ids.contains(id));
        let known = ids.iter().cloned().chain(older).take(KNOWN_PER_ARTIST);
        self.known.insert(artist.to_owned(), known.collect());
    }

    /// Drops releases past 60 days (or ahead of `now`) and the artists read
    /// longest ago.
    pub fn trim(&mut self, now: u64) {
        (self.releases).retain(|r| now.checked_sub(r.seen).is_some_and(|age| age <= KEPT_FOR));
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
                cards: self.releases.iter().map(|r| r.card.clone()).collect(),
                layout: CardLayout::Grid,
            }],
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{ArtistRef, CardKind};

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
        START + (n * DAY as f64) as u64
    }

    fn ids(radar: &Radar) -> Vec<&str> {
        radar.releases.iter().map(|r| r.card.id.as_str()).collect()
    }

    #[test]
    fn a_first_read_shows_this_years_and_later_ones_what_is_new() {
        let mut radar = Radar::default();
        let first = vec![release("a", Some(2026)), release("b", Some(2025))];
        radar.note("UC1", Some(first), START);
        assert_eq!(ids(&radar), ["a"], "last year's is taken as seen");
        let next = vec![
            release("c", Some(2026)),
            release("d", None),
            release("old", Some(2019)),
            release("a", Some(2026)),
            release("b", Some(2025)),
        ];
        radar.note("UC1", Some(next), days(1.0));
        assert_eq!(
            ids(&radar),
            ["c", "d", "a"],
            "newest first; one without a year may be upcoming; an old one isn't new"
        );
        assert_eq!(radar.releases[0].seen, days(1.0));
        radar.note("UC2", Some(vec![release("c", Some(2026))]), days(1.0));
        assert_eq!(ids(&radar), ["c", "d", "a"], "a release by two shows once");
        let known = &radar.known["UC1"];
        assert_eq!(&known[..2], ["c", "d"]);
        assert!(known.contains(&"b".to_owned()), "seen ones stay noted");
    }

    #[test]
    fn a_first_read_in_january_keeps_last_years_too() {
        let mut radar = Radar::default();
        let cards = vec![release("last", Some(2025)), release("older", Some(2024))];
        radar.note("UC1", Some(cards), 1_768_046_400);
        assert_eq!(ids(&radar), ["last"]);
    }

    #[test]
    fn a_failed_or_empty_read_counts_as_the_days_and_seeds_nothing() {
        let mut radar = Radar::default();
        radar.note("UC1", None, START);
        radar.note("UC2", Some(Vec::new()), START);
        let both = ["UC1".to_owned(), "UC2".to_owned()];
        assert!(radar.known.is_empty() && radar.due(&both, days(0.5)).is_empty());
        assert_eq!(radar.due(&both[..1], days(1.0)), ["UC1"]);
        radar.note("UC2", Some(vec![release("a", Some(2025))]), days(1.0));
        assert!(radar.releases.is_empty(), "still the first read");
    }

    #[test]
    fn reads_thirty_artists_a_day_at_most() {
        let mut radar = Radar::default();
        for n in 0..29 {
            radar.note(&format!("UC{n}"), None, days(0.5));
        }
        let asked = ["UC0", "UCa", "UCb"].map(str::to_owned);
        assert_eq!(radar.due(&asked, days(1.0)), ["UCa"], "one read left");
        assert_eq!(radar.due(&asked[..2], days(1.6)), ["UC0", "UCa"]);
    }

    #[test]
    fn a_clock_set_back_neither_stalls_reads_nor_keeps_releases() {
        let mut radar = Radar::default();
        radar.note("UC1", Some(vec![release("a", Some(2026))]), days(2.0));
        let asked = ["UC1", "UC2"].map(str::to_owned);
        assert_eq!(radar.due(&asked, START), asked);
        radar.trim(START);
        assert!(radar.releases.is_empty());
    }

    #[test]
    fn keeps_releases_sixty_days_and_a_hundred_artists() {
        let mut radar = Radar::default();
        radar.note("UC1", Some(vec![release("a", Some(2026))]), START);
        radar.trim(days(60.0));
        assert_eq!(ids(&radar), ["a"]);
        radar.trim(days(61.0));
        assert!(radar.releases.is_empty());
        for n in 1..=ARTISTS_KEPT {
            radar.note(&format!("UC{n}"), Some(Vec::new()), days(62.0));
        }
        radar.note("UCnew", Some(vec![release("x", Some(2026))]), days(63.0));
        radar.trim(days(63.0));
        assert_eq!(radar.checked.len(), ARTISTS_KEPT);
        assert!(radar.checked.contains_key("UCnew") && radar.known.contains_key("UCnew"));
        assert!(radar.known.keys().all(|id| radar.checked.contains_key(id)));
    }

    #[test]
    fn follows_subscriptions_then_the_artists_most_heard() {
        let song = |id: &str, artist: &str, video: bool| Track {
            id: id.into(),
            artists: vec![ArtistRef {
                id: Some(artist.into()),
                name: artist.into(),
            }],
            video,
            ..Default::default()
        };
        let heard = [
            song("1", "UCc", false),
            song("2", "UCb", false),
            song("3", "UCb", false),
            song("4", "UCsub", false),
            song("5", "UCv", true),
            Track {
                id: "6".into(),
                ..Default::default()
            },
        ];
        let followed = Radar::artists(["UCsub"].into_iter(), heard.iter());
        assert_eq!(followed, ["UCsub", "UCb", "UCc"]);
        let played = Radar::artists(std::iter::empty(), heard.iter());
        assert_eq!(
            played,
            ["UCb", "UCc", "UCsub"],
            "ties go to the latest played"
        );
    }

    #[test]
    fn shows_nothing_until_a_release_is_found() {
        let mut radar = Radar::default();
        assert!(radar.page().is_none());
        radar.note("UC1", Some(vec![release("a", Some(2026))]), START);
        let page = radar.page().unwrap();
        assert_eq!(page.sections[0].cards()[0].id, "a");
    }
}
