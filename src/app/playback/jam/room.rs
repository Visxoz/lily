//! What a Jam's host keeps about its guests and the queue they were last sent.

use std::collections::HashMap;

use crate::{
    api::Track,
    jam::{Action, Bucket, Entry, GUEST_LIMIT, Minute, Permissions, QUEUE_LIMIT, Refusal, State},
    queue::{Origin, Queue},
};

/// How many of a guest's songs, and of all guests', may wait in Up Next.
const OWN_LIMIT: usize = 5;
const TOTAL_LIMIT: usize = 50;
/// Songs the guests' copy keeps ahead before it's sent again.
const WINDOW_LOW: usize = 6;
/// How far apart two playheads still count as the same.
const SAME_WITHIN_MS: i64 = 100;

struct Guest {
    connected: bool,
    lookups: Minute,
    // Each costs the host three messages from the budget everyone shares.
    resyncs: Bucket,
}

pub(super) struct Room {
    /// Sets this Jam's songs apart from an earlier one's still in the queue.
    id: u32,
    guests: HashMap<u8, Guest>,
    /// Songs changed by any guest, as each may ask YouTube for a stream.
    skips: Bucket,
    window: Vec<Entry>,
    revision: u32,
    last: Option<State>,
}

impl Room {
    pub(super) fn new(id: u32) -> Self {
        Self {
            id,
            guests: HashMap::new(),
            skips: Bucket::new(5, 2_000),
            window: Vec::new(),
            revision: 0,
            last: None,
        }
    }

    pub(super) fn window(&self) -> &[Entry] {
        &self.window
    }

    pub(super) fn revision(&self) -> u32 {
        self.revision
    }

    /// Whether the guests were last told the music plays.
    pub(super) fn said_playing(&self) -> bool {
        self.last.is_some_and(|state| state.playing)
    }

    pub(super) fn approve(&mut self, slot: u8) -> bool {
        if slot == 0 || self.guests.contains_key(&slot) || self.guests.len() >= GUEST_LIMIT {
            return false;
        }
        let guest = Guest {
            connected: false,
            lookups: Minute::new(10),
            resyncs: Bucket::new(3, 5_000),
        };
        self.guests.insert(slot, guest);
        true
    }

    /// False for a slot never approved.
    pub(super) fn set_connected(&mut self, slot: u8, connected: bool) -> bool {
        let guest = self.guests.get_mut(&slot);
        guest.is_some_and(|guest| {
            guest.connected = connected;
            true
        })
    }

    pub(super) fn remove(&mut self, slot: u8) {
        self.guests.remove(&slot);
    }

    pub(super) fn origin(&self, slot: u8) -> Origin {
        Origin {
            room: self.id,
            slot,
        }
    }

    /// The slot of the guest here who added an entry, or 0.
    pub(super) fn credit(&self, origin: Option<Origin>) -> u8 {
        origin.filter(|o| o.room == self.id).map_or(0, |o| o.slot)
    }

    pub(super) fn allows(&self, slot: u8) -> bool {
        self.guests.get(&slot).is_some_and(|guest| guest.connected)
    }

    /// Whether `slot` may do `action`, asked with `entry` playing when `current` is.
    pub(super) fn check(
        &mut self,
        action: &Action,
        slot: u8,
        entry: u32,
        current: Option<u32>,
        permissions: Permissions,
        now: i64,
    ) -> Result<(), Refusal> {
        let guest = self.guests.get_mut(&slot).filter(|guest| guest.connected);
        let guest = guest.ok_or(Refusal::Permission)?;
        let (allowed, otherwise) = match action {
            Action::Resync => (guest.resyncs.take(now), Refusal::Limit),
            Action::Add { .. } if !permissions.add => (false, Refusal::Permission),
            // A made-up ID never reaches the queue, so its limits can't stop a guest sending more.
            Action::Add { .. } => (guest.lookups.accept(now), Refusal::Limit),
            _ if !permissions.control => (false, Refusal::Permission),
            Action::Jump(target) => (
                self.window.iter().any(|e| e.entry_id == *target),
                Refusal::Stale,
            ),
            _ => (current == Some(entry), Refusal::Stale),
        };
        if !allowed {
            return Err(otherwise);
        }
        let skips = matches!(action, Action::Next | Action::Previous | Action::Jump(_));
        if skips && !self.skips.take(now) {
            return Err(Refusal::Limit);
        }
        Ok(())
    }

