//! The bytes held, by 1 MB block, and which range the download fetches next,
//! so a long stream can keep only the blocks around the read position.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use super::{CHUNK, INITIAL_RANGE_LEN, KEEP_AHEAD, KEEP_BEHIND, SECOND_RANGE_LEN};

pub(super) type Block = Arc<Vec<u8>>;

#[derive(Default)]
pub(super) struct State {
    /// Sparse block map keyed by 1 MiB block index so seeking on huge totals never OOMs.
    pub(super) blocks: BTreeMap<u64, Block>,
    /// Complete blocks spilled to the temporary spill file and freed from `blocks`.
    pub(super) spilled: BTreeSet<u64>,
    /// Block currently being written to the spill file off-lock.
    pub(super) spilling: Option<u64>,
    /// Only non-windowed streams keep every byte from zero to this offset.
    pub(super) prefix_end: u64,
    pub(super) total: u64,
    /// Where the reader last read, which the download serves first.
    pub(super) pos: u64,
    /// Keeps only the blocks around `pos`, as the stream is too long to hold.
    pub(super) window: bool,
    pub(super) readers: usize,
    /// Every reader has gone, so a window has nothing left to follow.
    pub(super) abandoned: bool,
    /// Every byte is held.
    pub(super) done: bool,
    pub(super) cancelled: bool,
    pub(super) error: Option<String>,
    /// The error is the connection's, which outlasted `RIDE_OUT`.
    pub(super) dropped: bool,
}

impl State {
    pub(super) fn block_size(&self, block: u64) -> usize {
        match self.total {
            0 => CHUNK as usize,
            total => total.saturating_sub(block.saturating_mul(CHUNK)).min(CHUNK) as usize,
        }
    }

    pub(super) fn is_spilled(&self, block: u64) -> bool {
        self.spilled.contains(&block)
    }

    pub(super) fn mark_spilled(&mut self, block: u64) {
        self.spilled.insert(block);
    }

    pub(super) fn held(&self, block: u64) -> usize {
        if self.is_spilled(block) || self.spilling == Some(block) {
            self.block_size(block)
        } else {
            self.blocks.get(&block).map_or(0, |bytes| bytes.len())
        }
    }

    /// The end of the bytes held unbroken from `pos`, or `pos` if its byte is missing.
    pub(super) fn run_end(&self, pos: u64) -> u64 {
        if !self.window && pos <= self.prefix_end {
            return self.prefix_end;
        }
        let mut block = pos / CHUNK;
        loop {
            let held = self.held(block);
            if held < CHUNK as usize {
                return block
                    .saturating_mul(CHUNK)
                    .saturating_add(held as u64)
                    .max(pos);
            }
            block += 1;
        }
    }

    /// Where the next range starts: the read position's block and on from it,
    /// then any gap from the start unless windowed. `None` once all a window may hold is.
    pub(super) fn next_range(&self) -> Option<u64> {
        if self.total == 0 {
            return Some(self.run_end(0));
        }
        let from = (self.pos / CHUNK).min(self.total.div_ceil(CHUNK) - 1);
        self.within_reach(self.run_end(from.saturating_mul(CHUNK)), u64::MAX)
    }

    /// Predicts the next range after `filled_start..filled_end` finishes, for pipelining.
    pub(super) fn next_range_after(&self, filled_start: u64, filled_end: u64) -> Option<u64> {
        let pending = self.next_range()?;
        if !(filled_start..filled_end).contains(&pending) {
            return Some(pending);
        }
        let next = self.run_end(filled_end);
        if self.total == 0 {
            return Some(next);
        }
        self.within_reach(next, filled_start)
    }

    // `next` while the window or stream still takes it, else the first gap from the start
    // when that lies before `wrap_before`. Needs a known total.
    fn within_reach(&self, next: u64, wrap_before: u64) -> Option<u64> {
        if self.window {
            let count = self.total.div_ceil(CHUNK);
            let from = (self.pos / CHUNK).min(count - 1);
            let ahead_limit = from
                .saturating_add(KEEP_AHEAD as u64)
                .min(count)
                .saturating_mul(CHUNK)
                .min(self.total);
            return (next < ahead_limit).then_some(next);
        }
        if next < self.total {
            return Some(next);
        }
        let prefix = self.run_end(0);
        (prefix < wrap_before && prefix < self.total).then_some(prefix)
    }

