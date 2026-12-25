//! Albums and playlists downloaded whole. Albums stay as they were; playlists are
//! kept in step with YouTube's, and lose a song only once it's really gone.

use std::{
    collections::HashSet,
    time::{Duration, Instant, SystemTime},
};

use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;

use super::Downloads;
use crate::api::{self, Account, Api, Card, CardKind, PlaylistStamp, Rating, Track};

/// Playlists load whole once a day, for changes a stamp misses.
const REFRESH_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// A playlist that wouldn't load is due again this soon.
const RETRY_AFTER: Duration = Duration::from_secs(60 * 60);
/// YouTube can answer with the old list just after an edit, so an edited playlist rests.
const EDIT_SETTLES: Duration = Duration::from_secs(60);
/// How many playlists are asked for at once.
const PARALLEL_CHECKS: usize = 3;

/// An album or playlist downloaded whole.
#[derive(Serialize, Deserialize)]
pub struct Collection {
    pub card: Card,
    pub tracks: Vec<Track>,
    /// What YouTube said of the playlist when `tracks` last matched it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stamp: Option<PlaylistStamp>,
    /// When it last loaded whole; none while only part of it has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    synced: Option<SystemTime>,
    /// Whose list it is, for one ID that opens a different list for each account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner: Option<Account>,
    /// Songs in `tracks` that YouTube counts but doesn't list, as with ones it greys out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    kept: Vec<String>,
    /// How many songs YouTube counted but didn't list at the last whole load.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unlisted: Option<u64>,
    /// When it was last edited in Lily, so an answer from before is dropped.
    #[serde(skip)]
    edited: Option<Instant>,
}

/// Liked music and the episode playlists, which each account has its own of.
fn is_per_account(card: &Card) -> bool {
    card.kind == CardKind::Playlist && matches!(card.id.as_str(), "LM" | "SE" | "RDPN")
}

/// Without what a list said for one account or page only.
fn clean(mut track: Track) -> Track {
    track.rating = Rating::None;
    track.set_video_id = None;
    track
}

impl Collection {
    /// `whole` is false for a list whose rest wouldn't load, which is then due at once.
    pub fn new(card: Card, tracks: Vec<Track>, whole: bool, account: Option<&Account>) -> Self {
        let owner = account.filter(|_| is_per_account(&card)).cloned();
        Self {
            card,
            tracks: tracks.into_iter().map(clean).collect(),
            stamp: None,
            synced: whole.then(SystemTime::now),
            owner,
            kept: Vec::new(),
            unlisted: None,
            edited: None,
        }
    }

    /// Never when signed out, as nothing says whose is wanted.
    fn is_anothers(&self, account: Option<&Account>) -> bool {
        matches!((&self.owner, account), (Some(owner), Some(account)) if !owner.is(account))
    }

    /// Whether `account` may change it, or YouTube's answer to them may.
    fn follows(&self, account: Option<&Account>) -> bool {
        !is_per_account(&self.card) || account.is_some() && !self.is_anothers(account)
    }

    /// Whether every song YouTube listed is in `tracks`, downloaded or not.
    pub fn is_whole(&self) -> bool {
        self.synced.is_some()
    }

    fn is_due(&self, now: SystemTime) -> bool {
        // A clock set back makes it due.
        self.synced.is_none_or(|at| {
            now.duration_since(at)
                .map_or(true, |since| since >= REFRESH_EVERY)
        })
    }

