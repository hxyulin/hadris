use alloc::{boxed::Box, collections::BTreeMap};
use core::fmt;

use hadris_fs::Extent as FileExtent;
use hadris_fs::{
    Attributes, Capabilities, CaseRule, Charset, Clock, DateTime, DirCursor, DirEntry, ErrorKind,
    Field, FileType, FsResult, FsStats, Metadata, MountError, MountOptions, Name, NameBuf,
    NameError, NodeId, OpenMode, RenameMode, SetAttr, Stored,
};

use super::block_io::{BlockBuf, new_block, read_bytes, write_bytes};
use super::exio;
use super::fsapi::FileSystem;
use super::storage::BlockDevice;
use hadris_fat_raw::exfat::io::{BootRegion, ClusterState, DirWalk, ExFat, Extent, Upcase};
use hadris_fat_raw::exfat::{self as raw, ENTRY_SIZE, MAX_SET, NameUnits, RawEntry};
use hadris_fat_raw::name as names;

use crate::exfat::{Geometry, Guid, VolumeLabel, entry_guid, guid_entry, le16, le32, le64};
use crate::free_slots::FreeSlots;
use crate::table::{RESERVED, ROOT, Table, entry_name, node_id};
use crate::{DirectorySpace, permissions, push_run, read_only_bit};
use hadris_fat_raw::io::{ChainPos, Held};

/// A node id holds the slot of its File entry, the entry's byte offset
/// divided by 32, above its low tag bits, as in `FatFs`. Those hold the
/// entry set's [`set_tag`], counted up past ids pinned nodes that moved
/// away from the slot still hold, so a listing and a lookup of one set
/// agree on its id, and an unpinned id whose slot now holds a set with
/// another tag is refused. A mount takes as many tag bits as its slots
/// leave below bit 63, at most [`MAX_TAG_BITS`]: an exFAT heap ends below
/// `2^58` bytes, so slots stay below `2^53` and at least 10 bits remain.
const MAX_TAG_BITS: u32 = 32;
/// Directory clusters freed during a mount that are remembered one by one;
/// past this many runs any cluster may have been one.
const MAX_FREED_DIRS: usize = 64;
/// Byte offset of `VolumeSerialNumber` in the boot sector.
const SERIAL_AT: usize = 100;
/// The entry offset that stands for the root directory, which has none.
const ROOT_ENTRY: u64 = 0;
/// A parent not yet known.
const UNKNOWN_PARENT: u64 = u64::MAX;
/// The deepest directory the tree searches enter.
pub(super) const MAX_DEPTH: usize = 64;
/// The attribute bits [`Attributes`] maps to.
const ATTR_MAPPED: [(u16, Attributes); 4] = [
    (raw::ATTR_READ_ONLY, Attributes::READ_ONLY),
    (raw::ATTR_HIDDEN, Attributes::HIDDEN),
    (raw::ATTR_SYSTEM, Attributes::SYSTEM),
    (raw::ATTR_ARCHIVE, Attributes::ARCHIVE),
];

/// State of a pinned node.
#[derive(Debug, Clone, Copy)]
pub(super) struct Node {
    /// Byte offset of the node's File entry.
    entry: u64,
    /// Byte offset of the File entry of the directory holding it,
    /// [`ROOT_ENTRY`] or [`UNKNOWN_PARENT`].
    parent: u64,
    first: u32,
    /// `DataLength`.
    len: u64,
    /// `ValidDataLength`.
    valid: u64,
    /// `NoFatChain`: the allocation is contiguous and has no FAT chain.
    contiguous: bool,
    dir: bool,
    /// A known position in the allocation.
    hint: ChainPos,
}

impl Node {
    fn from_set(set: &Set, parent: u64) -> Self {
        Self {
            entry: set.offset,
            parent,
            first: set.first(),
            len: set.data_len(),
            valid: set.valid_len().min(set.data_len()),
            contiguous: set.flags() & raw::NO_FAT_CHAIN != 0,
            dir: set.is_dir(),
            hint: ChainPos::NONE,
        }
    }

    fn alloc(&self) -> Alloc {
        Alloc {
            first: self.first,
            contiguous: self.contiguous,
        }
    }
}

/// Where a file's or directory's clusters are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Alloc {
    /// 0 when nothing is allocated.
    first: u32,
    contiguous: bool,
}

/// Where a directory's entries live.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DirStart {
    pub(super) alloc: Alloc,
    /// `DataLength`; `u64::MAX` for the root, which ends with its chain.
    pub(super) size: u64,
}

/// A walk of the entries of `dir`.
fn walk(dir: DirStart) -> DirWalk {
    let Alloc { first, contiguous } = dir.alloc;
    DirWalk::new(if contiguous {
        Extent::contiguous(first, dir.size)
    } else {
        Extent::chain(first, dir.size)
    })
}

/// A File entry set read from a directory.
#[derive(Clone, Copy)]
pub(super) struct Set {
    /// Byte offset of the File entry.
    pub(super) offset: u64,
    pub(super) count: usize,
    pub(super) raw: [RawEntry; MAX_SET],
    /// Byte offset of each entry.
    pub(super) at: [u64; MAX_SET],
}

impl Set {
    /// An empty set for a read to fill.
    pub(super) fn new() -> Self {
        Self {
            offset: 0,
            count: 0,
            raw: [[0; ENTRY_SIZE]; MAX_SET],
            at: [0; MAX_SET],
        }
    }

    pub(super) fn attributes(&self) -> u16 {
        le16(&self.raw[0], 4)
    }

    pub(super) fn is_dir(&self) -> bool {
        self.attributes() & raw::ATTR_DIRECTORY != 0
    }

    pub(super) fn flags(&self) -> u8 {
        self.raw[1][1]
    }

    pub(super) fn first(&self) -> u32 {
        le32(&self.raw[1], 20)
    }

    pub(super) fn data_len(&self) -> u64 {
        le64(&self.raw[1], 24)
    }

    pub(super) fn valid_len(&self) -> u64 {
        le64(&self.raw[1], 8)
    }

    fn tag(&self) -> u32 {
        set_tag(&self.raw[0], &self.raw[1])
    }

    fn alloc(&self) -> Alloc {
        Alloc {
            first: self.first(),
            contiguous: self.flags() & raw::NO_FAT_CHAIN != 0,
        }
    }

    /// The name's length in code units, from the Stream Extension entry.
    fn name_len(&self) -> usize {
        self.raw[1][3] as usize
    }

    /// The name's code units, read from its File Name entries.
    fn name_units(&self) -> impl Iterator<Item = u16> + '_ {
        (0..self.name_len()).map(|at| {
            let entry = &self.raw[2 + at / raw::NAME_UNITS_PER_ENTRY];
            le16(entry, 2 + at % raw::NAME_UNITS_PER_ENTRY * 2)
        })
    }

    /// Benign secondary entries after the name.
    fn extras(&self) -> &[RawEntry] {
        &self.raw[2 + self.name_len().div_ceil(raw::NAME_UNITS_PER_ENTRY)..self.count]
    }

    /// The allocations and lengths that benign secondary entries, such as
    /// Vendor Allocation entries, hold.
    fn extra_allocs(&self) -> impl Iterator<Item = (Alloc, u64)> + '_ {
        self.extras()
            .iter()
            .filter(|entry| {
                entry[0] & raw::IMPORTANCE_BENIGN != 0 && entry[1] & raw::ALLOCATION_POSSIBLE != 0
            })
            .map(|entry| {
                let alloc = Alloc {
                    first: le32(entry, 20),
                    contiguous: entry[1] & raw::NO_FAT_CHAIN != 0,
                };
                (alloc, le64(entry, 24))
            })
    }
}

/// A 32-bit FNV-1a hash of the parts of an entry set that stay fixed while
/// it lives in its slot: the creation time, whether it is a directory, and
/// the length and `NameHash` of its name, which a rename that changes only
/// the case keeps. Node ids carry it, so an id whose slot now holds another
/// set, or bytes that only look like one, is refused. With a clock that
/// does not move, such as the default `NoClock`, a new set that takes the
/// slot of a removed one with the same name gets the same tag.
fn set_tag(primary: &RawEntry, stream: &RawEntry) -> u32 {
    let dir = le16(primary, 4) & raw::ATTR_DIRECTORY != 0;
    let fixed = [
        primary[8],
        primary[9],
        primary[10],
        primary[11],
        primary[20],
        primary[22],
        dir as u8,
        stream[3],
        stream[4],
        stream[5],
    ];
    fixed.iter().fold(0x811c_9dc5, |hash: u32, &byte| {
        (hash ^ byte as u32).wrapping_mul(0x0100_0193)
    })
}

/// The low bits of a node id that hold the tag on a volume whose cluster
/// heap ends at byte `end`.
fn tag_bits(end: u64) -> u32 {
    let slots = u64::BITS - (end / ENTRY_SIZE as u64).leading_zeros();
    63u32.saturating_sub(slots).min(MAX_TAG_BITS)
}

/// Whether the entries form a File entry set with a Stream Extension, the
/// File Name entries its name length needs, and a valid checksum.
pub(super) fn parse_set(entries: &[RawEntry]) -> bool {
    let Some(primary) = entries.first() else {
        return false;
    };
    if primary[0] != raw::ENTRY_FILE || !(2..MAX_SET).contains(&(primary[1] as usize)) {
        return false;
    }
    let count = 1 + primary[1] as usize;
    let Some(set) = entries.get(..count) else {
        return false;
    };
    let stream = &set[1];
    let len = stream[3] as usize;
    if stream[0] != raw::ENTRY_STREAM || len == 0 {
        return false;
    }
    let entries_needed = len.div_ceil(raw::NAME_UNITS_PER_ENTRY);
    if 2 + entries_needed > count {
        return false;
    }
    if set[2..2 + entries_needed]
        .iter()
        .any(|entry| entry[0] != raw::ENTRY_NAME)
    {
        return false;
    }
    if set[2 + entries_needed..]
        .iter()
        .any(|entry| entry[0] & raw::CATEGORY_SECONDARY == 0 || entry[0] & raw::IN_USE == 0)
    {
        return false;
    }
    raw::set_checksum(set) == le16(primary, 2)
}

/// A named entry set found by a directory scan.
struct Located {
    set: Set,
    slot: u32,
    hint: ChainPos,
    /// Whether the query equals the entry's name exactly.
    exact: bool,
}

impl Located {
    fn new() -> Self {
        Self {
            set: Set::new(),
            slot: 0,
            hint: ChainPos::NONE,
            exact: false,
        }
    }
}

/// Where a new entry set goes.
struct Plan {
    start: u32,
    hint: ChainPos,
    /// Clusters to append to the directory first.
    grow: u32,
}

struct DirectoryAppend {
    first: u32,
    hashes: alloc::vec::Vec<u16>,
    free: FreeSlots,
}

impl DirectoryAppend {
    const LIMIT: usize = 2048;

    fn record(cache: &mut Option<Box<Self>>, hash: Option<u16>) {
        let Some(index) = cache else { return };
        if let Some(hash) = hash
            && index.hashes.len() < Self::LIMIT
        {
            index.hashes.push(hash);
        } else {
            *cache = None;
        }
    }

    fn release(&mut self, entry: &Located) -> bool {
        let hash = le16(&entry.set.raw[1], 4);
        let Some(at) = self.hashes.iter().position(|stored| *stored == hash) else {
            return false;
        };
        self.hashes.swap_remove(at);
        self.free
            .release(entry.slot, entry.set.count as u32, entry.hint);
        true
    }
}

/// Clusters added to a file's allocation, to undo on failure.
#[derive(Clone, Copy)]
struct Growth {
    alloc: Alloc,
    /// The first added cluster, 0 when none were added.
    added: u32,
}

/// What links the chain of a [`Pending`] into the volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Owner {
    /// Nothing does.
    None,
    /// The FAT entry of this cluster.
    Cluster(u32),
    /// The FAT entry of this cluster, a file's last before growth whose new
    /// size is not yet recorded, or after a shrink: recovery cuts the chain
    /// there.
    Tail(u32),
    /// The entry set at this byte offset, of a node that stays.
    Entry(u64),
    /// The entry set at this byte offset, of a node being removed.
    Removed(u64),
    /// A shrink to `len` bytes that the entry set at `entry` may not record
    /// yet: once it records `len`, recovery cuts the chain at `tail`, or
    /// frees the run when `tail` is 0, and leaves the file whole otherwise.
    Cut { entry: u64, len: u64, tail: u32 },
}

/// Clusters an unfinished operation holds: allocated but not yet linked,
/// or unlinked but not yet freed. The next writing operation frees them
/// unless `owner` links `head`, or the first cluster of `run`, on disk.
#[derive(Debug, Clone, Copy)]
struct Pending {
    /// The chain, and one more chain, allocated or being freed, that the
    /// chain does not reach: a single cluster, or one that leads into it.
    held: Held,
    owner: Owner,
    /// Clusters of a contiguous (`NoFatChain`) allocation being freed.
    run: Run,
}

/// The `count` clusters from `first`.
#[derive(Debug, Clone, Copy)]
struct Run {
    first: u32,
    count: u32,
}

impl Run {
    const NONE: Self = Self { first: 0, count: 0 };
}

impl Pending {
    const fn chain(head: u32, owner: Owner) -> Self {
        Self {
            held: Held::new(head, 0),
            owner,
            run: Run::NONE,
        }
    }

    const fn run(first: u32, count: u32, owner: Owner) -> Self {
        Self {
            held: Held::NONE,
            owner,
            run: Run { first, count },
        }
    }
}

/// How the next writing operation finishes an interrupted write of an
/// entry set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SetWrite {
    /// A new set: removed unless all of it landed.
    Insert,
    /// Changes to a set: its name hash and checksum are made to match the
    /// entries that landed.
    Update,
    /// New sizes for clusters recovery frees: this Stream Extension entry,
    /// the one the set had, is put back, then the set is resealed.
    Revert(RawEntry),
    /// A removal: completed.
    Clear,
}

/// The entries of a set being written.
#[derive(Debug, Clone, Copy)]
struct SetPending {
    at: [u64; MAX_SET],
    count: u8,
    kind: SetWrite,
}

impl SetPending {
    fn new(at: &[u64], kind: SetWrite) -> Self {
        let mut all = [0u64; MAX_SET];
        all[..at.len()].copy_from_slice(at);
        Self {
            at: all,
            count: at.len() as u8,
            kind,
        }
    }
}

fn metadata(node: &Node, set: &Set, zone: Option<i16>) -> Metadata {
    let primary = &set.raw[0];
    let mut attributes = Attributes::NONE;
    for (bit, flag) in ATTR_MAPPED {
        if set.attributes() & bit != 0 {
            attributes |= flag;
        }
    }
    let (file_type, len) = if node.dir {
        (FileType::Dir, 0)
    } else {
        (FileType::File, node.len)
    };
    let read_only = attributes.contains(Attributes::READ_ONLY);
    let mut meta = Metadata::new(file_type, permissions(node.dir, read_only))
        .with_len(len)
        .with_attributes(attributes);
    if let Some(time) = raw::decode_time(le32(primary, 8), primary[20], primary[22], zone) {
        meta = meta.with_created(time);
    }
    if let Some(time) = raw::decode_time(le32(primary, 12), primary[21], primary[23], zone) {
        meta = meta.with_modified(time);
    }
    if let Some(time) = raw::decode_time(le32(primary, 16), 0, primary[24], zone) {
        meta = meta.with_accessed(time);
    }
    meta
}

fn set_read_only(primary: &mut RawEntry, read_only: bool) {
    let mut value = le16(primary, 4);
    match read_only {
        true => value |= raw::ATTR_READ_ONLY,
        false => value &= !raw::ATTR_READ_ONLY,
    }
    primary[4..6].copy_from_slice(&value.to_le_bytes());
}

fn set_attributes(primary: &mut RawEntry, attributes: Attributes) {
    let mut value = le16(primary, 4);
    for (bit, flag) in ATTR_MAPPED {
        if attributes.contains(flag) {
            value |= bit;
        } else {
            value &= !bit;
        }
    }
    primary[4..6].copy_from_slice(&value.to_le_bytes());
}

fn stamp(primary: &mut RawEntry, which: usize, time: DateTime) {
    let (stamp, increment, offset) = raw::encode_time(time);
    let (at, increment_at, offset_at) =
        [(8, Some(20), 22), (12, Some(21), 23), (16, None, 24)][which];
    primary[at..at + 4].copy_from_slice(&stamp.to_le_bytes());
    if let Some(increment_at) = increment_at {
        primary[increment_at] = increment;
    }
    primary[offset_at] = offset;
}

const CREATED: usize = 0;
const MODIFIED: usize = 1;
const ACCESSED: usize = 2;

fn set_stream(stream: &mut RawEntry, alloc: Alloc, len: u64, valid: u64) {
    let mut flags = stream[1] | raw::ALLOCATION_POSSIBLE;
    if alloc.contiguous {
        flags |= raw::NO_FAT_CHAIN;
    } else {
        flags &= !raw::NO_FAT_CHAIN;
    }
    stream[1] = flags;
    stream[8..16].copy_from_slice(&valid.to_le_bytes());
    stream[20..24].copy_from_slice(&alloc.first.to_le_bytes());
    stream[24..32].copy_from_slice(&len.to_le_bytes());
}

/// Builds a File entry set for `name` from a primary and stream template
/// and extra secondary entries into the front of `set`, and returns how many
/// entries it has. `hash` is the name's `NameHash`.
fn build_set(
    primary: &RawEntry,
    stream: &RawEntry,
    name: &NameUnits,
    hash: u16,
    extras: &[RawEntry],
    set: &mut [RawEntry; MAX_SET],
) -> Result<usize, ErrorKind> {
    let count = 2 + name.entries() + extras.len();
    if count > MAX_SET {
        return Err(ErrorKind::NameTooLong);
    }
    set[..count].fill([0; ENTRY_SIZE]);
    set[0] = *primary;
    set[0][0] = raw::ENTRY_FILE;
    set[0][1] = (count - 1) as u8;
    set[1] = *stream;
    set[1][0] = raw::ENTRY_STREAM;
    set[1][3] = name.len() as u8;
    set[1][4..6].copy_from_slice(&hash.to_le_bytes());
    for (index, chunk) in name
        .as_slice()
        .chunks(raw::NAME_UNITS_PER_ENTRY)
        .enumerate()
    {
        let entry = &mut set[2 + index];
        entry[0] = raw::ENTRY_NAME;
        for (unit, &value) in chunk.iter().enumerate() {
            entry[2 + unit * 2..4 + unit * 2].copy_from_slice(&value.to_le_bytes());
        }
    }
    set[2 + name.entries()..count].copy_from_slice(extras);
    raw::seal(&mut set[..count]);
    Ok(count)
}