    /// Detaches a window's blocks away from the read position so callers can free them outside the lock.
    pub(super) fn evict(&mut self, freed: &mut Vec<Block>) {
        // Once the worker exits there's nobody to fetch evicted blocks again.
        if !self.window || self.done || self.error.is_some() {
            return;
        }
        let keep = self.window_blocks();
        freed.extend(
            self.blocks
                .extract_if(.., |b, _| !keep.contains(b))
                .map(|(_, block)| block),
        );
    }

    /// A seek away and back can evict the start of an in-flight reply.
    pub(super) fn accepts(&self, at: u64) -> bool {
        let b = at / CHUNK;
        !self.cancelled
            && (!self.window
                || (self.window_blocks().contains(&b) && self.held(b) == (at % CHUNK) as usize))
    }

    fn window_blocks(&self) -> std::ops::Range<u64> {
        let from = self.pos / CHUNK;
        from.saturating_sub(KEEP_BEHIND as u64)..from + KEEP_AHEAD as u64
    }

    /// Adds `bytes` at `at`, which follows what its block holds.
    pub(super) fn put(&mut self, mut at: u64, mut bytes: &[u8]) {
        let start = at;
        while !bytes.is_empty() {
            let b = at / CHUNK;
            let size = self.block_size(b);
            if self.is_spilled(b) || self.spilling == Some(b) {
                let skip = bytes.len().min(CHUNK as usize - (at % CHUNK) as usize);
                bytes = &bytes[skip..];
                // The entire block is held even if the incoming slice ends partway through it.
                at = (b * CHUNK).saturating_add(size as u64);
                continue;
            }
            let entry = self.blocks.entry(b).or_default();
            let block = Arc::make_mut(entry);
            debug_assert_eq!(at, b * CHUNK + block.len() as u64);
            let n = bytes.len().min(CHUNK as usize - block.len());
            let new_len = block.len() + n;
            // Reserve no more than the next possible pause or queue boundary.
            if b > 0 || new_len > SECOND_RANGE_LEN as usize || size <= INITIAL_RANGE_LEN as usize {
                block.reserve_exact(size.saturating_sub(block.len()));
            } else if new_len > block.capacity() {
                let boundary = if new_len <= INITIAL_RANGE_LEN as usize {
                    INITIAL_RANGE_LEN
                } else {
                    SECOND_RANGE_LEN
                };
                let cap = (block.capacity() * 2)
                    .min(boundary as usize)
                    .min(size)
                    .max(new_len);
                block.reserve_exact(cap - block.len());
            }
            block.extend_from_slice(&bytes[..n]);
            bytes = &bytes[n..];
            at += n as u64;
        }
        // Only a block boundary can join a run fetched after a seek.
        if !self.window && start <= self.prefix_end && at > self.prefix_end {
            self.prefix_end = if at.is_multiple_of(CHUNK) {
                self.run_end(at)
            } else {
                at
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::source::tests::{MB, fill};

    fn sized(total: u64) -> State {
        State {
            total,
            ..State::default()
        }
    }

    #[test]
    fn fetches_a_seek_first_then_fills_the_gaps() {
        let mut state = sized(5 * MB + 100);
        state.put(0, &[0; 64 * 1024]);
        assert_eq!(state.next_range(), Some(64 * 1024), "on from the head");
        state.pos = 3 * MB + 10;
        assert_eq!(state.next_range(), Some(3 * MB), "the seek's block first");
        state.put(3 * MB, &[3; 1000]);
        assert_eq!(
            state.next_range(),
            Some(3 * MB + 1000),
            "then the rest of it"
        );
        fill(&mut state, 3);
        fill(&mut state, 4);
        assert_eq!(state.next_range(), Some(5 * MB), "on to the end");
        fill(&mut state, 5);
        assert_eq!(state.next_range(), Some(64 * 1024), "then the gap before");
        assert_eq!(state.run_end(state.pos), state.total);
        assert_eq!(state.run_end(MB), MB, "nothing held there");
        for block in 0..3 {
            fill(&mut state, block);
        }
        assert_eq!(state.next_range(), None);
        assert_eq!(state.run_end(0), state.total, "all of it");
    }

    #[test]
    fn a_stream_of_unknown_length_runs_on_across_blocks() {
        let mut state = State::default();
        state.put(0, &vec![1; MB as usize + 5]);
        assert_eq!(state.blocks.len(), 2);
        assert_eq!(state.next_range(), Some(MB + 5));
    }

    #[test]
    fn prefix_joins_a_partial_tail_and_stops_counting_evicted_bytes() {
        let mut state = sized(6 * MB);
        state.put(0, &[1; 17]);
        state.put(3 * MB, &[2; 23]);
        fill(&mut state, 2);
        fill(&mut state, 0);
        assert_eq!(state.run_end(0), MB, "the gap is still open");
        assert_eq!(state.run_end(2 * MB + 5), 3 * MB + 23);

        fill(&mut state, 1);
        assert_eq!(state.run_end(0), 3 * MB + 23, "joined the tail");
        state.put(3 * MB + 23, &[3; 13]);
        assert_eq!(state.run_end(MB), 3 * MB + 36);

        // Spill failure on an eager stream can turn a growing prefix into a window.
        state.window = true;
        state.pos = 3 * MB;
        state.evict(&mut Vec::new());
        assert_eq!(state.run_end(0), 0);
        assert_eq!(state.run_end(state.pos), 3 * MB + 36);
    }

    #[test]
    fn prefix_counts_the_whole_spilled_block_after_an_overlap() {
        let mut state = sized(3 * MB + 17);
        state.mark_spilled(1);
        state.mark_spilled(3);
        state.put(0, &vec![0; MB as usize + 1]);
        assert_eq!(state.run_end(0), 2 * MB);
        state.put(2 * MB, &vec![1; MB as usize + 1]);
        assert_eq!(state.run_end(0), state.total);
    }

    #[test]
    fn a_window_holds_only_blocks_around_the_reader() {
        let mut state = State {
            window: true,
            ..sized(100 * MB)
        };
        let (at, half) = (30, KEEP_AHEAD / 2);
        for block in 0..(at + half) as u64 {
            fill(&mut state, block);
        }
        state.pos = at as u64 * MB;
        state.evict(&mut Vec::new());
        let held: Vec<_> = (0..100u64).filter(|&b| state.held(b) > 0).collect();
        assert_eq!(
            held,
            ((at - KEEP_BEHIND) as u64..(at + half) as u64).collect::<Vec<_>>()
        );
        assert_eq!(
            state.next_range(),
            Some((at + half) as u64 * MB),
            "ahead, not the gap behind"
        );
        for block in (at + half) as u64..(at + KEEP_AHEAD) as u64 {
            fill(&mut state, block);
        }
        assert_eq!(state.next_range(), None, "far enough ahead");
        state.pos = 5 * MB;
        state.evict(&mut Vec::new());
        assert!(
            state
                .blocks
                .range((5 + KEEP_AHEAD) as u64..)
                .next()
                .is_none(),
            "dropped ahead too"
        );
        assert_eq!(
            state.next_range(),
            Some(5 * MB),
            "a seek back fetches again"
        );
    }

    #[test]
    fn long_file_sought_past_start_fetches_prefix_once_tail_is_held() {
        let mut state = sized(14 * MB);
        state.pos = 3 * MB;
        for block in 3..13 {
            assert_eq!(state.next_range(), Some(block * MB));
            fill(&mut state, block);
        }
        assert_eq!(state.next_range(), Some(13 * MB), "the tail first");
        fill(&mut state, 13);
        assert_eq!(state.next_range(), Some(0), "then wraps to the prefix");
        for block in 0..3 {
            assert_eq!(state.next_range(), Some(block * MB));
            fill(&mut state, block);
        }
        assert_eq!(state.next_range(), None);
    }

    #[test]
    fn block_zero_avoids_eager_one_mib_reservation_for_small_puts() {
        let mut state = sized(4 * MB);
        state.put(0, &[1; 64 * 1024]);
        assert_eq!(state.blocks[&0].capacity(), 64 * 1024);
        state.put(64 * 1024, &[2; 192 * 1024]);
        assert_eq!(state.blocks[&0].capacity(), 256 * 1024);
        for at in (256 * 1024..512 * 1024).step_by(64 * 1024) {
            state.put(at, &[3; 64 * 1024]);
        }
        assert_eq!(state.blocks[&0].capacity(), 512 * 1024);
        state.put(512 * 1024, &[4; 64 * 1024]);
        assert_eq!(state.blocks[&0].capacity(), MB as usize);
    }

    #[test]
    fn sparse_storage_handles_huge_seek_offsets_and_pipelined_prediction() {
        // 1 TiB total with a seek near the end allocates only one map entry.
        let total = 1024 * 1024 * MB;
        let mut state = sized(total);
        let far = total - 2 * MB;
        state.pos = far;
        assert_eq!(state.next_range(), Some(far));
        state.put(far, &[9; 1024]);
        assert_eq!(state.blocks.len(), 1);
        assert_eq!(state.next_range(), Some(far + 1024));
        assert_eq!(state.next_range_after(far + 1024, far + MB), Some(far + MB));
        // Finishing the final tail wraps around to byte 0.
        assert_eq!(state.next_range_after(far + 1024, total), Some(0));
    }
}
