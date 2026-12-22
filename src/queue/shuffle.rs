//! Shuffling, which spreads each artist's and album's songs apart, and
//! turning it off again.

use std::collections::{HashMap, HashSet};

use super::{Queue, Spread};

/// Apply a permutation of source indices without another buffer of tracks.
/// Follow each cycle, marking its slots fixed as we go.
fn reorder<T>(items: &mut [T], mut sources: Vec<usize>) {
    debug_assert_eq!(items.len(), sources.len());
    for start in 0..sources.len() {
        let mut to = start;
        loop {
            let from = std::mem::replace(&mut sources[to], to);
            if from == start {
                break;
            }
            items.swap(to, from);
            to = from;
        }
    }
}

impl<T: Clone + Spread> Queue<T> {
    fn random(&mut self) -> u64 {
        // xorshift64
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        self.rng
    }

    pub fn random_below(&mut self, n: usize) -> usize {
        (self.random() % n.max(1) as u64) as usize
    }

    /// A plain Fisher-Yates shuffle from the queue's own generator.
    pub fn shuffle<U>(&mut self, items: &mut [U]) {
        for i in (1..items.len()).rev() {
            items.swap(i, self.random_below(i + 1));
        }
    }

    /// Uniform in [0, 1).
    fn unit(&mut self) -> f64 {
        (self.random() >> 11) as f64 / (1u64 << 53) as f64
    }

    pub(super) fn shuffle_after_current(&mut self) {
        let start = self.queued_end();
        let mut entries = std::mem::take(&mut self.entries);
        let rest = &mut entries[start..];
        // Queued ones cut off from the run, as by going back, shuffle with the list.
        for entry in rest.iter_mut() {
            entry.queued = false;
        }
        let items: Vec<&T> = rest.iter().map(|e| &e.item).collect();
        let order = self.spread(&items, &[T::artist, T::album]);
        reorder(rest, order);
        self.entries = entries;
        // The spread doesn't see the entry before `start`, so its artist may follow it.
        if start > 0 {
            let artist = self.entries[start - 1].item.artist();
            if let Some(other) = self.entries[start..]
                .iter()
                .position(|e| e.item.artist() != artist)
            {
                self.entries[start..=start + other].rotate_right(1);
            }
        }
    }

    /// A random order of `items` in which each key's items sit evenly apart
    /// from a random offset, with a little jitter, as a plain shuffle bunches
    /// them by chance; within a key, the next key is spread the same way.
    fn spread(&mut self, items: &[&T], keys: &[fn(&T) -> &str]) -> Vec<usize> {
        let Some((key, keys)) = keys.split_first() else {
            let mut order: Vec<usize> = (0..items.len()).collect();
            self.shuffle(&mut order);
            return order;
        };
        // Groups in order of first appearance, as a map's order would make the
        // draws below differ from run to run.
        let mut index = HashMap::new();
        let mut groups: Vec<Vec<usize>> = Vec::new();
        for (i, item) in items.iter().enumerate() {
            let g = *index.entry(key(item)).or_insert_with(|| {
                groups.push(Vec::new());
                groups.len() - 1
            });
            groups[g].push(i);
        }
        let mut placed = Vec::with_capacity(items.len());
        for group in groups {
            let members: Vec<&T> = group.iter().map(|&i| items[i]).collect();
            let order = self.spread(&members, keys);
            let gap = 1.0 / group.len() as f64;
            let offset = self.unit();
            for (n, m) in order.into_iter().enumerate() {
                let jitter = 0.4 * self.unit() - 0.2;
                placed.push(((n as f64 + offset + jitter) * gap, group[m]));
            }
        }
        placed.sort_by(|a, b| a.0.total_cmp(&b.0));
        placed.into_iter().map(|(_, i)| i).collect()
    }

    // A fresh playlist, including any continuation pages, normally has
    // consecutive uids. Check for a complete permutation before swapping:
    // a missing or repeated uid would leave a cycle without a destination.
    fn consecutive_order(&self, order: &[u64]) -> Option<Vec<usize>> {
        let &first = order.first()?;
        if order.len() != self.entries.len()
            || !order.iter().copied().eq((first..).take(order.len()))
        {
            return None;
        }
        let mut sources = vec![usize::MAX; order.len()];
        for (i, entry) in self.entries.iter().enumerate() {
            let slot = sources.get_mut(entry.uid.checked_sub(first)? as usize)?;
            if *slot != usize::MAX {
                return None;
            }
            *slot = i;
        }
        Some(sources)
    }