    /// Why a song by `id` can't join `queue` for `slot`, if it can't.
    pub(super) fn refusal(&self, id: &str, slot: u8, queue: &Queue<Track>) -> Option<Refusal> {
        if !self.allows(slot) {
            return Some(Refusal::Permission);
        }
        let (mut own, mut total) = (0, 0);
        let start = queue.current_index().map_or(0, |current| current + 1);
        for (index, track) in queue.items().enumerate().skip(start) {
            if track.id == id {
                return Some(Refusal::Duplicate);
            }
            let credit = self.credit(queue.origin(index));
            total += usize::from(credit != 0);
            own += usize::from(credit == slot);
            if own >= OWN_LIMIT || total >= TOTAL_LIMIT {
                return Some(Refusal::Limit);
            }
        }
        None
    }

    /// Whether the guests need `entries` sent. Moving on within the window they have
    /// only takes a new playhead, unless it's `fresh` for someone joining.
    pub(super) fn update(&mut self, entries: Vec<Entry>, fresh: bool) -> bool {
        let at = entries.first().and_then(|first| {
            self.window
                .iter()
                .position(|e| e.entry_id == first.entry_id)
        });
        if !fresh && let Some(at) = at {
            let left = &self.window[at..];
            let full = self.window.len() == QUEUE_LIMIT && left.len() >= WINDOW_LOW;
            if entries.starts_with(left) && (entries.len() == left.len() || full) {
                return false;
            }
        }
        if self.window == entries {
            return false;
        }
        self.window = entries;
        self.revision = self.revision.wrapping_add(1);
        true
    }