    /// Takes YouTube's list, keeping downloaded songs it still counts but no longer lists.
    /// One really removed leaves the count as well, so it goes.
    fn take(
        &mut self,
        answer: Vec<Track>,
        stamp: Option<PlaylistStamp>,
        downloaded: impl Fn(&str) -> bool,
    ) {
        let listed: HashSet<&str> = answer.iter().map(|t| t.id.as_str()).collect();
        let before: HashSet<&str> = self.kept.iter().map(String::as_str).collect();
        let (old, new): (Vec<Track>, Vec<Track>) = std::mem::take(&mut self.tracks)
            .into_iter()
            .filter(|t| !listed.contains(t.id.as_str()) && downloaded(&t.id))
            .partition(|t| before.contains(t.id.as_str()));
        let count = stamp.as_ref().and_then(|s| s.count);
        let out = count.map_or(old.len(), |n| (n as usize).saturating_sub(answer.len()));
        // Those unlisted last time say nothing of a song that has only just gone, nor does a
        // first load. A kept one listed again no longer counts among them.
        let known = (self.unlisted.map_or(out, |n| n as usize))
            .saturating_sub(before.len().saturating_sub(old.len()));
        let fresh = out.saturating_sub(old.len().max(known));
        let stay: Vec<Track> = (old.into_iter().take(out))
            .chain(new.into_iter().take(fresh))
            .collect();
        self.kept = stay.iter().map(|t| t.id.clone()).collect();
        self.tracks = answer.into_iter().chain(stay).map(clean).collect();
        if count.is_some() {
            self.unlisted = Some(out as u64);
        }
        self.stamp = stamp;
    }
}

/// A downloaded playlist to compare with YouTube's.
pub struct Check {
    id: String,
    /// Loaded whole however it compares.
    due: bool,
    stamp: Option<PlaylistStamp>,
    held: Vec<String>,
    edited: Option<Instant>,
}

pub enum Answer {
    /// The songs held are YouTube's, as this says.
    Same(PlaylistStamp),
    Loaded(Option<PlaylistStamp>, Vec<Track>),
    Failed,
}

/// Whether `held` is what `stamp` was taken from, by its first songs and count.
fn matches(stamp: &PlaylistStamp, held: &[String]) -> bool {
    stamp.count == Some(held.len() as u64) && held.starts_with(&stamp.ids)
}

impl Check {
    /// None when nothing changed, or YouTube didn't say.
    async fn ask(&self, api: &Api) -> Option<Answer> {
        // Before the songs, so a change between the two shows next time.
        let stamp = if is_stamped(&self.id) {
            let stamp = api.playlist_stamp(&self.id).await.ok().flatten();
            // Without a count, a song greyed out would look removed.
            if stamp.is_none() {
                return self.due.then_some(Answer::Failed);
            }
            stamp
        } else {
            None
        };
        if !self.due {
            let stamp = stamp.as_ref().filter(|s| self.stamp.as_ref() != Some(s))?;
            if matches(stamp, &self.held) {
                return Some(Answer::Same(stamp.clone()));
            }
        }
        Some(match api.whole_playlist(&self.id, false).await {
            Ok(tracks) if !tracks.is_empty() => Answer::Loaded(stamp, tracks),
            Ok(_) => Answer::Failed,
            Err(e) => {
                log::warn!("could not check a downloaded playlist: {e}");
                Answer::Failed
            }
        })
    }
}

/// YouTube's own mixes can differ at every load, so they wait for the daily one.
fn is_stamped(id: &str) -> bool {
    !id.starts_with("RD")
}

/// Asks YouTube about each of `checks`, a few at a time.
pub async fn ask_all(api: Api, checks: Vec<Check>) -> Vec<(Check, Answer)> {
    let mut waiting = checks.into_iter();
    let mut asking = JoinSet::new();
    let mut answers = Vec::new();
    loop {
        while asking.len() < PARALLEL_CHECKS
            && let Some(check) = waiting.next()
        {
            let api = api.clone();
            asking.spawn(async move { (check.ask(&api).await).map(|answer| (check, answer)) });
        }
        match asking.join_next().await {
            Some(asked) => answers.extend(asked.ok().flatten()),
            None => return answers,
        }
    }
}

fn ids_in(collections: &[Collection]) -> HashSet<&str> {
    (collections.iter())
        .flat_map(|c| &c.tracks)
        .map(|t| t.id.as_str())
        .collect()
}

