use alloc::collections::{BTreeMap, btree_map};

use hadris_fs::{ErrorKind, Name, NodeId, OpenMode};

/// `NodeId::new` for ids that are not 0 by construction.
pub(crate) const fn node_id(raw: u64) -> NodeId {
    match NodeId::new(raw) {
        Some(id) => id,
        None => RESERVED,
    }
}

/// The id of the root directory.
pub(crate) const ROOT: NodeId = node_id(1);
/// The id of the table slot `create` reserves before it writes anything.
/// Never handed out.
pub(crate) const RESERVED: NodeId = match NodeId::new(1 << 63) {
    Some(id) => id,
    None => panic!("not 0"),
};

/// The name a query must be, as a string: not `.` or `..`.
pub(crate) fn entry_name(name: &Name, invalid: ErrorKind) -> Result<&str, ErrorKind> {
    match name.to_str() {
        Ok("." | "..") => Err(ErrorKind::InvalidInput),
        Ok(text) => Ok(text),
        Err(_) => Err(invalid),
    }
}

struct Entry<V> {
    pins: u32,
    opens: u32,
    dirty: bool,
    unlinked: bool,
    dir: bool,
    value: V,
}

/// Per-node driver state with a pin count per node, for pinned and open
/// nodes. An entry goes when its last pin does, or on `remove`.
pub(crate) struct Table<V> {
    nodes: BTreeMap<NodeId, Entry<V>>,
    limit: Option<usize>,
}

