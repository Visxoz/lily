//! Fixed-capacity O(1) LRU cache backed by a slot arena so lookups and
//! evictions never shift vectors or allocate per node.

use std::{borrow::Borrow, collections::HashMap, hash::Hash};

#[derive(Clone)]
struct Slot<K, V> {
    entry: Option<(K, V)>,
    prev: Option<usize>,
    next: Option<usize>,
}

/// Arena-backed LRU cache keeping the oldest entry at `head` and newest at `tail`.
#[derive(Clone)]
pub struct LruCache<K, V> {
    slots: Vec<Slot<K, V>>,
    index: HashMap<K, usize>,
    head: Option<usize>,
    tail: Option<usize>,
    free_head: Option<usize>,
    limit: usize,
}

impl<K: Eq + Hash + Clone, V> LruCache<K, V> {
    pub fn new(limit: usize) -> Self {
        let limit = limit.max(1);
        Self {
            slots: Vec::new(),
            index: HashMap::new(),
            head: None,
            tail: None,
            free_head: None,
            limit,
        }
    }

    pub fn len(&self) -> usize {
        self.index.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    #[cfg(test)]
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Reads `key` and marks it most-recently used.
    pub fn get<Q>(&mut self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let idx = *self.index.get(key)?;
        self.move_to_tail(idx);
        self.slots[idx].entry.as_ref().map(|(_, v)| v)
    }

    /// Reads `key` without changing recency order.
    pub fn peek<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let idx = *self.index.get(key)?;
        self.slots[idx].entry.as_ref().map(|(_, v)| v)
    }

    /// Inserts or updates `key`, moving it to the MRU tail and returning any evicted LRU entry.
    pub fn set(&mut self, key: K, value: V) -> Option<(K, V)> {
        if let Some(&idx) = self.index.get(&key) {
            if let Some((_, slot_val)) = self.slots[idx].entry.as_mut() {
                *slot_val = value;
            }
            self.move_to_tail(idx);
            return None;
        }
        // Evict before allocating so `slots.len()` never exceeds `limit`.
        let evicted = (self.index.len() >= self.limit)
            .then(|| self.pop_head())
            .flatten();
        let idx = self.alloc_slot(key.clone(), value);
        self.push_tail(idx);
        self.index.insert(key, idx);
        evicted
    }

    /// Removes `key`, returning its value if present.
    pub fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let idx = self.index.remove(key)?;
        self.unlink(idx);
        let (_, val) = self.slots[idx].entry.take()?;
        self.recycle_slot(idx);
        Some(val)
    }

    /// Empties the cache and frees arena storage.
    pub fn clear(&mut self) {
        self.slots.clear();
        self.slots.shrink_to_fit();
        self.index.clear();
        self.index.shrink_to_fit();
        self.head = None;
        self.tail = None;
        self.free_head = None;
    }

    // Compacts free arena holes and releases spare slot and map capacity.
    pub fn shrink_to_fit(&mut self) {
        if self.index.is_empty() {
            self.clear();
            return;
        }
        if self.slots.len() > self.index.len() {
            let mut compact = Vec::with_capacity(self.index.len());
            let mut cursor = self.head;
            while let Some(idx) = cursor {
                let next = self.slots[idx].next;
                if let Some((k, v)) = self.slots[idx].entry.take() {
                    let new_idx = compact.len();
                    if let Some(pos) = self.index.get_mut(&k) {
                        *pos = new_idx;
                    }
                    let prev = new_idx.checked_sub(1);
                    compact.push(Slot {
                        entry: Some((k, v)),
                        prev,
                        next: None,
                    });
                    if let Some(p) = prev {
                        compact[p].next = Some(new_idx);
                    }
                }
                cursor = next;
            }
            self.head = (!compact.is_empty()).then_some(0);
            self.tail = compact.len().checked_sub(1);
            self.free_head = None;
            self.slots = compact;
        }
        self.slots.shrink_to_fit();
        self.index.shrink_to_fit();
    }

    /// Keeps only entries where `keep(k, v)` is true, preserving recency order.
    pub fn retain(&mut self, mut keep: impl FnMut(&K, &V) -> bool) {
        let mut cursor = self.head;
        while let Some(idx) = cursor {
            let next = self.slots[idx].next;
            let drop_it = self.slots[idx]
                .entry
                .as_ref()
                .is_some_and(|(k, v)| !keep(k, v));
            if drop_it {
                self.unlink(idx);
                if let Some((k, _)) = self.slots[idx].entry.take() {
                    self.index.remove(&k);
                }
                self.recycle_slot(idx);
            }
            cursor = next;
        }
    }

    /// Iterates entries from oldest (LRU) to newest (MRU).
    pub fn iter(&self) -> Iter<'_, K, V> {
        Iter {
            slots: &self.slots,
            cursor: self.head,
        }
    }

    fn alloc_slot(&mut self, key: K, value: V) -> usize {
        if let Some(idx) = self.free_head {
            self.free_head = self.slots[idx].next;
            self.slots[idx] = Slot {
                entry: Some((key, value)),
                prev: None,
                next: None,
            };
            idx
        } else {
            let idx = self.slots.len();
            self.slots.push(Slot {
                entry: Some((key, value)),
                prev: None,
                next: None,
            });
            idx
        }
    }

    fn recycle_slot(&mut self, idx: usize) {
        self.slots[idx].prev = None;
        self.slots[idx].next = self.free_head;
        self.free_head = Some(idx);
    }

    fn push_tail(&mut self, idx: usize) {
        self.slots[idx].prev = self.tail;
        self.slots[idx].next = None;
        match self.tail {
            Some(old_tail) => self.slots[old_tail].next = Some(idx),
            None => self.head = Some(idx),
        }
        self.tail = Some(idx);
    }

    fn unlink(&mut self, idx: usize) {
        let prev = self.slots[idx].prev.take();
        let next = self.slots[idx].next.take();
        match prev {
            Some(p) => self.slots[p].next = next,
            None => self.head = next,
        }
        match next {
            Some(n) => self.slots[n].prev = prev,
            None => self.tail = prev,
        }
    }

    fn move_to_tail(&mut self, idx: usize) {
        if self.tail == Some(idx) {
            return;
        }
        self.unlink(idx);
        self.push_tail(idx);
    }

    fn pop_head(&mut self) -> Option<(K, V)> {
        let head = self.head?;
        self.unlink(head);
        let (k, v) = self.slots[head].entry.take()?;
        self.index.remove(&k);
        self.recycle_slot(head);
        Some((k, v))
    }
}