impl Downloads {
    /// Another account's list is left out, as downloading this one's then replaces it.
    pub fn collections<'a>(
        &'a self,
        account: Option<&'a Account>,
    ) -> impl Iterator<Item = &'a Collection> {
        (self.collections.iter()).filter(move |c| !c.is_anothers(account))
    }

    /// The album or playlist `id`, as YouTube gives no two of them the same.
    pub fn collection(&self, id: &str, account: Option<&Account>) -> Option<&Collection> {
        (self.collections.iter()).find(|c| c.card.id == id && !c.is_anothers(account))
    }

    /// Whether an album or playlist holds `id`, so it only goes with that.
    pub fn listed(&self, id: &str) -> bool {
        (self.collections.iter()).any(|c| c.tracks.iter().any(|t| t.id == id))
    }

    /// Those of `ids` no album or playlist holds.
    pub fn unlisted<'a>(&self, ids: &'a [String]) -> HashSet<&'a str> {
        let listed = ids_in(&self.collections);
        (ids.iter().map(String::as_str))
            .filter(|id| !listed.contains(id))
            .collect()
    }

    /// Whether anything still wants `id` downloaded.
    pub fn wanted(&self, id: &str) -> bool {
        self.singles.contains(id) || self.listed(id)
    }

    /// Those of `was` that nothing wants any more, once a list changed.
    fn unwanted(&mut self, was: &[Track]) -> Vec<String> {
        let listed = ids_in(&self.collections);
        self.skipped.retain(|id| listed.contains(id.as_str()));
        let mut seen = HashSet::new();
        (was.iter().map(|t| t.id.as_str()))
            .filter(|id| !listed.contains(id) && !self.singles.contains(*id) && seen.insert(*id))
            .map(str::to_owned)
            .collect()
    }

    /// Adds `new` in place of its older copy, giving the songs that leaves unwanted.
    pub fn keep(&mut self, new: Collection) -> Vec<String> {
        let old = (self.collections.iter())
            .position(|c| c.card.id == new.card.id)
            .map(|at| self.collections.remove(at));
        self.collections.insert(0, new);
        old.map_or_else(Vec::new, |old| self.unwanted(&old.tracks))
    }

    /// Forgets an album or playlist, giving the songs that leaves unwanted.
    pub fn remove_collection(&mut self, id: &str) -> Vec<String> {
        let Some(at) = self.collections.iter().position(|c| c.card.id == id) else {
            return Vec::new();
        };
        let gone = self.collections.remove(at);
        self.unwanted(&gone.tracks)
    }

    /// Brings a downloaded playlist in step with an edit made in Lily, giving the songs
    /// that leaves unwanted; none if nothing changed.
    pub fn edit(
        &mut self,
        id: &str,
        account: Option<&Account>,
        change: impl FnOnce(&mut Vec<Track>),
    ) -> Option<Vec<String>> {
        let held = (self.collections.iter_mut()).find(|c| c.card.id == id && c.follows(account))?;
        let before = held.tracks.clone();
        change(&mut held.tracks);
        held.tracks = std::mem::take(&mut held.tracks)
            .into_iter()
            .map(clean)
            .collect();
        held.edited = Some(Instant::now());
        if held.tracks == before {
            return None;
        }
        held.stamp = None;
        Some(self.unwanted(&before))
    }

    /// Shows a playlist's new name; whether it was downloaded.
    pub fn retitle(&mut self, id: &str, title: &str) -> bool {
        let held = self.collections.iter_mut().find(|c| c.card.id == id);
        held.map(|c| title.clone_into(&mut c.card.title)).is_some()
    }

    /// The playlists due a whole load, and every other a stamp can tell of.
    pub fn checks(&self, account: Option<&Account>, now: SystemTime) -> Vec<Check> {
        (self.collections.iter())
            .filter(|c| c.card.kind == CardKind::Playlist && c.follows(account))
            .filter(|c| c.edited.is_none_or(|at| at.elapsed() >= EDIT_SETTLES))
            .filter_map(|c| {
                let due = c.is_due(now);
                (due || is_stamped(&c.card.id)).then(|| Check {
                    id: c.card.id.clone(),
                    due,
                    stamp: c.stamp.clone(),
                    held: c.tracks.iter().map(|t| t.id.clone()).collect(),
                    edited: c.edited,
                })
            })
            .collect()
    }

    /// Takes YouTube's answer to `check`, giving the songs that leaves unwanted; none if it
    /// was removed or edited meanwhile. Only a whole list ever replaces one.
    pub fn land(
        &mut self,
        check: &Check,
        answer: Answer,
        account: Option<&Account>,
        now: SystemTime,
    ) -> Option<Vec<String>> {
        let songs = &self.songs;
        let held =
            (self.collections.iter_mut()).find(|c| c.card.id == check.id && c.follows(account))?;
        // Edited or downloaded afresh meanwhile, so the answer may lack that.
        if held.edited != check.edited || !held.tracks.iter().map(|t| &t.id).eq(&check.held) {
            return None;
        }
        if !matches!(answer, Answer::Failed) && is_per_account(&held.card) {
            held.owner = account.cloned();
        }
        match answer {
            Answer::Same(stamp) => {
                held.stamp = Some(stamp);
                // As many songs as counted, so none were unlisted.
                held.unlisted.get_or_insert(0);
                Some(Vec::new())
            }
            Answer::Loaded(stamp, tracks) => {
                let before = held.tracks.clone();
                held.take(tracks, stamp, |id| songs.contains_key(id));
                held.synced = Some(now);
                Some(self.unwanted(&before))
            }
            Answer::Failed => {
                // Only this one tries again so soon.
                held.synced = now.checked_sub(REFRESH_EVERY.saturating_sub(RETRY_AFTER));
                Some(Vec::new())
            }
        }
    }

    /// Songs `account`'s albums and playlists still lack, but for those the user cancelled.
    pub fn missing(&self, account: Option<&Account>) -> Vec<Track> {
        let mut seen = HashSet::new();
        self.collections(account)
            .flat_map(|c| &c.tracks)
            .filter(|t| {
                !self.songs.contains_key(&t.id)
                    && !self.skipped.contains(&t.id)
                    && api::is_video_id(&t.id)
                    && seen.insert(t.id.as_str())
            })
            .cloned()
            .collect()
    }

    /// Notes songs the user asked for, as chosen on their own unless a list holds them.
    pub fn ask_for<'a>(&mut self, ids: impl IntoIterator<Item = &'a str>) {
        let listed = ids_in(&self.collections);
        for id in ids {
            self.skipped.remove(id);
            if !listed.contains(id) {
                self.singles.insert(id.to_owned());
            }
        }
    }

    /// Notes missing songs the user no longer wants, so no list brings them back by itself.
    /// One cancelled before any of its songs came goes with them.
    pub fn give_up<'a>(&mut self, ids: impl IntoIterator<Item = &'a str>) {
        for id in ids {
            if !self.songs.contains_key(id) {
                self.singles.remove(id);
                self.skipped.insert(id.to_owned());
            }
        }
        let (songs, skipped) = (&self.songs, &mut self.skipped);
        self.collections.retain(|c| {
            c.tracks.is_empty()
                || (c.tracks.iter()).any(|t| songs.contains_key(&t.id) || !skipped.contains(&t.id))
        });
        let listed = ids_in(&self.collections);
        skipped.retain(|id| listed.contains(id.as_str()));
    }

    /// Keeps an account's lists its own once its handle changes. Whether any were.
    pub fn account_renamed(&mut self, from: &Account, to: &Account) -> bool {
        let mut renamed = false;
        for held in &mut self.collections {
            if held.owner.as_ref().is_some_and(|owner| owner.is(from)) {
                held.owner = Some(to.clone());
                renamed = true;
            }
        }
        renamed
    }

    /// Counts every song no list holds as chosen on its own, as all were before there were
    /// lists, so none is ever dropped for a list that's missing or wouldn't read.
    pub(super) fn claim_strays(&mut self) {
        let listed = ids_in(&self.collections);
        self.singles = (self.songs.keys())
            .filter(|id| self.singles.contains(*id) || !listed.contains(id.as_str()))
            .cloned()
            .collect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{downloads::Saved, streams::ResolvedStream};

    fn songs(ids: &[&str]) -> Vec<Track> {
        let song = |id: &&str| Track {
            id: (*id).to_owned(),
            title: id.to_uppercase(),
            ..Default::default()
        };
        ids.iter().map(song).collect()
    }

    fn stamp(ids: &[&str], count: u64) -> PlaylistStamp {
        PlaylistStamp {
            ids: ids.iter().map(|id| (*id).to_owned()).collect(),
            count: Some(count),
        }
    }

    fn account(handle: &str) -> Account {
        Account {
            name: "Same".into(),
            handle: Some(handle.into()),
            photo: None,
        }
    }

    fn list(kind: CardKind, id: &str, ids: &[&str]) -> Collection {
        Collection::new(Card::bare(kind, id, id), songs(ids), true, None)
    }

    #[test]
    fn a_list_loaded_in_part_is_not_whole() {
        for whole in [true, false] {
            let card = Card::bare(CardKind::Playlist, "PLx", "x");
            let held = Collection::new(card, songs(&["a"]), whole, None);
            assert_eq!(held.is_whole(), whole);
        }
    }

    fn playlist(id: &str, ids: &[&str]) -> Collection {
        list(CardKind::Playlist, id, ids)
    }

    /// Downloads holding `on_disk`, chosen by whatever lists them.
    fn downloads(collections: Vec<Collection>, on_disk: &[&str]) -> Downloads {
        let mut downloads = Downloads {
            collections,
            ..Default::default()
        };
        for track in songs(on_disk) {
            downloads.insert(Saved {
                track,
                stream: ResolvedStream::default(),
                added: SystemTime::now(),
                cover: false,
            });
        }
        downloads
    }

    fn held(downloads: &Downloads, id: &str) -> Vec<String> {
        let held = downloads.collection(id, None).unwrap();
        held.tracks.iter().map(|t| t.id.clone()).collect()
    }

    fn check(downloads: &Downloads, id: &str, account: Option<&Account>) -> Check {
        let checks = downloads.checks(account, SystemTime::now());
        checks.into_iter().find(|c| c.id == id).unwrap()
    }

    #[test]
    fn a_song_stays_while_anything_wants_it() {
        let lists = vec![
            list(CardKind::Album, "AL", &["a", "b"]),
            playlist("PL", &["b", "c", "s"]),
        ];
        let mut downloads = downloads(lists, &["a", "b", "c"]);
        downloads.singles.insert("s".into());
        assert!(downloads.listed("a") && !downloads.listed("x"));
        assert_eq!(
            downloads.remove_collection("PL"),
            ["c"],
            "the album still holds b, and s was chosen on its own"
        );
        assert_eq!(downloads.remove_collection("PL").len(), 0);
        assert_eq!(
            downloads.keep(list(CardKind::Album, "AL", &["b", "d"])),
            ["a"]
        );
        assert_eq!(downloads.collections.len(), 1, "in place of the old one");
    }

    #[test]
    fn songs_from_before_lists_count_as_chosen() {
        let before = downloads(Vec::new(), &["a", "b"]);
        let mut json: serde_json::Value = serde_json::to_value(&before).unwrap();
        for field in ["singles", "skipped", "collections"] {
            json.as_object_mut().unwrap().remove(field);
        }
        let mut read: Downloads = serde_json::from_value(json.clone()).unwrap();
        read.claim_strays();
        read.keep(playlist("PL", &["a", "c"]));
        assert_eq!(read.remove_collection("PL"), ["c"], "a was there first");

        // A list that won't read leaves its songs downloaded, and the rest of the index whole.
        let mut broken = serde_json::to_value(playlist("BAD", &["b"])).unwrap();
        broken["card"] = 1.into();
        json["collections"] = serde_json::json!([broken, playlist("PL", &["a"])]);
        json["singles"] = serde_json::json!([]);
        let mut read: Downloads = serde_json::from_str(&json.to_string()).unwrap();
        read.claim_strays();
        assert_eq!(read.collections.len(), 1);
        assert!(read.singles.contains("b") && !read.singles.contains("a"));
    }

    #[test]
    fn only_a_changed_playlist_is_loaded() {
        let held: Vec<String> = ["a", "b", "c"].map(str::to_owned).into();
        assert!(matches(&stamp(&["a", "b"], 3), &held));
        assert!(!matches(&stamp(&["b", "a"], 3), &held), "another order");
        assert!(!matches(&stamp(&["a", "b"], 4), &held), "a song more");
        let uncounted = PlaylistStamp {
            count: None,
            ..stamp(&["a"], 0)
        };
        assert!(!matches(&uncounted, &held));

        let lists = vec![
            list(CardKind::Album, "AL", &["a"]),
            playlist("PL", &["a"]),
            playlist("RDmix", &["a"]),
        ];
        let downloads = downloads(lists, &[]);
        let now = SystemTime::now();
        let asked = |now| {
            (downloads.checks(None, now).iter())
                .map(|c| (c.id.clone(), c.due))
                .collect::<Vec<_>>()
        };
        assert_eq!(asked(now), [("PL".to_owned(), false)]);
        let tomorrow = now + REFRESH_EVERY + RETRY_AFTER;
        assert_eq!(
            asked(tomorrow),
            [("PL".to_owned(), true), ("RDmix".to_owned(), true)],
            "never an album"
        );
    }

    #[test]
    fn only_a_whole_answer_replaces_a_list() {
        let mut downloads = downloads(
            vec![playlist("PL", &["a", "b"]), playlist("PL2", &["a"])],
            &["a", "b"],
        );
        let now = SystemTime::now();
        let asked = check(&downloads, "PL", None);
        assert_eq!(
            downloads.land(&asked, Answer::Failed, None, now),
            Some(Vec::new())
        );
        assert_eq!(held(&downloads, "PL"), ["a", "b"]);
        let mut soon = downloads.checks(None, now + RETRY_AFTER);
        soon.retain(|check| check.due);
        assert_eq!(soon.len(), 1, "it alone tries again in an hour");
        assert_eq!(soon[0].id, "PL");

        let asked = check(&downloads, "PL", None);
        let answer = Answer::Loaded(Some(stamp(&["a", "c"], 2)), songs(&["a", "c"]));
        assert_eq!(
            downloads.land(&asked, answer, None, now),
            Some(vec!["b".into()])
        );
        assert_eq!(held(&downloads, "PL"), ["a", "c"]);
        let missing = downloads.missing(None);
        assert!(
            missing.is_empty(),
            "c is no YouTube ID, so it's never asked"
        );
    }

    #[test]
    fn an_edit_shows_at_once_and_outlives_an_older_answer() {
        let now = SystemTime::now();
        let mut downloads = downloads(vec![playlist("PL", &["a", "b"])], &["a", "b"]);
        let asked = check(&downloads, "PL", None);
        let gone = downloads.edit("PL", None, |tracks| {
            tracks.retain(|t| t.id != "a");
            tracks.extend(songs(&["c"]));
        });
        assert_eq!(gone, Some(vec!["a".into()]));
        let old = Answer::Loaded(None, songs(&["a", "b"]));
        assert_eq!(downloads.land(&asked, old, None, now), None);
        assert_eq!(held(&downloads, "PL"), ["b", "c"]);
        assert!(downloads.checks(None, now).is_empty(), "just edited");
        assert_eq!(downloads.edit("PL", None, |_| {}), None);
        assert_eq!(downloads.edit("other", None, Vec::clear), None);
    }

    #[test]
    fn a_song_youtube_greys_out_stays_but_one_removed_goes() {
        let ids = |held: &Collection| -> Vec<String> {
            held.tracks.iter().map(|t| t.id.clone()).collect()
        };
        let on_disk = |id: &str| ["a", "b", "c"].contains(&id);
        let take = |held: &mut Collection, answer: &[&str], count: u64| {
            held.take(songs(answer), Some(stamp(answer, count)), on_disk);
        };
        let mut held = playlist("PL", &["a", "b", "c"]);
        take(&mut held, &["a", "b", "c"], 3);
        for sync in 1..=2 {
            take(&mut held, &["a", "c"], 3);
            assert_eq!(ids(&held), ["a", "c", "b"], "b still counts, sync {sync}");
        }
        held.take(songs(&["a"]), None, on_disk);
        assert_eq!(ids(&held), ["a", "b"], "no count, so nothing more is kept");
        take(&mut held, &["a", "c"], 3);
        take(&mut held, &["a"], 2);
        assert_eq!(ids(&held), ["a", "b"], "b's place doesn't save c");
        take(&mut held, &["a"], 1);
        assert_eq!(ids(&held), ["a"], "b was removed too");

        let mut back = playlist("PL", &["a", "b", "c"]);
        for answer in [&["a", "b", "c"][..], &["a", "c"], &["a", "b"]] {
            take(&mut back, answer, 3);
        }
        assert_eq!(ids(&back), ["a", "b", "c"], "b came back as c greyed out");

        let mut first = playlist("PL", &["a", "b"]);
        take(&mut first, &["a"], 3);
        assert_eq!(ids(&first), ["a"], "a first load can't tell which are out");

        let mut short = playlist("PL", &["a", "b", "d"]);
        take(&mut short, &["a", "b", "d"], 3);
        take(&mut short, &["a"], 3);
        assert_eq!(ids(&short), ["a", "b"], "d never downloaded");
    }

    #[test]
    fn liked_music_stays_with_its_account() {
        let now = SystemTime::now();
        let (mine, theirs) = (account("@mine"), account("@theirs"));
        // Downloaded before its account was known.
        let mut downloads = downloads(vec![playlist("LM", &["a"])], &["a"]);
        assert!(downloads.checks(None, now).is_empty(), "signed out");
        let asked = check(&downloads, "LM", Some(&mine));
        let answer = Answer::Loaded(None, songs(&["c", "a"]));
        assert!(downloads.land(&asked, answer, Some(&mine), now).is_some());

        assert!(downloads.checks(Some(&theirs), now).is_empty());
        for other in [Some(&theirs), None] {
            assert_eq!(downloads.edit("LM", other, Vec::clear), None);
        }
        let shown = |downloads: &Downloads, account: Option<&Account>| {
            downloads.collection("LM", account).is_some()
        };
        assert!(shown(&downloads, None), "still on this PC signed out");
        assert!(!shown(&downloads, Some(&theirs)));

        let renamed = account("@renamed");
        assert!(downloads.account_renamed(&mine, &renamed));
        assert!(!downloads.account_renamed(&mine, &renamed));
        assert!(shown(&downloads, Some(&renamed)) && !shown(&downloads, Some(&mine)));

        let card = Card::bare(CardKind::Playlist, "LM", "LM");
        let own = Collection::new(card, songs(&["x"]), true, Some(&theirs));
        assert_eq!(downloads.keep(own), ["c", "a"], "theirs replaces it");
        assert!(shown(&downloads, Some(&theirs)));
    }

    #[test]
    fn cancelled_songs_stay_away_until_asked_for() {
        const A: &str = "aaaaaaaaaaa";
        const B: &str = "bbbbbbbbbbb";
        let ids = |tracks: Vec<Track>| tracks.into_iter().map(|t| t.id).collect::<Vec<_>>();
        let lists = vec![playlist("PL", &[A, B]), playlist("NEW", &[B])];
        let mut downloads = downloads(lists, &[A]);
        assert_eq!(ids(downloads.missing(None)), [B]);
        downloads.give_up([A, B]);
        assert!(downloads.missing(None).is_empty());
        assert_eq!(downloads.collections.len(), 1, "NEW had nothing yet");
        downloads.ask_for([B]);
        assert_eq!(ids(downloads.missing(None)), [B]);
        assert!(!downloads.singles.contains(B), "its playlist holds it");
    }
}
