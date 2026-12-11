//! Artists whose songs play only when chosen, kept for every account on this
//! PC and never sent to YouTube.

use std::{
    collections::HashSet,
    hash::{DefaultHasher, Hasher},
    sync::Arc,
};

use serde::{Deserialize, Serialize};

use crate::api::{ArtistRef, Track};
#[cfg(test)]
use crate::api::{CardKind, Page, Section};

/// Drops tracks matching `drop` except the one at `chosen`, returning its new index.
pub fn leave_out_matching(
    tracks: &mut Vec<Track>,
    chosen: Option<usize>,
    drop: impl Fn(&Track) -> bool,
) -> Option<usize> {
    let (mut at, mut kept, mut index) = (0, 0, None);
    tracks.retain(|track| {
        let spared = Some(at) == chosen;
        let keep = spared || !drop(track);
        if spared {
            index = Some(kept);
        }
        kept += usize::from(keep);
        at += 1;
        keep
    });
    index
}

/// Saved as the list alone, oldest first; the sets are made from it, so
/// checking a song is a lookup per artist.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Blocked {
    artists: Vec<ArtistRef>,
    ids: HashSet<String>,
    /// Names by `name_key`, as some rows carry no ID and others an alias's.
    names: HashSet<u64>,
    /// Set each run, never saved.
    listed: Option<Listed>,
}

/// Artists named on a list, by `name_key` alone, sorted: about half a
/// `HashSet`'s memory. Two names sharing a 64-bit hash is a risk accepted.
#[derive(Debug, Clone, PartialEq)]
pub struct Listed(Arc<[u64]>);

// Collects hashed artist names straight into a sorted `Listed` without staging strings.
#[derive(Default)]
pub struct ListedBuilder(Vec<u64>);

impl ListedBuilder {
    pub fn push(&mut self, name: &str) {
        self.0.push(name_key(name));
    }

    pub fn finish(mut self) -> Listed {
        self.0.sort_unstable();
        self.0.dedup();
        Listed(self.0.into())
    }
}

impl<'a> FromIterator<&'a str> for Listed {
    fn from_iter<I: IntoIterator<Item = &'a str>>(names: I) -> Self {
        let mut builder = Self::builder();
        for name in names {
            builder.push(name);
        }
        builder.finish()
    }
}

impl Listed {
    pub fn builder() -> ListedBuilder {
        ListedBuilder::default()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    fn has(&self, key: u64) -> bool {
        self.0.binary_search(&key).is_ok()
    }
}

fn folded(name: &str) -> impl Iterator<Item = char> + '_ {
    name.chars().flat_map(char::to_lowercase)
}

/// Hashed as it folds to lower case, so checking a name allocates nothing.
fn name_key(name: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    folded(name).for_each(|c| hasher.write_u32(c.into()));
    hasher.finish()
}

impl FromIterator<ArtistRef> for Blocked {
    fn from_iter<I: IntoIterator<Item = ArtistRef>>(artists: I) -> Self {
        let artists: Vec<ArtistRef> = artists.into_iter().collect();
        Self {
            ids: artists.iter().filter_map(|a| a.id.clone()).collect(),
            names: artists.iter().map(|a| name_key(&a.name)).collect(),
            artists,
            listed: None,
        }
    }
}

impl Serialize for Blocked {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.artists.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Blocked {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut artists = Vec::new();
        super::read_seq_each(deserializer, |artist| artists.push(artist))?;
        Ok(artists.into_iter().collect())
    }
}

impl Blocked {
    pub fn artists(&self) -> &[ArtistRef] {
        &self.artists
    }

    /// Songs by the list's artists are left out too, as the user's own are.
    pub fn set_listed(&mut self, listed: Option<Listed>) {
        self.listed = listed;
    }

    pub fn listed(&self) -> Option<Listed> {
        self.listed.clone()
    }

    #[cfg(test)]
    pub fn is_listed(&self) -> bool {
        self.listed.is_some()
    }

    fn blocks_none(&self) -> bool {
        self.artists.is_empty() && self.listed.is_none()
    }

    /// The same artist by ID or by name, among those the user blocked.
    pub fn matches(&self, artist: &ArtistRef) -> bool {
        self.matches_id(artist) || self.matches_name(artist, name_key(&artist.name))
    }

    fn matches_id(&self, artist: &ArtistRef) -> bool {
        artist.id.as_ref().is_some_and(|id| self.ids.contains(id))
    }

    fn matches_name(&self, artist: &ArtistRef, key: u64) -> bool {
        self.names.contains(&key)
            // A hash alone could collide.
            && (self.artists.iter()).any(|b| folded(&b.name).eq(folded(&artist.name)))
    }