/// An exFAT volume on a block device.
///
/// `ExFatFs` is the sibling of `FatFs` for exFAT: it implements the
/// `hadris_fs` `FileSystem` trait, whose methods take `&mut self`, hold no
/// lock and need no allocator. Share it through `hadris_fs` `Volume`, or
/// call the trait methods directly.
///
/// Mount with [`mount`](ExFatFs::mount) and [`MountOptions`], which set
/// read-only, the [`Clock`], the UTC offset of timestamps stored without
/// one, and the node cap, as for `FatFs`. Nodes are
/// identified by the location of their File entry; `lookup`, `create` and
/// `parent` pin the node they return, `forget` unpins it, and a pinned node
/// keeps its id across `rename`. Ids from `readdir` are not pinned
/// and stay valid until that directory changes. An unpinned id carries a
/// hash of its entry set's creation time, type and name hash, so one whose
/// slot now holds another set, or that points into the clusters of a
/// directory removed during the mount without naming an entry set the tree
/// still reaches, fails with [`ErrorKind::InvalidHandle`]. A set that takes
/// the slot of a removed one with the same name and creation time, as with
/// a clock that does not move, is not told apart.
///
/// Names are UTF-16, up to 255 code units, and compare through the
/// volume's up-case table, so lookups ignore case as the volume defines
/// it. A lookup passes over entry sets whose `NameHash` differs from the
/// name's, so a set with a wrong `NameHash`, which `check` reports, is not
/// found by name. New names may not hold control characters or `"*/:<>?\|`, be `.`
/// or `..`, or end in a dot or space. `parent` finds the directory of a
/// node from the node table, or by searching the tree from the root when
/// it is not known; exFAT has no `..` entries.
///
/// The driver keeps one device block of at most 4096 bytes, an index of
/// the up-case table and three decoded pages of it, a little over 8 KiB
/// plus the node table. Runs of clusters that follow one another on disk
/// are read and written in one device call, and growing or freeing an
/// allocation writes the FAT and the bitmap a device block at a time.
///
/// # Writing
///
/// Writes go to the device at once. As in `FatFs`, `write` and
/// `truncate` keep a pinned file's new sizes and modification time in the
/// node table until `close`, `fsync` or `sync`, unless its
/// first cluster changes. New allocations always have a FAT chain; a
/// contiguous (`NoFatChain`) allocation made by another implementation is
/// given a chain when it grows. `truncate` grows a file by raising its
/// `DataLength` alone, and the bytes past `ValidDataLength` read as zeros,
/// so growing writes no data. Directories grow a cluster at a time, up to
/// 256 MiB.
///
/// The first write after mounting or after `sync` sets `VolumeDirty`, and
/// `sync` clears it again, as the specification recommends; a volume that
/// was dirty at mount stays dirty. The device is flushed after the flag is
/// set and before it is cleared, so the medium never holds a clean flag
/// over metadata that has not reached it. `sync` also records
/// `PercentInUse`.
///
/// A device that answers a write with `WriteError::ReadOnly` fails that
/// operation with [`ErrorKind::ReadOnly`], and the volume is read-only from
/// then on; `sync` and `unmount` then fail with [`ErrorKind::ReadOnly`]
/// while pending sizes are left unwritten.
///
/// # Crash and cancellation safety
///
/// With the default [`hadris_fs::Durability::Ordered`], dependency barriers
/// flush allocations and data before publishing entries
/// and sizes, and removed references before freeing clusters. Entry-set
/// blocks are separated by flushes. These require a device that honors
/// `BlockDevice::flush`; a block write is not assumed power-fail atomic.
/// They do not make multi-block updates or renames atomic after a restart.
/// [`hadris_fs::Durability::Buffered`] skips these dependency barriers but
/// retains ownership validation, dirty-marker ordering and explicit sync.
/// A crash before or during buffered synchronization can corrupt the volume.
///
/// Clusters are marked in the FAT and the bitmap before an entry set names
/// them, and freed only after the entry set is gone, so an interrupted
/// operation never leaves an allocation that another entry can take. The
/// entries of a set that lie in one device block are submitted with one
/// device write, which may still tear on power loss. Across a boundary a new set is written secondary
/// entries first and its File entry last, and a removed set loses its File
/// entry first. `rename` writes the new set before it removes the old one,
/// so a process that stops in between can leave the node under both names.
///
/// The driver remembers what an unfinished operation leaves: clusters
/// allocated but not yet linked or unlinked but not yet freed, chained or
/// contiguous (`NoFatChain`), and an entry set it was writing. Clusters a
/// shrinking `truncate` gives up are freed only once the entry set records
/// the new size; while it still records the old one the file keeps them. The next `create`, `mkdir`, `unlink`, `rmdir`,
/// `rename`, `write`, `truncate`, `setattr`, `set_label` or `sync` frees the clusters
/// unless the interrupted write linked them, removes a new set that did
/// not land whole or a moved set whose old set was not yet being removed,
/// completes a removal, reseals an updated set so its
/// checksum and name hash match, and cuts back a chain a dropped write had
/// grown past the file's size, putting back the file's old sizes when only
/// part of the entry set that recorded the new ones landed. Only a process that stops, or a driver that
/// is dropped, in between leaves lost clusters, or secondary entries and a
/// set checksum that `check` reports. What cannot be finished because the
/// volume turns out to be corrupt is dropped.
pub struct ExFatFs<D> {
    pub(super) dev: D,
    pub(super) vol: ExFat,
    nodes: Table<Node>,
    pub(super) block: BlockBuf,
    pub(super) upcase: Upcase,
    /// Clusters an interrupted operation left to free.
    pending: Option<Pending>,
    /// An entry set an interrupted operation was writing.
    pending_set: Option<SetPending>,
    read_only: bool,
    allocations_checked: Option<bool>,
    clock: &'static dyn Clock,
    /// The UTC offset new timestamps record, and old ones without an
    /// offset are read in; `None` for UTC.
    zone: Option<i16>,
    /// Current offsets of pinned nodes moved from the slot their id names.
    moved: BTreeMap<u64, NodeId>,
    /// A known `(index, cluster)` of the root directory's chain.
    root_hint: ChainPos,
    /// The low bits of a node id that hold its tag.
    tag_bits: u32,
    /// Runs of clusters of directories removed during the mount, which an
    /// id decoded from its slot may still point into.
    freed_dirs: alloc::vec::Vec<Run>,
    /// More directory clusters were freed than `freed_dirs` holds.
    freed_any: bool,
    append: Option<Box<DirectoryAppend>>,
}

impl<D> fmt::Debug for ExFatFs<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExFatFs")
            .field("cluster_size", &self.vol.geometry().cluster_size())
            .field("clusters", &self.vol.geometry().cluster_count())
            .field("open_nodes", &(self.nodes.len() + 1))
            .field("free_clusters", &self.vol.free_clusters())
            .field("read_only", &self.read_only)
            .finish_non_exhaustive()
    }
}

