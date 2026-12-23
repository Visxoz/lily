//! Edits from the queue panel and the player: songs put in, taken out and
//! moved, the current index following the song playing.

use std::collections::HashSet;

use super::{Entry, Identity, Origin, Queue, Spread};

enum Selection {
    One(usize),
    Many(Vec<bool>, usize),
}

impl<T: Clone + Spread> Queue<T> {
    /// The uid the next entry put in gets, so two reads bound the entries
    /// put in between them.
    pub fn uid_mark(&self) -> u64 {
        self.next_uid + 1
    }

    /// The current entry's uid, which stays its own as entries move.
    pub fn current_uid(&self) -> Option<u64> {
        self.current.map(|c| self.entries[c].uid)
    }

    pub fn uid(&self, index: usize) -> Option<u64> {
        self.entries.get(index).map(|e| e.uid)
    }

    pub fn find_uid(&self, uid: u64) -> Option<usize> {
        self.entries.iter().position(|e| e.uid == uid)
    }

    /// With their uids, which stay theirs as entries move.
    pub fn entries_after_with_uid(&self, index: usize) -> impl Iterator<Item = (u64, &T)> {
        index
            .checked_add(1)
            .and_then(|start| self.entries.get(start..))
            .into_iter()
            .flatten()
            .map(|e| (e.uid, &e.item))
    }

