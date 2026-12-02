use alloc::vec::Vec;
use hadris_fat_raw::io::ChainPos;
use hadris_fs::NodeId;

/// Bounds for optional node-driver caches, available with `alloc` and a mode
/// (`sync` or `async`), like `FatFs`.
///
/// `FatFs::mount` enables bounded creation caching. `FatFs::with_cache`
/// replaces the cache settings, including the creation cache limit. Applying
/// the options reads no FAT or file data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub struct CacheOptions {
    pub(crate) positions: usize,
    pub(crate) blocks: usize,
    pub(crate) directory_entries: usize,
    pub(crate) directory_hint: bool,
}

impl CacheOptions {
    /// Keeps up to 32 chain positions and eight metadata device blocks.
    /// Directory-prefix indexing and the listing hint remain disabled.
    pub const fn new() -> Self {
        Self {
            positions: 32,
            blocks: 8,
            directory_entries: 0,
            directory_hint: false,
        }
    }

    /// Retains one listed entry for sequential traversal, with other caches disabled.
    /// Names are copied lazily, including at most 255 UTF-16 units for a long name.
    pub const fn sequential() -> Self {
        Self {
            positions: 0,
            blocks: 0,
            directory_entries: 0,
            directory_hint: true,
        }
    }

    /// Reuses the most recently listed entry for matching lookups in that directory.
    /// Disabled by `new`; independent of the directory-prefix capacity.
    pub const fn with_directory_hint(mut self) -> Self {
        self.directory_hint = true;
        self
    }

    /// Disables reuse of the most recently listed entry for lookups.
    /// Other cache bounds remain unchanged.
    pub const fn without_directory_hint(mut self) -> Self {
        self.directory_hint = false;
        self
    }

    /// Sets the total chain-position bound; zero disables indexing.
    pub const fn with_chain_positions(mut self, capacity: usize) -> Self {
        self.positions = capacity;
        self
    }
    /// Caches up to `capacity` parsed entries in one directory's prefix.
    /// Entries are learned during lookups, without an upfront directory scan.
    /// Switching directories replaces the prefix; overflow falls back to scanning
    /// beyond it. Creation can retain up to `min(capacity, 2048)` names and
    /// 128 deleted slot runs to avoid rescanning for subsequent creates.
    /// Zero (the default) disables directory indexing and creation caching.
    pub const fn with_directory_entries(mut self, capacity: usize) -> Self {
        self.directory_entries = capacity;
        self
    }
    /// Sets the metadata-block bound; zero disables block caching.
    /// Payload reads bypass this cache, and writes invalidate overlapping blocks
    /// before reaching the device. No writes are deferred.
    pub const fn with_blocks(mut self, capacity: usize) -> Self {
        self.blocks = capacity;
        self
    }
}

impl Default for CacheOptions {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy)]
struct Position {
    node: NodeId,
    first: u32,
    at: ChainPos,
    bucket: u32,
}

pub(crate) struct ChainCache {
    limit: usize,
    next: usize,
    entries: Vec<Position>,
}

impl ChainCache {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            limit,
            next: 0,
            entries: Vec::with_capacity(limit),
        }
    }

    pub(crate) fn limit(&self) -> usize {
        self.limit
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.next = 0;
    }

    pub(crate) fn best(&self, node: NodeId, first: u32, hint: ChainPos, want: u32) -> ChainPos {
        let mut best = if hint.is_known() && hint.index() <= want {
            hint
        } else {
            ChainPos::NONE
        };
        for entry in &self.entries {
            if entry.node == node
                && entry.first == first
                && entry.at.index() <= want
                && (!best.is_known() || entry.at.index() > best.index())
            {
                best = entry.at;
            }
        }
        best
    }

    pub(crate) fn insert(&mut self, node: NodeId, first: u32, at: ChainPos, stride: u32) {
        if self.limit == 0 || !at.is_known() {
            return;
        }
        let bucket = at.index() / stride;
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.node == node && entry.first == first && entry.bucket == bucket)
        {
            if at.index() < entry.at.index() {
                entry.at = at;
            }
            return;
        }
        let entry = Position {
            node,
            first,
            at,
            bucket,
        };
        if self.entries.len() < self.limit {
            self.entries.push(entry);
        } else {
            self.entries[self.next] = entry;
            self.next = (self.next + 1) % self.limit;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_positions_keep_guards_and_file_identity() {
        let node = NodeId::new(2).unwrap();
        let other = NodeId::new(3).unwrap();
        let mut cache = ChainCache::new(2);
        let start = ChainPos::start(5);
        let later = ChainPos::new(64, 100);
        cache.insert(node, 5, start, 64);
        cache.insert(node, 5, later, 64);
        cache.insert(node, 5, ChainPos::new(65, 101), 64);
        assert_eq!(cache.entries.len(), 2);
        assert_eq!(cache.best(node, 5, ChainPos::NONE, 80), later);
        assert_eq!(cache.best(node, 5, later, 10), start);
        assert_eq!(cache.best(other, 5, ChainPos::NONE, 80), ChainPos::NONE);
        assert_eq!(cache.best(node, 6, ChainPos::NONE, 80), ChainPos::NONE);
        cache.insert(other, 8, ChainPos::start(8), 64);
        assert_eq!(cache.entries.len(), 2);
        assert_eq!(cache.best(node, 5, ChainPos::NONE, 10), ChainPos::NONE);
        cache.clear();
        assert_eq!(cache.best(node, 5, ChainPos::NONE, 80), ChainPos::NONE);
        let mut disabled = ChainCache::new(0);
        disabled.insert(node, 5, start, 1);
        assert!(disabled.entries.is_empty());
        assert_eq!(disabled.entries.capacity(), 0);
    }
}