    /// Whether the guests need `state` sent. Compares both playheads at the same
    /// instant, even if the relay's clock was corrected.
    pub(super) fn changed(&mut self, state: State) -> bool {
        let same = self.last.is_some_and(|last| {
            let moved = i64::from(state.position_ms) - i64::from(last.position_ms);
            let elapsed = if state.playing {
                state.at_relay_ms.saturating_sub(last.at_relay_ms)
            } else {
                0
            };
            (last.queue_rev, last.entry_id, last.playing)
                == (state.queue_rev, state.entry_id, state.playing)
                && (moved - SAME_WITHIN_MS..=moved + SAME_WITHIN_MS).contains(&elapsed)
        });
        if !same {
            self.last = Some(state);
        }
        !same
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADD: Permissions = Permissions {
        add: true,
        control: false,
    };
    const CONTROL: Permissions = Permissions {
        add: false,
        control: true,
    };

    fn entry(number: u32) -> Entry {
        Entry::new(number, "abcdefghijk".into(), "Song", "", 60, false, 0)
    }

    fn song(id: &str) -> Track {
        Track {
            id: id.to_owned(),
            ..Track::default()
        }
    }

    fn add() -> Action {
        Action::Add {
            video_id: "abcdefghijk".into(),
            next: false,
        }
    }

    fn with_guest() -> Room {
        let mut room = Room::new(1);
        assert!(room.approve(1));
        assert!(room.set_connected(1, true));
        room
    }

    fn enqueue(queue: &mut Queue<Track>, ids: impl Iterator<Item = String>, origin: Origin) {
        let tracks: Vec<_> = ids.map(|id| song(&id)).collect();
        let count = tracks.len();
        let at = queue.enqueue(tracks, false);
        queue.mark_origin(at..at + count, origin);
    }

    #[test]
    fn pending_away_removed_and_unprivileged_slots_cannot_control_the_host() {
        let mut room = Room::new(1);
        assert!(!room.approve(0));
        assert!(!room.set_connected(1, true));
        assert!(room.approve(1));
        assert!(!room.allows(1));
        assert!(room.set_connected(1, true));
        assert!(room.update(vec![entry(1), entry(2)], false));
        for action in [
            Action::Play,
            Action::Pause,
            Action::Seek(10),
            Action::Next,
            Action::Previous,
            Action::Jump(2),
            add(),
        ] {
            let result = room.check(&action, 1, 1, Some(1), Permissions::default(), 0);
            assert_eq!(result, Err(Refusal::Permission));
        }
        let stale = room.check(&Action::Next, 1, 1, Some(2), CONTROL, 1);
        assert_eq!(stale, Err(Refusal::Stale));
        let unknown = room.check(&Action::Jump(3), 1, 1, Some(1), CONTROL, 1);
        assert_eq!(unknown, Err(Refusal::Stale));
        assert!(
            room.check(&Action::Jump(2), 1, 1, Some(1), CONTROL, 1)
                .is_ok()
        );

        assert!(room.set_connected(1, false));
        assert!(!room.allows(1));
        assert!(room.set_connected(1, true));
        let mut resync = |now| room.check(&Action::Resync, 1, 0, None, Permissions::default(), now);
        for _ in 0..3 {
            assert!(resync(1).is_ok());
        }
        assert_eq!(resync(1), Err(Refusal::Limit));
        assert!(resync(5_001).is_ok());
        room.remove(1);
        assert!(!room.allows(1));
    }

    #[test]
    fn guests_share_one_limit_on_changing_songs() {
        let mut room = with_guest();
        assert!(room.approve(2));
        assert!(room.set_connected(2, true));
        let mut ask = |action, slot, now| room.check(&action, slot, 1, Some(1), CONTROL, now);
        for at in 0..5 {
            assert!(ask(Action::Next, 1 + at % 2, 0).is_ok());
        }
        assert_eq!(ask(Action::Previous, 1, 0), Err(Refusal::Limit));
        assert_eq!(ask(Action::Next, 2, 0), Err(Refusal::Limit));
        assert!(ask(Action::Pause, 1, 0).is_ok());
        assert!(ask(Action::Seek(10), 2, 0).is_ok());
        assert!(ask(Action::Next, 2, 2_000).is_ok());
        assert_eq!(ask(Action::Next, 1, 2_000), Err(Refusal::Limit));
    }

    #[test]
    fn quotas_count_only_waiting_songs_even_after_edits() {
        let mut queue = Queue::new();
        queue.set(vec![song("first")], 0, false);
        let room = with_guest();
        enqueue(
            &mut queue,
            (1..=5).map(|i| format!("song {i}")),
            room.origin(1),
        );
        assert_eq!(room.refusal("song 2", 1, &queue), Some(Refusal::Duplicate));
        assert_eq!(room.refusal("new", 1, &queue), Some(Refusal::Limit));
        queue.advance(true);
        assert_eq!(room.refusal("new", 1, &queue), None);
        enqueue(
            &mut queue,
            (1..=46).map(|i| format!("more {i}")),
            room.origin(2),
        );
        assert_eq!(room.refusal("new", 1, &queue), Some(Refusal::Limit));
        queue.clear_upcoming();
        assert_eq!(room.refusal("new", 1, &queue), None);
    }

    #[test]
    fn a_guest_cannot_keep_the_host_looking_up_songs() {
        let mut room = with_guest();
        let mut ask = |now| room.check(&add(), 1, 0, None, ADD, now);
        for second in 0..10 {
            assert!(ask(second * 2_000).is_ok());
        }
        assert_eq!(ask(20_000), Err(Refusal::Limit));
        assert!(ask(60_000).is_ok());
    }

    #[test]
    fn the_window_slides_only_when_needed_and_hides_past_songs_on_join() {
        let mut room = Room::new(1);
        let list = |from: u32| (from..from + 21).map(entry).collect::<Vec<_>>();
        assert!(room.update(list(0), false));
        assert!(!room.update(list(1), false));
        assert!(!room.update(list(15), false));
        assert!(room.update(list(16), false));
        assert!(room.update(list(17), true));
        assert_eq!(room.window()[0].entry_id, 17);
        assert_eq!(room.revision(), 3);
    }

    #[test]
    fn publishing_tolerates_clock_corrections_and_skips_the_same_position() {
        let mut room = Room::new(1);
        let mut changed = |position_ms, at_relay_ms, playing| {
            room.changed(State {
                queue_rev: 1,
                entry_id: 2,
                position_ms,
                at_relay_ms,
                playing,
            })
        };
        assert!(changed(0, 5, true));
        assert!(!changed(1_100, 1_005, true));
        assert!(changed(1_101, 1_005, true));
        assert!(changed(1_101, 1_005, false));
        assert!(!changed(1_101, i64::MAX, false));
        assert!(changed(1_101, i64::MAX, true));
        assert!(changed(1_101, 0, true));
    }
}