    // Each entry from the saved order brings along the songs queued or
    // recommended immediately after it. Walk backwards to find the end of
    // each such run. An unranked prefix stays at the front.
    fn edited_order(&self, order: &[u64]) -> Vec<usize> {
        let mut rank: HashMap<_, _> = order.iter().enumerate().map(|(i, &uid)| (uid, i)).collect();
        let mut runs = vec![0..0; order.len()];
        let mut end = self.entries.len();
        for (i, entry) in self.entries.iter().enumerate().rev() {
            if let Some(r) = rank.remove(&entry.uid) {
                runs[r] = i..end;
                end = i;
            }
        }
        let mut sources = Vec::with_capacity(self.entries.len());
        sources.extend(0..end);
        for run in runs {
            sources.extend(run);
        }
        sources
    }

    pub fn set_shuffle(&mut self, on: bool) {
        match (on, self.unshuffled.is_some()) {
            (true, false) => {
                self.revision += 1;
                self.unshuffled = Some(self.entries.iter().map(|e| e.uid).collect());
                self.shuffle_after_current();
            }
            (false, true) => {
                self.revision += 1;
                let order = self.unshuffled.take().unwrap_or_default();
                let sources = self
                    .consecutive_order(&order)
                    .unwrap_or_else(|| self.edited_order(&order));
                self.current = self
                    .current
                    .and_then(|c| sources.iter().position(|&i| i == c));
                reorder(&mut self.entries, sources);
            }
            _ => {}
        }
    }

    /// While shuffled, each item goes in at random among the entries still to
    /// play, and goes last should shuffle be turned off.
    pub fn extend(&mut self, items: impl IntoIterator<Item = T>) {
        // Behind the entries played next or recommended right after the
        // current, which the order doesn't know, so they still play next.
        let mut start = self.unshuffled.as_ref().map(|order| {
            if order.len() == self.entries.len() {
                return self.queued_end();
            }
            let known: HashSet<u64> = order.iter().copied().collect();
            let after = self.current.map_or(0, |c| c + 1);
            after
                + self.entries[after..]
                    .iter()
                    .take_while(|e| !known.contains(&e.uid) || e.queued)
                    .count()
        });
        // For a page of tracks, insert just the indices and move the tracks
        // once the order is known. Small additions can slide directly into
        // place more cheaply than permuting the whole remaining queue.
        let items = items.into_iter();
        let count = items.size_hint().0;
        let mut plan = start.filter(|_| count >= 16).map(|base| {
            let remaining = self.entries.len() - base;
            let mut sources = Vec::with_capacity(remaining + count);
            sources.extend(0..remaining);
            (base, sources)
        });
        for item in items {
            let entry = self.entry(item);
            let at = match (start, &mut self.unshuffled) {
                (Some(start), Some(order)) => {
                    order.push(entry.uid);
                    // A few draws for a place not beside the same artist, as
                    // spreading again would reorder what is already shown.
                    let mut at = start;
                    for _ in 0..4 {
                        at = start + self.random_below(self.entries.len() - start + 1);
                        if !self.beside(at, entry.item.artist(), plan.as_ref()) {
                            break;
                        }
                    }
                    at
                }
                _ => self.entries.len(),
            };
            if let Some((base, sources)) = &mut plan {
                sources.insert(at - *base, sources.len());
                self.entries.push(entry);
            } else {
                self.entries.insert(at, entry);
            }
            if self.current.is_none() {
                self.current = Some(at);
                // The rest go after it, or one landing in front would take its place.
                start = start.map(|_| at + 1);
            }
        }
        if let Some((base, sources)) = plan {
            reorder(&mut self.entries[base..], sources);
        }
    }

    // Look up neighbours in the planned order, including the last song
    // before the suffix being shuffled.
    fn beside(&self, at: usize, artist: &str, plan: Option<&(usize, Vec<usize>)>) -> bool {
        let same = |i: usize| {
            let source = match plan {
                Some((base, sources)) if i >= *base => base + sources[i - base],
                _ => i,
            };
            self.entries[source].item.artist() == artist
        };
        (at > 0 && same(at - 1)) || (at < self.entries.len() && same(at))
    }
}