    /// Whether any of the song's artists is blocked or listed.
    pub fn has(&self, track: &Track) -> bool {
        !self.blocks_none()
            && track.artists.iter().any(|a| {
                self.matches_id(a) || {
                    let key = name_key(&a.name);
                    self.matches_name(a, key) || self.listed.as_ref().is_some_and(|l| l.has(key))
                }
            })
    }

    /// Blocks `artist`, or unblocks it, returning whether it is now blocked.
    pub fn toggle(&mut self, artist: ArtistRef) -> bool {
        let blocking = !self.matches(&artist);
        let mut artists = std::mem::take(&mut self.artists);
        if blocking {
            artists.push(artist);
        } else {
            let unblocked: Self = [artist].into_iter().collect();
            artists.retain(|a| !unblocked.matches(a));
        }
        let listed = self.listed.take();
        *self = artists.into_iter().collect();
        self.listed = listed;
        blocking
    }

    /// Leaves out blocked and listed artists' songs but the one at `chosen`,
    /// returning its new index.
    pub fn leave_out(&self, tracks: &mut Vec<Track>, chosen: Option<usize>) -> Option<usize> {
        if self.blocks_none() {
            return chosen;
        }
        leave_out_matching(tracks, chosen, |track| self.has(track))
    }
}

/// Skip keeps explicit songs out of queues and radios; Hide strips them off pages too.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExplicitFilter {
    #[default]
    Off,
    Skip,
    Hide,
}

impl ExplicitFilter {
    pub fn index(self) -> i32 {
        self as i32
    }

    pub fn from_index(i: i32) -> Self {
        match i {
            1 => Self::Skip,
            2 => Self::Hide,
            _ => Self::Off,
        }
    }

    pub fn skips(self, track: &Track) -> bool {
        self != Self::Off && track.explicit
    }

    #[cfg(test)]
    pub fn hides(self, track: &Track) -> bool {
        self == Self::Hide && track.explicit
    }

    pub fn hides_explicit(self) -> bool {
        self == Self::Hide
    }

    /// Drops explicit rows and song cards when Hide is on, keeping a page's header track list.
    #[cfg(test)]
    pub fn filter_page(self, mut page: Page) -> Page {
        if self != Self::Hide {
            return page;
        }
        let has_header = page.header.is_some();
        let has_more = page.more.is_some();
        let mut out = Vec::with_capacity(page.sections.len());
        for (at, section) in page.sections.into_iter().enumerate() {
            match section {
                Section::Tracks {
                    title,
                    mut tracks,
                    mode,
                    numbered,
                } => {
                    tracks.retain(|t| !t.explicit);
                    if !tracks.is_empty() || has_more || (at == 0 && has_header) {
                        out.push(Section::Tracks {
                            title,
                            tracks,
                            mode,
                            numbered,
                        });
                    }
                }
                Section::Cards {
                    title,
                    mut cards,
                    layout,
                } => {
                    cards.retain(|c| {
                        c.kind != CardKind::Song || !c.track.as_ref().is_some_and(|t| t.explicit)
                    });
                    if !cards.is_empty() || has_more {
                        out.push(Section::Cards {
                            title,
                            cards,
                            layout,
                        });
                    }
                }
            }
        }
        page.sections = out;
        page
    }
}

/// Compact song details kept in `settings.json` so blocked songs stay lightweight.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockedSong {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artists: String,
}

impl From<&Track> for BlockedSong {
    fn from(track: &Track) -> Self {
        Self {
            id: track.id.clone(),
            title: track.title.clone(),
            artists: track.artist_names(),
        }
    }
}

/// Songs that play only when chosen, oldest first; `ids` keeps lookups O(1).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlockedSongs {
    songs: Vec<BlockedSong>,
    ids: HashSet<String>,
}

impl FromIterator<BlockedSong> for BlockedSongs {
    fn from_iter<I: IntoIterator<Item = BlockedSong>>(items: I) -> Self {
        let mut songs = Vec::new();
        let mut ids = HashSet::new();
        for song in items {
            if !song.id.is_empty() && ids.insert(song.id.clone()) {
                songs.push(song);
            }
        }
        Self { songs, ids }
    }
}

impl Serialize for BlockedSongs {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.songs.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for BlockedSongs {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut songs = Vec::new();
        super::read_seq_each(deserializer, |song| songs.push(song))?;
        Ok(songs.into_iter().collect())
    }
}