    /// The entries put in within `uids`, with Smart Shuffle's put in since
    /// its start.
    pub fn added(&self, uids: &std::ops::Range<u64>) -> Vec<usize> {
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, e)| uids.contains(&e.uid) || (e.recommended && e.uid >= uids.start))
            .map(|(i, _)| i)
            .collect()
    }

    pub fn mark_recommended(&mut self, indices: impl IntoIterator<Item = usize>) {
        for index in indices {
            if let Some(entry) = self.entries.get_mut(index)
                && !entry.recommended
            {
                entry.recommended = true;
                self.content_changes += 1;
            }
        }
    }

    /// Never the current, which a hand-edited session could name.
    pub fn mark_queued(&mut self, indices: impl IntoIterator<Item = usize>) {
        for index in indices {
            if Some(index) != self.current
                && let Some(entry) = self.entries.get_mut(index)
                && !entry.queued
            {
                entry.queued = true;
                self.content_changes += 1;
            }
        }
    }

    pub fn mark_origin(&mut self, indices: impl IntoIterator<Item = usize>, origin: Origin) {
        for index in indices {
            if let Some(entry) = self.entries.get_mut(index) {
                entry.origin = Some(origin);
                self.content_changes += 1;
            }
        }
    }

    /// Does nothing unless `index` is after the current track.
    pub fn insert_recommended(&mut self, index: usize, item: T) {
        let Some(current) = self.current else { return };
        if index <= current || index > self.entries.len() {
            return;
        }
        let mut entry = self.entry(item);
        entry.recommended = true;
        self.entries.insert(index, entry);
    }

    /// Keeps the one playing and the user's own order. Returns whether any was removed.
    pub fn remove_recommended(&mut self) -> bool {
        let Some(current) = self.current else {
            return false;
        };
        let before = self.entries.len();
        let removed_before = self.entries[..current]
            .iter()
            .filter(|e| e.recommended)
            .count();
        let mut removed_uids = self.unshuffled.is_some().then(HashSet::new);
        let mut index = 0;
        self.entries.retain(|e| {
            let keep = !e.recommended || index == current;
            if !keep && let Some(uids) = &mut removed_uids {
                uids.insert(e.uid);
            }
            index += 1;
            keep
        });
        if self.entries.len() == before {
            return false;
        }
        if let (Some(order), Some(uids)) = (&mut self.unshuffled, removed_uids) {
            order.retain(|u| !uids.contains(u));
        }
        self.revision += 1;
        self.current = Some(current - removed_before);
        self.maybe_shrink();
        true
    }

    /// User-queued songs go right after the current one, ahead of earlier
    /// queued songs when `next` and behind them otherwise. Returns where they went.
    pub fn enqueue(&mut self, items: impl IntoIterator<Item = T>, next: bool) -> usize {
        let at = if next {
            self.current.map_or(self.entries.len(), |c| c + 1)
        } else {
            self.queued_end()
        };
        let mut items = items.into_iter().peekable();
        if items.peek().is_none() {
            return at;
        }
        let had_current = self.current.is_some();
        let mut added = Vec::new();
        for item in items {
            let mut entry = self.entry(item);
            entry.queued = had_current || !added.is_empty();
            added.push(entry);
        }
        self.entries.splice(at..at, added);
        if !had_current {
            self.current = Some(at);
        }
        at
    }

    #[cfg(test)]
    pub fn play_next(&mut self, item: T) {
        self.enqueue([item], true);
    }

    #[cfg(test)]
    pub fn push(&mut self, item: T) {
        self.enqueue([item], false);
    }

    // Only a selection of two or more distinct songs needs a bitmap to
    // deduplicate the rows and visit them in queue order.
    fn selection(
        &self,
        indices: impl IntoIterator<Item = usize>,
        current: usize,
    ) -> Option<Selection> {
        let mut rows = indices
            .into_iter()
            .filter(|&i| i != current && i < self.entries.len());
        let first = rows.next()?;
        let Some(second) = rows.find(|&i| i != first) else {
            return Some(Selection::One(first));
        };
        let mut selected = vec![false; self.entries.len()];
        selected[first] = true;
        selected[second] = true;
        let mut count = 2;
        for row in rows {
            count += usize::from(!selected[row]);
            selected[row] = true;
        }
        Some(Selection::Many(selected, count))
    }

    /// Never removes the current entry. Returns what went, in order, to put back.
    pub fn remove_many(&mut self, indices: impl IntoIterator<Item = usize>) -> Taken<T> {
        let mut taken = Taken {
            entries: Vec::new(),
            unshuffled: TakenOrder::None,
            revision: self.revision,
        };
        let Some(current) = self.current else {
            return taken;
        };
        match self.selection(indices, current) {
            None => return taken,
            Some(Selection::One(i)) => taken.entries = vec![(i, self.entries.remove(i))],
            Some(Selection::Many(drop, count)) => {
                let mut kept = Vec::with_capacity(self.entries.len() - count);
                taken.entries.reserve_exact(count);
                for (index, entry) in std::mem::take(&mut self.entries).into_iter().enumerate() {
                    if drop[index] {
                        taken.entries.push((index, entry));
                    } else {
                        kept.push(entry);
                    }
                }
                self.entries = kept;
            }
        }
        if let Some(order) = &mut self.unshuffled {
            if let [(_, entry)] = taken.entries.as_slice() {
                if let Some(pos) = order.iter().position(|&u| u == entry.uid) {
                    order.remove(pos);
                    taken.unshuffled = TakenOrder::Single(pos, entry.uid);
                }
            } else {
                taken.unshuffled = TakenOrder::Full(order.clone());
                let uids: HashSet<u64> = taken.entries.iter().map(|(_, e)| e.uid).collect();
                order.retain(|u| !uids.contains(u));
            }
        }
        self.revision += 1;
        taken.revision = self.revision;
        let before = taken.indices().take_while(|&i| i < current).count();
        self.current = Some(current - before);
        self.maybe_shrink();
        taken
    }

    /// Puts back what `remove_many` or `clear_upcoming` took, only while
    /// nothing else changed the entries since. The current one stays current.
    pub fn put_back(&mut self, taken: Taken<T>) -> bool {
        if taken.revision != self.revision || taken.entries.is_empty() {
            return false;
        }
        // A song may have ended since the removal. Follow the live cursor.
        let mut removed = taken.entries.into_iter();
        if removed.len() == 1 {
            let (at, entry) = removed.next().unwrap();
            self.entries.insert(at.min(self.entries.len()), entry);
            self.current = self.current.map(|i| i + usize::from(i >= at));
        } else {
            let current = self.current_uid();
            let mut kept = std::mem::take(&mut self.entries).into_iter();
            let mut entries = Vec::with_capacity(kept.len() + removed.len());
            for (at, entry) in removed {
                entries.extend(kept.by_ref().take(at.saturating_sub(entries.len())));
                entries.push(entry);
            }
            entries.extend(kept);
            self.entries = entries;
            self.current = current.and_then(|uid| self.find_uid(uid));
        }
        match taken.unshuffled {
            TakenOrder::None => {}
            TakenOrder::Single(pos, uid) => {
                if let Some(order) = &mut self.unshuffled {
                    order.insert(pos.min(order.len()), uid);
                }
            }
            TakenOrder::Full(order) => {
                self.unshuffled = Some(order);
            }
        }
        self.revision += 1;
        true
    }

    /// The current index follows the current track, which may itself move.
    pub fn move_to(&mut self, from: usize, to: usize) -> bool {
        if from == to || from >= self.entries.len() || to >= self.entries.len() {
            return false;
        }
        self.revision += 1;
        if from < to {
            self.entries[from..=to].rotate_left(1);
        } else {
            self.entries[to..=from].rotate_right(1);
        }
        if let Some(current) = self.current {
            self.current = Some(if current == from {
                to
            } else if from < current && current <= to {
                current - 1
            } else if to <= current && current < from {
                current + 1
            } else {
                current
            });
        }
        self.settle(to..to + 1);
        true
    }

    /// Keeps the entries' queue order. Returns whether anything moved or changed.
    pub fn play_next_many(&mut self, indices: impl IntoIterator<Item = usize>) -> bool {
        let Some(current) = self.current else {
            return false;
        };
        let (pick, picked) = match self.selection(indices, current) {
            None => return false,
            Some(Selection::One(from)) => {
                // Moving a past song up shifts the current one left.
                let to = if from < current { current } else { current + 1 };
                if from != to {
                    return self.move_to(from, to);
                }
                return self.settle_next(to..to + 1);
            }
            Some(Selection::Many(pick, picked)) => (pick, picked),
        };
        let already_next = pick[..current].iter().all(|&p| !p)
            && pick[current + 1..].iter().take(picked).all(|&p| p);
        if already_next {
            return self.settle_next(current + 1..current + 1 + picked);
        }
        self.revision += 1;
        let mut kept = Vec::with_capacity(self.entries.len());
        let mut moved = Vec::with_capacity(picked);
        let mut after = Vec::with_capacity(self.entries.len() - current - 1);
        for (index, entry) in std::mem::take(&mut self.entries).into_iter().enumerate() {
            if pick[index] {
                moved.push(entry);
            } else if index <= current {
                kept.push(entry);
            } else {
                after.push(entry);
            }
        }
        let new_current = kept.len() - 1;
        self.current = Some(new_current);
        kept.append(&mut moved);
        kept.append(&mut after);
        self.entries = kept;
        self.settle(new_current + 1..new_current + 1 + picked);
        true
    }

    // Already next, so only a change of flags counts as an edit.
    fn settle_next(&mut self, rows: std::ops::Range<usize>) -> bool {
        let changed = self.settle(rows);
        if changed {
            self.revision += 1;
        }
        changed
    }

    /// Entries landing in the queued run right after the current join it,
    /// others leave it; returns whether any flag changed.
    fn settle(&mut self, landed: std::ops::Range<usize>) -> bool {
        let Some(current) = self.current else {
            return false;
        };
        let shuffled = self.unshuffled.is_some();
        let mut one = None;
        let mut many = (shuffled && landed.len() > 1).then(|| HashSet::with_capacity(landed.len()));
        let mut changed = false;
        for index in landed {
            if index == current || index >= self.entries.len() {
                continue;
            }
            let queued =
                index > current && (index == current + 1 || self.entries[index - 1].queued);
            let entry = &mut self.entries[index];
            changed |= entry.queued != queued || (queued && entry.recommended);
            entry.queued = queued;
            if queued {
                entry.recommended = false;
                if let Some(uids) = &mut many {
                    uids.insert(entry.uid);
                } else if shuffled {
                    one = Some(entry.uid);
                }
            }
        }
        // Unranked so turning shuffle off keeps them behind the current, in
        // one pass however many landed.
        if let Some(order) = &mut self.unshuffled {
            if let Some(uids) = many {
                order.retain(|u| !uids.contains(u));
            } else if let Some(uid) = one {
                order.retain(|&u| u != uid);
            }
        }
        changed
    }

    /// Puts `item` in place of every entry `matches` picks. Returns the indices replaced.
    pub fn replace(&mut self, matches: impl Fn(&T) -> bool, item: &T) -> Vec<usize> {
        self.update(|kept| {
            let hit = matches(kept);
            if hit {
                *kept = item.clone();
            }
            hit
        })
    }

    /// Runs `change` on every item, keeping their places, so the revision stays.
    /// Returns the indices of those it says it changed.
    pub fn update(&mut self, change: impl Fn(&mut T) -> bool) -> Vec<usize> {
        let mut changed = Vec::new();
        for (index, entry) in self.entries.iter_mut().enumerate() {
            if change(&mut entry.item) {
                changed.push(index);
                self.content_changes += 1;
            }
        }
        changed
    }

    /// Returns what went, to put back, unless nothing followed the current.
    pub fn clear_upcoming(&mut self) -> Option<Taken<T>> {
        let current = self.current?;
        let kept = current + 1;
        if kept >= self.entries.len() {
            return None;
        }
        let unshuffled = self
            .unshuffled
            .clone()
            .map_or(TakenOrder::None, TakenOrder::Full);
        self.revision += 1;
        if let Some(order) = &mut self.unshuffled {
            if kept == 1 {
                let uid = self.entries[0].uid;
                order.retain(|&u| u == uid);
            } else if self.entries.len() - kept < kept {
                let dropped: HashSet<u64> = self.entries[kept..].iter().map(|e| e.uid).collect();
                order.retain(|u| !dropped.contains(u));
            } else {
                let keep: HashSet<u64> = self.entries[..kept].iter().map(|e| e.uid).collect();
                order.retain(|u| keep.contains(u));
            }
        }
        let entries = (kept..).zip(self.entries.split_off(kept)).collect();
        self.maybe_shrink();
        Some(Taken {
            entries,
            unshuffled,
            revision: self.revision,
        })
    }
}