pub struct Iter<'a, K, V> {
    slots: &'a [Slot<K, V>],
    cursor: Option<usize>,
}

impl<'a, K, V> Iterator for Iter<'a, K, V> {
    type Item = (&'a K, &'a V);

    fn next(&mut self) -> Option<Self::Item> {
        let idx = self.cursor?;
        self.cursor = self.slots[idx].next;
        self.slots[idx].entry.as_ref().map(|(k, v)| (k, v))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evicts_lru_and_recycles_arena_slots() {
        let mut cache = LruCache::new(3);
        assert!(cache.is_empty());
        assert_eq!(cache.limit(), 3);
        assert_eq!(cache.set("a".to_owned(), 1), None);
        assert_eq!(cache.set("b".to_owned(), 2), None);
        assert_eq!(cache.set("c".to_owned(), 3), None);
        // Touching "a" makes "b" the oldest entry.
        assert_eq!(cache.get("a"), Some(&1));
        assert_eq!(cache.peek("b"), Some(&2));
        assert_eq!(cache.set("d".to_owned(), 4), Some(("b".to_owned(), 2)));
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.slots.len(), 3, "arena never grows past limit");
        let order: Vec<_> = cache.iter().map(|(k, v)| (k.as_str(), *v)).collect();
        assert_eq!(order, vec![("c", 3), ("a", 1), ("d", 4)]);

        assert_eq!(cache.remove("a"), Some(1));
        assert_eq!(cache.set("e".to_owned(), 5), None);
        assert_eq!(cache.slots.len(), 3);
    }

    #[test]
    fn retain_and_clear_preserve_links() {
        let mut cache = LruCache::new(4);
        for i in 0..4 {
            cache.set(i, i * 10);
        }
        cache.set(1, 99);
        cache.retain(|&k, &v| k != 0 && v != 20);
        cache.shrink_to_fit();
        assert_eq!(cache.slots.len(), 2);
        let keys: Vec<_> = cache.iter().map(|(&k, &v)| (k, v)).collect();
        assert_eq!(keys, vec![(3, 30), (1, 99)]);
        assert_eq!(cache.get(&3), Some(&30));
        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.slots.capacity(), 0);
        assert_eq!(cache.index.capacity(), 0);
        assert_eq!(cache.iter().count(), 0);
    }
}