impl BlockedSongs {
    pub fn songs(&self) -> &[BlockedSong] {
        &self.songs
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.songs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.songs.is_empty()
    }

    pub fn contains(&self, id: &str) -> bool {
        self.ids.contains(id)
    }

    pub fn has(&self, track: &Track) -> bool {
        self.ids.contains(&track.id)
    }

    /// Blocks `track`, returning whether it wasn't already blocked.
    pub fn block(&mut self, track: &Track) -> bool {
        if track.id.is_empty() || !self.ids.insert(track.id.clone()) {
            return false;
        }
        self.songs.push(BlockedSong::from(track));
        true
    }

    /// Unblocks `id`, returning whether it was blocked.
    pub fn unblock(&mut self, id: &str) -> bool {
        if !self.ids.remove(id) {
            return false;
        }
        self.songs.retain(|s| s.id != id);
        true
    }

    /// Blocks or unblocks `track`, returning whether it's blocked now.
    pub fn toggle(&mut self, track: &Track) -> bool {
        if self.contains(&track.id) {
            self.unblock(&track.id);
            false
        } else {
            self.block(track)
        }
    }

    /// Drops blocked songs except the one at `chosen`, returning its new index.
    pub fn leave_out(&self, tracks: &mut Vec<Track>, chosen: Option<usize>) -> Option<usize> {
        if self.ids.is_empty() {
            return chosen;
        }
        leave_out_matching(tracks, chosen, |track| self.has(track))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn by(id: &str, artist: Option<&str>, name: &str) -> Track {
        Track {
            id: id.into(),
            artists: vec![ArtistRef {
                id: artist.map(Into::into),
                name: name.into(),
            }],
            ..Default::default()
        }
    }

    #[test]
    fn blocks_an_artist_by_id_or_name() {
        let mut blocked = Blocked::default();
        let tame = ArtistRef {
            id: Some("UC1".into()),
            name: "Tame Impala".into(),
        };
        assert!(blocked.toggle(tame.clone()));
        let by_name = by("a", None, "tame impala");
        let alias = by("b", Some("UC2"), "Tame Impala");
        let by_id = by("c", Some("UC1"), "Tame Impala & Friends");
        let other = by("d", Some("UC3"), "Pond");
        assert!(blocked.has(&by_name), "a row without an ID");
        assert!(blocked.has(&alias), "another ID for the same name");
        assert!(blocked.has(&by_id));
        assert!(!blocked.has(&other));
        let mut featuring = other.clone();
        featuring.artists.push(tame.clone());
        assert!(blocked.has(&featuring), "any of a song's artists");

        let mut kept = vec![by_name.clone(), other.clone(), by_name.clone()];
        let index = blocked.leave_out(&mut kept, Some(2));
        assert_eq!(
            kept.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["d", "a"]
        );
        assert_eq!(index, Some(1), "bar the one chosen");
        let mut kept = vec![by_name, other];
        assert_eq!(blocked.leave_out(&mut kept, None), None);
        assert_eq!(kept.len(), 1);

        assert!(
            !blocked.toggle(ArtistRef {
                id: Some("UC1".into()),
                name: "Renamed".into(),
            }),
            "unblocked by ID"
        );
        assert!(blocked.artists().is_empty() && !blocked.has(&by_id));
    }

    #[test]
    fn listed_artists_are_left_out_but_never_blocked_or_saved() {
        let mut blocked = Blocked::default();
        blocked.set_listed(Some(["Aria Vale"].into_iter().collect()));
        let listed = by("a", Some("UC1"), "ARIA VALE");
        let other = by("b", None, "Pond");
        assert!(blocked.has(&listed), "by name, whatever its case");
        assert!(!blocked.has(&other));
        let mut kept = vec![listed.clone(), other, listed.clone()];
        assert_eq!(blocked.leave_out(&mut kept, Some(2)), Some(1));
        assert_eq!(
            kept.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["b", "a"]
        );
        assert!(!blocked.matches(&listed.artists[0]), "menus block it still");
        assert!(blocked.toggle(listed.artists[0].clone()));
        assert!(!blocked.toggle(listed.artists[0].clone()));
        assert!(blocked.has(&listed), "toggling keeps the list");
        assert_eq!(serde_json::to_string(&blocked).unwrap(), "[]");
    }

    #[test]
    fn blocked_artists_round_trip_and_older_settings_have_none() {
        use crate::settings::Settings;
        let mut settings = Settings::default();
        settings.blocked_artists.toggle(ArtistRef {
            id: Some("UC1".into()),
            name: "Tame Impala".into(),
        });
        let json = serde_json::to_vec(&settings).unwrap();
        assert_eq!(Settings::parse(&json), settings);
        assert!(Settings::parse(b"{}").blocked_artists.artists().is_empty());
        let file = br#"{"blocked_artists": [{"id": "UC1", "name": "Tame Impala"}, {"id": 3}]}"#;
        assert_eq!(
            Settings::parse(file).blocked_artists,
            settings.blocked_artists,
            "one that won't read loses only itself"
        );
    }

    #[test]
    fn blocks_and_unblocks_individual_songs() {
        let mut songs = BlockedSongs::default();
        let a = Track {
            title: "Song A".into(),
            ..by("a", Some("UC1"), "Artist")
        };
        let b = Track {
            title: "Song B".into(),
            ..by("b", Some("UC2"), "Other")
        };
        assert!(songs.block(&a));
        assert!(!songs.block(&a), "deduplicated by ID");
        assert!(songs.contains("a") && songs.has(&a) && !songs.has(&b));
        assert_eq!(songs.songs()[0].title, "Song A");
        assert_eq!(songs.songs()[0].artists, "Artist");

        let mut list = vec![a.clone(), b.clone(), a.clone()];
        assert_eq!(songs.leave_out(&mut list, Some(2)), Some(1));
        assert_eq!(
            list.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["b", "a"]
        );

        assert!(!songs.toggle(&a));
        assert!(!songs.contains("a") && songs.is_empty());
        assert!(songs.toggle(&b));
        assert!(songs.unblock("b"));
        assert!(!songs.unblock("b"));
    }

    #[test]
    fn blocked_songs_round_trip_and_drop_corrupt_entries() {
        let json = r#"[
            {"id": "v1", "title": "Track", "artists": "Band"},
            {"id": "", "title": "Empty ID"},
            {"id": 123},
            {"id": "v1", "title": "Duplicate"}
        ]"#;
        let songs: BlockedSongs = serde_json::from_str(json).unwrap();
        assert_eq!(songs.len(), 1);
        assert!(songs.contains("v1"));
        assert_eq!(songs.songs()[0].title, "Track");

        let round: BlockedSongs =
            serde_json::from_str(&serde_json::to_string(&songs).unwrap()).unwrap();
        assert_eq!(round, songs);
    }