impl<V> Table<V> {
    /// An empty table holding at most `limit` entries.
    pub(crate) const fn new(limit: Option<usize>) -> Self {
        Self {
            nodes: BTreeMap::new(),
            limit,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.nodes.len()
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub(crate) fn get(&self, id: NodeId) -> Option<&V> {
        self.nodes.get(&id).map(|entry| &entry.value)
    }

    pub(crate) fn get_linked(&self, id: NodeId) -> Result<Option<&V>, ErrorKind> {
        match self.nodes.get(&id) {
            Some(entry) if entry.unlinked => Err(ErrorKind::NotFound),
            entry => Ok(entry.map(|entry| &entry.value)),
        }
    }

    pub(crate) fn get_mut(&mut self, id: NodeId) -> Option<&mut V> {
        self.nodes.get_mut(&id).map(|entry| &mut entry.value)
    }

    /// The pin count of `id`, 0 when absent.
    #[cfg(test)]
    pub(crate) fn pins(&self, id: NodeId) -> u32 {
        self.nodes.get(&id).map_or(0, |entry| entry.pins)
    }

    /// The first entry for which `pred` holds.
    pub(crate) fn find(&self, mut pred: impl FnMut(NodeId, &V) -> bool) -> Option<NodeId> {
        self.nodes
            .iter()
            .find_map(|(&id, entry)| pred(id, &entry.value).then_some(id))
    }

    /// The first entry with an id in `from..=to` for which `pred` holds.
    pub(crate) fn find_in(
        &self,
        from: NodeId,
        to: NodeId,
        mut pred: impl FnMut(NodeId, &V) -> bool,
    ) -> Option<NodeId> {
        if from > to {
            return None;
        }
        self.nodes
            .range(from..=to)
            .find_map(|(&id, entry)| pred(id, &entry.value).then_some(id))
    }

    pub(crate) fn for_each_mut(&mut self, mut f: impl FnMut(NodeId, &mut V)) {
        for (id, entry) in &mut self.nodes {
            f(*id, &mut entry.value);
        }
    }

    /// Adds `id` with one pin, or replaces its state and keeps its pins.
    /// [`ErrorKind::LimitExceeded`] when a new entry would pass the limit.
    pub(crate) fn insert(&mut self, id: NodeId, value: V, dir: bool) -> Result<(), ErrorKind> {
        let entry = Entry {
            pins: 1,
            opens: 0,
            dirty: false,
            unlinked: false,
            dir,
            value,
        };
        let full = self.limit.is_some_and(|limit| self.nodes.len() >= limit);
        match self.nodes.entry(id) {
            btree_map::Entry::Occupied(mut old) => {
                old.insert(Entry {
                    pins: old.get().pins,
                    ..entry
                });
            }
            btree_map::Entry::Vacant(_) if full => return Err(ErrorKind::LimitExceeded),
            btree_map::Entry::Vacant(slot) => {
                slot.insert(entry);
            }
        }
        Ok(())
    }

    /// Adds a pin and returns the new count, or `None` when absent.
    pub(crate) fn pin(&mut self, id: NodeId) -> Option<u32> {
        let entry = self.nodes.get_mut(&id)?;
        entry.pins = entry.pins.saturating_add(1);
        Some(entry.pins)
    }

    fn release_pins(&mut self, id: NodeId, release: impl FnOnce(&mut Entry<V>)) -> Option<V> {
        let btree_map::Entry::Occupied(mut slot) = self.nodes.entry(id) else {
            return None;
        };
        release(slot.get_mut());
        (slot.get().pins == 0).then(|| slot.remove().value)
    }

    pub(crate) fn remove(&mut self, id: NodeId) -> Option<V> {
        self.nodes.remove(&id).map(|entry| entry.value)
    }

    pub(crate) fn get_dirty(&self, id: NodeId) -> Option<&V> {
        self.nodes
            .get(&id)
            .filter(|entry| entry.dirty)
            .map(|entry| &entry.value)
    }

    pub(crate) fn first_dirty(&self) -> Option<NodeId> {
        self.nodes
            .iter()
            .find_map(|(&id, entry)| entry.dirty.then_some(id))
    }

    pub(crate) fn is_open(&self, id: NodeId) -> bool {
        self.nodes.get(&id).is_some_and(|entry| entry.opens > 0)
    }

    /// Updates a node and takes the driver's pin if it was clean.
    pub(crate) fn update_dirty(&mut self, id: NodeId, update: impl FnOnce(&mut V)) {
        if let Some(entry) = self.nodes.get_mut(&id) {
            update(&mut entry.value);
            if !core::mem::replace(&mut entry.dirty, true) {
                entry.pins = entry.pins.saturating_add(1);
            }
        }
    }

    /// Drops the driver's dirty pin and returns the state if it was the last pin.
    pub(crate) fn clean(&mut self, id: NodeId) -> Option<V> {
        self.release_pins(id, |entry| {
            let was_dirty = core::mem::take(&mut entry.dirty);
            entry.pins = entry.pins.saturating_sub(u32::from(was_dirty));
        })
    }

    /// Marks a removed node unlinked and returns its format state for cleanup
    /// while callers still pin it. Otherwise drops it.
    pub(crate) fn mark_unlinked(&mut self, id: NodeId) -> Option<&mut V> {
        self.clean(id);
        let entry = self.nodes.get_mut(&id)?;
        entry.unlinked = true;
        Some(&mut entry.value)
    }

    /// Counts one `open` of a pinned file, refusing the root, directories,
    /// removed nodes, writes to a read-only volume and ids that are not
    /// pinned.
    pub(crate) fn open(
        &mut self,
        id: NodeId,
        mode: OpenMode,
        read_only: bool,
    ) -> Result<(), ErrorKind> {
        if id == ROOT {
            return Err(ErrorKind::IsADirectory);
        }
        match self.nodes.get_mut(&id) {
            Some(node) if node.unlinked => Err(ErrorKind::NotFound),
            Some(node) if node.dir => Err(ErrorKind::IsADirectory),
            Some(node) => {
                match mode {
                    OpenMode::Read => {}
                    OpenMode::Write if read_only => return Err(ErrorKind::ReadOnly),
                    OpenMode::Write => {}
                    _ => return Err(ErrorKind::Unsupported),
                }
                node.opens = node.opens.saturating_add(1);
                Ok(())
            }
            None => Err(ErrorKind::InvalidHandle),
        }
    }

    /// Ends one `open`.
    pub(crate) fn close(&mut self, id: NodeId) {
        if let Some(node) = self.nodes.get_mut(&id) {
            node.opens = node.opens.saturating_sub(1);
        }
    }

    /// Drops up to `count` caller pins and returns the state on the last pin.
    pub(crate) fn forget(&mut self, id: NodeId, count: u64) -> Option<V> {
        if id == ROOT {
            return None;
        }
        self.release_pins(id, |entry| {
            let caller_pins = entry.pins.saturating_sub(u32::from(entry.dirty));
            entry.pins -= count.min(u64::from(caller_pins)) as u32;
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(raw: u64) -> NodeId {
        NodeId::new(raw).unwrap()
    }

    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
    struct State {
        entry: u64,
    }

    #[test]
    fn dirty_nodes_hold_one_driver_pin() {
        let mut table = Table::new(None);
        table.insert(id(2), State::default(), false).unwrap();
        table.update_dirty(id(2), |_| {});
        table.update_dirty(id(2), |_| {});
        assert_eq!(table.pins(id(2)), 2);
        assert_eq!(table.forget(id(2), 5), None);
        assert_eq!(table.pins(id(2)), 1);
        assert!(table.get_dirty(id(2)).is_some());
        assert_eq!(table.clean(id(2)), Some(State::default()));
        assert_eq!(table.clean(id(2)), None);
        assert_eq!(table.get(id(2)), None);
    }

    #[test]
    fn bulk_forget_preserves_the_driver_pin_at_saturation() {
        let node = id(2);
        let mut table = Table::new(None);
        table.insert(node, State { entry: 64 }, false).unwrap();
        table.nodes.get_mut(&node).unwrap().pins = u32::MAX;
        table.update_dirty(node, |state| state.entry = 96);
        assert_eq!(table.pins(node), u32::MAX);
        assert_eq!(table.forget(node, u64::from(u32::MAX - 2)), None);
        assert_eq!(table.pins(node), 2);
        assert_eq!(table.forget(node, u64::MAX), None);
        assert_eq!(table.clean(node), Some(State { entry: 96 }));
        assert!(table.is_empty());
    }

    #[test]
    fn changing_format_data_preserves_lifecycle_accounting() {
        let mut table = Table::new(None);
        table.insert(id(2), State { entry: 64 }, false).unwrap();
        table.open(id(2), OpenMode::Write, false).unwrap();
        table.update_dirty(id(2), |_| {});
        table.get_mut(id(2)).unwrap().entry = 96;
        table.for_each_mut(|_, node| node.entry += 32);
        assert!(table.get_dirty(id(2)).is_some());
        assert!(table.is_open(id(2)));
        assert_eq!(table.first_dirty(), Some(id(2)));
        table.forget(id(2), u64::MAX);
        assert_eq!(table.get(id(2)).map(|node| node.entry), Some(128));
        table.close(id(2));
        assert!(!table.is_open(id(2)));
        table.clean(id(2));
        assert!(table.is_empty());
    }

    #[test]
    fn opens_refuse_what_cannot_be_opened() {
        let mut table = Table::new(None);
        table.insert(id(2), State::default(), false).unwrap();
        table.insert(id(3), State::default(), true).unwrap();
        assert_eq!(
            table.open(ROOT, OpenMode::Read, false),
            Err(ErrorKind::IsADirectory)
        );
        assert_eq!(
            table.open(id(3), OpenMode::Read, false),
            Err(ErrorKind::IsADirectory)
        );
        assert_eq!(
            table.open(id(9), OpenMode::Read, false),
            Err(ErrorKind::InvalidHandle)
        );
        assert_eq!(
            table.open(id(2), OpenMode::Write, true),
            Err(ErrorKind::ReadOnly)
        );
        assert_eq!(table.open(id(2), OpenMode::Read, true), Ok(()));
        assert_eq!(table.open(id(2), OpenMode::Write, false), Ok(()));
        assert!(table.is_open(id(2)));
        table.close(id(2));
        assert!(table.is_open(id(2)));
        table.close(id(2));
        table.close(id(2));
        assert!(!table.is_open(id(2)));
        assert_eq!(table.nodes.get(&id(2)).map(|node| node.opens), Some(0));
    }

    #[test]
    fn unlinked_nodes_stay_until_their_last_pin() {
        let mut table = Table::new(None);
        table.insert(id(2), State { entry: 64 }, false).unwrap();
        table.insert(id(3), State::default(), false).unwrap();
        table.pin(id(2));
        table.update_dirty(id(2), |_| {});
        assert!(table.mark_unlinked(id(2)).is_some());
        let node = *table.get(id(2)).unwrap();
        assert_eq!(table.get_linked(id(2)), Err(ErrorKind::NotFound));
        assert_eq!(table.get_dirty(id(2)), None);
        assert_eq!(node.entry, 64);
        assert_eq!(
            table.open(id(2), OpenMode::Read, false),
            Err(ErrorKind::NotFound)
        );
        table.forget(id(2), 1);
        assert_eq!(table.pins(id(2)), 1);
        table.forget(id(2), 1);
        assert_eq!(table.get(id(2)), None);
        table.forget(id(3), 1);
        assert!(table.mark_unlinked(id(3)).is_none());
        assert!(table.is_empty());
        table.forget(ROOT, 1);
    }

    #[test]
    fn entry_names_refuse_dot_entries() {
        assert_eq!(
            entry_name(Name::new("a.txt"), ErrorKind::NotFound),
            Ok("a.txt")
        );
        assert_eq!(
            entry_name(Name::new("."), ErrorKind::NotFound),
            Err(ErrorKind::InvalidInput)
        );
        assert_eq!(
            entry_name(Name::new(".."), ErrorKind::NotFound),
            Err(ErrorKind::InvalidInput)
        );
        assert_eq!(
            entry_name(Name::new(b"\xff"), ErrorKind::NotFound),
            Err(ErrorKind::NotFound)
        );
        assert_ne!(ROOT, RESERVED);
        assert_eq!(node_id(0), RESERVED);
    }

    #[test]
    fn pins_and_removal() {
        let mut table = Table::new(None);
        assert!(table.is_empty());
        assert_eq!(table.insert(id(4), 10, false), Ok(()));
        assert_eq!(table.pins(id(4)), 1);
        assert_eq!(table.pin(id(4)), Some(2));
        assert_eq!(table.pin(id(9)), None);
        assert_eq!(table.forget(id(4), 1), None);
        assert_eq!(table.pins(id(4)), 1);
        assert_eq!(table.get_linked(id(4)), Ok(Some(&10)));
        assert_eq!(table.forget(id(4), 1), Some(10));
        assert_eq!(table.get_linked(id(4)), Ok(None));
        assert_eq!(table.forget(id(4), 1), None);
        table.insert(id(2), 20, false).unwrap();
        table.insert(id(3), 30, false).unwrap();
        table.pin(id(3));
        table.insert(id(3), 31, false).unwrap();
        assert_eq!(table.pins(id(3)), 2);
        *table.get_mut(id(2)).unwrap() += 1;
        assert_eq!(table.find(|_, value| *value == 21), Some(id(2)));
        let mut sum = 0;
        table.for_each_mut(|_, value| {
            *value += 1;
            sum += *value;
        });
        assert_eq!(sum, 22 + 32);
        assert_eq!(table.remove(id(3)), Some(32));
        assert_eq!(table.len(), 1);
    }

    #[test]
    fn the_limit_caps_new_entries() {
        let mut table = Table::new(Some(1));
        table.insert(id(1), 1, false).unwrap();
        assert_eq!(table.insert(id(2), 2, false), Err(ErrorKind::LimitExceeded));
        assert_eq!(table.insert(id(1), 3, false), Ok(()));
        table.remove(id(1));
        assert_eq!(table.insert(id(2), 2, false), Ok(()));
    }
}
