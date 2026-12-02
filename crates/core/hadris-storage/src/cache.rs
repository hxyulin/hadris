use alloc::boxed::Box;
use alloc::collections::BTreeMap;
#[cfg(any(feature = "sync", feature = "async"))]
use alloc::collections::BTreeSet;
use alloc::vec;
use alloc::vec::Vec;

use crate::BlockSize;

const NIL: usize = usize::MAX;

/// Most blocks one coalesced flush write carries.
#[cfg(any(feature = "sync", feature = "async"))]
pub(crate) const MAX_RUN: usize = 256;

#[derive(Debug)]
struct Entry {
    index: Option<u64>,
    data: Box<[u8]>,
    prev: usize,
    next: usize,
}

/// A bounded LRU of whole blocks. The caller invalidates cached blocks
/// whenever their contents on the underlying device may change.
#[derive(Debug)]
pub struct BlockCache {
    capacity: usize,
    block_size: usize,
    entries: Vec<Entry>,
    slots: BTreeMap<u64, usize>,
    head: usize,
    tail: usize,
}

impl BlockCache {
    /// Creates an empty cache. Zero capacity disables caching.
    pub fn new(capacity: usize, block_size: BlockSize) -> Self {
        Self {
            capacity,
            block_size: block_size.get() as usize,
            entries: Vec::new(),
            slots: BTreeMap::new(),
            head: NIL,
            tail: NIL,
        }
    }

    /// The maximum number of cached blocks.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Returns the cached block at `index` and marks it recently used.
    pub fn get(&mut self, index: u64) -> Option<&[u8]> {
        let slot = self.lookup(index)?;
        Some(self.data(slot))
    }

    /// Caches `bytes` at `index`, evicting the least recently used block if full.
    ///
    /// # Panics
    ///
    /// Panics if `bytes` does not hold exactly one block.
    pub fn insert(&mut self, index: u64, bytes: &[u8]) {
        assert_eq!(bytes.len(), self.block_size);
        if self.capacity == 0 {
            return;
        }
        let slot = self.lookup(index).unwrap_or_else(|| {
            let slot = self.replacement_slot();
            self.assign(slot, index);
            slot
        });
        self.data_mut(slot).copy_from_slice(bytes);
    }

    /// Drops all blocks in the range, retaining their buffers for later inserts.
    pub fn invalidate(&mut self, first: u64, count: u64) {
        if count == 0 {
            return;
        }
        let last = first.saturating_add(count - 1);
        while let Some(slot) = self.slots.range(first..=last).next().map(|(_, &slot)| slot) {
            self.forget(slot);
        }
    }

    /// Drops all cached blocks, retaining their buffers for later inserts.
    pub fn clear(&mut self) {
        self.retain(|_| false);
    }

    fn retain(&mut self, mut keep: impl FnMut(u64) -> bool) {
        for slot in 0..self.entries.len() {
            if self.entries[slot].index.is_some_and(|index| !keep(index)) {
                self.forget(slot);
            }
        }
    }

    pub(crate) fn lookup(&mut self, index: u64) -> Option<usize> {
        let slot = *self.slots.get(&index)?;
        self.touch(slot);
        Some(slot)
    }

    /// An unused slot or the least recently used slot once the cache is full.
    pub(crate) fn replacement_slot(&mut self) -> usize {
        if self.entries.len() == self.capacity
            || self.tail != NIL && self.entries[self.tail].index.is_none()
        {
            return self.tail;
        }
        let slot = self.entries.len();
        self.entries.push(Entry {
            index: None,
            data: vec![0; self.block_size].into_boxed_slice(),
            prev: NIL,
            next: NIL,
        });
        self.push_front(slot);
        slot
    }

    /// Drops the block a slot holds and makes the slot the next victim.
    fn forget(&mut self, slot: usize) {
        if let Some(index) = self.entries[slot].index.take() {
            self.slots.remove(&index);
        }
        self.unlink(slot);
        self.push_back(slot);
    }