io_transform! {

impl<D: BlockDevice> ExFatFs<D> {
    /// Mounts the volume on `dev` with `options`.
    ///
    /// A main boot region whose boot sector or checksum is bad is replaced by
    /// a valid backup boot region, and [`MountOptions::backup_boot`] reads
    /// the backup region without trying the main one; the volume is then
    /// mounted read-only,
    /// as it is when the up-case table does not match its `TableChecksum`
    /// or maps the first 128 code points wrongly; [`check`](super::check)
    /// reports both.
    ///
    /// Before the first mutation, the driver checks exclusive ownership of
    /// reachable allocations, including system files and vendor allocations.
    /// Cross-links, claims of free clusters, malformed allocations and trees
    /// deeper than 64 directories fail with [`ErrorKind::Corrupt`] before
    /// writes. The result is cached for this mount; the device must not be
    /// changed externally while mounted. The check uses at most 65 KiB of
    /// temporary heap scratch, walking the tree once per 524288 clusters and
    /// scanning the allocation bitmap. Later mutations retain the validated
    /// ownership invariant without rescanning dirty nodes or pending recovery.
    ///
    /// On a TexFAT volume with two FATs the FAT and Allocation Bitmap that
    /// `ActiveFat` selects are read, and every change is written to both
    /// FATs and both bitmaps.
    ///
    /// # Errors
    ///
    /// Fails with [`ErrorKind::NotRecognized`] when the first sector does not
    /// name exFAT, and with [`ErrorKind::Corrupt`] when neither boot region
    /// holds a valid exFAT boot sector and checksum, the boot sector describes a
    /// volume larger than the device, or the root directory lacks an
    /// Allocation Bitmap or Up-case Table entry whose chain holds it; and
    /// with [`ErrorKind::Unsupported`] when the device's blocks are larger
    /// than 4096 bytes. The [`MountError`] gives `dev` back.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::exfat", level = "trace", skip_all))]
    pub async fn mount(mut dev: D, options: MountOptions) -> Result<Self, MountError<D, D::Error>> {
        let read_only = options.is_read_only() || !dev.writable();
        let mut block = match new_block(dev.block_size().get() as usize) {
            Ok(block) => block,
            Err(error) => return Err(MountError::new(error.into(), dev)),
        };
        let found = match options.is_backup_boot() {
            true => exio::read_backup_boot(&mut dev, &mut block).await.map(|geo| (geo, BootRegion::Backup)),
            false => exio::read_boot(&mut dev, &mut block).await,
        };
        let (geo, region) = match found {
            Ok(found) => found,
            Err(error) => return Err(MountError::new(error, dev)),
        };
        let backup = region == BootRegion::Backup;
        let mut upcase = Upcase::new();
        let vol = match exio::read_volume(&mut dev, &mut block, geo, &mut upcase).await {
            Ok(vol) => vol.with_durability(options.durability()),
            Err(error) => return Err(MountError::new(error, dev)),
        };
        let upcase_valid = upcase.is_valid();
        let geometry = vol.geometry();
        let heap_end = geometry.heap_start().saturating_add(u64::from(geometry.cluster_count()).saturating_mul(geometry.cluster_size()));
        Ok(Self {
            dev,
            vol,
            nodes: Table::new(options.node_limit()),
            block,
            upcase,
            pending: None,
            pending_set: None,
            read_only: read_only || backup || !upcase_valid,
            allocations_checked: None,
            clock: options.clock(),
            zone: options.utc_offset(),
            moved: BTreeMap::new(),
            root_hint: ChainPos::NONE,
            tag_bits: tag_bits(heap_end),
            freed_dirs: alloc::vec::Vec::new(),
            freed_any: false,
            append: None,
        })
    }

    /// Syncs the volume, as `FileSystem::sync` does, and gives the device
    /// back. When the sync fails the [`MountError`] holds its error and the
    /// device.
    ///
    /// A volume mounted read-only has nothing to write. One that became
    /// read-only because the device refused a write fails with
    /// [`ErrorKind::ReadOnly`] while it still holds pending sizes, or what an
    /// interrupted operation left, that can no longer be written.
    ///
    /// # Errors
    ///
    /// Returns the sync error and the device if pending changes cannot be
    /// written or the device cannot be flushed.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::exfat", level = "trace", skip_all))]
    pub async fn unmount(mut self) -> Result<D, MountError<D, D::Error>> {
        let synced = FileSystem::sync(&mut self).await;
        match synced {
            Ok(()) => Ok(self.dev),
            Err(error) => Err(MountError::new(error, self.dev)),
        }
    }

    /// Returns the device without syncing; [`unmount`](Self::unmount)
    /// syncs first.
    pub fn into_inner(self) -> D {
        self.dev
    }

    /// Whether the volume was mounted with
    /// [`MountOptions::read_only`], on a device that is not
    /// [`writable`](BlockDevice::writable), from its backup boot region or
    /// with an up-case table that fails its checksum, or the device has
    /// refused a write since.
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// The clock that stamps new and modified entries.
    pub fn clock(&self) -> &'static dyn Clock {
        self.clock
    }

    /// The UTC offset new timestamps record, in minutes, `None` for UTC.
    pub fn utc_offset(&self) -> Option<i16> {
        self.zone
    }

    /// Number of nodes in the node table, plus one for the root, which is
    /// always pinned.
    pub fn open_nodes(&self) -> usize {
        self.nodes.len() + 1
    }

    /// The volume's geometry from its boot sector, with its serial.
    pub fn info(&self) -> &Geometry {
        self.vol.geometry()
    }

    /// Whether `VolumeDirty` was set at mount: the volume was not cleanly
    /// unmounted.
    pub fn was_dirty(&self) -> bool {
        self.vol.was_dirty()
    }

    /// Has the next [`sync`](Self::sync) clear a `VolumeDirty` set at
    /// mount, as `fsck.exfat` does. Call it after `check` found the volume
    /// clean. Fails with [`ErrorKind::ReadOnly`] on a read-only mount.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::ReadOnly`] when the volume cannot accept writes.
    pub fn mark_clean(&mut self) -> FsResult<(), D::Error> {
        self.writable()?;
        self.vol.mark_clean();
        Ok(())
    }

    /// Maps `node` to the device, FIEMAP style: fills `out` with the runs
    /// of consecutive clusters that hold its bytes from file offset `from`
    /// on, and returns how many it filled. A run ends with the file, and
    /// the bytes past `ValidDataLength` are a run of their own marked
    /// unwritten, since they read as zeros. Call again from the end of the
    /// last run for more; 0 means there are none. An empty file has none.
    /// Fails with [`ErrorKind::Corrupt`] when the allocation leaves the
    /// heap or a chain is longer than the volume.
    ///
    /// # Errors
    ///
    /// Returns an error if the node is missing, its allocation is corrupt,
    /// or reading the allocation metadata fails. `out` may be partly filled.
    pub async fn extents(&mut self, node: NodeId, from: u64, out: &mut [FileExtent]) -> FsResult<usize, D::Error> {
        let (alloc, len, valid) = if node == ROOT {
            (self.root_start().alloc, u64::MAX, u64::MAX)
        } else {
            let state = self.node(node).await?;
            (state.alloc(), state.len, if state.dir { state.len } else { state.valid })
        };
        if alloc.first == 0 || out.is_empty() {
            return Ok(0);
        }
        let cluster_size = self.vol.geometry().cluster_size();
        let mut cluster = self.check_cluster(alloc.first)?;
        let mut count = 0usize;
        if alloc.contiguous {
            let clusters = len.div_ceil(cluster_size);
            if clusters == 0 {
                return Ok(0);
            }
            let last = u32::try_from(cluster as u64 + clusters - 1).map_err(|_| ErrorKind::Corrupt)?;
            self.check_cluster(last)?;
            push_run(out, &mut count, (0, self.cluster_at(cluster)?, clusters * cluster_size), from, len, valid);
            return Ok(count);
        }
        let mut run: Option<(u64, u64, u64)> = None;
        let mut index = 0u64;
        while index.saturating_mul(cluster_size) < len {
            let at = self.cluster_at(cluster)?;
            run = match run {
                Some((file, disk, bytes)) if disk + bytes == at => Some((file, disk, bytes + cluster_size)),
                Some(done) => {
                    if push_run(out, &mut count, done, from, len, valid) {
                        return Ok(count);
                    }
                    Some((index * cluster_size, at, cluster_size))
                }
                None => Some((index * cluster_size, at, cluster_size)),
            };
            index += 1;
            if index > self.vol.geometry().cluster_count() as u64 {
                return Err(ErrorKind::Corrupt.into());
            }
            match self.next_cluster(cluster).await? {
                Some(next) => cluster = self.check_cluster(next)?,
                None => break,
            }
        }
        if let Some(done) = run {
            push_run(out, &mut count, done, from, len, valid);
        }
        Ok(count)
    }

    /// Locates `node`'s on-disk records: its entry set, one range per run
    /// of entries that follow one another on the device. The root, which
    /// has no entry set, has none. Returns how many it filled; fails with
    /// [`ErrorKind::LimitExceeded`] when `out` is too short.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::LimitExceeded`] if `out` is too short.
    /// Propagates missing-node, corrupt-record, and device errors.
    pub async fn records(&mut self, node: NodeId, out: &mut [FileExtent]) -> FsResult<usize, D::Error> {
        if node == ROOT {
            return Ok(0);
        }
        let entry = self.node(node).await?.entry;
        let mut set = Set::new();
        self.set_at(entry, &mut set).await?;
        let mut count = 0usize;
        for &at in &set.at[..set.count] {
            if count > 0 && out[count - 1].end() == at {
                let last = out[count - 1];
                out[count - 1] = FileExtent::new(last.offset(), last.len() + ENTRY_SIZE as u64);
                continue;
            }
            *out.get_mut(count).ok_or(ErrorKind::LimitExceeded)? = FileExtent::new(at, ENTRY_SIZE as u64);
            count += 1;
        }
        Ok(count)
    }

    /// Reads `buf.len()` bytes of the device at byte `offset`, through the
    /// driver's block buffer.
    ///
    /// # Errors
    ///
    /// Returns an error if the requested byte range is outside the device
    /// or a device read fails. `buf` may be partly modified.
    pub async fn read_raw(&mut self, offset: u64, buf: &mut [u8]) -> FsResult<(), D::Error> {
        self.get_bytes(offset, buf).await
    }

    /// Writes `serial` to both boot regions, the backup first, and
    /// recomputes each region's boot checksum, which covers it.
    ///
    /// # Errors
    ///
    /// Returns an error if the volume is read-only or a boot-sector read
    /// or write fails. A device error may leave the boot copies inconsistent.
    pub async fn set_volume_serial(&mut self, serial: u32) -> FsResult<(), D::Error> {
        self.prepare().await?;
        let sector = self.vol.geometry().sector_size();
        let region = raw::BOOT_REGION_SECTORS * sector;
        for base in [region, 0] {
            let mut sum = 0u32;
            let mut chunk = [0u8; 512];
            for index in 0..raw::BOOT_REGION_SECTORS - 1 {
                let mut done = 0;
                while done < sector {
                    let n = (sector - done).min(chunk.len() as u64) as usize;
                    let at = base + index * sector + done;
                    self.get_bytes(at, &mut chunk[..n]).await?;
                    if index == 0 && done == 0 {
                        chunk[SERIAL_AT..SERIAL_AT + 4].copy_from_slice(&serial.to_le_bytes());
                    }
                    sum = raw::boot_checksum(sum, if done == 0 { index } else { index.max(1) }, &chunk[..n]);
                    done += n as u64;
                }
            }
            self.put_bytes(base + SERIAL_AT as u64, &serial.to_le_bytes()).await?;
            let checksum_at = base + (raw::BOOT_REGION_SECTORS - 1) * sector;
            for word in 0..sector / 4 {
                self.put_bytes(checksum_at + word * 4, &sum.to_le_bytes()).await?;
            }
        }
        self.vol.set_volume_serial(serial);
        Ok(())
    }

    /// Sets the volume label, or empties it with `None`. The root
    /// directory's Volume Label entry is rewritten, or created in a free
    /// slot of the root directory, which grows when it has none.
    ///
    /// # Errors
    ///
    /// Returns an error if the volume is read-only, no directory space can
    /// be allocated, or updating the label fails. A device error may leave
    /// partial changes; call [`sync`](Self::sync) for durability.
    pub async fn set_label(&mut self, label: Option<VolumeLabel>) -> FsResult<(), D::Error> {
        self.prepare().await?;
        let mut entry = [0u8; ENTRY_SIZE];
        entry[0] = raw::ENTRY_LABEL;
        if let Some(label) = &label {
            entry[1] = label.as_utf16().len() as u8;
            for (index, unit) in label.as_utf16().iter().enumerate() {
                entry[2 + index * 2..4 + index * 2].copy_from_slice(&unit.to_le_bytes());
            }
        }
        if let Some((offset, _)) = self.find_root_entry(raw::ENTRY_LABEL).await? {
            return self.put_bytes(offset, &entry).await;
        }
        if label.is_none() {
            return Ok(());
        }
        let start = self.root_start();
        let plan = self.plan(start, None, 1, None).await?;
        let mut set = [[0u8; ENTRY_SIZE]; MAX_SET];
        set[0] = entry;
        self.insert(start, ROOT_ENTRY, &plan, &set[..1], SetWrite::Insert).await?;
        Ok(())
    }

    /// Sets the Volume GUID, or removes the root directory's Volume GUID
    /// entry with `None`. The entry is rewritten with its `SetChecksum`, or
    /// created in a free slot of the root directory, which grows when it has
    /// none. The GUID is stored as the Microsoft `GUID` structure, as
    /// [`volume_guid`](Self::volume_guid) reads it. Fails with
    /// [`ErrorKind::InvalidInput`] for the null GUID, which the
    /// specification reserves.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidInput`] for the null GUID, or an error
    /// if the volume is read-only, directory space is exhausted, or reading
    /// or writing the entry fails. Failure may leave partial changes.
    pub async fn set_volume_guid(&mut self, guid: Option<Guid>) -> FsResult<(), D::Error> {
        if guid.is_some_and(Guid::is_nil) {
            return Err(ErrorKind::InvalidInput.into());
        }
        self.prepare().await?;
        let found = self.find_root_entry(raw::ENTRY_GUID).await?;
        let Some(guid) = guid else {
            if let Some((offset, _)) = found {
                self.put_bytes(offset, &[raw::ENTRY_GUID & !raw::IN_USE]).await?;
            }
            return Ok(());
        };
        let entry = guid_entry(guid);
        if let Some((offset, _)) = found {
            return self.put_bytes(offset, &entry).await;
        }
        let start = self.root_start();
        let plan = self.plan(start, None, 1, None).await?;
        let mut set = [[0u8; ENTRY_SIZE]; MAX_SET];
        set[0] = entry;
        self.insert(start, ROOT_ENTRY, &plan, &set[..1], SetWrite::Insert).await?;
        Ok(())
    }

    /// Where the last listing of `dir` left its chain, [`ChainPos::NONE`] when
    /// unknown.
    fn dir_hint(&self, dir: NodeId) -> ChainPos {
        if dir == ROOT {
            return self.root_hint;
        }
        self.nodes.get(dir).map_or(ChainPos::NONE, |node| node.hint)
    }

    /// Records a position in the chain of `dir`, which only ever grows, for
    /// the next `readdir` to start from.
    fn set_dir_hint(&mut self, dir: NodeId, hint: ChainPos) {
        if dir == ROOT {
            self.root_hint = hint;
        } else if let Some(node) = self.nodes.get_mut(dir)
            && node.dir
        {
            node.hint = hint;
        }
    }

    /// Writes the node's pending sizes and modification time to its entry
    /// set, without making the final metadata write durable.
    async fn publish_node(&mut self, node: NodeId) -> FsResult<(), D::Error> {
        if node != ROOT {
            let (id, _) = self.any_node(node).await?;
            if let Some(id) = id {
                self.flush_node(id).await?;
            }
        }
        Ok(())
    }

    /// The volume label from the Volume Label entry of the root directory,
    /// or `None` when there is none or it is empty.
    async fn volume_label(&mut self) -> FsResult<Option<VolumeLabel>, D::Error> {
        Ok(self.find_root_entry(raw::ENTRY_LABEL).await?.and_then(|(_, entry)| {
            let count = entry[1] as usize;
            if count == 0 || count > raw::MAX_LABEL_UNITS {
                return None;
            }
            let mut units = [0u16; raw::MAX_LABEL_UNITS];
            for (index, unit) in units.iter_mut().enumerate().take(count) {
                *unit = le16(&entry, 2 + index * 2);
            }
            Some(VolumeLabel::from_disk(units, count as u8))
        }))
    }

    /// Creates a file or directory `name` in `dir` and pins it.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::exfat", level = "trace", skip_all, fields(dir = ?dir, is_dir = is_dir)))]
    async fn create_node(&mut self, dir: NodeId, name: &Name, is_dir: bool, attrs: &SetAttr) -> FsResult<NodeId, D::Error> {
        self.prepare().await?;
        name.check()?;
        let (start, dir_entry) = self.dir_info(dir).await?;
        let text = entry_name(name, ErrorKind::InvalidInput)?;
        let units = NameUnits::encode(text)?;
        let hash = self.name_hash(&units).await?;
        let plan = self.plan(start, Some((&units, hash)), 2 + units.entries() as u32, None).await?;
        let placeholder = Node {
            entry: u64::MAX,
            parent: dir_entry,
            first: 0,
            len: 0,
            valid: 0,
            contiguous: false,
            dir: is_dir,
            hint: ChainPos::NONE,
        };
        self.nodes.insert(RESERVED, placeholder, placeholder.dir).map_err(|_| ErrorKind::LimitExceeded)?;
        let mut append = self.append.take();
        let created = self.create_set(start, dir_entry, &units, hash, &plan, is_dir, attrs).await;
        self.nodes.remove(RESERVED);
        let (node, tag) = created?;
        DirectoryAppend::record(&mut append, Some(hash));
        if let Some(mut index) = append {
            index.free.consume(plan.start, 2 + units.entries() as u32, plan.hint);
            self.append = Some(index);
        }
        let id = self.free_id(node.entry, tag).ok_or(ErrorKind::LimitExceeded)?;
        self.nodes.insert(id, node, node.dir).map_err(|_| ErrorKind::LimitExceeded)?;
        Ok(id)
    }

    /// Removes `name` from `dir`, a directory when `want_dir`.
    async fn remove_entry(&mut self, dir: NodeId, name: &Name, want_dir: bool) -> FsResult<(), D::Error> {
        self.prepare().await?;
        name.check()?;
        let (start, _) = self.dir_info(dir).await?;
        let query = entry_name(name, ErrorKind::NotFound)?;
        let query = NameUnits::query(query).ok_or(ErrorKind::NotFound)?;
        let mut found = Located::new();
        if !self.find(start, &query, &mut found).await? {
            return Err(ErrorKind::NotFound.into());
        }
        match (want_dir, found.set.is_dir()) {
            (false, true) => return Err(ErrorKind::IsADirectory.into()),
            (true, false) => return Err(ErrorKind::NotADirectory.into()),
            _ => {}
        }
        let pinned = self.pinned_at(found.set.offset);
        if pinned.is_some_and(|id| self.nodes.is_open(id)) {
            return Err(ErrorKind::Busy.into());
        }
        let state = match pinned.and_then(|id| self.nodes.get(id)) {
            Some(node) => *node,
            None => Node::from_set(&found.set, UNKNOWN_PARENT),
        };
        if state.dir && !self.dir_is_empty(state.alloc(), state.len).await? {
            return Err(ErrorKind::DirectoryNotEmpty.into());
        }
        self.check_set_allocs(&found.set, &state).await?;
        if state.dir {
            self.note_freed_dir(&state).await?;
        }
        let mut append = self.append.take().filter(|index| index.first == start.alloc.first);
        if let Some(held) = self.held_alloc(&state, Owner::Removed(found.set.offset))? {
            self.pending = Some(held);
        }
        self.clear_set(&found.set).await?;
        if let Some(id) = pinned {
            self.mark_unlinked(id);
        }
        self.free_alloc(state.alloc(), state.len).await?;
        self.free_extras(&found.set).await?;
        if let Some(index) = &mut append && index.release(&found) {
            self.append = append;
        }
        Ok(())
    }

    fn now(&self) -> DateTime {
        let now = self.clock.now();
        match self.zone {
            Some(_) => now.with_utc_offset_minutes(self.zone).unwrap_or(now),
            None => now,
        }
    }

    fn writable(&self) -> Result<(), ErrorKind> {
        if self.read_only { Err(ErrorKind::ReadOnly) } else { Ok(()) }
    }

    /// Whether a node's sizes, or what an interrupted operation left, are
    /// not yet written.
    fn unwritten(&self) -> bool {
        self.pending.is_some() || self.pending_set.is_some() || self.nodes.first_dirty().is_some()
    }

    /// Checks that the volume is writable and finishes what an interrupted
    /// operation left.
    async fn prepare(&mut self) -> FsResult<(), D::Error> {
        self.writable()?;
        self.check_ownership().await?;
        self.nodes.remove(RESERVED);
        self.recover().await
    }

    async fn check_ownership(&mut self) -> FsResult<(), D::Error> {
        if let Some(valid) = self.allocations_checked {
            return if valid { Ok(()) } else { Err(ErrorKind::Corrupt.into()) };
        }
        let bytes = (self.vol.geometry().cluster_count() as usize).div_ceil(8).clamp(512, 65536) + 1024;
        let mut scratch = alloc::vec::Vec::new();
        scratch.try_reserve_exact(bytes).map_err(|_| ErrorKind::LimitExceeded)?;
        scratch.resize(bytes, 0);
        sync_only! {
            let result = exio::check_allocations(&mut self.dev, self.vol, &self.upcase, &mut scratch).await;
        }
        async_only! {
            let result = alloc::boxed::Box::pin(exio::check_allocations(&mut self.dev, self.vol, &self.upcase, &mut scratch)).await;
        }
        match &result {
            Ok(()) => self.allocations_checked = Some(true),
            Err(error) if error.kind() == ErrorKind::Corrupt => self.allocations_checked = Some(false),
            _ => {}
        }
        result
    }

    /// Finishes an entry set write and frees the clusters an interrupted
    /// operation held, unless it linked them. What cannot be finished
    /// because the volume is corrupt is dropped.
    async fn recover(&mut self) -> FsResult<(), D::Error> {
        if self.pending_set.is_some() || self.pending.is_some() {
            self.append = None;
        }
        let result = match self.finish_set().await {
            Ok(()) => self.finish_pending().await,
            Err(err) => Err(err),
        };
        match result {
            Err(err) if err.kind() == ErrorKind::Corrupt => {
                self.pending_set = None;
                self.pending = None;
                Ok(())
            }
            other => other,
        }
    }

    async fn finish_set(&mut self) -> FsResult<(), D::Error> {
        let Some((count, kind)) = self.pending_set.as_ref().map(|set| (set.count as usize, set.kind)) else {
            return Ok(());
        };
        let mut primary = [0u8; ENTRY_SIZE];
        let mut stream = [0u8; ENTRY_SIZE];
        self.get_bytes(self.pending_at(0), &mut primary).await?;
        if count > 1 {
            self.get_bytes(self.pending_at(1), &mut stream).await?;
        }
        let whole = primary[0] == raw::ENTRY_FILE && 1 + primary[1] as usize == count;
        let hash = if whole { self.pending_hash(count, &stream).await? } else { None };
        match kind {
            SetWrite::Insert if hash.is_some() && self.pending_checksum(count, &primary, &stream).await? == le16(&primary, 2) => {}
            SetWrite::Insert | SetWrite::Clear => {
                for index in 0..count {
                    let at = self.pending_at(index);
                    let mut kind = [0u8; 1];
                    self.get_bytes(at, &mut kind).await?;
                    if kind[0] & raw::IN_USE != 0 {
                        self.put_bytes(at, &[kind[0] & !raw::IN_USE]).await?;
                    }
                }
                if let SetWrite::Clear = kind
                    && let Some(id) = self.pinned_at(self.pending_at(0))
                {
                    self.mark_unlinked(id);
                }
            }
            SetWrite::Update | SetWrite::Revert(_) => {
                if let Some(hash) = hash {
                    if let SetWrite::Revert(old) = kind {
                        stream = old;
                    }
                    stream[4..6].copy_from_slice(&hash.to_le_bytes());
                    let sum = self.pending_checksum(count, &primary, &stream).await?;
                    primary[2..4].copy_from_slice(&sum.to_le_bytes());
                    let at = [self.pending_at(0), self.pending_at(1)];
                    self.writable()?;
                    let written = exio::write_set(&mut self.dev, &mut self.block, &mut self.vol, &at, &[primary, stream]).await;
                    self.note_refusal(&written);
                    written?;
                    self.reload_dir(at[0], &stream);
                }
            }
        }
        self.pending_set = None;
        Ok(())
    }

    /// Offset of entry `index` of the set being written.
    fn pending_at(&self, index: usize) -> u64 {
        self.pending_set.as_ref().map_or(0, |set| set.at[index])
    }

    /// The `NameHash` of the set being written, whose `count` entries
    /// start with a File entry, or `None` when they do not form a File
    /// entry set.
    async fn pending_hash(&mut self, count: usize, stream: &RawEntry) -> FsResult<Option<u16>, D::Error> {
        let len = stream[3] as usize;
        let names = len.div_ceil(raw::NAME_UNITS_PER_ENTRY);
        if !(3..=MAX_SET).contains(&count) || stream[0] != raw::ENTRY_STREAM || len == 0 || 2 + names > count {
            return Ok(None);
        }
        let mut hash = 0;
        for index in 2..count {
            let mut entry = [0u8; ENTRY_SIZE];
            self.get_bytes(self.pending_at(index), &mut entry).await?;
            if index < 2 + names {
                if entry[0] != raw::ENTRY_NAME {
                    return Ok(None);
                }
                let units = (len - (index - 2) * raw::NAME_UNITS_PER_ENTRY).min(raw::NAME_UNITS_PER_ENTRY);
                for unit in 0..units {
                    hash = raw::hash_unit(hash, self.upcase_unit(le16(&entry, 2 + unit * 2)).await?);
                }
            } else if entry[0] & raw::CATEGORY_SECONDARY == 0 || entry[0] & raw::IN_USE == 0 {
                return Ok(None);
            }
        }
        Ok(Some(hash))
    }

    /// The checksum of the set being written, with `primary` and `stream`
    /// in place of its first two entries.
    async fn pending_checksum(&mut self, count: usize, primary: &RawEntry, stream: &RawEntry) -> FsResult<u16, D::Error> {
        let mut sum = raw::set_checksum(&[*primary, *stream]);
        for index in 2..count {
            let mut entry = [0u8; ENTRY_SIZE];
            self.get_bytes(self.pending_at(index), &mut entry).await?;
            sum = entry.iter().fold(sum, |sum, &byte| sum.rotate_right(1).wrapping_add(byte as u16));
        }
        Ok(sum)
    }

    /// Takes a pinned directory's allocation and size from its stream
    /// entry, after an interrupted write to it.
    fn reload_dir(&mut self, offset: u64, stream: &RawEntry) {
        if let Some(id) = self.pinned_at(offset)
            && let Some(node) = self.nodes.get_mut(id)
            && node.dir
        {
            node.first = le32(stream, 20);
            node.contiguous = stream[1] & raw::NO_FAT_CHAIN != 0;
            node.len = le64(stream, 24);
            node.valid = le64(stream, 8).min(node.len);
            node.hint = ChainPos::NONE;
        }
    }

    async fn finish_pending(&mut self) -> FsResult<(), D::Error> {
        let Some(mut pending) = self.pending else {
            return Ok(());
        };
        if let Owner::Cut { entry, len, tail } = pending.owner {
            if !self.shrunk(entry, len).await? {
                self.pending = None;
                return Ok(());
            }
            pending.owner = if tail == 0 { Owner::None } else { Owner::Tail(tail) };
        }
        let run = pending.run.count != 0;
        let head = if run { pending.run.first } else { pending.held.head() };
        let extra = pending.held.extra();
        let mut owned = head != 0 && self.links(pending.owner, head).await?;
        if let Owner::Tail(tail) = pending.owner
            && owned
        {
            self.set_fat(tail, raw::FAT_END).await?;
            owned = false;
        }
        match pending.owner {
            Owner::Entry(offset) => self.reconcile(offset).await?,
            Owner::Removed(offset) if !owned => {
                if let Some(id) = self.pinned_at(offset)
                    && self.nodes.get(id).is_some_and(|node| node.first == head)
                {
                    self.mark_unlinked(id);
                }
            }
            _ => {}
        }
        if !owned {
            self.pending = Some(Pending {
                owner: Owner::None,
                ..pending
            });
            if run {
                self.free_run(head, pending.run.count).await?;
            } else {
                if extra != 0 {
                    self.reclaim(extra, head).await?;
                }
                if head != 0 {
                    self.reclaim(head, 0).await?;
                }
            }
        }
        self.pending = None;
        Ok(())
    }

    /// Whether the entry set at `offset` records the `DataLength` an
    /// interrupted shrink wrote, as it does once that write landed. A
    /// pinned node there then takes the sizes, as the shrink would have
    /// given it.
    async fn shrunk(&mut self, offset: u64, len: u64) -> FsResult<bool, D::Error> {
        let mut set = Set::new();
        match self.set_at(offset, &mut set).await {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::Corrupt => return Ok(false),
            Err(err) => return Err(err),
        }
        if set.data_len() != len {
            return Ok(false);
        }
        if let Some(id) = self.pinned_at(offset) {
            self.clean_node(id);
            if let Some(node) = self.nodes.get_mut(id) {
                node.len = len;
                node.valid = set.valid_len().min(len);
                node.hint = ChainPos::NONE;
            }
        }
        Ok(true)
    }

    /// Whether `owner` links the chain at `head` on disk.
    async fn links(&mut self, owner: Owner, head: u32) -> FsResult<bool, D::Error> {
        Ok(match owner {
            Owner::None => false,
            Owner::Cluster(prev) | Owner::Tail(prev) | Owner::Cut { tail: prev, .. } => {
                self.vol.geometry().is_cluster(prev) && self.fat_entry(prev).await? == head
            }
            Owner::Entry(offset) | Owner::Removed(offset) => {
                let mut set = Set::new();
                match self.set_at(offset, &mut set).await {
                    Ok(()) => set.first() == head,
                    Err(err) if err.kind() == ErrorKind::Corrupt => false,
                    Err(err) => return Err(err),
                }
            }
        })
    }

    /// Brings a pinned node at `offset` in line with its entry set after an
    /// interrupted write to it.
    async fn reconcile(&mut self, offset: u64) -> FsResult<(), D::Error> {
        let Some(id) = self.pinned_at(offset) else {
            return Ok(());
        };
        let mut set = Set::new();
        match self.set_at(offset, &mut set).await {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::Corrupt => return Ok(()),
            Err(err) => return Err(err),
        }
        let stale = self.nodes.get(id).is_some_and(|node| node.first != set.first());
        if stale {
            self.clean_node(id);
            if let Some(node) = self.nodes.get_mut(id) {
                node.first = set.first();
                node.contiguous = set.flags() & raw::NO_FAT_CHAIN != 0;
                node.len = set.data_len();
                node.valid = set.valid_len().min(set.data_len());
                node.hint = ChainPos::NONE;
            }
        }
        Ok(())
    }

    /// Frees the clusters of a chain from `head` for as long as they are
    /// allocated, stopping at a free cluster, the end, or a link out of
    /// range. `keep` stays pending once the chain ends.
    async fn reclaim(&mut self, head: u32, keep: u32) -> FsResult<(), D::Error> {
        let mut cluster = head;
        for _ in 0..self.vol.geometry().cluster_count() {
            if !self.vol.geometry().is_cluster(cluster) || !self.bit(cluster).await? {
                break;
            }
            let next = Some(self.fat_entry(cluster).await?).filter(|&next| self.vol.geometry().is_cluster(next));
            self.pending = Some(Pending {
                held: Held::new(next.unwrap_or(keep), cluster),
                owner: Owner::None,
                run: Run::NONE,
            });
            self.set_bit(cluster, ClusterState::Free).await?;
            match next {
                Some(next) => cluster = next,
                None => break,
            }
        }
        Ok(())
    }

    /// Drops the table state of a node whose entry was just removed. A node
    /// callers still pin stays, marked unlinked, so its id answers
    /// `NotFound` until the last `forget`.
    fn mark_unlinked(&mut self, id: NodeId) {
        if let Some(entry) = self.nodes.get(id).map(|node| node.entry) {
            self.unindex_moved(entry, id);
        }
        if let Some(node) = self.nodes.mark_unlinked(id) {
            node.entry = u64::MAX;
            node.first = 0;
            node.len = 0;
            node.valid = 0;
        }
    }

    fn clean_node(&mut self, id: NodeId) {
        let entry = self.nodes.get(id).map(|node| node.entry);
        self.nodes.clean(id);
        if let Some(entry) = entry && self.nodes.get(id).is_none() {
            self.unindex_moved(entry, id);
        }
    }

    fn unindex_moved(&mut self, offset: u64, id: NodeId) {
        if self.moved.get(&offset) == Some(&id) {
            self.moved.remove(&offset);
        }
    }

    fn note_refusal<V>(&mut self, result: &FsResult<V, D::Error>) {
        if let Err(err) = result
            && err.kind() == ErrorKind::ReadOnly
        {
            self.read_only = true;
        }
    }

    pub(super) async fn put(&mut self, offset: u64, data: Option<&[u8]>, len: u64) -> FsResult<(), D::Error> {
        self.begin_write().await?;
        let len = usize::try_from(len).map_err(|_| ErrorKind::LimitExceeded)?;
        let result = write_bytes(&mut self.dev, &mut self.block, offset, data, len).await;
        self.note_refusal(&result);
        result
    }

    /// Fails on a read-only volume, and sets `VolumeDirty` before the first
    /// write.
    async fn begin_write(&mut self) -> FsResult<(), D::Error> {
        self.writable()?;
        self.check_ownership().await?;
        let result = exio::begin_write(&mut self.dev, &mut self.block, &mut self.vol).await;
        self.note_refusal(&result);
        result
    }

    async fn put_bytes(&mut self, offset: u64, data: &[u8]) -> FsResult<(), D::Error> {
        self.put(offset, Some(data), data.len() as u64).await
    }

    async fn flush_device(&mut self) -> FsResult<(), D::Error> {
        if self.read_only {
            return Ok(());
        }
        let result = self.dev.flush().await;
        self.note_refusal(&result);
        result
    }

    pub(super) async fn get_bytes(&mut self, offset: u64, out: &mut [u8]) -> FsResult<(), D::Error> {
        read_bytes(&mut self.dev, &mut self.block, offset, out).await
    }

    /// Records a node's allocation and sizes in `set` and marks it modified
    /// now.
    fn touch(&self, set: &mut Set, node: &Node, alloc: Alloc, len: u64, valid: u64) {
        set_stream(&mut set.raw[1], alloc, len, valid);
        let now = self.now();
        stamp(&mut set.raw[0], MODIFIED, now);
        stamp(&mut set.raw[0], ACCESSED, now);
        if !node.dir {
            let attributes = le16(&set.raw[0], 4) | raw::ATTR_ARCHIVE;
            set.raw[0][4..6].copy_from_slice(&attributes.to_le_bytes());
        }
        raw::seal(&mut set.raw[..set.count]);
    }

    /// Writes a file's allocation, sizes and modification time to its entry
    /// set and updates its table state.
    async fn store(
        &mut self,
        id: Option<NodeId>,
        state: &Node,
        alloc: Alloc,
        len: u64,
        valid: u64,
        hint: ChainPos,
    ) -> FsResult<(), D::Error> {
        let mut set = Set::new();
        self.set_at(state.entry, &mut set).await?;
        let kind = match self.pending {
            Some(Pending { owner: Owner::Tail(_), .. }) => SetWrite::Revert(set.raw[1]),
            _ => SetWrite::Update,
        };
        self.touch(&mut set, state, alloc, len, valid);
        self.write_set(&set, 2, kind).await?;
        if let Some(id) = id {
            if let Some(node) = self.nodes.get_mut(id) {
                node.first = alloc.first;
                node.contiguous = alloc.contiguous;
                node.len = len;
                node.valid = valid;
                node.hint = hint;
            }
            self.clean_node(id);
        }
        Ok(())
    }

    /// Records a file's new sizes: in the table for a pinned node whose
    /// allocation starts where it did, else in its entry set.
    async fn publish(
        &mut self,
        id: Option<NodeId>,
        state: &Node,
        alloc: Alloc,
        len: u64,
        valid: u64,
        hint: ChainPos,
    ) -> FsResult<(), D::Error> {
        match id {
            Some(id) if alloc == state.alloc() => {
                if let Some(node) = self.nodes.get_mut(id) {
                    node.len = len;
                    node.valid = valid;
                    node.hint = hint;
                }
                self.nodes.mark_dirty(id);
                Ok(())
            }
            _ => self.store(id, state, alloc, len, valid, hint).await,
        }
    }

    async fn flush_node(&mut self, id: NodeId) -> FsResult<(), D::Error> {
        match self.nodes.get(id).copied() {
            Some(node) if self.nodes.is_dirty(id) => {
                self.store(Some(id), &node, node.alloc(), node.len, node.valid, node.hint).await
            }
            _ => Ok(()),
        }
    }

    /// Writes the first `count` entries of `set` back, the File entry last.
    async fn write_set(&mut self, set: &Set, count: usize, kind: SetWrite) -> FsResult<(), D::Error> {
        self.pending_set = Some(SetPending::new(&set.at[..set.count], kind));
        let count = count.min(set.count);
        self.put_entries(&set.at[..count], &set.raw[..count]).await?;
        self.pending_set = None;
        Ok(())
    }

    /// Marks every entry of `set` unused, the File entry first.
    async fn clear_set(&mut self, set: &Set) -> FsResult<(), D::Error> {
        self.append = None;
        self.pending_set = Some(SetPending::new(&set.at[..set.count], SetWrite::Clear));
        let mut entries = set.raw;
        self.writable()?;
        let result = exio::clear_set(&mut self.dev, &mut self.block, &mut self.vol, &set.at[..set.count], &mut entries[..set.count]).await;
        self.note_refusal(&result);
        result?;
        self.pending_set = None;
        Ok(())
    }

    /// Writes `entries` at the offsets `at`, the File entry's block last.
    async fn put_entries(&mut self, at: &[u64], entries: &[RawEntry]) -> FsResult<(), D::Error> {
        self.writable()?;
        let result = exio::write_set(&mut self.dev, &mut self.block, &mut self.vol, at, entries).await;
        self.note_refusal(&result);
        result
    }

    /// The table id and state of a node that is not the root.
    async fn any_node(&mut self, id: NodeId) -> FsResult<(Option<NodeId>, Node), D::Error> {
        if id == ROOT {
            return Err(ErrorKind::InvalidHandle.into());
        }
        if let Some(node) = self.nodes.get(id) {
            if self.nodes.is_unlinked(id) {
                return Err(ErrorKind::NotFound.into());
            }
            return Ok((Some(id), *node));
        }
        let mut set = Set::new();
        self.unpinned(id, &mut set).await?;
        Ok((None, Node::from_set(&set, UNKNOWN_PARENT)))
    }

    async fn node(&mut self, id: NodeId) -> FsResult<Node, D::Error> {
        Ok(self.any_node(id).await?.1)
    }

    async fn file_node(&mut self, id: NodeId) -> FsResult<(Option<NodeId>, Node), D::Error> {
        if id == ROOT {
            return Err(ErrorKind::IsADirectory.into());
        }
        let (id, node) = self.any_node(id).await?;
        if node.dir {
            return Err(ErrorKind::IsADirectory.into());
        }
        Ok((id, node))
    }

    pub(super) fn root_start(&self) -> DirStart {
        DirStart {
            alloc: Alloc { first: self.vol.geometry().root(), contiguous: false },
            size: u64::MAX,
        }
    }

    /// Where a directory's entries are, and the offset of its File entry.
    async fn dir_info(&mut self, dir: NodeId) -> FsResult<(DirStart, u64), D::Error> {
        if dir == ROOT {
            return Ok((self.root_start(), ROOT_ENTRY));
        }
        let node = self.node(dir).await?;
        if !node.dir {
            return Err(ErrorKind::NotADirectory.into());
        }
        Ok((DirStart { alloc: node.alloc(), size: node.len }, node.entry))
    }

    /// Scans `dir` for inactive entries and its unused allocated tail.
    ///
    /// The counts describe the directory at the time of the scan.
    ///
    /// # Errors
    /// Returns an error for invalid handles, non-directories, invalid directory
    /// chains, or device read failures.
    pub async fn directory_space(&mut self, dir: NodeId) -> FsResult<DirectorySpace, D::Error> {
        let (dir, _) = self.dir_info(dir).await?;
        let mut walk = walk(dir);
        let mut space = DirectorySpace::default();
        let mut slot = 0;
        let mut run = 0;
        while let Some(offset) = self.slot_offset(&mut walk, slot).await? {
            if space.unused_tail_slots != 0 {
                space.unused_tail_slots += 1;
            } else {
                let mut kind = [0];
                self.get_bytes(offset, &mut kind).await?;
                if kind[0] == raw::ENTRY_END {
                    space.unused_tail_slots = 1;
                } else if kind[0] & raw::IN_USE == 0 {
                    run += 1;
                    space.record_deleted(run);
                } else {
                    run = 0;
                }
            }
            slot += 1;
        }
        Ok(space)
    }

    pub(super) fn check_cluster(&self, cluster: u32) -> Result<u32, ErrorKind> {
        if self.vol.geometry().is_cluster(cluster) { Ok(cluster) } else { Err(ErrorKind::Corrupt) }
    }

    pub(super) fn cluster_at(&self, cluster: u32) -> Result<u64, ErrorKind> {
        self.vol.geometry().cluster_offset(cluster).ok_or(ErrorKind::Corrupt)
    }

    fn tag_mask(&self) -> u64 {
        (1 << self.tag_bits) - 1
    }

    /// The lowest id of the slot at `offset`.
    fn slot_base(&self, offset: u64) -> u64 {
        (offset / ENTRY_SIZE as u64) << self.tag_bits
    }

    /// The pinned node whose File entry is at `offset`. Unless a pinned
    /// node has moved, its id is among the ids of the slot.
    fn pinned_at(&self, offset: u64) -> Option<NodeId> {
        if let Some(&id) = self.moved.get(&offset) {
            return Some(id);
        }
        let base = self.slot_base(offset);
        self.nodes
            .find_in(node_id(base), node_id(base | self.tag_mask()), |_, node| node.entry == offset)
    }

    /// The first id for a set with `tag` at `offset` that no node in the
    /// table holds, from the one its tag names. `None` only when every id
    /// of the slot is taken.
    fn free_id(&self, offset: u64, tag: u32) -> Option<NodeId> {
        let (base, mask) = (self.slot_base(offset), self.tag_mask());
        let tag = u64::from(tag) & mask;
        (0..=mask)
            .map(|step| node_id(base | (tag + step) & mask))
            .find(|&id| self.nodes.get(id).is_none())
    }

    /// The id of `set` without pinning it: its pinned id, else the id a
    /// lookup would pin.
    fn id_at(&self, set: &Set) -> NodeId {
        self.pinned_at(set.offset)
            .or_else(|| self.free_id(set.offset, set.tag()))
            .unwrap_or(RESERVED)
    }

    /// Remembers the clusters of the directory `node` before it is removed,
    /// so that ids of sets it held are checked against the tree once the
    /// clusters may hold something else.
    async fn note_freed_dir(&mut self, node: &Node) -> FsResult<(), D::Error> {
        let size = self.vol.geometry().cluster_size();
        let count = u32::try_from(node.len.div_ceil(size)).unwrap_or(u32::MAX);
        if node.first == 0 || count == 0 {
            return Ok(());
        }
        if node.contiguous {
            self.note_freed_run(Run { first: node.first, count });
            return Ok(());
        }
        let mut run = Run { first: node.first, count: 1 };
        let mut at = node.first;
        for _ in 1..count.min(self.vol.geometry().cluster_count()) {
            let next = match self.next_cluster(at).await {
                Ok(Some(next)) => next,
                Ok(None) => break,
                Err(err) if err.kind() == ErrorKind::Corrupt => break,
                Err(err) => return Err(err),
            };
            if next == at.wrapping_add(1) {
                run.count += 1;
            } else {
                self.note_freed_run(run);
                run = Run { first: next, count: 1 };
            }
            at = next;
        }
        self.note_freed_run(run);
        Ok(())
    }

    fn note_freed_run(&mut self, run: Run) {
        if self.freed_any {
            return;
        }
        if self.freed_dirs.len() == MAX_FREED_DIRS {
            self.freed_dirs = alloc::vec::Vec::new();
            self.freed_any = true;
            return;
        }
        self.freed_dirs.push(run);
    }

    /// Whether `cluster` may have belonged to a directory removed during the
    /// mount.
    fn freed_dir(&self, cluster: u32) -> bool {
        self.freed_any || self.freed_dirs.iter().any(|run| cluster.wrapping_sub(run.first) < run.count)
    }

    /// Pins the node whose entry set is `set`, found in the directory whose
    /// File entry is at `parent`.
    fn intern(&mut self, set: &Set, parent: u64) -> Result<NodeId, ErrorKind> {
        if let Some(id) = self.pinned_at(set.offset) {
            self.nodes.pin(id);
            if let Some(node) = self.nodes.get_mut(id)
                && node.parent == UNKNOWN_PARENT
            {
                node.parent = parent;
            }
            return Ok(id);
        }
        let id = self.free_id(set.offset, set.tag()).ok_or(ErrorKind::LimitExceeded)?;
        self.nodes
            .insert(id, Node::from_set(set, parent), set.is_dir())
            .map_err(|_| ErrorKind::LimitExceeded)?;
        Ok(id)
    }

    /// Reads the entry set of an id that is not pinned, decoded from its
    /// location, into `set`.
    async fn unpinned(&mut self, id: NodeId, set: &mut Set) -> FsResult<(), D::Error> {
        let raw_id = id.get();
        if raw_id == ROOT.get() || raw_id >= RESERVED.get() {
            return Err(ErrorKind::InvalidHandle.into());
        }
        let offset = (raw_id >> self.tag_bits) * ENTRY_SIZE as u64;
        let Some(cluster) = self.vol.geometry().cluster_of(offset) else {
            return Err(ErrorKind::InvalidHandle.into());
        };
        match self.set_at(offset, set).await {
            Err(err) if err.kind() == ErrorKind::Corrupt => return Err(ErrorKind::InvalidHandle.into()),
            other => other?,
        }
        if self.pinned_at(offset).is_some() || self.free_id(offset, set.tag()) != Some(id) {
            return Err(ErrorKind::InvalidHandle.into());
        }
        if self.freed_dir(cluster) && !self.reachable(offset).await? {
            return Err(ErrorKind::InvalidHandle.into());
        }
        Ok(())
    }

    /// Whether the tree reaches the entry set at `offset`. The async search
    /// is boxed so that the futures of every node lookup do not hold it.
    async fn reachable(&mut self, offset: u64) -> FsResult<bool, D::Error> {
        let target = Target::ParentOf(offset);
        sync_only! {
            let found = self.search(target).await?;
        }
        async_only! {
            let found = alloc::boxed::Box::pin(self.search(target)).await?;
        }
        Ok(found.is_some())
    }

    /// Reads the entry set whose File entry is at `offset` into `set`.
    ///
    /// The directory holding it is not known, so where the set crosses
    /// into another cluster both the FAT's next cluster and the one after
    /// are tried, and the one whose entries make a valid set wins.
    pub(super) async fn set_at(&mut self, offset: u64, set: &mut Set) -> FsResult<(), D::Error> {
        let mut primary = [0u8; ENTRY_SIZE];
        self.get_bytes(offset, &mut primary).await?;
        if primary[0] != raw::ENTRY_FILE || !(2..MAX_SET).contains(&(primary[1] as usize)) {
            return Err(ErrorKind::Corrupt.into());
        }
        let count = 1 + primary[1] as usize;
        for contiguous in [false, true] {
            set.offset = offset;
            set.count = count;
            set.raw[0] = primary;
            set.at[0] = offset;
            let mut at = offset;
            let mut ok = true;
            for index in 1..count {
                at += ENTRY_SIZE as u64;
                if at % self.vol.geometry().cluster_size() == self.vol.geometry().heap_start() % self.vol.geometry().cluster_size() {
                    let cluster = self.vol.geometry().cluster_of(at - 1).ok_or(ErrorKind::Corrupt)?;
                    let next = if contiguous {
                        Some(cluster + 1).filter(|&next| self.vol.geometry().is_cluster(next))
                    } else {
                        let value = self.fat_entry(cluster).await?;
                        self.vol.geometry().is_cluster(value).then_some(value)
                    };
                    let Some(next) = next else {
                        ok = false;
                        break;
                    };
                    at = self.cluster_at(next)?;
                }
                set.at[index] = at;
                self.get_bytes(at, &mut set.raw[index]).await?;
            }
            if ok && parse_set(&set.raw[..count]) {
                return Ok(());
            }
            if set.at[1..count].windows(2).all(|pair| pair[1] == pair[0] + ENTRY_SIZE as u64)
                && set.at[1] == offset + ENTRY_SIZE as u64
            {
                break;
            }
        }
        Err(ErrorKind::Corrupt.into())
    }

    /// Byte offset of directory slot `slot`, or `None` past the end.
    pub(super) async fn slot_offset(&mut self, walk: &mut DirWalk, slot: u32) -> FsResult<Option<u64>, D::Error> {
        exio::slot_offset(&mut self.dev, &mut self.block, self.vol.geometry(), walk, slot).await
    }

    /// Reads the entry set whose File entry is directory slot `slot` into
    /// `set`. False when the entries there are not a valid set.
    async fn read_set(&mut self, walk: &mut DirWalk, slot: u32, primary: RawEntry, offset: u64, set: &mut Set) -> FsResult<bool, D::Error> {
        let count = 1 + primary[1] as usize;
        if !(3..=MAX_SET).contains(&count) {
            return Ok(false);
        }
        set.offset = offset;
        set.count = count;
        set.raw[0] = primary;
        set.at[0] = offset;
        for index in 1..count {
            let Some(at) = self.slot_offset(walk, slot + index as u32).await? else {
                return Ok(false);
            };
            set.at[index] = at;
            self.get_bytes(at, &mut set.raw[index]).await?;
        }
        Ok(parse_set(&set.raw[..count]))
    }

    /// Scans from `slot` to the next valid File entry set, reads it into
    /// `set`, and leaves `slot` after it. Returns the set's slot.
    async fn next_set(&mut self, walk: &mut DirWalk, slot: &mut u32, set: &mut Set) -> FsResult<Option<u32>, D::Error> {
        while let Some(offset) = self.slot_offset(walk, *slot).await? {
            let at = *slot;
            let mut entry = [0u8; ENTRY_SIZE];
            self.get_bytes(offset, &mut entry).await?;
            match entry[0] {
                raw::ENTRY_END => return Ok(None),
                raw::ENTRY_FILE if self.read_set(walk, at, entry, offset, set).await? => {
                    *slot = at + set.count as u32;
                    return Ok(Some(at));
                }
                _ => {}
            }
            *slot = at + 1;
        }
        Ok(None)
    }

    /// Up-cases one code unit through the volume's table.
    pub(super) async fn upcase_unit(&mut self, unit: u16) -> FsResult<u16, D::Error> {
        exio::upcase(&mut self.dev, &mut self.block, self.vol.geometry(), &mut self.upcase, unit).await
    }

    /// The `NameHash` of `name`, up-cased through the volume's table.
    async fn name_hash(&mut self, name: &NameUnits) -> FsResult<u16, D::Error> {
        let mut hash = 0;
        for &unit in name.as_slice() {
            hash = raw::hash_unit(hash, self.upcase_unit(unit).await?);
        }
        Ok(hash)
    }

    /// Whether `set` is named `name` up to case.
    async fn named(&mut self, set: &Set, name: &NameUnits) -> FsResult<bool, D::Error> {
        if set.name_len() != name.len() {
            return Ok(false);
        }
        for (unit, &other) in set.name_units().zip(name.as_slice()) {
            if unit != other && self.upcase_unit(unit).await? != self.upcase_unit(other).await? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Finds the entry set named `query`, up to case, fills `found` and
    /// returns true when there is one. Sets whose stream entry records
    /// another name length or hash are passed over unread.
    async fn find(&mut self, start: DirStart, query: &NameUnits, found: &mut Located) -> FsResult<bool, D::Error> {
        let hash = self.name_hash(query).await?;
        let mut walk = walk(start);
        let mut slot = 0;
        while let Some(offset) = self.slot_offset(&mut walk, slot).await? {
            let at = slot;
            slot += 1;
            let mut entry = [0u8; ENTRY_SIZE];
            self.get_bytes(offset, &mut entry).await?;
            match entry[0] {
                raw::ENTRY_END => break,
                raw::ENTRY_FILE if self.may_be_named(&mut walk, at, query, hash).await? => {
                    if !self.read_set(&mut walk, at, entry, offset, &mut found.set).await? {
                        continue;
                    }
                    if self.named(&found.set, query).await? {
                        found.slot = at;
                        found.hint = walk.pos();
                        found.exact = found.set.name_units().eq(query.as_slice().iter().copied());
                        return Ok(true);
                    }
                    slot = at + found.set.count as u32;
                }
                _ => {}
            }
        }
        Ok(false)
    }

    /// Whether the set whose File entry is slot `slot` may be named
    /// `name`: false only when its stream entry records another name
    /// length or name hash. `hash` is the `NameHash` of `name`.
    async fn may_be_named(&mut self, walk: &mut DirWalk, slot: u32, name: &NameUnits, hash: u16) -> FsResult<bool, D::Error> {
        Ok(self.stream_name_signature(walk, slot).await?
            .is_none_or(|(len, stored)| len == name.len() && stored == hash))
    }

    async fn stream_name_signature(&mut self, walk: &mut DirWalk, slot: u32) -> FsResult<Option<(usize, u16)>, D::Error> {
        let Some(at) = self.slot_offset(walk, slot + 1).await? else {
            return Ok(None);
        };
        let mut stream = [0u8; ENTRY_SIZE];
        self.get_bytes(at, &mut stream).await?;
        Ok((stream[0] == raw::ENTRY_STREAM).then(|| (usize::from(stream[3]), le16(&stream, 4))))
    }

    /// The first in-use root directory entry of type `kind`, with its
    /// byte offset.
    async fn find_root_entry(&mut self, kind: u8) -> FsResult<Option<(u64, RawEntry)>, D::Error> {
        let mut walk = walk(self.root_start());
        let mut slot = 0;
        while let Some(offset) = self.slot_offset(&mut walk, slot).await? {
            let mut entry = [0u8; ENTRY_SIZE];
            self.get_bytes(offset, &mut entry).await?;
            match entry[0] {
                raw::ENTRY_END => break,
                found if found == kind => return Ok(Some((offset, entry))),
                _ => {}
            }
            slot += 1;
        }
        Ok(None)
    }

    async fn dir_is_empty(&mut self, alloc: Alloc, len: u64) -> FsResult<bool, D::Error> {
        let mut walk = walk(DirStart { alloc, size: len });
        let mut slot = 0;
        while let Some(offset) = self.slot_offset(&mut walk, slot).await? {
            let mut entry = [0u8; ENTRY_SIZE];
            self.get_bytes(offset, &mut entry).await?;
            match entry[0] {
                raw::ENTRY_END => break,
                kind if kind & raw::IN_USE != 0 && kind & raw::CATEGORY_SECONDARY == 0 => return Ok(false),
                _ => {}
            }
            slot += 1;
        }
        Ok(true)
    }

    /// Searches the tree from the root, to a depth of [`MAX_DEPTH`].
    ///
    /// Fails with [`ErrorKind::Corrupt`] when a directory holds one of its
    /// ancestors, or when the directories entered, each counted at its
    /// `DataLength` and at least one cluster, add up to more than the heap.
    async fn search(&mut self, target: Target) -> FsResult<Option<u64>, D::Error> {
        let (start, entry) = match target {
            Target::Below(start, _) => (start, u64::MAX),
            Target::ParentOf(_) => (self.root_start(), ROOT_ENTRY),
        };
        let mut stack = [(start, entry, 0u32); MAX_DEPTH];
        let mut depth = 1;
        let geo = self.vol.geometry();
        let mut budget = geo.cluster_count() as u64 * geo.cluster_size();
        let mut deeper = false;
        let mut set = Set::new();
        while depth > 0 {
            let (dir, dir_entry, slot) = stack[depth - 1];
            let mut walk = walk(dir);
            let mut next = slot;
            if self.next_set(&mut walk, &mut next, &mut set).await?.is_none() {
                depth -= 1;
                continue;
            }
            stack[depth - 1].2 = next;
            match target {
                Target::ParentOf(offset) if set.offset == offset => return Ok(Some(dir_entry)),
                Target::Below(_, first) if set.is_dir() && set.first() == first => return Ok(Some(set.offset)),
                _ => {}
            }
            if set.is_dir() && set.first() != 0 {
                if stack[..depth].iter().any(|(dir, _, _)| dir.alloc.first == set.first()) {
                    return Err(ErrorKind::Corrupt.into());
                }
                if depth == MAX_DEPTH {
                    deeper = true;
                } else {
                    let cost = set.data_len().max(self.vol.geometry().cluster_size());
                    budget = budget.checked_sub(cost).ok_or(ErrorKind::Corrupt)?;
                    stack[depth] = (DirStart { alloc: set.alloc(), size: set.data_len() }, set.offset, 0);
                    depth += 1;
                }
            }
        }
        if deeper {
            return Err(ErrorKind::LimitExceeded.into());
        }
        Ok(None)
    }

    /// Whether the directory at `dir` is the one at `ancestor` or below it.
    async fn is_within(&mut self, dir: DirStart, ancestor: Alloc, len: u64) -> FsResult<bool, D::Error> {
        if dir.alloc.first == 0 || ancestor.first == 0 {
            return Ok(false);
        }
        if dir.alloc.first == ancestor.first {
            return Ok(true);
        }
        let below = DirStart { alloc: ancestor, size: len };
        Ok(self.search(Target::Below(below, dir.alloc.first)).await?.is_some())
    }

    /// Finds room for an entry set of `needed` entries in `dir`. With
    /// `check`, a name and its `NameHash`, an entry set with that name fails with
    /// [`ErrorKind::AlreadyExists`]. The entries of `reuse` count as free.
    async fn plan(
        &mut self,
        dir: DirStart,
        check: Option<(&NameUnits, u16)>,
        needed: u32,
        reuse: Option<&Set>,
    ) -> FsResult<Plan, D::Error> {
        if needed as usize > MAX_SET {
            return Err(ErrorKind::NameTooLong.into());
        }
        let eligible = check.is_some() && reuse.is_none();
        if let Some((_, hash)) = check
            && reuse.is_none()
            && let Some(index) = &self.append
            && index.first == dir.alloc.first
            && !index.hashes.contains(&hash)
        {
            let (start, hint) = match index.free.first_fit(needed) {
                Ok(fit) => fit,
                Err((slot, hint)) => {
                    let scan = self.scan_free_suffix(dir, slot, hint, needed);
                    async_only! { let scan = Box::pin(scan); }
                    scan.await?
                }
            };
            let end = u64::from(start + needed) * ENTRY_SIZE as u64;
            let cluster_size = self.vol.geometry().cluster_size();
            if end.div_ceil(cluster_size) * cluster_size > raw::MAX_DIRECTORY_SIZE {
                return Err(ErrorKind::NoSpace.into());
            }
            let mut walk = DirWalk::resume(walk(dir).dir(), hint);
            let available = self.slot_offset(&mut walk, start + needed - 1).await?.is_some();
            if available {
                return Ok(Plan { start, grow: 0, hint: walk.pos() });
            }
            if dir.size == u64::MAX {
                let known = u64::from(walk.pos().index() + 1);
                let grow = (end.div_ceil(cluster_size) - known) as u32;
                return Ok(Plan { start, grow, hint: walk.pos() });
            }
        }
        self.append = None;
        let mut append = eligible.then(|| Box::new(DirectoryAppend {
            first: dir.alloc.first, hashes: alloc::vec::Vec::new(), free: FreeSlots::new(),
        }));
        let mut walk = walk(dir);
        let mut slot = 0u32;
        let mut end = false;
        let (mut run_start, mut run_len) = (0, 0);
        let mut found = None;
        let mut scanned = Set::new();
        while let Some(offset) = self.slot_offset(&mut walk, slot).await? {
            let reused = reuse.is_some_and(|set| set.at[..set.count].contains(&offset));
            let mut entry = [0u8; ENTRY_SIZE];
            if !end && !reused {
                self.get_bytes(offset, &mut entry).await?;
            }
            let mut advance = 1;
            let free = if end || reused {
                true
            } else if entry[0] == raw::ENTRY_END {
                end = true;
                true
            } else if entry[0] == raw::ENTRY_FILE {
                if let Some((query, hash)) = check {
                    let signature = self.stream_name_signature(&mut walk, slot).await?;
                    DirectoryAppend::record(&mut append, signature.map(|(_, hash)| hash));
                    if signature.is_none_or(|(len, stored)| len == query.len() && stored == hash)
                        && self.read_set(&mut walk, slot, entry, offset, &mut scanned).await?
                    {
                        if self.named(&scanned, query).await? {
                            return Err(ErrorKind::AlreadyExists.into());
                        }
                        advance = scanned.count as u32;
                    }
                }
                false
            } else {
                entry[0] & raw::IN_USE == 0
            };
            if free {
                if run_len == 0 {
                    run_start = slot;
                    if let Some(index) = &mut append {
                        index.free.begin_run(slot, walk.pos());
                    }
                }
                run_len += 1;
                if run_len == needed && found.is_none() {
                    found = Some(run_start);
                }
            } else {
                if let Some(index) = &mut append {
                    index.free.record_run(run_len);
                }
                run_len = 0;
            }
            slot += advance;
            if found.is_some() && (end || check.is_none()) {
                break;
            }
        }
        let start = found.unwrap_or(if run_len == 0 { slot } else { run_start });
        let mut hint = walk.pos();
        if let Some(mut index) = append {
            if run_len == 0 {
                index.free.begin_run(slot, hint);
            }
            if let Ok((_, position)) = index.free.first_fit(needed) {
                hint = position;
            }
            self.append = Some(index);
        }
        if found.is_some() {
            return Ok(Plan { start, grow: 0, hint });
        }
        let per_cluster = (self.vol.geometry().cluster_size() / ENTRY_SIZE as u64) as u32;
        let grow = (needed - run_len).div_ceil(per_cluster);
        let size_after = ((start as u64 + needed as u64) * ENTRY_SIZE as u64).div_ceil(self.vol.geometry().cluster_size())
            * self.vol.geometry().cluster_size();
        if size_after > raw::MAX_DIRECTORY_SIZE {
            return Err(ErrorKind::NoSpace.into());
        }
        Ok(Plan { start, grow, hint })
    }

    async fn scan_free_suffix(&mut self, dir: DirStart, mut slot: u32, hint: ChainPos, needed: u32) -> FsResult<(u32, ChainPos), D::Error> {
        let mut walk = DirWalk::resume(walk(dir).dir(), hint);
        let mut len = 0;
        while let Some(offset) = self.slot_offset(&mut walk, slot).await? {
            let mut kind = [0];
            self.get_bytes(offset, &mut kind).await?;
            if kind[0] == raw::ENTRY_END {
                break;
            }
            if kind[0] & raw::IN_USE == 0 {
                len += 1;
            } else {
                len = 0;
            }
            slot += 1;
            if len == needed {
                break;
            }
        }
        Ok((slot - len, walk.pos()))
    }

    /// Writes `entries` into the run `plan` found in `dir`, growing it
    /// first when needed; secondary entries go first. Returns the offset
    /// of the first entry. `kind` is how recovery finishes a set that was
    /// being written: `Insert` keeps it when it landed whole, `Clear`
    /// removes it.
    /// A pending allocation is owned by the new set from its write on.
    async fn insert(&mut self, dir: DirStart, dir_entry: u64, plan: &Plan, entries: &[RawEntry], kind: SetWrite) -> FsResult<u64, D::Error> {
        let dir = if plan.grow > 0 { self.grow_dir(dir, dir_entry, plan.grow).await? } else { dir };
        let mut walk = DirWalk::resume(walk(dir).dir(), plan.hint);
        let mut at = [0u64; MAX_SET];
        for (index, slot) in at.iter_mut().enumerate().take(entries.len()) {
            *slot = self
                .slot_offset(&mut walk, plan.start + index as u32)
                .await?
                .ok_or(ErrorKind::Corrupt)?;
        }
        let at = &at[..entries.len()];
        if let Some(pending) = self.pending.as_mut()
            && pending.owner == Owner::None
        {
            pending.owner = Owner::Entry(at[0]);
        }
        if entries.len() > 1 {
            self.pending_set = Some(SetPending::new(at, kind));
        }
        if let Err(err) = self.put_entries(at, entries).await {
            let _ = self.finish_set().await;
            return Err(err);
        }
        self.pending_set = None;
        Ok(at[0])
    }

    /// Grows `dir` by what `plan` needs, so the entries can then be written
    /// with no other allocation pending. Returns the directory and the plan
    /// without growth.
    async fn grow_first(&mut self, dir: DirStart, dir_entry: u64, plan: &Plan) -> FsResult<(DirStart, Plan), D::Error> {
        let dir = if plan.grow > 0 { self.grow_dir(dir, dir_entry, plan.grow).await? } else { dir };
        Ok((dir, Plan { start: plan.start, grow: 0, hint: plan.hint }))
    }

    /// Appends `count` zeroed clusters to a directory and records its new
    /// size in its entry set. Returns where its entries now are.
    async fn grow_dir(&mut self, dir: DirStart, dir_entry: u64, count: u32) -> FsResult<DirStart, D::Error> {
        let cluster_size = self.vol.geometry().cluster_size();
        let old_len = if dir_entry == ROOT_ENTRY {
            0
        } else {
            dir.size
        };
        let old = Node {
            entry: dir_entry,
            parent: UNKNOWN_PARENT,
            first: dir.alloc.first,
            len: if dir_entry == ROOT_ENTRY { u64::MAX } else { old_len },
            valid: old_len,
            contiguous: dir.alloc.contiguous,
            dir: true,
            hint: ChainPos::NONE,
        };
        if old.first != 0 && old.contiguous {
            self.used_run_tail(old.first, old.len).await?;
        }
        let owner = if old.first == 0 { Owner::Entry(dir_entry) } else { Owner::None };
        let added = self.allocate_chain(count, true, owner).await?;
        let linked = self.link(&old, added).await;
        let alloc = match linked {
            Ok(alloc) => alloc,
            Err(err) => {
                let _ = self.recover().await;
                return Err(err);
            }
        };
        if dir_entry == ROOT_ENTRY {
            self.pending = None;
            return Ok(DirStart { alloc, size: u64::MAX });
        }
        if let Some(pending) = self.pending.as_mut()
            && let Owner::Cluster(tail) = pending.owner
        {
            pending.owner = Owner::Tail(tail);
        }
        let len = old_len.div_ceil(cluster_size) * cluster_size + count as u64 * cluster_size;
        let mut set = Set::new();
        self.set_at(dir_entry, &mut set).await?;
        let kind = match self.pending {
            Some(Pending { owner: Owner::Tail(_), .. }) => SetWrite::Revert(set.raw[1]),
            _ => SetWrite::Update,
        };
        set_stream(&mut set.raw[1], alloc, len, len);
        raw::seal(&mut set.raw[..set.count]);
        self.write_set(&set, 2, kind).await?;
        self.pending = None;
        if let Some(id) = self.pinned_at(dir_entry)
            && let Some(node) = self.nodes.get_mut(id)
        {
            node.first = alloc.first;
            node.contiguous = alloc.contiguous;
            node.len = len;
            node.valid = len;
        }
        Ok(DirStart { alloc, size: len })
    }

    /// The last cluster of a contiguous allocation, or
    /// [`ErrorKind::Corrupt`] when its size runs past the cluster heap.
    fn contiguous_tail(&self, node: &Node) -> Result<u32, ErrorKind> {
        self.run_tail(node.first, node.len)
    }

    /// The last cluster of the contiguous run of `len` bytes at `first`, or
    /// [`ErrorKind::Corrupt`] when it runs past the cluster heap.
    fn run_tail(&self, first: u32, len: u64) -> Result<u32, ErrorKind> {
        let clusters = u32::try_from(len.div_ceil(self.vol.geometry().cluster_size())).map_err(|_| ErrorKind::Corrupt)?;
        let tail = self.check_cluster(first)?.checked_add(clusters.max(1) - 1).ok_or(ErrorKind::Corrupt)?;
        self.check_cluster(tail)
    }

    /// The last cluster of the contiguous run of `len` bytes at `first`, or
    /// [`ErrorKind::Corrupt`] when it runs past the cluster heap or the
    /// bitmap does not mark all of it used.
    async fn used_run_tail(&mut self, first: u32, len: u64) -> FsResult<u32, D::Error> {
        let tail = self.run_tail(first, len)?;
        if !exio::run_used(&mut self.dev, &mut self.block, &mut self.vol, first, tail - first + 1).await? {
            return Err(ErrorKind::Corrupt.into());
        }
        Ok(tail)
    }

    /// Checks that `free_alloc` may free the allocation of `len` bytes: a
    /// contiguous one must lie in the cluster heap and be marked used.
    async fn check_alloc(&mut self, alloc: Alloc, len: u64) -> FsResult<(), D::Error> {
        if alloc.first != 0 && alloc.contiguous && len != 0 {
            self.used_run_tail(alloc.first, len).await?;
        }
        Ok(())
    }

    /// Checks every allocation that removing `set`, whose node is `node`,
    /// frees, before anything is written.
    async fn check_set_allocs(&mut self, set: &Set, node: &Node) -> FsResult<(), D::Error> {
        self.check_alloc(node.alloc(), node.len).await?;
        for (alloc, len) in set.extra_allocs() {
            self.check_alloc(alloc, len).await?;
        }
        Ok(())
    }

    /// Links the chain at `added` after the allocation of `node`, giving a
    /// contiguous allocation a FAT chain first. Returns the new allocation.
    async fn link(&mut self, node: &Node, added: u32) -> FsResult<Alloc, D::Error> {
        if node.first == 0 {
            return Ok(Alloc { first: added, contiguous: false });
        }
        let tail = if node.contiguous {
            let tail = self.contiguous_tail(node)?;
            self.writable()?;
            let linked = exio::link_run(&mut self.dev, &mut self.block, &mut self.vol, node.first, tail - node.first + 1).await;
            self.note_refusal(&linked);
            linked?;
            tail
        } else {
            let clusters = node.len.div_ceil(self.vol.geometry().cluster_size());
            let mut at = if node.hint.cluster() != 0 && (node.hint.index() as u64) < clusters {
                node.hint
            } else {
                ChainPos::start(self.check_cluster(node.first)?)
            };
            while let Some(next) = self.next_cluster(at.cluster()).await? {
                if !at.advance(next) || at.index() > self.vol.geometry().cluster_count() {
                    return Err(ErrorKind::Corrupt.into());
                }
            }
            at.cluster()
        };
        if let Some(pending) = self.pending.as_mut()
            && pending.owner == Owner::None
        {
            pending.owner = Owner::Cluster(tail);
        }
        self.set_fat(tail, added).await?;
        Ok(Alloc { first: node.first, contiguous: false })
    }

    /// Writes a new node's entry set: a directory's cluster first, then
    /// the set.
    #[allow(clippy::too_many_arguments)]
    async fn create_set(
        &mut self,
        dir: DirStart,
        dir_entry: u64,
        name: &NameUnits,
        hash: u16,
        plan: &Plan,
        is_dir: bool,
        attrs: &SetAttr,
    ) -> FsResult<(Node, u32), D::Error> {
        let now = self.now();
        let mut primary = [0u8; ENTRY_SIZE];
        let attributes = if is_dir { raw::ATTR_DIRECTORY } else { raw::ATTR_ARCHIVE };
        primary[4..6].copy_from_slice(&attributes.to_le_bytes());
        if let Some(attributes) = attrs.attributes() {
            set_attributes(&mut primary, attributes);
        }
        if attrs.permissions().is_some_and(|mode| mode.bits() & 0o222 == 0) {
            set_read_only(&mut primary, true);
        }
        stamp(&mut primary, CREATED, attrs.created().unwrap_or(now));
        stamp(&mut primary, MODIFIED, attrs.modified().unwrap_or(now));
        stamp(&mut primary, ACCESSED, attrs.accessed().unwrap_or(now));
        let mut stream = [0u8; ENTRY_SIZE];
        let mut alloc = Alloc { first: 0, contiguous: false };
        let mut len = 0;
        let (dir, plan) = self.grow_first(dir, dir_entry, plan).await?;
        if is_dir {
            alloc.first = self.allocate_chain(1, true, Owner::None).await?;
            len = self.vol.geometry().cluster_size();
        }
        set_stream(&mut stream, alloc, len, len);
        let mut set = [[0; ENTRY_SIZE]; MAX_SET];
        let inserted = match build_set(&primary, &stream, name, hash, &[], &mut set) {
            Ok(count) => self.insert(dir, dir_entry, &plan, &set[..count], SetWrite::Insert).await,
            Err(kind) => Err(kind.into()),
        };
        match inserted {
            Ok(entry) => {
                self.pending = None;
                let node = Node {
                    entry,
                    parent: dir_entry,
                    first: alloc.first,
                    len,
                    valid: len,
                    contiguous: false,
                    dir: is_dir,
                    hint: ChainPos::NONE,
                };
                Ok((node, set_tag(&set[0], &set[1])))
            }
            Err(err) => {
                let _ = self.recover().await;
                Err(err)
            }
        }
    }

    /// The primary and stream entries a moved node gets: its pending
    /// sizes, and the archive attribute for a file.
    fn moved_entries(&self, set: &Set, node: &Node, id: Option<NodeId>) -> (RawEntry, RawEntry) {
        let mut primary = set.raw[0];
        let mut stream = set.raw[1];
        set_stream(&mut stream, node.alloc(), node.len, node.valid);
        if !node.dir {
            let attributes = le16(&primary, 4) | raw::ATTR_ARCHIVE;
            primary[4..6].copy_from_slice(&attributes.to_le_bytes());
        }
        if id.is_some_and(|id| self.nodes.is_dirty(id)) {
            let now = self.now();
            stamp(&mut primary, MODIFIED, now);
            stamp(&mut primary, ACCESSED, now);
        }
        (primary, stream)
    }

    /// Renames in place to a name that differs only in case.
    async fn rewrite_name(&mut self, set: &Set, node: &Node, id: Option<NodeId>, name: &NameUnits, hash: u16) -> FsResult<(), D::Error> {
        let (primary, stream) = self.moved_entries(set, node, id);
        let mut new = *set;
        let count = build_set(&primary, &stream, name, hash, set.extras(), &mut new.raw)?;
        if count != set.count {
            return Err(ErrorKind::Corrupt.into());
        }
        self.write_set(&new, count, SetWrite::Update).await?;
        if let Some(id) = id {
            self.clean_node(id);
        }
        Ok(())
    }

    /// Writes `set` under `name` where `plan` found room in `to`, and
    /// points the pinned nodes at it. Recovery removes the new set until it
    /// has landed; [`remove_moved`](Self::remove_moved) then removes the old
    /// one.
    #[allow(clippy::too_many_arguments)]
    async fn place_moved(
        &mut self,
        set: &Set,
        node: &Node,
        id: Option<NodeId>,
        to: DirStart,
        to_entry: u64,
        plan: &Plan,
        name: &NameUnits,
        hash: u16,
    ) -> FsResult<(), D::Error> {
        let (primary, stream) = self.moved_entries(set, node, id);
        let mut raw = [[0; ENTRY_SIZE]; MAX_SET];
        let count = build_set(&primary, &stream, name, hash, set.extras(), &mut raw)?;
        let offset = self.insert(to, to_entry, plan, &raw[..count], SetWrite::Clear).await?;
        self.repoint(id, set.offset, offset, to_entry);
        if let Some(id) = id {
            self.clean_node(id);
        }
        Ok(())
    }

    /// Removes the set a move left behind. A failed removal is tried once
    /// more, and otherwise finished by the next recovery, so only the moved
    /// set keeps the name.
    async fn remove_moved(&mut self, set: &Set) -> FsResult<(), D::Error> {
        match self.clear_set(set).await {
            Err(err) => self.finish_set().await.map_err(|_| err),
            ok => ok,
        }
    }

    /// Moves the pinned node `id` and the parent of its pinned children
    /// from the set at `from` to the set at `to`, in the directory whose
    /// set is at `parent`.
    fn repoint(&mut self, id: Option<NodeId>, from: u64, to: u64, parent: u64) {
        self.nodes.for_each_mut(|_, child| {
            if child.parent == from {
                child.parent = to;
            }
        });
        if let Some(id) = id
            && let Some(state) = self.nodes.get_mut(id)
        {
            self.moved.remove(&from);
            state.entry = to;
            state.parent = parent;
            if id.get() >> self.tag_bits != to / ENTRY_SIZE as u64 {
                self.moved.insert(to, id);
            }
        }
    }

    /// Renames onto an existing entry set: the target is removed and the
    /// source written under `name`, in the target's entries when it fits
    /// them, then the target's clusters are freed.
    #[allow(clippy::too_many_arguments)]
    async fn replace(
        &mut self,
        src: &Located,
        src_node: &Node,
        src_id: Option<NodeId>,
        to: DirStart,
        to_entry: u64,
        target: &Located,
        name: &NameUnits,
        hash: u16,
    ) -> FsResult<(), D::Error> {
        let target_id = self.pinned_at(target.set.offset);
        if target_id.is_some_and(|id| self.nodes.is_open(id)) {
            return Err(ErrorKind::Busy.into());
        }
        match (src_node.dir, target.set.is_dir()) {
            (true, false) => return Err(ErrorKind::NotADirectory.into()),
            (false, true) => return Err(ErrorKind::IsADirectory.into()),
            _ => {}
        }
        let target_node = match target_id.and_then(|id| self.nodes.get(id)) {
            Some(node) => *node,
            None => Node::from_set(&target.set, UNKNOWN_PARENT),
        };
        if target_node.dir && !self.dir_is_empty(target_node.alloc(), target_node.len).await? {
            return Err(ErrorKind::DirectoryNotEmpty.into());
        }
        self.check_set_allocs(&target.set, &target_node).await?;
        if target_node.dir {
            self.note_freed_dir(&target_node).await?;
        }
        let needed = 2 + name.entries() as u32 + src.set.extras().len() as u32;
        let plan = self.plan(to, None, needed, Some(&target.set)).await?;
        let (to, plan) = self.grow_first(to, to_entry, &plan).await?;
        let held = self.held_alloc(&target_node, Owner::Removed(target.set.offset))?;
        self.pending = held;
        let placed = match self.clear_set(&target.set).await {
            Ok(()) => self.place_moved(&src.set, src_node, src_id, to, to_entry, &plan, name, hash).await,
            Err(err) => Err(err),
        };
        if let Err(err) = placed {
            let _ = self.write_set(&target.set, target.set.count, SetWrite::Insert).await;
            self.pending = held;
            let _ = self.recover().await;
            return Err(err);
        }
        let removed = self.remove_moved(&src.set).await;
        self.pending = held;
        if let Some(id) = target_id {
            self.mark_unlinked(id);
        }
        let _ = target.slot;
        self.free_alloc(target_node.alloc(), target_node.len).await?;
        self.free_extras(&target.set).await?;
        removed
    }

    /// Stores `value` as the FAT entry of `cluster`.
    pub(super) async fn set_fat(&mut self, cluster: u32, value: u32) -> FsResult<(), D::Error> {
        self.writable()?;
        let result = exio::set(&mut self.dev, &mut self.block, &mut self.vol, cluster, value).await;
        self.note_refusal(&result);
        result
    }

    /// The stored FAT entry of `cluster`.
    pub(super) async fn fat_entry(&mut self, cluster: u32) -> FsResult<u32, D::Error> {
        exio::get(&mut self.dev, &mut self.block, self.vol.geometry(), cluster).await
    }

    pub(super) async fn next_cluster(&mut self, cluster: u32) -> FsResult<Option<u32>, D::Error> {
        exio::next(&mut self.dev, &mut self.block, self.vol.geometry(), cluster).await
    }

    /// The position of cluster `want` of an allocation, walked from `hint`
    /// when it is not past `want`. A chain that ends first or loops fails
    /// with [`ErrorKind::Corrupt`].
    async fn locate_cluster(&mut self, alloc: Alloc, hint: ChainPos, want: u32) -> FsResult<ChainPos, D::Error> {
        if alloc.contiguous {
            let cluster = alloc.first.checked_add(want).ok_or(ErrorKind::Corrupt)?;
            return Ok(ChainPos::new(want, self.check_cluster(cluster)?));
        }
        let mut at = if hint.cluster() != 0 && hint.index() <= want {
            hint
        } else {
            ChainPos::start(self.check_cluster(alloc.first)?)
        };
        while at.index() < want {
            let next = self.next_cluster(at.cluster()).await?.ok_or(ErrorKind::Corrupt)?;
            if !at.advance(next) {
                return Err(ErrorKind::Corrupt.into());
            }
        }
        Ok(at)
    }

    /// Clears the bitmap bits of the `count` clusters from `first`.
    async fn free_run(&mut self, first: u32, count: u32) -> FsResult<(), D::Error> {
        self.writable()?;
        let result = exio::set_bits(&mut self.dev, &mut self.block, &mut self.vol, first, count, ClusterState::Free).await;
        self.note_refusal(&result);
        result
    }

    /// Reads bitmap bytes from `pos`, at most to the end of a cluster.
    async fn set_bit(&mut self, cluster: u32, state: ClusterState) -> FsResult<(), D::Error> {
        self.writable()?;
        let result = exio::set_bit(&mut self.dev, &mut self.block, &mut self.vol, cluster, state).await;
        self.note_refusal(&result);
        result
    }

    /// Allocates a chain of `count` clusters, zeroed when `zero` is set, and
    /// returns its first cluster. The chain stays pending, to be linked
    /// through `owner`; the caller clears `pending` once it is. Nothing is
    /// left allocated on failure.
    async fn allocate_chain(&mut self, count: u32, zero: bool, owner: Owner) -> FsResult<u32, D::Error> {
        self.pending = Some(Pending::chain(0, owner));
        let allocated = if zero {
            self.allocate_zeroed(count).await
        } else if let Err(err) = self.writable() {
            Err(err.into())
        } else {
            let held = self.pending.as_mut().map(|pending| &mut pending.held);
            let result = exio::allocate_run(&mut self.dev, &mut self.block, &mut self.vol, held, count).await;
            self.note_refusal(&result);
            result
        };
        if allocated.is_err() {
            let _ = self.recover().await;
        }
        allocated
    }

    /// Allocates a chain of `count` zeroed clusters one by one, recording
    /// them in the pending allocation.
    async fn allocate_zeroed(&mut self, count: u32) -> FsResult<u32, D::Error> {
        let (mut first, mut last) = (0, 0);
        for _ in 0..count {
            self.writable()?;
            let held = self.pending.as_mut().map(|pending| &mut pending.held);
            let result = exio::allocate(&mut self.dev, &mut self.block, &mut self.vol, held).await;
            self.note_refusal(&result);
            let cluster = result?;
            let at = self.cluster_at(cluster)?;
            self.put(at, None, self.vol.geometry().cluster_size()).await?;
            if last != 0 {
                self.set_fat(last, cluster).await?;
                if let Some(pending) = self.pending.as_mut() {
                    pending.held.set_extra(0);
                }
            }
            if first == 0 {
                first = cluster;
            }
            last = cluster;
        }
        Ok(first)
    }

    /// Frees the chain at `first`, which nothing links any more: every
    /// bitmap bit, following the FAT. Clears `pending`; on failure what is
    /// left of the chain stays pending.
    async fn free_chain(&mut self, first: u32) -> FsResult<(), D::Error> {
        let held = self.pending.map_or(Held::NONE, |pending| pending.held);
        self.writable()?;
        let pending = self.pending.insert(Pending {
            held,
            owner: Owner::None,
            run: Run::NONE,
        });
        let result = exio::free_chain(&mut self.dev, &mut self.block, &mut self.vol, &mut pending.held, first).await;
        self.note_refusal(&result);
        result?;
        self.pending = None;
        Ok(())
    }

    /// Whether the bitmap marks `cluster` used.
    async fn bit(&mut self, cluster: u32) -> FsResult<bool, D::Error> {
        exio::bit(&mut self.dev, &mut self.block, &mut self.vol, cluster).await
    }

    /// Frees an allocation of `len` bytes.
    async fn free_alloc(&mut self, alloc: Alloc, len: u64) -> FsResult<(), D::Error> {
        if alloc.first == 0 {
            return Ok(());
        }
        if !alloc.contiguous {
            return self.free_chain(alloc.first).await;
        }
        if len == 0 {
            return Ok(());
        }
        let tail = self.run_tail(alloc.first, len)?;
        self.free_run(alloc.first, tail - alloc.first + 1).await?;
        self.pending = None;
        Ok(())
    }

    /// What freeing the allocation of `node` holds until it is freed,
    /// linked through `owner`.
    fn held_alloc(&self, node: &Node, owner: Owner) -> Result<Option<Pending>, ErrorKind> {
        if node.first == 0 {
            return Ok(None);
        }
        if !node.contiguous {
            return Ok(Some(Pending::chain(node.first, owner)));
        }
        if node.len == 0 {
            return Ok(None);
        }
        let tail = self.run_tail(node.first, node.len)?;
        Ok(Some(Pending::run(node.first, tail - node.first + 1, owner)))
    }

    /// Frees the allocations of the benign secondary entries of `set`,
    /// which is no longer on disk.
    async fn free_extras(&mut self, set: &Set) -> FsResult<(), D::Error> {
        for (alloc, len) in set.extra_allocs() {
            self.free_alloc(alloc, len).await?;
        }
        Ok(())
    }

        /// Extends a file's allocation to hold `end` bytes. The new clusters
    /// are linked but not zeroed, and stay pending until the caller has
    /// recorded the new size.
    async fn cover(&mut self, state: &Node, end: u64) -> FsResult<Growth, D::Error> {
        let cluster_size = self.vol.geometry().cluster_size();
        let have = state.len.div_ceil(cluster_size);
        let need = end.div_ceil(cluster_size);
        let none = Growth { alloc: state.alloc(), added: 0 };
        if need <= have && (state.first != 0 || need == 0) {
            return Ok(none);
        }
        let extra = u32::try_from(need - have).map_err(|_| ErrorKind::NoSpace)?;
        if extra > exio::count_free(&mut self.dev, &mut self.block, &mut self.vol).await? {
            return Err(ErrorKind::NoSpace.into());
        }
        if state.first != 0 && state.contiguous {
            self.used_run_tail(state.first, state.len).await?;
        }
        let owner = if state.first == 0 { Owner::Entry(state.entry) } else { Owner::None };
        let added = self.allocate_chain(extra, false, owner).await?;
        if state.first == 0 {
            return Ok(Growth { alloc: Alloc { first: added, contiguous: false }, added });
        }
        match self.link(state, added).await {
            Ok(alloc) => {
                if let Some(pending) = self.pending.as_mut()
                    && let Owner::Cluster(tail) = pending.owner
                {
                    pending.owner = Owner::Tail(tail);
                }
                Ok(Growth { alloc, added })
            }
            Err(err) => {
                let _ = self.recover().await;
                Err(err)
            }
        }
    }

    /// Frees what [`cover`](Self::cover) added, which is still pending.
    /// Best effort.
    async fn undo_growth(&mut self, growth: Growth) {
        if growth.added != 0 {
            let _ = self.recover().await;
        }
    }

    /// Writes `len` bytes of `data`, or zeros, at byte `pos` of an
    /// allocation, and returns a hint for the last cluster written.
    async fn fill(&mut self, alloc: Alloc, hint: ChainPos, pos: u64, data: Option<&[u8]>, len: u64) -> FsResult<ChainPos, D::Error> {
        if len == 0 {
            return Ok(hint);
        }
        let cluster_size = self.vol.geometry().cluster_size();
        let mut hint = hint;
        let mut done = 0u64;
        while done < len {
            let at = pos + done;
            hint = self.locate_cluster(alloc, hint, (at / cluster_size) as u32).await?;
            let within = at % cluster_size;
            let n = (cluster_size - within).min(len - done);
            let offset = self.cluster_at(hint.cluster())? + within;
            let max = usize::try_from(len - done).unwrap_or(usize::MAX);
            let n = self.run(alloc, &mut hint, n as usize, max).await? as u64;
            let chunk = data.map(|data| &data[done as usize..(done + n) as usize]);
            self.put(offset, chunk, n).await?;
            done += n;
        }
        Ok(hint)
    }

    /// Extends `n` bytes that start in the cluster at `at` of an
    /// allocation over the clusters that follow it on disk and in the
    /// allocation, up to `max` bytes, so they take one device call. Returns
    /// the length and leaves `at` at the run's last cluster.
    async fn run(&mut self, alloc: Alloc, at: &mut ChainPos, mut n: usize, max: usize) -> FsResult<usize, D::Error> {
        let cluster_size = self.vol.geometry().cluster_size() as usize;
        if alloc.contiguous {
            let extra = u32::try_from((max - n).div_ceil(cluster_size)).map_err(|_| ErrorKind::Corrupt)?;
            let cluster = at.cluster().checked_add(extra).ok_or(ErrorKind::Corrupt)?;
            let index = at.index().checked_add(extra).ok_or(ErrorKind::Corrupt)?;
            *at = ChainPos::new(index, self.check_cluster(cluster)?);
            return Ok(max);
        }
        while n < max {
            match self.next_cluster(at.cluster()).await? {
                Some(next) if next == at.cluster() + 1 => {
                    if !at.advance(next) {
                        return Err(ErrorKind::Corrupt.into());
                    }
                    n = n.saturating_add(cluster_size).min(max);
                }
                _ => break,
            }
        }
        Ok(n)
    }
}

impl<D: BlockDevice> ExFatFs<D> {

    /// What this volume supports: case-insensitive, case-preserving UTF-16
    /// names of up to 255 code units (765 bytes of UTF-8), creation,
    /// modification and access times in 10 ms steps, the DOS attributes
    /// and, through the read-only attribute, part of the permissions.
    /// Writable unless [`is_read_only`](ExFatFs::is_read_only).
    pub fn capabilities(&self) -> Capabilities {
        let caps = Capabilities::new(CaseRule::InsensitivePreserving, Charset::Unicode, raw::MAX_NAME_UNITS * 3)
            .with_stored(Field::Created, Stored::Yes)
            .with_stored(Field::Modified, Stored::Yes)
            .with_stored(Field::Accessed, Stored::Yes)
            .with_stored(Field::Permissions, Stored::Partial)
            .with_stored(Field::Attributes, Stored::Yes)
            .with_timestamp_resolution_ns(10_000_000);
        if self.read_only { caps } else { caps.with_writable() }
    }

    /// The root directory. Always pinned.
    pub fn root(&self) -> NodeId {
        ROOT
    }

    /// Space usage in clusters. Free space comes from one scan of the
    /// allocation bitmap, which is then kept up to date.
    ///
    /// # Errors
    ///
    /// Returns allocation-metadata corruption or device read errors while obtaining an
    /// uncached free count.
    pub async fn statfs(&mut self) -> FsResult<FsStats, D::Error> {
        let free = exio::count_free(&mut self.dev, &mut self.block, &mut self.vol).await?;
        Ok(FsStats::new(self.vol.geometry().cluster_count() as u64, free as u64, self.vol.geometry().cluster_size() as u32))
    }

    /// The volume label from the Volume Label entry of the root directory,
    /// or `None` when there is none or it is empty. Unpaired surrogates
    /// read as U+FFFD. Fails with [`ErrorKind::LimitExceeded`] when `buf` is
    /// too small; 33 bytes hold any label.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::LimitExceeded`] when `buf` cannot hold the decoded label, or
    /// root-directory corruption and device read errors.
    pub async fn label<'b>(&mut self, buf: &'b mut [u8]) -> FsResult<Option<&'b str>, D::Error> {
        let Some(label) = self.volume_label().await? else {
            return Ok(None);
        };
        let len = names::utf16_to_utf8(label.as_utf16().iter().copied(), buf).ok_or(ErrorKind::LimitExceeded)?;
        Ok(core::str::from_utf8(&buf[..len]).ok())
    }

    /// The Volume GUID from the root directory's Volume GUID entry, or
    /// `None` when there is none or it is invalid: a `SecondaryCount` or
    /// `AllocationPossible` other than 0, a wrong `SetChecksum`, or the
    /// null GUID.
    ///
    /// The 16 bytes are read as the Microsoft `GUID` structure, the layout
    /// [`Guid::to_bytes`] uses. exfatprogs 1.2 `tune.exfat -u` prints the
    /// same bytes in raw order, so its text differs from [`Guid`]'s
    /// `Display` in the first three groups.
    ///
    /// # Errors
    ///
    /// Returns an error if the root directory or Volume GUID entry is
    /// corrupt or cannot be read.
    pub async fn volume_guid(&mut self) -> FsResult<Option<Guid>, D::Error> {
        Ok(self.find_root_entry(raw::ENTRY_GUID).await?.and_then(|(_, entry)| entry_guid(&entry)))
    }

    /// Finds `name` in `dir` and pins the result. Names compare through
    /// the up-case table.
    ///
    /// # Errors
    ///
    /// Returns name-validation errors, [`ErrorKind::NotADirectory`] for a file parent,
    /// [`ErrorKind::NotFound`] for a missing name, or node-capacity, corrupt-directory and
    /// device errors.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::exfat", level = "trace", skip_all, fields(dir = ?dir)))]
    pub async fn lookup(&mut self, dir: NodeId, name: &Name) -> FsResult<NodeId, D::Error> {
        name.check()?;
        let (start, dir_entry) = self.dir_info(dir).await?;
        let Some(query) = name.to_str().ok().and_then(NameUnits::query) else {
            return Err(ErrorKind::NotFound.into());
        };
        let mut found = Located::new();
        if !self.find(start, &query, &mut found).await? {
            return Err(ErrorKind::NotFound.into());
        }
        Ok(self.intern(&found.set, dir_entry)?)
    }

    /// Drops `count` pins of a node. Unknown ids and the root are ignored.
    /// A node whose sizes are not yet written stays in the table until
    /// `close`, `fsync` or `sync`; a removed node leaves the table with its
    /// last pin.
    pub fn forget(&mut self, node: NodeId, count: u64) {
        let entry = self.nodes.get(node).map(|node| node.entry);
        self.nodes.forget(node, count);
        if let Some(entry) = entry && self.nodes.get(node).is_none() {
            self.unindex_moved(entry, node);
        }
    }

    /// The directory containing `dir`, pinned. The root is its own parent.
    ///
    /// The node table remembers the directory a node was found in; when it
    /// does not, the tree is searched from the root, to a depth of 64. A
    /// directory that holds one of its ancestors, or a tree with more
    /// directories than the volume has clusters, fails the search with
    /// [`ErrorKind::Corrupt`].
    ///
    /// # Errors
    ///
    /// Returns invalid-node, non-directory, node-capacity, corrupt-directory or device read
    /// errors while finding the parent.
    pub async fn parent(&mut self, dir: NodeId) -> FsResult<NodeId, D::Error> {
        if dir == ROOT {
            return Ok(ROOT);
        }
        let (id, state) = self.any_node(dir).await?;
        if !state.dir {
            return Err(ErrorKind::NotADirectory.into());
        }
        let parent = match state.parent {
            UNKNOWN_PARENT => self.search(Target::ParentOf(state.entry)).await?.ok_or(ErrorKind::Corrupt)?,
            parent => parent,
        };
        if let Some(node) = id.and_then(|id| self.nodes.get_mut(id)) {
            node.parent = parent;
        }
        if parent == ROOT_ENTRY {
            return Ok(ROOT);
        }
        if let Some(id) = self.pinned_at(parent) {
            self.nodes.pin(id);
            return Ok(id);
        }
        let mut set = Set::new();
        self.set_at(parent, &mut set).await?;
        Ok(self.intern(&set, UNKNOWN_PARENT)?)
    }

    /// Metadata of a pinned node or of an id just returned by `readdir`.
    /// Directories have length 0.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidHandle`] for a stale id, [`ErrorKind::NotFound`] for a
    /// removed node, or corruption and device read errors.
    pub async fn stat(&mut self, node: NodeId) -> FsResult<Metadata, D::Error> {
        if node == ROOT {
            return Ok(Metadata::new(FileType::Dir, permissions(true, false)));
        }
        let (_, state) = self.any_node(node).await?;
        let mut set = Set::new();
        self.set_at(state.entry, &mut set).await?;
        Ok(metadata(&state, &set, self.zone))
    }

    /// The entry at or after `from`, or `None` at the end. The raw cursor
    /// is the index of a directory entry. A directory whose cluster chain
    /// loops fails with [`ErrorKind::Corrupt`] once the walk comes back
    /// around.
    ///
    /// # Errors
    ///
    /// Returns invalid-directory, corrupt-entry or corrupt-chain errors, or device read
    /// errors. Cursors beyond the directory return `None`.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::exfat", level = "trace", skip_all, fields(dir = ?dir)))]
    pub async fn readdir(&mut self, dir: NodeId, from: DirCursor) -> FsResult<Option<DirEntry>, D::Error> {
        let (start, dir_entry) = self.dir_info(dir).await?;
        let Ok(mut slot) = u32::try_from(from.into_raw()) else {
            return Ok(None);
        };
        let mut walk = walk(start);
        if !start.alloc.contiguous {
            walk = DirWalk::resume(walk.dir(), self.dir_hint(dir));
        }
        let mut set = Set::new();
        let next = self.next_set(&mut walk, &mut slot, &mut set).await?;
        if walk.pos().cluster() != 0 {
            self.set_dir_hint(dir, walk.pos());
        }
        if next.is_none() {
            return Ok(None);
        }
        let mut name: NameBuf = NameBuf::new();
        name.fill(|buf| names::utf16_to_utf8(set.name_units(), buf).ok_or(NameError::TooLong))
            .map_err(|_| ErrorKind::Corrupt)?;
        let node = self.id_at(&set);
        let state = match self.pinned_at(set.offset).and_then(|id| self.nodes.get(id)) {
            Some(state) => *state,
            None => Node::from_set(&set, dir_entry),
        };
        let name = name.as_name().ok_or(ErrorKind::Corrupt)?;
        let entry = DirEntry::new(name, node, metadata(&state, &set, self.zone), DirCursor::from_raw(slot as u64))
            .map_err(|_| ErrorKind::Corrupt)?
            .with_complete_metadata();
        Ok(Some(entry))
    }

    /// exFAT has no symlinks: fails with [`ErrorKind::InvalidInput`] for
    /// any node that exists.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidInput`] because this format has no symbolic links, or an
    /// error validating the supplied node.
    pub async fn readlink<'b>(&mut self, node: NodeId, buf: &'b mut [u8]) -> FsResult<&'b [u8], D::Error> {
        let _ = buf;
        if node != ROOT {
            self.any_node(node).await?;
        }
        Err(ErrorKind::InvalidInput.into())
    }

    /// Opens a pinned file: until the matching `close`, `unlink` and a
    /// replacing `rename` of it fail with [`ErrorKind::Busy`]. Fails with
    /// [`ErrorKind::IsADirectory`] for a directory, [`ErrorKind::ReadOnly`]
    /// for [`OpenMode::Write`] on a read-only volume,
    /// [`ErrorKind::InvalidHandle`] for an id that is not pinned, and
    /// [`ErrorKind::NotFound`] for a removed node.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::IsADirectory`] for a directory, [`ErrorKind::ReadOnly`] for
    /// refused write access, [`ErrorKind::InvalidHandle`] for an unpinned id, or
    /// [`ErrorKind::NotFound`] for a removed node.
    pub async fn open(&mut self, node: NodeId, mode: OpenMode) -> FsResult<(), D::Error> {
        Ok(self.nodes.open(node, mode, self.read_only)?)
    }

    /// Ends one `open` and writes the node's pending sizes and modification
    /// time to its entry set. Preceding data is flushed first; use `fsync`
    /// or `sync` to make the final metadata write durable.
    ///
    /// # Errors
    ///
    /// Returns corruption or device errors publishing pending file metadata. A returned
    /// error still consumes the open. Cancelling the async close before it finishes leaves
    /// the open for retry.
    pub async fn close(&mut self, node: NodeId) -> FsResult<(), D::Error> {
        let result = self.publish_node(node).await;
        self.nodes.close(node);
        result
    }

    /// Reads from a file at `offset`. Returns 0 at or past the end. Bytes
    /// past `ValidDataLength` read as zeros. A chain that ends before the
    /// file's size or loops fails with [`ErrorKind::Corrupt`].
    ///
    /// # Errors
    ///
    /// Returns invalid-node or directory errors, [`ErrorKind::Corrupt`] for an invalid,
    /// short or cyclic allocation chain, or device read errors. `buf` may be partly changed
    /// on failure.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::exfat", level = "trace", skip_all, fields(node = ?node, offset = offset, bytes = buf.len())))]
    pub async fn read(&mut self, node: NodeId, offset: u64, buf: &mut [u8]) -> FsResult<usize, D::Error> {
        let (_, state) = self.file_node(node).await?;
        if offset >= state.len || buf.is_empty() {
            return Ok(0);
        }
        let count = (state.len - offset).min(buf.len() as u64) as usize;
        let cluster_size = self.vol.geometry().cluster_size();
        let mut index = ChainPos::NONE;
        let mut hint = state.hint;
        let mut done = 0;
        while done < count {
            let pos = offset + done as u64;
            let within = pos % cluster_size;
            let n = ((cluster_size - within) as usize).min(count - done);
            let out = &mut buf[done..done + n];
            if pos >= state.valid {
                out.fill(0);
                done += n;
            } else {
                let valid = (state.valid - pos).min((count - done) as u64) as usize;
                index = self.locate_cluster(state.alloc(), hint, (pos / cluster_size) as u32).await?;
                let at = self.cluster_at(index.cluster())? + within;
                let n = self.run(state.alloc(), &mut index, n.min(valid), valid).await?;
                hint = index;
                read_bytes(&mut self.dev, &mut self.block, at, &mut buf[done..done + n]).await?;
                done += n;
            }
        }
        if index.cluster() != 0
            && let Some(state) = self.nodes.get_mut(node)
        {
            state.hint = index;
        }
        Ok(count)
    }

    /// Changes attributes, times and permissions. Permissions are stored
    /// only as the read-only attribute, so only the values exFAT reports
    /// (see `stat`) are accepted; others and an owner fail with
    /// [`ErrorKind::Unsupported`], as does any change to the root, which has
    /// no entry set. A pending size is written too.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::ReadOnly`] for refused writes, [`ErrorKind::Unsupported`] for
    /// fields this format cannot store, or invalid-node, corruption and device errors.
    /// Pending metadata may already be published on failure.
    pub async fn setattr(&mut self, node: NodeId, changes: &SetAttr) -> FsResult<(), D::Error> {
        self.prepare().await?;
        if changes.owner().is_some() {
            return Err(ErrorKind::Unsupported.into());
        }
        if node == ROOT {
            return match changes.is_empty() {
                true => Ok(()),
                false => Err(ErrorKind::Unsupported.into()),
            };
        }
        let (id, state) = self.any_node(node).await?;
        let read_only = match changes.permissions() {
            Some(wanted) => Some(read_only_bit(state.dir, wanted).ok_or(ErrorKind::Unsupported)?),
            None => None,
        };
        if !self.nodes.is_dirty(node) && changes.is_empty() {
            return Ok(());
        }
        let mut set = Set::new();
        self.set_at(state.entry, &mut set).await?;
        if self.nodes.is_dirty(node) {
            self.touch(&mut set, &state, state.alloc(), state.len, state.valid);
        }
        if let Some(attributes) = changes.attributes() {
            set_attributes(&mut set.raw[0], attributes);
        }
        if let Some(read_only) = read_only {
            set_read_only(&mut set.raw[0], read_only);
        }
        for (which, time) in [(CREATED, changes.created()), (MODIFIED, changes.modified()), (ACCESSED, changes.accessed())] {
            if let Some(time) = time {
                stamp(&mut set.raw[0], which, time);
            }
        }
        raw::seal(&mut set.raw[..set.count]);
        self.write_set(&set, 2, SetWrite::Update).await?;
        if let Some(id) = id {
            self.clean_node(id);
        }
        Ok(())
    }

    /// Writes to a file at `offset`, growing it. Bytes between the old
    /// `ValidDataLength` and `offset` are zeroed first. A volume without
    /// room for the new clusters fails with [`ErrorKind::NoSpace`] and
    /// changes nothing, and a write that would end past `u64::MAX` with
    /// [`ErrorKind::FileTooLarge`].
    ///
    /// The new sizes of a pinned file are written by `close`, `fsync`
    /// or `sync`, with the modification time and the archive
    /// attribute.
    ///
    /// # Errors
    ///
    /// Returns read-only, invalid-node or directory errors, [`ErrorKind::FileTooLarge`] for
    /// an unrepresentable end position, [`ErrorKind::NoSpace`] for exhausted allocation
    /// space, or corruption and device errors. Failure can leave partial data or metadata
    /// changes without reporting progress.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::exfat", level = "trace", skip_all, fields(node = ?node, offset = offset, bytes = buf.len())))]
    pub async fn write(&mut self, node: NodeId, offset: u64, buf: &[u8]) -> FsResult<usize, D::Error> {
        self.prepare().await?;
        let (id, state) = self.file_node(node).await?;
        if buf.is_empty() {
            return Ok(0);
        }
        let end = offset.checked_add(buf.len() as u64).ok_or(ErrorKind::FileTooLarge)?;
        let growth = self.cover(&state, end).await?;
        let hint = if growth.alloc == state.alloc() { state.hint } else { ChainPos::NONE };
        let filled = if offset > state.valid {
            self.fill(growth.alloc, hint, state.valid, None, offset - state.valid).await
        } else {
            Ok(hint)
        };
        let written = match filled {
            Ok(hint) => self.fill(growth.alloc, hint, offset, Some(buf), buf.len() as u64).await,
            Err(err) => Err(err),
        };
        let hint = match written {
            Ok(hint) => hint,
            Err(err) => {
                self.undo_growth(growth).await;
                return Err(err);
            }
        };
        let len = state.len.max(end);
        let valid = state.valid.max(end);
        if let Err(err) = self.publish(id, &state, growth.alloc, len, valid, hint).await {
            self.undo_growth(growth).await;
            return Err(err);
        }
        self.pending = None;
        Ok(buf.len())
    }

    /// Truncates or extends a file. Growth allocates clusters and raises
    /// `DataLength` only, so it reads as zeros without writing them.
    /// Shrinking writes the new sizes at once and frees the clusters past
    /// them. A changed size sets the archive attribute. A contiguous
    /// allocation that runs past the cluster heap, or that the bitmap does
    /// not mark used throughout, fails with [`ErrorKind::Corrupt`] before
    /// anything is written. The first mutation also validates exclusive
    /// allocation ownership, as described by [`Self::mount`].
    ///
    /// # Errors
    ///
    /// Returns read-only, invalid-node or directory errors, allocation-capacity errors, or
    /// corruption and device errors. A failure may follow a partial resize.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::exfat", level = "trace", skip_all, fields(node = ?node, len = len)))]
    pub async fn truncate(&mut self, node: NodeId, len: u64) -> FsResult<(), D::Error> {
        self.prepare().await?;
        let (id, state) = self.file_node(node).await?;
        if len > state.len {
            let growth = self.cover(&state, len).await?;
            let hint = if growth.alloc == state.alloc() { state.hint } else { ChainPos::NONE };
            if let Err(err) = self.publish(id, &state, growth.alloc, len, state.valid, hint).await {
                self.undo_growth(growth).await;
                return Err(err);
            }
            self.pending = None;
            return Ok(());
        }
        if len == state.len {
            return Ok(());
        }
        if state.first != 0 && state.contiguous {
            self.used_run_tail(state.first, state.len).await?;
        }
        let cluster_size = self.vol.geometry().cluster_size();
        let keep = len.div_ceil(cluster_size) as u32;
        let had = state.len.div_ceil(cluster_size) as u32;
        let alloc = if keep == 0 { Alloc { first: 0, contiguous: false } } else { state.alloc() };
        let shrinks = state.first != 0 && keep != had;
        let mut tail = None;
        if shrinks && keep == 0 {
            self.pending = self.held_alloc(&state, Owner::Entry(state.entry))?;
        } else if shrinks && state.contiguous {
            let cut = Owner::Cut { entry: state.entry, len, tail: 0 };
            self.pending = Some(Pending::run(state.first + keep, had - keep, cut));
        } else if shrinks {
            let last = self.locate_cluster(state.alloc(), ChainPos::NONE, keep - 1).await?.cluster();
            if let Some(next) = self.next_cluster(last).await? {
                tail = Some((last, next));
                let cut = Owner::Cut { entry: state.entry, len, tail: last };
                self.pending = Some(Pending::chain(next, cut));
            }
        }
        self.store(id, &state, alloc, len, state.valid.min(len), ChainPos::NONE).await?;
        if !shrinks {
            return Ok(());
        }
        if keep == 0 {
            return self.free_alloc(state.alloc(), state.len).await;
        }
        if state.contiguous {
            self.pending = Some(Pending::run(state.first + keep, had - keep, Owner::None));
            self.free_run(state.first + keep, had - keep).await?;
            self.pending = None;
            return Ok(());
        }
        if let Some((last, next)) = tail {
            self.pending = Some(Pending::chain(next, Owner::Tail(last)));
            self.set_fat(last, raw::FAT_END).await?;
            self.free_chain(next).await?;
        }
        Ok(())
    }

    /// Writes the node's pending sizes and modification time, then flushes
    /// the device.
    ///
    /// # Errors
    ///
    /// Returns corruption or device errors publishing pending file metadata or flushing the
    /// device. Earlier successful writes remain applied.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::exfat", level = "trace", skip_all, fields(node = ?node)))]
    pub async fn fsync(&mut self, node: NodeId) -> FsResult<(), D::Error> {
        self.publish_node(node).await?;
        self.flush_device().await
    }

    /// Creates the empty file `name` in `dir` and pins it.
    ///
    /// `attrs` sets the attributes, which default to archive, the creation,
    /// modification and access times, which default to now, and, when it
    /// has no write bits, the read-only attribute; owners and other
    /// permissions are ignored. Fails with [`ErrorKind::AlreadyExists`]
    /// when a name matches through the up-case table,
    /// [`ErrorKind::InvalidInput`] or [`ErrorKind::NameTooLong`] for a name
    /// exFAT cannot hold, and [`ErrorKind::NoSpace`] when the volume or a
    /// 256 MiB directory is full.
    ///
    /// # Errors
    ///
    /// Returns invalid-name or invalid-parent errors, [`ErrorKind::AlreadyExists`] for a
    /// matching name, capacity or read-only errors, or corruption and device errors. A
    /// failure may follow allocation or partial entry writes.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::exfat", level = "trace", skip_all, fields(dir = ?dir)))]
    pub async fn create(&mut self, dir: NodeId, name: &Name, attrs: &SetAttr) -> FsResult<NodeId, D::Error> {
        self.create_node(dir, name, false, attrs).await
    }

    /// Creates the empty directory `name` in `dir` with one zeroed cluster
    /// and pins it, as `create` does for a file.
    ///
    /// # Errors
    ///
    /// Returns the same name, parent, collision, capacity, read-only and device errors as
    /// [`create`](Self::create). Directory allocation may have begun before failure.
    pub async fn mkdir(&mut self, dir: NodeId, name: &Name, attrs: &SetAttr) -> FsResult<NodeId, D::Error> {
        self.create_node(dir, name, true, attrs).await
    }

    /// Removes the file `name` from `dir` and frees its clusters, with
    /// those its Vendor Allocation entries hold. Fails with
    /// [`ErrorKind::IsADirectory`] for a directory and with
    /// [`ErrorKind::Busy`] while the node is open. A pinned node that is
    /// not open is removed; its id then answers [`ErrorKind::NotFound`]
    /// until its last `forget`.
    ///
    /// # Errors
    ///
    /// Returns invalid-name or invalid-parent errors, [`ErrorKind::NotFound`] for a missing
    /// name, [`ErrorKind::IsADirectory`] for a directory, [`ErrorKind::Busy`] for an open
    /// file, or read-only, corruption and device errors. A failure may follow entry
    /// deletion or partial reclamation.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::exfat", level = "trace", skip_all, fields(dir = ?dir)))]
    pub async fn unlink(&mut self, dir: NodeId, name: &Name) -> FsResult<(), D::Error> {
        self.remove_entry(dir, name, false).await
    }

    /// Removes the empty directory `name` from `dir`, as `unlink` does a
    /// file. Fails with [`ErrorKind::NotADirectory`] for anything else and
    /// [`ErrorKind::DirectoryNotEmpty`] for a directory with entries.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::NotADirectory`] for a file, [`ErrorKind::DirectoryNotEmpty`]
    /// for a nonempty directory, or the name, parent, lookup, read-only, corruption and
    /// device errors of [`unlink`](Self::unlink). Earlier writes are not rolled back.
    pub async fn rmdir(&mut self, dir: NodeId, name: &Name) -> FsResult<(), D::Error> {
        self.remove_entry(dir, name, true).await
    }

    /// Moves `from` in `from_dir` to `to` in `to_dir`. The moved node keeps
    /// its `NodeId` when it is pinned. A renamed file gets the archive
    /// attribute; a directory keeps its attributes.
    ///
    /// An existing `to` is replaced unless `mode` is
    /// [`RenameMode::NoReplace`] ([`ErrorKind::AlreadyExists`]): a file by
    /// a file, an empty directory by a directory; the replaced node's
    /// clusters are freed as by `unlink`; an open target fails with
    /// [`ErrorKind::Busy`]. The result is named `to` as given, and takes
    /// the target's entries when it fits them. A rename that changes only
    /// the case rewrites the entry set in place. Moving a directory into
    /// itself or below, or a `to` that `create` would refuse, fails with
    /// [`ErrorKind::InvalidInput`].
    ///
    /// # Errors
    ///
    /// Returns the replacement and ancestry errors described above, or invalid-name,
    /// missing-entry, invalid-parent, capacity, read-only, corruption and device errors. An
    /// I/O failure may leave partial directory changes.
    pub async fn rename(
        &mut self,
        from_dir: NodeId,
        from: &Name,
        to_dir: NodeId,
        to: &Name,
        mode: RenameMode,
    ) -> FsResult<(), D::Error> {
        self.prepare().await?;
        self.append = None;
        from.check()?;
        to.check()?;
        let (from_start, _) = self.dir_info(from_dir).await?;
        let (to_start, to_entry) = self.dir_info(to_dir).await?;
        let from_text = entry_name(from, ErrorKind::NotFound)?;
        let to_text = entry_name(to, ErrorKind::InvalidInput)?;
        let units = NameUnits::encode(to_text)?;
        let hash = self.name_hash(&units).await?;
        let from_query = NameUnits::query(from_text).ok_or(ErrorKind::NotFound)?;
        let mut src = Located::new();
        if !self.find(from_start, &from_query, &mut src).await? {
            return Err(ErrorKind::NotFound.into());
        }
        let src_id = self.pinned_at(src.set.offset);
        let src_node = match src_id.and_then(|id| self.nodes.get(id)) {
            Some(node) => *node,
            None => Node::from_set(&src.set, UNKNOWN_PARENT),
        };
        if src_node.dir && self.is_within(to_start, src_node.alloc(), src_node.len).await? {
            return Err(ErrorKind::InvalidInput.into());
        }
        let mut target = Located::new();
        let exists = self.find(to_start, &units, &mut target).await?;
        match exists.then_some(&target) {
            Some(target) if target.set.offset == src.set.offset => {
                if target.exact {
                    return Ok(());
                }
                self.rewrite_name(&src.set, &src_node, src_id, &units, hash).await
            }
            Some(target) => {
                if mode == RenameMode::NoReplace {
                    return Err(ErrorKind::AlreadyExists.into());
                }
                self.replace(&src, &src_node, src_id, to_start, to_entry, target, &units, hash).await
            }
            None => {
                let plan = self.plan(to_start, None, 2 + units.entries() as u32 + src.set.extras().len() as u32, None).await?;
                self.place_moved(&src.set, &src_node, src_id, to_start, to_entry, &plan, &units, hash).await?;
                self.remove_moved(&src.set).await
            }
        }
    }

    /// Writes every pending size and modification time and `PercentInUse`,
    /// flushes the device, clears the `VolumeDirty` flag this driver set,
    /// then flushes the device again.
    ///
    /// A node whose entry set cannot be read any more does not stop the
    /// others: its pending sizes are dropped, the rest is written and the
    /// device flushed, `VolumeDirty` stays set, and `sync` then fails with
    /// [`ErrorKind::Corrupt`].
    ///
    /// A read-only volume is not written: `sync` fails with
    /// [`ErrorKind::ReadOnly`] when a refused write left pending sizes, or
    /// what an interrupted operation left, unwritten, and succeeds otherwise.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::ReadOnly`] for unwritable pending changes,
    /// [`ErrorKind::Corrupt`] when pending metadata or interrupted operations cannot be
    /// recovered, or device read, write and flush errors. Completed writes remain applied.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::exfat", level = "trace", skip_all))]
    pub async fn sync(&mut self) -> FsResult<(), D::Error> {
        if self.read_only {
            return if self.unwritten() { Err(ErrorKind::ReadOnly.into()) } else { Ok(()) };
        }
        self.recover().await?;
        let mut corrupt = None;
        while let Some(id) = self.nodes.first_dirty() {
            match self.flush_node(id).await {
                Err(err) if err.kind() == ErrorKind::Corrupt => {
                    self.clean_node(id);
                    corrupt = Some(err);
                }
                other => other?,
            }
        }
        if let Some(err) = corrupt {
            self.flush_device().await?;
            return Err(err);
        }
        if self.vol.allocation_changed() {
            exio::count_free(&mut self.dev, &mut self.block, &mut self.vol).await?;
            self.writable()?;
            let written = exio::write_percent_in_use(&mut self.dev, &mut self.block, &mut self.vol).await;
            self.note_refusal(&written);
            written?;
        }
        let cleared = exio::clear_dirty(&mut self.dev, &mut self.block, &mut self.vol).await;
        self.note_refusal(&cleared);
        cleared?;
        self.flush_device().await
    }

    /// Resolves a path relative to the filesystem root.
    ///
    /// # Errors
    ///
    /// Returns invalid-component, missing-entry, non-directory or policy errors from
    /// [`FileSystem::resolve`], and propagates filesystem and device errors.
    pub async fn resolve(&mut self, path: &[u8], how: hadris_fs::Resolve) -> FsResult<NodeId, D::Error> {
        FileSystem::resolve(self, path, how).await
    }
}

filesystem_impl!(ExFatFs);

}

/// What a tree search looks for.
#[derive(Clone, Copy)]
enum Target {
    /// The directory holding the entry set at this offset.
    ParentOf(u64),
    /// A directory with this first cluster, below the given directory.
    Below(DirStart, u32),
}