impl<T: Clone + Spread + Identity> Queue<T> {
    /// Add to queue leaves out songs already waiting; Play next moves them up instead.
    /// Returns where the songs went and whether any were moved.
    pub fn enqueue_unique(
        &mut self,
        items: impl IntoIterator<Item = T>,
        next: bool,
    ) -> (std::ops::Range<usize>, bool) {
        let mut items: Vec<T> = items.into_iter().collect();
        if items.is_empty() {
            return (0..0, false);
        }
        let mut keep = Vec::with_capacity(items.len());
        let dupes: Vec<usize> = {
            let waiting: &[Entry<T>] = self.current.map_or(&[], |c| &self.entries[c + 1..]);
            let mut seen = HashSet::with_capacity(items.len());
            for item in &items {
                keep.push(seen.insert(item.id()));
            }
            if next && let Some(current) = self.current {
                waiting
                    .iter()
                    .enumerate()
                    .filter_map(|(offset, e)| {
                        seen.contains(&e.item.id()).then_some(current + 1 + offset)
                    })
                    .collect()
            } else {
                let mut dropped = false;
                for e in waiting {
                    dropped |= seen.remove(&e.item.id());
                    if seen.is_empty() {
                        return (0..0, false);
                    }
                }
                if dropped {
                    for (item, kept) in items.iter().zip(&mut keep) {
                        if *kept && !seen.contains(&item.id()) {
                            *kept = false;
                        }
                    }
                }
                Vec::new()
            }
        };
        let mut keep = keep.into_iter();
        items.retain(|_| keep.next().unwrap_or(false));
        if items.is_empty() {
            return (0..0, false);
        }
        let removed = !dupes.is_empty();
        if removed {
            self.remove_many(dupes);
        }
        let added = items.len();
        let at = self.enqueue(items, next);
        (at..at + added, removed)
    }
}

/// How `Taken` restores `Queue::unshuffled` on `put_back` without cloning
/// the full order vector when a single track is removed.
enum TakenOrder {
    None,
    Single(usize, u64),
    Full(Vec<u64>),
}

/// Entries taken out of a queue, with where each was, its shuffle order
/// before and the revision they left it at.
pub struct Taken<T> {
    entries: Vec<(usize, Entry<T>)>,
    unshuffled: TakenOrder,
    revision: u64,
}

impl<T> Taken<T> {
    pub fn indices(&self) -> impl DoubleEndedIterator<Item = usize> + '_ {
        self.entries.iter().map(|&(at, _)| at)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}