    pub(crate) fn assign(&mut self, slot: usize, index: u64) {
        if let Some(previous) = self.entries[slot].index.replace(index) {
            self.slots.remove(&previous);
        }
        self.slots.insert(index, slot);
        self.touch(slot);
    }

    pub(crate) fn data(&self, slot: usize) -> &[u8] {
        &self.entries[slot].data
    }

    pub(crate) fn data_mut(&mut self, slot: usize) -> &mut [u8] {
        &mut self.entries[slot].data
    }

    fn touch(&mut self, slot: usize) {
        if self.head != slot {
            self.unlink(slot);
            self.push_front(slot);
        }
    }

    fn unlink(&mut self, slot: usize) {
        let (prev, next) = (self.entries[slot].prev, self.entries[slot].next);
        if prev == NIL {
            self.head = next
        } else {
            self.entries[prev].next = next
        }
        if next == NIL {
            self.tail = prev
        } else {
            self.entries[next].prev = prev
        }
        self.entries[slot].prev = NIL;
        self.entries[slot].next = NIL;
    }

    fn push_front(&mut self, slot: usize) {
        self.entries[slot].next = self.head;
        if self.head == NIL {
            self.tail = slot
        } else {
            self.entries[self.head].prev = slot
        }
        self.head = slot;
    }

    fn push_back(&mut self, slot: usize) {
        self.entries[slot].prev = self.tail;
        if self.tail == NIL {
            self.head = slot
        } else {
            self.entries[self.tail].next = slot
        }
        self.tail = slot;
    }
}

#[derive(Debug)]
#[cfg(any(feature = "sync", feature = "async"))]
pub(crate) struct CacheState {
    pub(crate) blocks: BlockCache,
    dirty: BTreeSet<u64>,
    run: Vec<u8>,
}

#[cfg(any(feature = "sync", feature = "async"))]
impl CacheState {
    pub(crate) fn new(capacity: usize, block_size: BlockSize) -> Self {
        Self {
            blocks: BlockCache::new(capacity.max(1), block_size),
            dirty: BTreeSet::new(),
            run: Vec::new(),
        }
    }

    pub(crate) fn is_dirty(&self) -> bool {
        !self.dirty.is_empty()
    }

    pub(crate) fn dirty_index(&self, slot: usize) -> Option<u64> {
        self.blocks.entries[slot]
            .index
            .filter(|index| self.dirty.contains(index))
    }

    pub(crate) fn mark_dirty(&mut self, slot: usize) {
        if let Some(index) = self.blocks.entries[slot].index {
            self.dirty.insert(index);
        }
    }

    pub(crate) fn first_dirty(&self) -> Option<u64> {
        self.dirty.first().copied()
    }

    /// How many consecutive dirty blocks start at `start`, at most [`MAX_RUN`].
    pub(crate) fn dirty_run(&self, start: u64) -> usize {
        let mut len = 1;
        while len < MAX_RUN && self.dirty.contains(&(start + len as u64)) {
            len += 1;
        }
        len
    }

    /// Copies `len` cached blocks from `start` into one buffer for a single
    /// device write. Every block in the range must be cached.
    pub(crate) fn gather(&mut self, start: u64, len: usize) {
        self.run.clear();
        for index in start..start + len as u64 {
            let slot = self.blocks.slots[&index];
            self.run.extend_from_slice(self.blocks.data(slot));
        }
    }

    /// The blocks the last [`gather`](Self::gather) copied.
    pub(crate) fn run(&self) -> &[u8] {
        &self.run
    }

    pub(crate) fn clean_range(&mut self, start: u64, len: usize) {
        for index in start..start + len as u64 {
            self.dirty.remove(&index);
        }
    }