    #[test]
    fn explicit_filter_skips_and_hides_tracks_and_pages() {
        use crate::api::{Card, CardLayout, Header, QueueMode};

        let clean = Track {
            id: "c".into(),
            title: "Clean".into(),
            explicit: false,
            ..Default::default()
        };
        let dirty = Track {
            id: "e".into(),
            title: "Explicit".into(),
            explicit: true,
            ..Default::default()
        };

        assert!(!ExplicitFilter::Off.skips(&dirty) && !ExplicitFilter::Off.hides(&dirty));
        assert!(ExplicitFilter::Skip.skips(&dirty) && !ExplicitFilter::Skip.hides(&dirty));
        assert!(ExplicitFilter::Hide.skips(&dirty) && ExplicitFilter::Hide.hides(&dirty));
        assert!(!ExplicitFilter::Hide.skips(&clean) && !ExplicitFilter::Hide.hides(&clean));

        for filter in [
            ExplicitFilter::Off,
            ExplicitFilter::Skip,
            ExplicitFilter::Hide,
        ] {
            assert_eq!(ExplicitFilter::from_index(filter.index()), filter);
        }

        let page = Page {
            header: Some(Header {
                title: "Album".into(),
                ..Default::default()
            }),
            sections: vec![
                Section::Tracks {
                    title: String::new(),
                    tracks: vec![dirty.clone()],
                    mode: QueueMode::Section,
                    numbered: true,
                },
                Section::Tracks {
                    title: "More".into(),
                    tracks: vec![dirty.clone()],
                    mode: QueueMode::Section,
                    numbered: false,
                },
                Section::Cards {
                    title: "Quick picks".into(),
                    cards: vec![Card::song(&dirty), Card::song(&clean)],
                    layout: CardLayout::Carousel,
                },
            ],
            ..Default::default()
        };

        let skipped = ExplicitFilter::Skip.filter_page(page.clone());
        assert_eq!(skipped.sections.len(), 3, "Skip leaves pages untouched");

        let hidden = ExplicitFilter::Hide.filter_page(page);
        assert_eq!(
            hidden.sections.len(),
            2,
            "header section kept, empty non-header track section dropped"
        );
        assert!(hidden.header_tracks().is_empty());
        assert_eq!(hidden.sections[1].cards().len(), 1);
        assert_eq!(hidden.sections[1].cards()[0].id, "c");
    }
}