    /// Dirty blocks in `first..first + count`.
    fn dirty_in(&self, first: u64, count: usize) -> impl Iterator<Item = u64> + '_ {
        self.dirty
            .range(first..first.saturating_add(count as u64))
            .copied()
    }

    pub(crate) fn first_dirty_in(&self, first: u64, count: usize) -> Option<(u64, usize)> {
        let index = self.dirty_in(first, count).next()?;
        Some((index, self.blocks.slots[&index]))
    }

    /// Copies the dirty cached blocks among those `buf` holds from block
    /// `first` over the device's copies, after a read that bypassed the cache.
    pub(crate) fn overlay_dirty(&self, first: u64, buf: &mut [u8]) {
        let size = self.blocks.block_size;
        for index in self.dirty_in(first, buf.len() / size) {
            let at = (index - first) as usize * size;
            let slot = self.blocks.slots[&index];
            buf[at..at + size].copy_from_slice(self.blocks.data(slot));
        }
    }

    /// The end of the run of uncached blocks of a `count`-block request from
    /// block `first` that starts at its uncached block `from`.
    pub(crate) fn uncached_end(&self, first: u64, from: usize, count: usize) -> usize {
        let mut end = from + 1;
        while end < count && !self.blocks.slots.contains_key(&(first + end as u64)) {
            end += 1;
        }
        end
    }

    /// Drops every cached block that has no unflushed write.
    pub(crate) fn drop_clean(&mut self) {
        self.blocks.retain(|index| self.dirty.contains(&index));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evicts_the_oldest_and_invalidates_only_overlapping_blocks() {
        let size = BlockSize::new(512).unwrap();
        let mut cache = BlockCache::new(2, size);
        cache.insert(4, &[1; 512]);
        cache.insert(5, &[2; 512]);
        assert_eq!(cache.get(4), Some([1; 512].as_slice()));
        cache.insert(6, &[3; 512]);
        assert_eq!(cache.get(5), None);
        cache.insert(4, &[9; 512]);
        assert_eq!(cache.get(4), Some([9; 512].as_slice()));
        cache.invalidate(3, 2);
        assert_eq!(cache.get(4), None);
        assert_eq!(cache.get(6), Some([3; 512].as_slice()));
        cache.insert(u64::MAX, &[7; 512]);
        cache.invalidate(u64::MAX, 0);
        assert_eq!(cache.get(u64::MAX), Some([7; 512].as_slice()));
        cache.invalidate(u64::MAX, 1);
        assert_eq!(cache.get(u64::MAX), None);
        cache.clear();
        assert_eq!(cache.get(6), None);

        let mut disabled = BlockCache::new(0, size);
        disabled.insert(0, &[0; 512]);
        assert_eq!(disabled.get(0), None);
        assert_eq!(disabled.entries.capacity(), 0);
    }

    #[test]
    fn retains_block_buffers_after_invalidation_and_clear() {
        for size in [512, 4096] {
            let mut cache = BlockCache::new(4, BlockSize::new(size as u32).unwrap());
            cache.insert(4, &alloc::vec![1; size]);
            cache.insert(5, &alloc::vec![2; size]);
            let addresses: Vec<_> = cache
                .entries
                .iter()
                .map(|entry| entry.data.as_ptr())
                .collect();
            for round in 0..32 {
                cache.invalidate(4, 1);
                assert_eq!(cache.get(4), None);
                assert_eq!(cache.get(5), Some(alloc::vec![2; size].as_slice()));
                cache.insert(4, &alloc::vec![round; size]);
                assert_eq!(cache.get(4), Some(alloc::vec![round; size].as_slice()));
                assert_eq!(cache.entries.len(), 2);
            }
            cache.clear();
            assert_eq!(cache.get(4), None);
            assert_eq!(cache.get(5), None);
            cache.insert(u64::MAX, &alloc::vec![3; size]);
            cache.insert(8, &alloc::vec![4; size]);
            assert_eq!(cache.get(u64::MAX), Some(alloc::vec![3; size].as_slice()));
            assert_eq!(cache.get(8), Some(alloc::vec![4; size].as_slice()));
            assert_eq!(cache.entries.len(), 2);
            for (entry, address) in cache.entries.iter().zip(&addresses) {
                assert_eq!(entry.data.as_ptr(), *address);
            }
        }
    }
}
