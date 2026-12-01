use alloc::{boxed::Box, collections::BTreeMap};
use core::fmt;

use super::block_io::{BlockBuf, new_block, read_bytes, write_bytes};
use super::dirs;
use super::fsapi::FileSystem;
use super::rawio;
use super::storage::BlockDevice;
use hadris_fat_raw::io::{ChainPos, DirStart, DirWalk, Fat, Held};
use hadris_fat_raw::lfn::{self, Assembler};
use hadris_fat_raw::{
    self as raw, LongEntry, RootLocation, ShortEntry, Slot, date, name as names, short_name,
};
use hadris_fs::{
    Capabilities, CaseRule, Charset, Clock, CodePage, DateTime, DirCursor, DirEntry, ErrorKind,
    Extent, Field, FileType, FsResult, FsStats, Metadata, MountError, MountOptions, Name, NameBuf,
    NameError, NodeId, OpenMode, RenameMode, SetAttr, Stored,
};

use crate::CacheOptions;
use crate::cache::{Blocks, ChainCache};
use crate::free_slots::FreeSlots;
use crate::names::{
    CANDIDATES, NewName, Query, apply_attributes, hashed_short_names, is_exact, permissions,
    read_only_bit, set_read_only, stamp,
};
use crate::table::{RESERVED, ROOT, Table, entry_name, node_id};
use crate::{DirectorySpace, FatKind, Geometry, RenamePhase, VolumeLabel, push_run};

struct MetadataDevice<D> {
    inner: D,
    blocks: Blocks,
}

impl<D: hadris_io::ErrorType> hadris_io::ErrorType for MetadataDevice<D> {
    type Error = D::Error;
}

sync_only! {
io_transform! {
impl<D: BlockDevice> BlockDevice for MetadataDevice<D> {
    fn block_size(&self) -> hadris_storage::BlockSize {
        self.inner.block_size()
    }
    fn physical_block_size(&self) -> hadris_storage::BlockSize {
        self.inner.physical_block_size()
    }
    fn block_count(&self) -> u64 {
        self.inner.block_count()
    }
    fn max_block_count(&self) -> u64 {
        self.inner.max_block_count()
    }
    fn disk_offset(&self) -> u64 {
        self.inner.disk_offset()
    }
    fn writable(&self) -> bool {
        self.inner.writable()
    }

    async fn read_blocks(
        &mut self,
        first: hadris_storage::BlockIndex,
        buf: &mut [u8],
    ) -> Result<(), hadris_io::Error<D::Error>> {
        let Self { inner, blocks } = self;
        if !blocks.enabled() {
            return inner.read_blocks(first, buf).await;
        }
        if buf.len() == inner.block_size().get() as usize && let Some(bytes) = blocks.get(first.get()) {
            buf.copy_from_slice(bytes);
            return Ok(());
        }
        inner.read_blocks(first, buf).await?;
        if buf.len() == inner.block_size().get() as usize {
            blocks.insert(first.get(), buf);
        }
        Ok(())
    }

    async fn write_blocks(
        &mut self,
        first: hadris_storage::BlockIndex,
        buf: &[u8],
    ) -> Result<(), hadris_io::Error<D::Error>> {
        if !self.blocks.enabled() {
            return self.inner.write_blocks(first, buf).await;
        }
        let count = buf.len().div_ceil(self.block_size().get() as usize) as u64;
        self.blocks.invalidate(first.get(), count);
        self.inner.write_blocks(first, buf).await
    }

    async fn flush(&mut self) -> Result<(), hadris_io::Error<D::Error>> {
        self.inner.flush().await
    }
}

}
}
async_only! {
impl<D: BlockDevice> BlockDevice for MetadataDevice<D> {
    type State = D::State;
    fn block_size(&self) -> hadris_storage::BlockSize {
        self.inner.block_size()
    }
    fn physical_block_size(&self) -> hadris_storage::BlockSize {
        self.inner.physical_block_size()
    }
    fn block_count(&self) -> u64 {
        self.inner.block_count()
    }
    fn max_block_count(&self) -> u64 {
        self.inner.max_block_count()
    }
    fn disk_offset(&self) -> u64 {
        self.inner.disk_offset()
    }
    fn writable(&self) -> bool {
        self.inner.writable()
    }
    fn poll_read_blocks(
        &mut self,
        state: &mut Self::State,
        cx: &mut core::task::Context<'_>,
        first: hadris_storage::BlockIndex,
        buf: &mut [u8],
    ) -> core::task::Poll<Result<(), hadris_io::Error<D::Error>>> {
        if !self.blocks.enabled() {
            return self.inner.poll_read_blocks(state, cx, first, buf);
        }
        if buf.len() == self.block_size().get() as usize
            && let Some(bytes) = self.blocks.get(first.get())
        {
            buf.copy_from_slice(bytes);
            return core::task::Poll::Ready(Ok(()));
        }
        match self.inner.poll_read_blocks(state, cx, first, buf) {
            core::task::Poll::Ready(Ok(())) => {
                if buf.len() == self.block_size().get() as usize {
                    self.blocks.insert(first.get(), buf);
                }
                core::task::Poll::Ready(Ok(()))
            }
            result => result,
        }
    }
    fn poll_write_blocks(
        &mut self,
        state: &mut Self::State,
        cx: &mut core::task::Context<'_>,
        first: hadris_storage::BlockIndex,
        buf: &[u8],
    ) -> core::task::Poll<Result<(), hadris_io::Error<D::Error>>> {
        let count = buf.len().div_ceil(self.block_size().get() as usize) as u64;
        self.blocks.invalidate(first.get(), count);
        self.inner.poll_write_blocks(state, cx, first, buf)
    }
    fn poll_flush(
        &mut self,
        state: &mut Self::State,
        cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<Result<(), hadris_io::Error<D::Error>>> {
        self.inner.poll_flush(state, cx)
    }
    fn cancel(&mut self, state: &mut Self::State) {
        self.inner.cancel(state);
        self.blocks.clear();
    }
}
}

/// Size of one directory entry.
const ENTRY_SIZE: u64 = raw::ENTRY_SIZE as u64;
const MAX_FILE_SIZE: u64 = u32::MAX as u64;
/// The first name byte of a deleted entry.
const DELETED: u8 = raw::ENTRY_FREE;

/// State of a pinned node.
#[derive(Debug, Clone, Copy)]
struct Node {
    /// Byte offset of the node's short entry on the volume.
    entry: u64,
    first: u32,
    size: u32,
    dir: bool,
    /// A known position in the chain, so sequential reads do not walk it
    /// from the start.
    hint: ChainPos,
}

impl Node {
    fn new(entry: u64, short: &ShortEntry, kind: FatKind) -> Self {
        Self {
            entry,
            first: short.first_cluster(kind),
            size: short.size(),
            dir: short.is_dir(),
            hint: ChainPos::NONE,
        }
    }
}

/// A visible short entry found by a directory scan.
struct Found {
    slot: u32,
    offset: u64,
    entry: ShortEntry,
    /// The slot of the last long-name fragment that started a name before
    /// this entry, meaningful only when the name assembled.
    long_start: u32,
}

/// A named entry: its short entry and the slots its name occupies.
#[derive(Clone, Copy)]
struct Located {
    /// The first slot of the entry, its first long-name fragment if it has a
    /// valid long name.
    first: u32,
    slot: u32,
    offset: u64,
    entry: ShortEntry,
    hint: ChainPos,
    /// Whether the query equals the entry's name exactly.
    exact: bool,
}

struct IndexedName {
    located: Located,
    long: Option<alloc::boxed::Box<[u16]>>,
    long_hash: Option<u64>,
    short_hash: u64,
}

struct ListedEntry {
    start: DirStart,
    located: Located,
    long: Option<alloc::boxed::Box<[u16]>>,
}

struct DirectoryIndex {
    limit: usize,
    start: Option<DirStart>,
    entries: alloc::vec::Vec<IndexedName>,
    walk: DirWalk,
    slot: u32,
}

impl DirectoryIndex {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            start: None,
            entries: alloc::vec::Vec::with_capacity(limit),
            walk: DirWalk::new(DirStart::Chain(0)),
            slot: 0,
        }
    }

    fn clear(&mut self) {
        self.start = None;
        self.entries.clear();
        self.slot = 0;
    }

    fn select(&mut self, start: DirStart) {
        if self.start != Some(start) {
            self.clear();
            self.start = Some(start);
            self.walk = DirWalk::new(start);
        }
    }
}

struct AppendIndex {
    limit: usize,
    dir: DirStart,
    names: alloc::vec::Vec<[u8; 11]>,
    long_names: alloc::vec::Vec<(u32, Box<[u16]>)>,
    free: FreeSlots,
}

impl AppendIndex {
    const LIMIT: usize = 2048;

    fn record_name(
        append: &mut Option<Box<Self>>,
        slot: u32,
        name: [u8; 11],
        long: Option<&[u16]>,
    ) {
        let Some(index) = append else {
            return;
        };
        if index.names.len() == index.limit
            || index.long_names.len() == index.limit
            || name[0] == 0x05
            || !name.is_ascii()
            || name.iter().any(u8::is_ascii_lowercase)
        {
            *append = None;
            return;
        }
        let at = index.names.partition_point(|existing| *existing < name);
        if index.names.len() == index.names.capacity() {
            let capacity = (index.names.capacity().max(4) * 2).min(index.limit);
            index.names.reserve_exact(capacity - index.names.len());
        }
        index.names.insert(at, name);
        if let Some(long) = long {
            index.long_names.push((slot, long.into()));
        }
    }

    fn release(&mut self, entry: &Located) -> bool {
        let Ok(at) = self.names.binary_search(&entry.entry.name()) else {
            return false;
        };
        self.names.remove(at);
        if let Some(at) = self
            .long_names
            .iter()
            .position(|(slot, _)| *slot == entry.slot)
        {
            self.long_names.swap_remove(at);
        }
        self.free
            .release(entry.first, entry.slot - entry.first + 1, entry.hint);
        true
    }
}

/// Where a new entry goes.
struct Plan {
    hint: ChainPos,
    /// The first slot of the run.
    start: u32,
    slots: u32,
    /// Clusters to append to the directory first, after `tail`.
    grow: u32,
    tail: u32,
    short: [u8; 11],
    nt_case: u8,
}

/// Entries a new name may take the place of while it is planned.
#[derive(Clone, Copy, Default)]
struct Skip {
    /// A short entry whose name does not count as taken.
    entry: Option<u64>,
    /// Slots, inclusive, that count as free and whose names do not count.
    run: Option<(u32, u32)>,
    /// No name counts as taken: the entry planned is a volume label.
    label: bool,
}

impl Skip {
    fn covers(&self, slot: u32, offset: u64) -> bool {
        self.label
            || self.entry == Some(offset)
            || self
                .run
                .is_some_and(|(first, last)| (first..=last).contains(&slot))
    }
}

/// The raw slots of an entry and its long name, kept to undo its removal.
struct SavedRun {
    first: u32,
    len: u32,
    raw: [[u8; ENTRY_SIZE as usize]; lfn::MAX_ENTRIES + 1],
}

#[derive(Clone, Copy)]
struct NodeSlot {
    dir: DirStart,
    slot: u32,
    offset: u64,
    position: ChainPos,
}

struct PendingRename {
    source: Run,
    source_offset: u64,
    destination: Run,
    offset: u64,
    entry: ShortEntry,
    dot_dot: Option<(u32, u32)>,
    target_offset: Option<u64>,
    saved: Option<alloc::boxed::Box<SavedRun>>,
    end: Option<u64>,
    phase: RenamePhase,
}

/// Clusters added to a file's chain, to undo on failure.
#[derive(Clone, Copy)]
struct Growth {
    first: u32,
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
    /// The short entry at this byte offset, of a node that stays.
    Entry(u64),
    /// The short entry at this byte offset, of a node being removed.
    Removed(u64),
    /// The FAT entry of `tail` after a shrink to `size` bytes that the short
    /// entry at `entry` may not record yet: recovery cuts the chain there
    /// once the entry records `size`, and leaves it to the file otherwise.
    Cut { entry: u64, size: u32, tail: u32 },
}

/// Clusters an unfinished operation holds: allocated but not yet linked,
/// or unlinked but not yet freed. The next writing operation frees them
/// unless `owner` links `head` on disk.
#[derive(Debug, Clone, Copy)]
struct Pending {
    /// The chain, and one more chain, allocated or being freed, that the
    /// chain does not reach: a single cluster, or one that leads into it.
    held: Held,
    owner: Owner,
}

impl Pending {
    const fn chain(head: u32, owner: Owner) -> Self {
        Self {
            held: Held::new(head, 0),
            owner,
        }
    }
}

/// Long-name slots `first..short` of `dir` that belong to the short entry
/// in slot `short`. An operation that writes or clears them sets this
/// first; the next writing operation clears them when that short entry is
/// not there.
#[derive(Debug, Clone, Copy)]
struct Run {
    dir: DirStart,
    first: u32,
    short: u32,
}

impl Run {
    fn of(dir: DirStart, first: u32, short: u32) -> Option<Self> {
        (first < short).then_some(Self { dir, first, short })
    }
}

fn metadata(node: &Node, entry: &ShortEntry, zone: Option<i16>) -> Metadata {
    crate::names::metadata(entry, node.dir, node.size as u64, zone)
}

/// Writes the entry's name into `out`: the long name when it is a valid
/// name, else the short name.
fn write_name(
    out: &mut NameBuf,
    long: Option<&[u16]>,
    entry: &ShortEntry,
    code_page: &dyn CodePage,
) -> Result<usize, ErrorKind> {
    if let Some(units) = long
        && out
            .fill(|buf| names::utf16_to_utf8(units.iter().copied(), buf).ok_or(NameError::TooLong))
            .is_ok()
    {
        return Ok(out.len());
    }
    let mut short = [0u8; short_name::DISPLAY_MAX];
    let len = short_name::display(
        &entry.name(),
        entry.nt_case(),
        |byte| code_page.decode(byte),
        &mut short,
    );
    out.set_bytes(&short[..len]).map_err(|err| match err {
        NameError::TooLong => ErrorKind::LimitExceeded,
        _ => ErrorKind::Corrupt,
    })?;
    Ok(len)
}

io_transform! {

/// A FAT12, FAT16 or FAT32 volume on a block device.
///
/// `FatFs` implements the `hadris_fs` `FileSystem` trait, whose methods
/// take `&mut self`, hold no lock and need no allocator. Share it through
/// `hadris_fs` `Volume`, or call the trait methods directly.
///
/// Mount with [`mount`](FatFs::mount) and [`MountOptions`]:
///
/// - Node IDs are issued by the mount and are never reused.
///   `lookup`, `create` and `parent` pin the node they return in a table
///   on the heap, and `forget` unpins it. A pinned node keeps its id across
///   `rename`. The table grows without a limit unless
///   [`MountOptions::with_node_limit`] caps it; past the cap `lookup` and
///   `create` fail with [`ErrorKind::LimitExceeded`] before anything is
///   written. Ids from `readdir` are not pinned and stay valid until that
///   entry changes and are the ids a `lookup` of the same names pins. The
///   mount retains a slot locator for each issued id until the entry is retired.
/// - The [`Clock`] stamps created and modified entries. The default
///   `NoClock` writes 1980-01-01, so images are reproducible; `SystemClock`
///   with `std` writes the current time.
/// - FAT stores local time with no zone. Timestamps are read and written
///   as UTC unless [`MountOptions::with_utc_offset`] names the zone.
/// - The [`CodePage`] maps short-name bytes above `0x7F`. The default is
///   `Cp437`; `Ascii` reads a byte `b` above `0x7F` as the private-use
///   character `U+F700 + b`, so distinct short names stay distinct and can
///   be looked up by the name listed.
///
/// Long names are always read and written. Names compare
/// case-insensitively, by the long name or by the short name, with each
/// UTF-16 unit folded by `hadris_fat_raw::fold_unicode` as Windows does,
/// so characters outside the Basic Multilingual Plane match only
/// exactly. A new name that is a valid
/// 8.3 name, in one case per part, is stored as a short entry alone;
/// others get long-name entries and a generated short name with a `~N`
/// tail, as Windows and Linux do.
///
/// The driver keeps one device block, at most 4096 bytes, inline as its
/// buffer, so a `FatFs` is a little over 4 KiB plus the node table. Reads
/// and writes of whole blocks go straight between the device and the
/// caller's buffer, one device call for each run of clusters that follow
/// one another on disk. On FAT16 and FAT32, growing and freeing a chain
/// writes the FAT a device block at a time. Devices with blocks larger than 4096 bytes are rejected
/// with [`ErrorKind::Unsupported`]; the device block may be smaller or
/// larger than the FAT sector.
///
/// # Writing
///
/// Writes go to the device at once; the driver caches no data. What it
/// defers is the size and modification time in the directory entry of a
/// pinned file: `write` and growing `truncate` keep them in the node table,
/// so every handle on the node sees one size, and `close`, `fsync` or
/// `sync` writes them. `close` does not make its final metadata write
/// durable; `fsync` and `sync` do. Until then the node stays in the table under a pin of the
/// driver's own, even after the last `forget`, and counts towards
/// [`open_nodes`](Self::open_nodes) and the table's capacity. Writes through
/// an unpinned id, shrinking `truncate`, and a file's first cluster are
/// written to the entry at once. `sync` also writes the FAT32 FSInfo free
/// count and flushes the device.
///
/// A device that answers a write with `WriteError::ReadOnly` fails that
/// operation with [`ErrorKind::ReadOnly`] and changes nothing, and the
/// volume is read-only from then on; `sync` and `unmount` then fail with
/// [`ErrorKind::ReadOnly`] while pending sizes are left unwritten. Other
/// failed operations are undone as far as the device allows.
///
/// # Crash and cancellation safety
///
/// With the default [`hadris_fs::Durability::Ordered`], dependency barriers
/// flush allocations and data before publishing directory entries or sizes,
/// and removed references before freeing
/// clusters. They require a device that honors `BlockDevice::flush`.
/// Multi-block updates are not atomic, and recovery state does not survive
/// a reset: torn writes and interrupted renames can require external repair.
/// While the same driver remains alive, it recovers cancelled futures and
/// failed operations on the next writing operation or `sync`.
///
/// [`hadris_fs::Durability::Buffered`] skips dependency barriers; a crash
/// before or during synchronization can corrupt the filesystem. Explicit
/// synchronization, dirty-marker ordering and ownership checks are retained.
///
/// Recovery follows these steps:
///
/// - Clusters are marked in the FAT before anything points to them, and
///   freed only after their references are removed. The driver remembers the clusters an
///   unfinished operation holds, allocated but not yet linked or unlinked
///   but not yet freed, and the next writing operation or `sync` frees
///   them unless the interrupted write did link them. Lost clusters remain
///   only when the process stops, or the driver is dropped, in between.
/// - `write` and `truncate` link new clusters before they publish the new
///   size, so an interrupted write leaves a chain longer than the size;
///   the next writing operation cuts it back. A shrinking `truncate` writes
///   the new size before it frees clusters; when that write fails or is
///   interrupted, the next writing operation frees the clusters past the
///   new size if the entry records it, and leaves the file whole if not.
/// - `create` prepares a new directory's cluster, then writes the name
///   entries, the short entry last. `unlink` and `rmdir` clear the short entry first.
///   Long-name entries an interruption leaves without their short entry
///   are cleared by the next writing operation.
/// - `rename` writes the new entry, then the moved directory's `..`, then
///   clears the old entry, so an interruption can leave the node under both
///   names.
///
/// That clean-up runs at the start of the next `create`, `mkdir`,
/// `unlink`, `rmdir`, `rename`, `write`, `truncate`, `setattr` or `sync`. What it
/// cannot finish because the volume turns out to be corrupt is dropped,
/// and `check` reports it as lost clusters.
/// - FAT copies are written active copy first. An entry whose mirrors an
///   interruption left behind is copied to them by the next FAT write or
///   `sync`, so after `sync` the copies match. The FSInfo free count is a
///   hint and is written by `sync`.
///
/// Data written by an interrupted `write` may be partly on disk.
pub struct FatFs<D> {
    dev: MetadataDevice<D>,
    fat: Fat,
    nodes: Table<Node>,
    block: BlockBuf,
    /// Clusters an interrupted operation left to free.
    pending: Option<Pending>,
    /// Long-name slots an interrupted operation may have left without
    /// their short entry.
    run: Option<Run>,
    rename: Option<alloc::boxed::Box<PendingRename>>,
    read_only: bool,
    /// FAT entry 1's clean bit was clear at mount.
    was_dirty: bool,
    clock: &'static dyn Clock,
    code_page: &'static dyn CodePage,
    /// The UTC offset of the volume's timestamps, `None` for UTC.
    zone: Option<i16>,
    next_id: u64,
    ids_by_offset: BTreeMap<u64, NodeId>,
    issued: BTreeMap<NodeId, NodeSlot>,
    /// A known `(index, cluster)` of a FAT32 root directory's chain.
    root_hint: ChainPos,
    chain_cache: ChainCache,
    directory_index: Option<alloc::boxed::Box<DirectoryIndex>>,
    append_index: Option<Box<AppendIndex>>,
    append_limit: usize,
    directory_hint: bool,
    listed_entry: Option<alloc::boxed::Box<ListedEntry>>,
}

impl<D> fmt::Debug for FatFs<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FatFs")
            .field("kind", &self.fat.geometry().kind())
            .field("cluster_size", &self.fat.geometry().cluster_size())
            .field("open_nodes", &(self.nodes.len() + 1))
            .field("free_clusters", &self.fat.free_clusters())
            .field("read_only", &self.read_only)
            .finish_non_exhaustive()
    }
}

impl<D: BlockDevice> FatFs<D> {
    /// Mounts the volume on `dev`. `options` set read-only, the clock, the
    /// UTC offset of the volume's timestamps, the code page of short names
    /// and the node cap. With [`MountOptions::backup_boot`] a FAT32 volume
    /// is mounted read-only from its backup boot sector (sector 6), which
    /// fails with [`ErrorKind::Corrupt`] when that is not valid; FAT12 and
    /// FAT16 have no backup and mount from the boot sector as usual.
    ///
    /// # Errors
    ///
    /// Fails with [`ErrorKind::NotRecognized`] when the first sector has no
    /// FAT BIOS parameter block (its sector and cluster sizes are not ones
    /// FAT allows), with [`ErrorKind::Corrupt`] when the boot sector is not a
    /// valid FAT12, FAT16 or FAT32 boot sector or describes a volume larger
    /// than the device, and with [`ErrorKind::Unsupported`] when the device's
    /// blocks are larger than 4096 bytes. The [`MountError`] gives `dev`
    /// back.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat", level = "trace", skip_all))]
    pub async fn mount(dev: D, options: MountOptions) -> Result<Self, MountError<D, D::Error>> {
        let mut dev = MetadataDevice { inner: dev, blocks: Blocks::new(0) };
        let read_only = options.is_read_only() || !dev.writable();
        let mut block = match new_block(dev.block_size().get() as usize) {
            Ok(block) => block,
            Err(error) => return Err(MountError::new(error.into(), dev.inner)),
        };
        let backup = options.is_backup_boot();
        let fat = match Self::read_volume(&mut dev, &mut block, backup).await {
            Ok(fat) => fat.with_durability(options.durability()),
            Err(error) => return Err(MountError::new(error, dev.inner)),
        };
        let read_only = read_only || (backup && fat.geometry().kind() == FatKind::Fat32);
        let was_dirty = fat.was_dirty();
        Ok(Self {
            dev,
            fat,
            nodes: Table::new(options.node_limit()),
            block,
            pending: None,
            run: None,
            rename: None,
            read_only,
            was_dirty,
            clock: options.clock(),
            code_page: options.code_page(),
            zone: options.utc_offset(),
            next_id: ROOT.get() + 1,
            ids_by_offset: BTreeMap::new(),
            issued: BTreeMap::new(),
            root_hint: ChainPos::NONE,
            chain_cache: ChainCache::new(0),
            directory_index: None,
            append_index: None,
            append_limit: AppendIndex::LIMIT,
            directory_hint: false,
            listed_entry: None,
        })
    }

    /// Enables bounded metadata-block caching, lazy chain-position caching and
    /// optional directory-prefix indexing or reuse of one listed entry.
    /// The chain-position bound is shared by
    /// all files. Mutations and recovery discard the index; the backing device
    /// must not be changed externally while mounted. Directory indexing also
    /// enables a bounded index of names and free slots for creates. Applying
    /// the options replaces the default creation cache limit and reads no I/O.
    pub fn with_cache(mut self, options: CacheOptions) -> Self {
        self.listed_entry = None;
        self.directory_hint = options.directory_hint;
        self.append_index = None;
        self.append_limit = options.directory_entries.min(AppendIndex::LIMIT);
        self.chain_cache = ChainCache::new(options.positions);
        self.dev.blocks = Blocks::new(options.blocks);
        self.directory_index = (options.directory_entries != 0)
            .then(|| alloc::boxed::Box::new(DirectoryIndex::new(options.directory_entries)));
        self
    }

    /// Discards cached directory names, the listed-entry hint, chain positions,
    /// metadata blocks and the buffered block.
    /// Allocated metadata-block storage is retained for reuse.
    /// Pinned metadata is retained; external device changes require a remount.
    pub fn clear_cache(&mut self) {
        self.append_index = None;
        self.chain_cache.clear();
        self.invalidate_directory();
        self.dev.blocks.clear();
        self.block.invalidate();
        self.root_hint = ChainPos::NONE;
        self.nodes.for_each_mut(|_, node| node.hint = ChainPos::NONE);
    }

    fn invalidate_directory(&mut self) {
        self.listed_entry = None;
        if let Some(index) = &mut self.directory_index {
            index.clear();
        }
    }

    async fn walk_file(&mut self, node: NodeId, state: &Node, hint: ChainPos, want: u32) -> FsResult<ChainPos, D::Error> {
        let limit = self.chain_cache.limit();
        if limit == 0 {
            return rawio::walk(&mut self.dev, &mut self.block, &self.fat, state.first, hint, want).await;
        }
        if hint.is_known() && hint.index() == want {
            return Ok(hint);
        }
        let clusters = (state.size as u64).div_ceil(self.fat.geometry().cluster_size() as u64);
        let stride = clusters.div_ceil(limit as u64).max(1) as u32;
        if hint.is_known() && hint.index() <= want && want - hint.index() <= stride {
            let at = rawio::walk(&mut self.dev, &mut self.block, &self.fat, state.first, hint, want).await?;
            if at.index() % stride == 0 {
                self.chain_cache.insert(node, state.first, at, stride);
            }
            return Ok(at);
        }
        let mut at = self.chain_cache.best(node, state.first, hint, want);
        if !at.is_known() {
            at = ChainPos::start(self.check_cluster(state.first)?);
        }
        self.chain_cache.insert(node, state.first, at, stride);
        while at.index() < want {
            let target = ((at.index() as u64 / stride as u64 + 1) * stride as u64).min(want as u64) as u32;
            let reached = rawio::walk(&mut self.dev, &mut self.block, &self.fat, state.first, at, target).await?;
            self.chain_cache.insert(node, state.first, reached, stride);
            if reached.index() == at.index() {
                break;
            }
            at = reached;
        }
        Ok(at)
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
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat", level = "trace", skip_all))]
    pub async fn unmount(mut self) -> Result<D, MountError<D, D::Error>> {
        let synced = FileSystem::sync(&mut self).await;
        match synced {
            Ok(()) => Ok(self.dev.inner),
            Err(error) => Err(MountError::new(error, self.dev.inner)),
        }
    }

    /// The volume's state from its boot sector, or with `backup` from the
    /// FAT32 backup boot sector. A volume whose boot sector reads as FAT12
    /// or FAT16 has no backup and is read from its boot sector.
    async fn read_volume(dev: &mut MetadataDevice<D>, block: &mut BlockBuf, backup: bool) -> FsResult<Fat, D::Error> {
        let geo = match backup {
            true => match rawio::read_geometry(dev, block).await {
                Ok(geo) if geo.kind() != FatKind::Fat32 => geo,
                Err(err) if err.kind() == ErrorKind::Io => return Err(err),
                primary => match rawio::read_backup_geometry(dev, block).await {
                    Ok(geo) => geo,
                    Err(err) => match primary {
                        Err(first) if first.kind() == ErrorKind::NotRecognized && err.kind() != ErrorKind::Io => {
                            return Err(first);
                        }
                        _ => return Err(err),
                    },
                },
            },
            false => rawio::read_geometry(dev, block).await?,
        };
        rawio::read_fat(dev, block, geo).await
    }

    /// Returns the device without syncing; [`unmount`](Self::unmount)
    /// syncs first.
    pub fn into_inner(self) -> D {
        self.dev.inner
    }

    /// Whether the volume was mounted with
    /// [`MountOptions::read_only`] or on a device that is not
    /// [`writable`](BlockDevice::writable), or the device has refused a
    /// write since.
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// The clock that stamps new and modified entries.
    pub fn clock(&self) -> &'static dyn Clock {
        self.clock
    }

    /// The code page of short names.
    pub fn code_page(&self) -> &'static dyn CodePage {
        self.code_page
    }

    /// The UTC offset of the volume's timestamps in minutes, `None` for
    /// UTC.
    pub fn utc_offset(&self) -> Option<i16> {
        self.zone
    }

    /// Number of nodes in the node table, plus one for the root, which is
    /// always pinned. Nodes whose size is not yet written count until
    /// `close`, `fsync` or `sync`.
    pub fn open_nodes(&self) -> usize {
        self.nodes.len() + 1
    }

    /// The volume's geometry from its boot sector, with its FAT variant
    /// and serial.
    pub fn info(&self) -> &Geometry {
        self.fat.geometry()
    }

    /// Whether the volume was not cleanly unmounted: the clean bit of FAT
    /// entry 1 was clear at mount. Always false on FAT12, which has no
    /// such bit.
    pub fn was_dirty(&self) -> bool {
        self.was_dirty
    }

    /// Has the next [`sync`](Self::sync) mark a FAT16/32 volume clean even
    /// though it was dirty at mount or recovery found corruption, as
    /// `fsck.fat -a` clears the dirty bit. Call it after `check` found the
    /// volume clean; corruption found later keeps the volume dirty again.
    /// Fails with [`ErrorKind::ReadOnly`] on a read-only mount.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::ReadOnly`] when the volume cannot accept writes.
    pub fn mark_clean(&mut self) -> FsResult<(), D::Error> {
        self.writable()?;
        self.fat.mark_clean();
        Ok(())
    }

    /// Maps `node` to the device, FIEMAP style: fills `out` with the runs
    /// of consecutive clusters that hold its bytes from file offset `from`
    /// on, and returns how many it filled. A run is whole clusters, except
    /// that a file's last run ends with the file. Call again from the end
    /// of the last run for more; 0 means there are none. An empty file has
    /// none, and the FAT12/16 root directory is one run, its fixed region.
    /// Fails with [`ErrorKind::Corrupt`] when the chain leaves the data
    /// clusters or is longer than the volume.
    ///
    /// # Errors
    ///
    /// Returns an error if the node is missing, its allocation is corrupt,
    /// or reading the allocation metadata fails. `out` may be partly filled.
    pub async fn extents(&mut self, node: NodeId, from: u64, out: &mut [Extent]) -> FsResult<usize, D::Error> {
        let (first, len) = if node == ROOT {
            match self.fat.geometry().root() {
                RootLocation::Fixed { start, size } => {
                    return Ok(match out.first_mut() {
                        Some(slot) if from < size => {
                            *slot = Extent::new(start, size);
                            1
                        }
                        _ => 0,
                    });
                }
                RootLocation::Cluster(cluster) => (cluster, u64::MAX),
            }
        } else {
            let state = self.node(node).await?;
            (state.first, if state.dir { u64::MAX } else { state.size as u64 })
        };
        if first == 0 || out.is_empty() {
            return Ok(0);
        }
        let cluster_size = self.fat.geometry().cluster_size() as u64;
        let mut cluster = self.check_cluster(first)?;
        let mut count = 0usize;
        let mut run: Option<(u64, u64, u64)> = None;
        let mut index = 0u64;
        while index * cluster_size < len {
            let at = self.cluster_at(cluster)?;
            run = match run {
                Some((file, disk, bytes)) if disk + bytes == at => Some((file, disk, bytes + cluster_size)),
                Some(done) => {
                    if push_run(out, &mut count, done, from, len, len) {
                        return Ok(count);
                    }
                    Some((index * cluster_size, at, cluster_size))
                }
                None => Some((index * cluster_size, at, cluster_size)),
            };
            index += 1;
            if index >= self.fat.geometry().max_cluster() as u64 {
                return Err(ErrorKind::Corrupt.into());
            }
            match rawio::next(&mut self.dev, &mut self.block, &self.fat, cluster).await? {
                Some(next) => cluster = self.check_cluster(next)?,
                None => break,
            }
        }
        if let Some(done) = run {
            push_run(out, &mut count, done, from, len, len);
        }
        Ok(count)
    }

    /// Locates `node`'s on-disk records: its 32-byte short directory
    /// entry. Long-name entries are not included, and the root, which has
    /// no entry, has none. Returns how many it filled; fails with
    /// [`ErrorKind::LimitExceeded`] when `out` is empty and there is one.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::LimitExceeded`] if `out` is too short.
    /// Propagates missing-node, corrupt-record, and device errors.
    pub async fn records(&mut self, node: NodeId, out: &mut [Extent]) -> FsResult<usize, D::Error> {
        if node == ROOT {
            return Ok(0);
        }
        let state = self.node(node).await?;
        let slot = out.first_mut().ok_or(ErrorKind::LimitExceeded)?;
        *slot = Extent::new(state.entry, ENTRY_SIZE);
        Ok(1)
    }

    /// Reads `buf.len()` bytes of the device at byte `offset`, through the
    /// driver's block buffer.
    ///
    /// # Errors
    ///
    /// Returns an error if the requested byte range is outside the device
    /// or a device read fails. `buf` may be partly modified.
    pub async fn read_raw(&mut self, offset: u64, buf: &mut [u8]) -> FsResult<(), D::Error> {
        read_bytes(&mut self.dev.inner, &mut self.block, offset, buf).await
    }

    /// Sets the volume label, or removes it with `None`: the label entry
    /// of the root directory is rewritten, created in a free slot (the
    /// FAT32 root grows when it has none) or deleted, then the copy in the
    /// boot sector, and on FAT32 in the backup boot sector, is set, to
    /// `NO NAME` when removed. A boot sector without an extended boot
    /// signature of `0x29` has no copy.
    ///
    /// # Errors
    ///
    /// Returns an error if the volume is read-only, no directory space can
    /// be allocated, or updating the label fails. A device error may leave
    /// partial changes; call [`sync`](Self::sync) for durability.
    pub async fn set_label(&mut self, label: Option<VolumeLabel>) -> FsResult<(), D::Error> {
        self.prepare().await?;
        let found = self.find_label().await?;
        match (found, label) {
            (Some((offset, _)), None) => self.put_bytes(offset, &[DELETED]).await?,
            (Some((offset, mut entry)), Some(label)) => {
                entry.set_name(*label.as_bytes());
                self.stamp_label(&mut entry);
                self.put_bytes(offset, &entry.encode()).await?;
            }
            (None, Some(label)) => {
                let mut entry = ShortEntry::new(*label.as_bytes(), raw::ATTR_VOLUME_ID);
                self.stamp_label(&mut entry);
                let start = self.dir_start(ROOT).await?;
                let new = NewName::new("LABEL", self.code_page, raw::fold_unicode)?;
                let skip = Skip { label: true, ..Skip::default() };
                let plan = self.plan(start, "LABEL", false, &new, skip).await?;
                let grown = self.grow(&plan).await?;
                self.insert_entry(start, &new, &plan, &entry, grown).await?;
            }
            (None, None) => {}
        }
        let serial_at = crate::names::bpb_serial_offset(self.fat.geometry().kind());
        let mut signature = [0u8];
        self.read_raw(serial_at - 1, &mut signature).await?;
        if signature[0] == crate::names::EXT_BOOT_SIGNATURE_LABEL {
            let bytes = label.map_or(*crate::names::NO_NAME, |label| *label.as_bytes());
            self.put_boot(serial_at + 4, &bytes).await?;
        }
        Ok(())
    }

    /// Writes `serial` to the boot sector, and on FAT32 to the backup boot
    /// sector. Fails with [`ErrorKind::Unsupported`] when the boot sector
    /// has no extended boot signature, and so no serial field.
    ///
    /// # Errors
    ///
    /// Returns an error if the volume is read-only or a boot-sector read
    /// or write fails. A device error may leave the boot copies inconsistent.
    pub async fn set_volume_serial(&mut self, serial: u32) -> FsResult<(), D::Error> {
        self.prepare().await?;
        if self.fat.geometry().volume_serial().is_none() {
            return Err(ErrorKind::Unsupported.into());
        }
        self.put_boot(crate::names::bpb_serial_offset(self.fat.geometry().kind()), &serial.to_le_bytes()).await?;
        self.fat.set_volume_serial(serial);
        Ok(())
    }

    /// Writes `bytes` at `offset` in the boot sector, and first in the
    /// FAT32 backup boot sector when that is valid and within the reserved
    /// sectors.
    async fn put_boot(&mut self, offset: u64, bytes: &[u8]) -> FsResult<(), D::Error> {
        if self.fat.geometry().kind() == FatKind::Fat32
            && self.fat.geometry().reserved_sectors() > raw::layout::BACKUP_BOOT_SECTOR
            && rawio::read_backup_geometry(&mut self.dev, &mut self.block).await.is_ok()
        {
            let backup = raw::layout::BACKUP_BOOT_SECTOR as u64 * self.fat.geometry().sector_size() as u64;
            self.put_bytes(backup + offset, bytes).await?;
        }
        self.put_bytes(offset, bytes).await
    }

    fn stamp_label(&self, entry: &mut ShortEntry) {
        let (date, time, tenths) = date::encode(self.now(), self.zone);
        entry.set_created(date, time, tenths);
        entry.set_modified(date, time);
        entry.set_accessed_date(date);
    }

    /// Where the last listing of `dir` left its chain, [`ChainPos::NONE`] when
    /// unknown.
    fn dir_hint(&self, dir: NodeId) -> ChainPos {
        if dir == ROOT {
            return self.root_hint;
        }
        self.nodes.get(dir).map_or(ChainPos::NONE, |node| node.hint)
    }

    /// Records a position in the chain of `dir` for the next
    /// `readdir` to start from. Shrinking a directory chain resets
    /// the positions.
    fn set_dir_hint(&mut self, dir: NodeId, hint: ChainPos) {
        if dir == ROOT {
            self.root_hint = hint;
        } else if let Some(node) = self.nodes.get_mut(dir)
            && node.dir
        {
            node.hint = hint;
        }
    }

    /// The root directory's label entry and its offset.
    async fn find_label(&mut self) -> FsResult<Option<(u64, ShortEntry)>, D::Error> {
        let mut walk = DirWalk::new(self.fat.root());
        let mut slot = 0;
        while let Some(offset) = rawio::slot_offset(&mut self.dev, &mut self.block, &self.fat, &mut walk, slot).await? {
            match rawio::read_slot(&mut self.dev, &mut self.block, offset).await? {
                Slot::End => break,
                Slot::Short(entry) if entry.is_label() => return Ok(Some((offset, entry))),
                _ => {}
            }
            slot += 1;
        }
        Ok(None)
    }

    /// Writes the node's pending size and modification time to its
    /// directory entry, without flushing the device.
    async fn publish_node(&mut self, node: NodeId) -> FsResult<(), D::Error> {
        if node != ROOT {
            let (id, _) = self.any_node(node).await?;
            if let Some(id) = id {
                self.flush_node(id).await?;
            }
        }
        Ok(())
    }

    /// Creates `name` in `dir` as a file or directory and pins it.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat", level = "trace", skip_all, fields(dir = ?dir, is_dir = is_dir)))]
    async fn create_node(
        &mut self,
        dir: NodeId,
        name: &Name,
        is_dir: bool,
        attrs: &SetAttr,
    ) -> FsResult<NodeId, D::Error> {
        self.prepare().await?;
        name.check()?;
        let start = self.dir_start(dir).await?;
        let text = entry_name(name, ErrorKind::InvalidInput)?;
        let new = NewName::new(text, self.code_page, raw::fold_unicode)?;
        let plan = self.plan(start, text, true, &new, Skip::default()).await?;
        let id = self.allocate_id()?;
        let reserved = RESERVED;
        let placeholder = Node {
            entry: u64::MAX,
            first: 0,
            size: 0,
            dir: is_dir,
            hint: ChainPos::NONE,
        };
        self.nodes
            .insert(reserved, placeholder, placeholder.dir)
            .map_err(|_| ErrorKind::LimitExceeded)?;
        let mut append = self.append_index.take();
        let (node, _) = match self.create_entry(start, &new, &plan, is_dir, attrs).await {
            Ok(created) => created,
            Err(err) => {
                self.nodes.remove(reserved);
                return Err(err);
            }
        };
        if append.is_some() {
            let units = (!new.short_only()).then(|| text.encode_utf16().collect::<alloc::vec::Vec<_>>());
            AppendIndex::record_name(&mut append, plan.start + plan.slots - 1, plan.short, units.as_deref());
        }
        if let Some(mut append) = append {
            append.free.consume(plan.start, plan.slots, plan.hint);
            self.append_index = Some(append);
        }
        self.nodes.remove(reserved);
        let slot = plan.start + plan.slots - 1;
        self.nodes.insert(id, node, node.dir)?;
        self.record_id(id, NodeSlot { dir: start, slot, offset: node.entry, position: ChainPos::NONE });
        Ok(id)
    }

    /// Removes the file (or, with `want_dir`, the empty directory) `name`
    /// from `dir` and frees its clusters.
    async fn remove_entry(&mut self, dir: NodeId, name: &Name, want_dir: bool) -> FsResult<(), D::Error> {
        self.prepare().await?;
        name.check()?;
        let start = self.dir_start(dir).await?;
        let query = entry_name(name, ErrorKind::NotFound)?;
        let found = self.find_entry(start, query).await?.ok_or(ErrorKind::NotFound)?;
        match (want_dir, found.entry.is_dir()) {
            (false, true) => return Err(ErrorKind::IsADirectory.into()),
            (true, false) => return Err(ErrorKind::NotADirectory.into()),
            _ => {}
        }
        let pinned = self.pinned_at(found.offset);
        if pinned.is_some_and(|id| self.nodes.is_open(id)) {
            return Err(ErrorKind::Busy.into());
        }
        let first = match pinned.and_then(|id| self.nodes.get(id)) {
            Some(node) => node.first,
            None => found.entry.first_cluster(self.fat.geometry().kind()),
        };
        if found.entry.is_dir() && !self.dir_is_empty(self.check_cluster(first)?).await? {
            return Err(ErrorKind::DirectoryNotEmpty.into());
        }
        let mut append = self.append_index.take().filter(|index| index.dir == start);
        if first != 0 {
            self.pending = Some(Pending::chain(first, Owner::Removed(found.offset)));
        }
        self.invalidate_slot(found.offset);
        self.run = Some(Run { dir: start, first: found.first, short: found.slot });
        self.put_bytes(found.offset, &[raw::ENTRY_FREE]).await?;
        if let Some(id) = pinned {
            self.mark_unlinked(id);
        }
        self.clear_slots(start, found.first, found.slot).await?;
        self.run = None;
        if first != 0 {
            self.free_chain(first).await?;
        }
        if let Some(index) = &mut append && index.release(&found) {
            self.append_index = append;
        }
        Ok(())
    }

    fn now(&self) -> DateTime {
        self.clock.now()
    }

    fn writable(&self) -> Result<(), ErrorKind> {
        if self.read_only { Err(ErrorKind::ReadOnly) } else { Ok(()) }
    }

    /// Whether a node's size, or what an interrupted operation left, is not
    /// yet written.
    fn unwritten(&self) -> bool {
        self.fat.needs_sync()
            || self.pending.is_some()
            || self.run.is_some()
            || self.rename.is_some()
            || self.fat.unmirrored().is_some()
            || self.nodes.first_dirty().is_some()
    }

    /// Checks that the volume is writable and finishes what an interrupted
    /// operation left.
    async fn prepare(&mut self) -> FsResult<(), D::Error> {
        self.writable()?;
        self.chain_cache.clear();
        self.invalidate_directory();
        self.nodes.remove(RESERVED);
        self.recover().await
    }

    /// Copies FAT entries an interrupted write did not mirror, clears
    /// long-name slots it left without their short entry, and frees the
    /// clusters it held unless it linked them. What cannot be finished
    /// because the volume is corrupt is dropped.
    async fn recover(&mut self) -> FsResult<(), D::Error> {
        match self.finish_interrupted().await {
            Err(err) if err.kind() == ErrorKind::Corrupt => {
                self.fat.preserve_dirty();
                self.fat.forget_unmirrored();
                self.run = None;
                self.rename = None;
                self.pending = None;
                Ok(())
            }
            other => other,
        }
    }

    async fn rename_end(&mut self) -> FsResult<(), D::Error> {
        let rename = self.rename.as_ref().unwrap();
        if rename.end.is_none() {
            return Ok(());
        }
        let destination = rename.destination;
        let mut walk = DirWalk::new(destination.dir);
        if let Some(offset) = rawio::slot_offset(&mut self.dev, &mut self.block, &self.fat, &mut walk, destination.short + 1).await? {
            self.put_bytes(offset, &[raw::ENTRY_END]).await?;
        }
        Ok(())
    }

    async fn finish_rename(&mut self) -> FsResult<(), D::Error> {
        let Some(rename) = self.rename.as_ref() else {
            return Ok(());
        };
        let (source_offset, offset, target_offset) = (rename.source_offset, rename.offset, rename.target_offset);
        self.invalidate_slot(source_offset);
        self.invalidate_slot(offset);
        if let Some(target) = target_offset {
            self.invalidate_slot(target);
        }
        let rename = self.rename.as_ref().unwrap();
        let phase = dirs::recover_rename(
            &mut self.dev,
            &mut self.block,
            rename.phase,
            rename.offset,
            &rename.entry.encode(),
        )
        .await?;
        self.rename.as_mut().unwrap().phase = phase;
        if phase == RenamePhase::Committed {
            self.rename_end().await?;
            if let Some((dir, parent)) = self.rename.as_ref().unwrap().dot_dot {
                self.set_dot_dot(dir, parent).await?;
            }
            let source = self.rename.as_ref().unwrap().source;
            self.clear_slots(source.dir, source.first, source.short + 1).await?;
            let rename = self.rename.as_ref().unwrap();
            let source_id = self.pinned_at(source_offset);
            let destination = rename.destination;
            for old in [target_offset, Some(offset)].into_iter().flatten() {
                if let Some(id) = self.pinned_at(old)
                    && Some(id) != source_id
                {
                    self.mark_unlinked(id);
                }
            }
            if let Some(id) = source_id
                && let Some(node) = self.nodes.get_mut(id)
            {
                self.ids_by_offset.remove(&source_offset);
                node.entry = offset;
                self.record_id(id, NodeSlot { dir: destination.dir, slot: destination.short, offset, position: ChainPos::NONE });
            }
        } else {
            let destination = self.rename.as_ref().unwrap().destination;
            self.clear_slots(destination.dir, destination.first, destination.short + 1).await?;
            let len = self.rename.as_ref().unwrap().saved.as_ref().map_or(0, |saved| saved.len);
            let mut walk = DirWalk::new(destination.dir);
            for index in 0..len {
                let saved = self.rename.as_ref().unwrap().saved.as_ref().unwrap();
                let slot = saved.first + index;
                let raw = saved.raw[index as usize];
                let at = self.required_slot_offset(&mut walk, slot).await?;
                self.put_bytes(at, &raw).await?;
            }
            if let Some(end) = self.rename.as_ref().unwrap().end {
                self.put_bytes(end, &[raw::ENTRY_END]).await?;
            }
        }
        self.run = None;
        self.rename = None;
        Ok(())
    }

    async fn finish_interrupted(&mut self) -> FsResult<(), D::Error> {
        if self.pending.is_some() || self.run.is_some() || self.rename.is_some() || self.fat.unmirrored().is_some() {
            self.append_index = None;
            self.chain_cache.clear();
            self.invalidate_directory();
        }
        if self.fat.unmirrored().is_some() {
            let mirrored = rawio::mirror(&mut self.dev, &mut self.block, &mut self.fat).await;
            self.note(mirrored)?;
        }
        self.finish_rename().await?;
        if let Some(run) = self.run {
            let mut walk = DirWalk::new(run.dir);
            let short = match rawio::slot_offset(&mut self.dev, &mut self.block, &self.fat, &mut walk, run.short).await? {
                Some(at) => {
                    let visible = matches!(rawio::read_slot(&mut self.dev, &mut self.block, at).await?, Slot::Short(entry) if entry.is_visible());
                    if !visible {
                        self.invalidate_slot(at);
                        if let Some(id) = self.pinned_at(at) {
                            self.mark_unlinked(id);
                        }
                    }
                    visible
                }
                None => true,
            };
            if !short {
                self.clear_slots(run.dir, run.first, run.short).await?;
            }
            self.run = None;
        }
        let Some(mut pending) = self.pending else {
            return Ok(());
        };
        if let Owner::Cut { entry, size, tail } = pending.owner {
            if !self.shrunk(entry, size).await? {
                self.pending = None;
                return Ok(());
            }
            pending.owner = Owner::Tail(tail);
        }
        let (head, extra) = (pending.held.head(), pending.held.extra());
        let mut owned = head != 0 && self.links(pending.owner, head).await?;
        if matches!(pending.owner, Owner::Tail(_)) && !owned && extra != 0 {
            owned = self.links(pending.owner, extra).await?;
        }
        if let Owner::Tail(tail) = pending.owner
            && owned
        {
            self.set_fat(tail, self.fat.geometry().kind().end_of_chain()).await?;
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
            if extra != 0 {
                self.reclaim(extra, head).await?;
            }
            if head != 0 {
                self.reclaim(head, 0).await?;
            }
        }
        self.pending = None;
        Ok(())
    }

    /// Whether `owner` links the chain at `head` on disk.
    async fn links(&mut self, owner: Owner, head: u32) -> FsResult<bool, D::Error> {
        Ok(match owner {
            Owner::None => false,
            Owner::Cluster(prev) | Owner::Tail(prev) | Owner::Cut { tail: prev, .. } => {
                self.check_cluster(prev).is_ok()
                    && rawio::get(&mut self.dev, &mut self.block, &self.fat, prev).await? & self.fat.geometry().kind().mask() == head
            }
            Owner::Entry(offset) | Owner::Removed(offset) => matches!(
                rawio::read_slot(&mut self.dev, &mut self.block, offset).await?,
                Slot::Short(entry) if entry.is_visible() && entry.first_cluster(self.fat.geometry().kind()) == head
            ),
        })
    }

    /// Whether the short entry at `offset` records the `size` an
    /// interrupted shrink wrote, as it does once that write landed. A
    /// pinned node there then takes the size, as the shrink would have
    /// given it.
    async fn shrunk(&mut self, offset: u64, size: u32) -> FsResult<bool, D::Error> {
        let landed = matches!(
            rawio::read_slot(&mut self.dev, &mut self.block, offset).await?,
            Slot::Short(entry) if entry.is_visible() && entry.size() == size
        );
        if landed && let Some(id) = self.pinned_at(offset) {
            self.nodes.clean(id);
            if let Some(node) = self.nodes.get_mut(id) {
                node.size = size;
                node.hint = ChainPos::NONE;
            }
        }
        Ok(landed)
    }

    /// Brings a pinned node at `offset` in line with its entry after an
    /// interrupted write to that entry.
    async fn reconcile(&mut self, offset: u64) -> FsResult<(), D::Error> {
        let Some(id) = self.pinned_at(offset) else {
            return Ok(());
        };
        let Slot::Short(entry) = rawio::read_slot(&mut self.dev, &mut self.block, offset).await? else {
            return Ok(());
        };
        let first = entry.first_cluster(self.fat.geometry().kind());
        let stale = self.nodes.get(id).is_some_and(|node| node.first != first);
        if stale {
            self.nodes.clean(id);
            if let Some(node) = self.nodes.get_mut(id) {
                node.first = first;
                node.size = entry.size();
                node.hint = ChainPos::NONE;
            }
        }
        Ok(())
    }

    /// Frees the clusters of a chain from `head` for as long as they are
    /// allocated, stopping at a free or bad cluster, the end, or a link out
    /// of range. `keep` stays pending once the chain ends.
    async fn reclaim(&mut self, head: u32, keep: u32) -> FsResult<(), D::Error> {
        let kind = self.fat.geometry().kind();
        let mut cluster = head;
        for _ in 0..self.fat.geometry().max_cluster() {
            if self.check_cluster(cluster).is_err() {
                break;
            }
            let stored = rawio::get(&mut self.dev, &mut self.block, &self.fat, cluster).await? & kind.mask();
            if stored == 0 || kind.is_bad(stored) {
                break;
            }
            let next = kind.next(stored, self.fat.geometry().max_cluster()).ok().flatten();
            self.pending = Some(Pending {
                held: Held::new(next.unwrap_or(keep), cluster),
                owner: Owner::None,
            });
            self.set_fat(cluster, 0).await?;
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
        self.issued.remove(&id);
        if let Some(node) = self.nodes.get(id) {
            self.ids_by_offset.remove(&node.entry);
        }
        if let Some(node) = self.nodes.mark_unlinked(id) {
            node.entry = u64::MAX;
            node.first = 0;
            node.size = 0;
        }
    }

    /// The parent cluster a `..` entry records for a child of `dir`.
    fn parent_cluster(&self, dir: DirStart) -> u32 {
        match dir {
            DirStart::Chain(cluster) if self.fat.geometry().root() != RootLocation::Cluster(cluster) => cluster,
            _ => 0,
        }
    }

    async fn put_data(&mut self, offset: u64, data: Option<&[u8]>, len: usize) -> FsResult<(), D::Error> {
        if len > 0 {
            self.begin_write().await?;
        }
        self.invalidate_directory();
        let result = write_bytes(&mut self.dev, &mut self.block, offset, data, len).await;
        self.note(result)
    }

    async fn begin_write(&mut self) -> FsResult<(), D::Error> {
        let result = rawio::begin_write(&mut self.dev, &mut self.block, &mut self.fat).await;
        self.note(result)
    }

    /// Marks the volume read-only when the device refused a write.
    fn note<R>(&mut self, result: FsResult<R, D::Error>) -> FsResult<R, D::Error> {
        if let Err(err) = &result
            && err.kind() == ErrorKind::ReadOnly
        {
            self.read_only = true;
        }
        result
    }

    async fn put_bytes(&mut self, offset: u64, data: &[u8]) -> FsResult<(), D::Error> {
        if !data.is_empty() {
            self.barrier().await?;
        }
        self.append_index = None;
        self.put_data(offset, Some(data), data.len()).await
    }

    async fn barrier(&mut self) -> FsResult<(), D::Error> {
        if self.read_only {
            return Ok(());
        }
        let result = rawio::barrier(&mut self.dev, self.fat.durability()).await;
        self.note(result)
    }

    async fn flush_device(&mut self) -> FsResult<(), D::Error> {
        if self.read_only {
            return Ok(());
        }
        let result = self.dev.flush().await;
        self.note(result)
    }

    async fn read_short(&mut self, offset: u64) -> FsResult<ShortEntry, D::Error> {
        match rawio::read_slot(&mut self.dev, &mut self.block, offset).await? {
            Slot::Short(entry) => Ok(entry),
            _ => Err(ErrorKind::Corrupt.into()),
        }
    }

    /// Records the node's size and first cluster in `entry` and marks it
    /// modified now.
    fn touch(&self, entry: &mut ShortEntry, node: &Node) {
        if !node.dir {
            entry.set_size(node.size);
        }
        entry.set_first_cluster(self.fat.geometry().kind(), node.first);
        let (date, time, _) = date::encode(self.now(), self.zone);
        entry.set_modified(date, time);
        entry.set_accessed_date(date);
        entry.set_attributes(entry.attributes() | raw::ATTR_ARCHIVE);
    }

    /// Writes a file's first cluster, size and modification time to its
    /// entry and updates its table state.
    async fn store(
        &mut self,
        id: Option<NodeId>,
        state: &Node,
        first: u32,
        size: u32,
        hint: ChainPos,
    ) -> FsResult<(), D::Error> {
        self.barrier().await?;
        let next = Node { first, size, hint, ..*state };
        let mut entry = self.read_short(state.entry).await?;
        self.touch(&mut entry, &next);
        self.put_data(state.entry, Some(&entry.encode()), ENTRY_SIZE as usize).await?;
        if let Some(id) = id {
            if let Some(node) = self.nodes.get_mut(id) {
                node.first = first;
                node.size = size;
                node.hint = hint;
            }
            self.nodes.clean(id);
        }
        Ok(())
    }

    /// Records a file's new size: in the table for a pinned node whose first
    /// cluster is unchanged, else in its entry.
    async fn publish(
        &mut self,
        id: Option<NodeId>,
        state: &Node,
        first: u32,
        size: u32,
        hint: ChainPos,
    ) -> FsResult<(), D::Error> {
        match id {
            Some(id) if first == state.first => {
                if let Some(node) = self.nodes.get_mut(id) {
                    node.size = size;
                    node.hint = hint;
                }
                self.nodes.mark_dirty(id);
                Ok(())
            }
            _ => self.store(id, state, first, size, hint).await,
        }
    }

    async fn flush_node(&mut self, id: NodeId) -> FsResult<(), D::Error> {
        match self.nodes.get(id).copied() {
            Some(node) if self.nodes.is_dirty(id) => {
                self.store(Some(id), &node, node.first, node.size, node.hint)
                    .await
            }
            _ => Ok(()),
        }
    }

    /// The table id and state of a node that is not the root.
    async fn any_node(&mut self, id: NodeId) -> FsResult<(Option<NodeId>, Node), D::Error> {
        if let Some(node) = self.nodes.get(id) {
            if self.nodes.is_unlinked(id) {
                return Err(ErrorKind::NotFound.into());
            }
            return Ok((Some(id), *node));
        }
        let (offset, entry) = self.unpinned(id).await?;
        Ok((None, Node::new(offset, &entry, self.fat.geometry().kind())))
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

    /// Finds the visible entry named `query`, by long or short name.
    async fn find_entry(&mut self, start: DirStart, query: &str) -> FsResult<Option<Located>, D::Error> {
        let prepared = Query::new(query, raw::fold_unicode);
        if let Some(listed) = &self.listed_entry
            && listed.start == start
            && prepared.matches(listed.long.as_deref(), &listed.located.entry, self.code_page, raw::fold_unicode)
        {
            let mut located = listed.located;
            located.exact = is_exact(query, listed.long.as_deref(), &located.entry, self.code_page);
            return Ok(Some(located));
        }
        let mut walk = DirWalk::new(start);
        let mut slot = 0;
        if let Some(index) = &mut self.directory_index {
            index.select(start);
            if let Some(hash) = prepared.fingerprint() {
                for cached in &index.entries {
                    if (cached.long_hash == Some(hash) || cached.short_hash == hash)
                        && prepared.matches(cached.long.as_deref(), &cached.located.entry, self.code_page, raw::fold_unicode)
                    {
                        let mut located = cached.located;
                        located.exact = is_exact(query, cached.long.as_deref(), &located.entry, self.code_page);
                        return Ok(Some(located));
                    }
                }
            }
            walk = index.walk;
            slot = index.slot;
        }
        let mut long = Assembler::new();
        while let Some(found) = self.next_visible(&mut walk, &mut slot, &mut long).await? {
            let units = long.finish(found.entry.lfn_checksum());
            let named = units.is_some();
            let units = units.filter(|units| !units.is_empty());
            if let Some(index) = &mut self.directory_index
                && index.entries.len() < index.limit
            {
                let short_hash = crate::names::short_fingerprint(&found.entry, self.code_page);
                index.entries.push(IndexedName {
                    located: Located { first: if named { found.long_start } else { found.slot }, slot: found.slot, offset: found.offset, entry: found.entry, hint: walk.pos(), exact: false },
                    long: units.map(Into::into),
                    long_hash: units.map(|units| {
                        crate::names::name_hash(units.iter().copied().map(raw::fold_unicode))
                    }),
                    short_hash,
                });
                index.walk = walk;
                index.slot = slot;
            }
            if prepared.matches(units, &found.entry, self.code_page, raw::fold_unicode) {
                return Ok(Some(Located {
                    first: if named { found.long_start } else { found.slot },
                    slot: found.slot,
                    offset: found.offset,
                    exact: is_exact(query, units, &found.entry, self.code_page),
                    entry: found.entry,
                    hint: walk.pos(),
                }));
            }
        }
        Ok(None)
    }

    async fn dir_is_empty(&mut self, first: u32) -> FsResult<bool, D::Error> {
        let mut walk = DirWalk::new(DirStart::Chain(first));
        let mut slot = 0;
        while let Some(offset) = rawio::slot_offset(&mut self.dev, &mut self.block, &self.fat, &mut walk, slot).await? {
            match rawio::read_slot(&mut self.dev, &mut self.block, offset).await? {
                Slot::End => break,
                Slot::Short(entry) if entry.is_visible() => return Ok(false),
                _ => {}
            }
            slot += 1;
        }
        Ok(true)
    }

    /// Whether `dir` is the directory starting at `ancestor` or below it.
    async fn is_within(&mut self, dir: DirStart, ancestor: u32) -> FsResult<bool, D::Error> {
        let DirStart::Chain(mut cluster) = dir else {
            return Ok(false);
        };
        for _ in 0..=self.fat.geometry().max_cluster() {
            if cluster == ancestor {
                return Ok(true);
            }
            if self.fat.geometry().root() == RootLocation::Cluster(cluster) {
                return Ok(false);
            }
            match dirs::dot_dot(&mut self.dev, &mut self.block, &self.fat, cluster).await? {
                Some(up) => cluster = up,
                None => return Ok(false),
            }
        }
        Err(ErrorKind::Corrupt.into())
    }

    /// Finds room for `new` in `dir` and picks its short name. With
    /// `check_exists`, an entry matching `text` fails with
    /// [`ErrorKind::AlreadyExists`]. Entries `skip` covers are ignored, and
    /// its run counts as free.
    async fn plan(
        &mut self,
        dir: DirStart,
        text: &str,
        check_exists: bool,
        new: &NewName<'_>,
        skip: Skip,
    ) -> FsResult<Plan, D::Error> {
        let eligible = self.append_limit != 0 && check_exists && skip.entry.is_none() && skip.run.is_none() && !skip.label;
        let prepared = Query::new(text, raw::fold_unicode);
        let needed = new.slots();
        if eligible && (new.short_only() || text.chars().nth(short_name::DISPLAY_CHARS).is_some())
            && let Some(index) = &self.append_index && index.dir == dir
        {
            let taken = |candidate: &[u8; 11]| candidate[0] == 0 || index.names.binary_search(candidate).is_ok();
            if (new.short_only() && taken(&new.candidates[0]))
                || index.long_names.iter().any(|(_, units)| prepared.matches_long(units, raw::fold_unicode))
            {
                return Err(ErrorKind::AlreadyExists.into());
            }
            let short = if new.lossless && !taken(&new.candidates[0]) {
                Some(new.candidates[0])
            } else {
                new.candidates[1..].iter().copied()
                    .chain(hashed_short_names(text, self.code_page, raw::fold_unicode))
                    .find(|candidate| !taken(candidate))
            };
            if let Some(short) = short {
                let (start, hint) = match index.free.first_fit(needed) {
                    Ok(fit) => fit,
                    Err((slot, hint)) => {
                        let scan = self.scan_free_suffix(dir, slot, hint, needed);
                        async_only! { let scan = Box::pin(scan); }
                        scan.await?
                    }
                };
                let last = start.checked_add(needed - 1).filter(|&last| last < raw::MAX_DIR_ENTRIES)
                    .ok_or(ErrorKind::NoSpace)?;
                let mut walk = DirWalk::resume(dir, hint);
                let available = rawio::slot_offset(&mut self.dev, &mut self.block, &self.fat, &mut walk, last).await?.is_some();
                let (grow, tail) = if available {
                    (0, 0)
                } else if matches!(dir, DirStart::Fixed { .. }) {
                    return Err(ErrorKind::NoSpace.into());
                } else {
                    let per_cluster = self.fat.geometry().cluster_size() / ENTRY_SIZE as u32;
                    (last / per_cluster - walk.pos().index(), walk.pos().cluster())
                };
                return Ok(Plan {
                    hint: walk.pos(), start, slots: needed, grow, tail, short,
                    nt_case: if new.short_only() { new.case_bits.unwrap_or(0) } else { 0 },
                });
            }
        }
        self.append_index = None;
        let mut append = eligible.then(|| Box::new(AppendIndex {
            limit: self.append_limit, dir, names: alloc::vec::Vec::new(),
            long_names: alloc::vec::Vec::new(), free: FreeSlots::new(),
        }));
        let mut walk = DirWalk::new(dir);
        let mut long = Assembler::new();
        let mut slot = 0;
        let mut end = false;
        let mut taken = 0u8;
        if new.candidates[CANDIDATES - 1][0] == 0 {
            taken |= 1 << (CANDIDATES - 1);
        }
        let (mut run_start, mut run_len) = (0, 0);
        let mut found = None;
        while let Some(offset) = rawio::slot_offset(&mut self.dev, &mut self.block, &self.fat, &mut walk, slot).await? {
            let reused = skip.run.is_some_and(|(first, last)| (first..=last).contains(&slot));
            if reused {
                long.reset();
            }
            let free = end
                || reused
                || match rawio::read_slot(&mut self.dev, &mut self.block, offset).await? {
                    Slot::End => {
                        end = true;
                        true
                    }
                    Slot::Free => {
                        long.reset();
                        true
                    }
                    Slot::Long(part) => {
                        long.push(&part);
                        false
                    }
                    Slot::Short(entry) => {
                        let units = long
                            .finish(entry.lfn_checksum())
                            .filter(|units| !units.is_empty());
                        if !skip.covers(slot, offset) && !entry.is_label() {
                            AppendIndex::record_name(&mut append, slot, entry.name(), units.filter(|_| entry.is_visible()));
                            if check_exists && entry.is_visible() && prepared.matches(units, &entry, self.code_page, raw::fold_unicode) {
                                return Err(ErrorKind::AlreadyExists.into());
                            }
                            for (bit, candidate) in new.candidates.iter().enumerate() {
                                if entry.name() == *candidate {
                                    taken |= 1 << bit;
                                }
                            }
                        }
                        false
                    }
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
            slot += 1;
            if end && found.is_some() {
                break;
            }
        }
        let (start, grow, tail) = match found {
            Some(start) => (start, 0, 0),
            None => {
                let start = if run_len == 0 { slot } else { run_start };
                if matches!(dir, DirStart::Fixed { .. })
                    || start as u64 + needed as u64 > raw::MAX_DIR_ENTRIES as u64
                {
                    return Err(ErrorKind::NoSpace.into());
                }
                let per_cluster = self.fat.geometry().cluster_size() / ENTRY_SIZE as u32;
                (start, (needed - run_len).div_ceil(per_cluster), walk.pos().cluster())
            }
        };
        let short = if new.lossless && taken & 1 == 0 {
            new.candidates[0]
        } else if new.short_only() {
            return Err(ErrorKind::AlreadyExists.into());
        } else if let Some(bit) = (1..new.candidates.len()).find(|bit| taken & (1 << bit) == 0) {
            new.candidates[bit]
        } else {
            let skip = |slot, offset| skip.covers(slot, offset);
            dirs::hashed_short(&mut self.dev, &mut self.block, &self.fat, dir, text, self.code_page, raw::fold_unicode, &skip).await?
        };
        let mut hint = walk.pos();
        if let Some(mut index) = append {
            if run_len == 0 {
                index.free.begin_run(slot, hint);
            }
            if let Ok((_, position)) = index.free.first_fit(needed) {
                hint = position;
            }
            self.append_index = Some(index);
        }
        Ok(Plan {
            hint,
            start,
            slots: needed,
            grow,
            tail,
            short,
            nt_case: if new.short_only() { new.case_bits.unwrap_or(0) } else { 0 },
        })
    }

    async fn scan_free_suffix(&mut self, dir: DirStart, mut slot: u32, hint: ChainPos, needed: u32) -> FsResult<(u32, ChainPos), D::Error> {
        let mut walk = DirWalk::resume(dir, hint);
        let mut len = 0;
        while let Some(offset) = rawio::slot_offset(&mut self.dev, &mut self.block, &self.fat, &mut walk, slot).await? {
            match rawio::read_slot(&mut self.dev, &mut self.block, offset).await? {
                Slot::End => break,
                Slot::Free => len += 1,
                _ => len = 0,
            }
            slot += 1;
            if len == needed {
                break;
            }
        }
        Ok((slot - len, walk.pos()))
    }

    /// Appends the zeroed clusters `plan` needs to its directory. Returns
    /// the first, 0 when none were needed.
    async fn grow(&mut self, plan: &Plan) -> FsResult<u32, D::Error> {
        if plan.grow == 0 {
            return Ok(0);
        }
        let grown = self.allocate_chain(plan.grow, true, Owner::Cluster(plan.tail)).await?;
        if let Err(err) = self.set_fat(plan.tail, grown).await {
            let _ = self.recover().await;
            return Err(err);
        }
        self.pending = None;
        Ok(grown)
    }

    /// Takes back the clusters [`grow`](Self::grow) appended. Best effort.
    /// Another pending chain is kept.
    async fn ungrow(&mut self, plan: &Plan, grown: u32) {
        if grown == 0 {
            return;
        }
        let held = self.pending.replace(Pending::chain(grown, Owner::Cluster(plan.tail)));
        let _ = self.set_fat(plan.tail, self.fat.geometry().kind().end_of_chain()).await;
        self.root_hint = ChainPos::NONE;
        while let Some(id) = self.nodes.find(|_, node| node.dir && node.hint.is_known()) {
            if let Some(node) = self.nodes.get_mut(id) {
                node.hint = ChainPos::NONE;
            }
        }
        if self.recover().await.is_ok() {
            self.pending = held;
        }
    }

    /// Writes `entry` and the long name of `new` into the run `plan` found,
    /// in a directory [`grow`](Self::grow) has grown by `grown`. Returns
    /// the short entry's offset. A pending allocation is owned by the short
    /// entry from its write on.
    async fn insert_entry(
        &mut self,
        dir: DirStart,
        new: &NewName<'_>,
        plan: &Plan,
        entry: &ShortEntry,
        grown: u32,
    ) -> FsResult<u64, D::Error> {
        self.append_index = None;
        self.invalidate_directory();
        self.run = Run::of(dir, plan.start, plan.start + plan.slots - 1);
        let checksum = entry.lfn_checksum();
        let mut walk = DirWalk::resume(dir, plan.hint);
        let mut written = 0;
        let result = match rawio::slot_offset(&mut self.dev, &mut self.block, &self.fat, &mut walk, plan.start + plan.slots - 1).await {
            Ok(Some(offset)) => {
                if let Some(pending) = self.pending.as_mut()
                    && pending.owner == Owner::None
                {
                    pending.owner = Owner::Entry(offset);
                }
                self.begin_write().await?;
                let rename = &mut self.rename;
                let result = rawio::write_slots(
                    &mut self.dev,
                    &mut self.block,
                    &self.fat,
                    &mut walk,
                    plan.start,
                    plan.slots,
                    |index| {
                        if index + 1 == plan.slots {
                            if let Some(rename) = rename.as_mut() {
                                rename.phase = RenamePhase::Publishing;
                            }
                            entry.encode()
                        } else {
                            let (sequence, units) = new.encoded.entry(index as usize);
                            LongEntry::new(sequence, checksum, &units).encode()
                        }
                    },
                    &mut written,
                )
                .await;
                self.note(result).map(|()| offset)
            }
            Ok(None) => Err(ErrorKind::Corrupt.into()),
            Err(err) => Err(err),
        };
        let err = match result {
            Ok(offset) => {
                self.run = None;
                return Ok(offset);
            }
            Err(err) => err,
        };
        if self.rename.is_some() {
            let _ = self.recover().await;
            return Err(err);
        }
        if self.clear_slots(dir, plan.start, plan.start + written).await.is_ok() {
            self.run = None;
        }
        self.ungrow(plan, grown).await;
        Err(err)
    }

    /// Marks slots `from..to` of `dir` deleted.
    async fn clear_slots(&mut self, dir: DirStart, from: u32, to: u32) -> FsResult<(), D::Error> {
        if from < to {
            self.begin_write().await?;
        }
        self.append_index = None;
        self.invalidate_directory();
        let result = rawio::clear_slots(&mut self.dev, &mut self.block, &self.fat, dir, from, to).await;
        self.note(result)
    }

    /// Writes a new node's entries: a directory's cluster with `.` and `..`
    /// first, then the name.
    async fn create_entry(
        &mut self,
        dir: DirStart,
        new: &NewName<'_>,
        plan: &Plan,
        is_dir: bool,
        attrs: &SetAttr,
    ) -> FsResult<(Node, ShortEntry), D::Error> {
        let kind = self.fat.geometry().kind();
        let now = self.now();
        let attr = if is_dir { raw::ATTR_DIRECTORY } else { raw::ATTR_ARCHIVE };
        let mut entry = ShortEntry::new(plan.short, attr);
        entry.set_nt_case(plan.nt_case);
        if let Some(attributes) = attrs.attributes() {
            apply_attributes(&mut entry, attributes);
        }
        if attrs.permissions().is_some_and(|mode| mode.bits() & 0o222 == 0) {
            set_read_only(&mut entry, true);
        }
        stamp(
            &mut entry,
            attrs.created().unwrap_or(now),
            attrs.modified().unwrap_or(now),
            attrs.accessed().unwrap_or(now),
            self.zone,
        );
        let grown = self.grow(plan).await?;
        let mut first = 0;
        if is_dir {
            first = match self.allocate_chain(1, true, Owner::None).await {
                Ok(first) => first,
                Err(err) => {
                    self.ungrow(plan, grown).await;
                    return Err(err);
                }
            };
            entry.set_first_cluster(kind, first);
            let mut dot = entry;
            dot.set_name(*b".          ");
            dot.set_nt_case(0);
            dot.set_attributes(raw::ATTR_DIRECTORY);
            let mut dot_dot = dot;
            dot_dot.set_name(*b"..         ");
            dot_dot.set_first_cluster(kind, self.parent_cluster(dir));
            let mut raw = [0u8; 2 * ENTRY_SIZE as usize];
            raw[..32].copy_from_slice(&dot.encode());
            raw[32..].copy_from_slice(&dot_dot.encode());
            let written = match self.cluster_at(first) {
                Ok(at) => self.put_bytes(at, &raw).await,
                Err(kind) => Err(kind.into()),
            };
            if let Err(err) = written {
                let _ = self.recover().await;
                self.ungrow(plan, grown).await;
                return Err(err);
            }
        }
        let offset = match self.insert_entry(dir, new, plan, &entry, grown).await {
            Ok(offset) => offset,
            Err(err) => {
                let _ = self.recover().await;
                return Err(err);
            }
        };
        self.pending = None;
        let node = Node {
            entry: offset,
            first,
            size: 0,
            dir: is_dir,
            hint: ChainPos::NONE,
        };
        Ok((node, entry))
    }

    async fn set_dot_dot(&mut self, dir: u32, parent: u32) -> FsResult<(), D::Error> {
        let at = self.cluster_at(dir)? + ENTRY_SIZE;
        let mut entry = self.read_short(at).await?;
        if !entry.is_dot_dot() {
            return Err(ErrorKind::Corrupt.into());
        }
        entry.set_first_cluster(self.fat.geometry().kind(), parent);
        self.put_bytes(at, &entry.encode()).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn begin_rename(
        &mut self,
        from: DirStart,
        src: &Located,
        to: DirStart,
        plan: &Plan,
        mut entry: ShortEntry,
        dot_dot: Option<(u32, u32, u32)>,
        target_offset: Option<u64>,
        saved: Option<alloc::boxed::Box<SavedRun>>,
    ) -> FsResult<(), D::Error> {
        entry.set_name(plan.short);
        entry.set_nt_case(plan.nt_case);
        let short = plan.start + plan.slots - 1;
        let mut walk = DirWalk::new(to);
        let mut end = None;
        let mut offset = 0;
        for slot in plan.start..=short {
            offset = self.required_slot_offset(&mut walk, slot).await?;
            if end.is_none() && matches!(rawio::read_slot(&mut self.dev, &mut self.block, offset).await?, Slot::End) {
                end = Some(offset);
            }
        }
        self.invalidate_slot(src.offset);
        self.invalidate_slot(offset);
        if let Some(target) = target_offset {
            self.invalidate_slot(target);
        }
        self.rename = Some(alloc::boxed::Box::new(PendingRename {
            source: Run { dir: from, first: src.first, short: src.slot },
            source_offset: src.offset,
            destination: Run { dir: to, first: plan.start, short },
            offset,
            entry,
            dot_dot: dot_dot.map(|(dir, _, parent)| (dir, parent)),
            target_offset,
            end,
            phase: RenamePhase::Inserting,
            saved,
        }));
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn move_entry(
        &mut self,
        from: DirStart,
        src: &Located,
        to: DirStart,
        new: &NewName<'_>,
        plan: &Plan,
        grown: u32,
        moved: ShortEntry,
        dot_dot: Option<(u32, u32, u32)>,
    ) -> FsResult<(), D::Error> {
        if self.rename.is_none() {
            self.begin_rename(from, src, to, plan, moved, dot_dot, None, None).await?;
        }
        let offset = self.rename.as_ref().unwrap().offset;
        if let Err(err) = self.put_bytes(offset, &[raw::ENTRY_FREE]).await {
            let _ = self.recover().await;
            return Err(err);
        }
        if let Err(err) = self.rename_end().await {
            let _ = self.recover().await;
            return Err(err);
        }
        let entry = self.rename.as_ref().unwrap().entry;
        self.insert_entry(to, new, plan, &entry, grown).await?;
        self.rename.as_mut().unwrap().phase = RenamePhase::Committed;
        if let Err(err) = self.finish_rename().await {
            let _ = self.recover().await;
            return Err(err);
        }
        Ok(())
    }

    /// Renames onto an existing entry: `target` and its long name are
    /// cleared and `src` is written under the name `new`, in `target`'s
    /// slots when it fits there, then `target`'s clusters are freed.
    #[allow(clippy::too_many_arguments)]
    async fn replace_entry(
        &mut self,
        from: DirStart,
        src: &Located,
        to: DirStart,
        target: &Located,
        text: &str,
        new: &NewName<'_>,
        moved: ShortEntry,
        dot_dot: Option<(u32, u32, u32)>,
    ) -> FsResult<(), D::Error> {
        let target_id = self.pinned_at(target.offset);
        if target_id.is_some_and(|id| self.nodes.is_open(id)) {
            return Err(ErrorKind::Busy.into());
        }
        match (moved.is_dir(), target.entry.is_dir()) {
            (true, false) => return Err(ErrorKind::NotADirectory.into()),
            (false, true) => return Err(ErrorKind::IsADirectory.into()),
            _ => {}
        }
        let target_first = match target_id.and_then(|id| self.nodes.get(id)) {
            Some(node) => node.first,
            None => target.entry.first_cluster(self.fat.geometry().kind()),
        };
        if target.entry.is_dir() && !self.dir_is_empty(self.check_cluster(target_first)?).await? {
            return Err(ErrorKind::DirectoryNotEmpty.into());
        }
        let skip = Skip {
            entry: (from == to).then_some(src.offset),
            run: Some((target.first, target.slot)),
            label: false,
        };
        let plan = self.plan(to, text, false, new, skip).await?;
        let mut saved = alloc::boxed::Box::new(SavedRun {
            first: target.first,
            len: 0,
            raw: [[0; ENTRY_SIZE as usize]; lfn::MAX_ENTRIES + 1],
        });
        self.save_run(to, target.slot, &mut saved).await?;
        let grown = self.grow(&plan).await?;
        self.begin_rename(from, src, to, &plan, moved, dot_dot, Some(target.offset), Some(saved)).await?;
        let held = (target_first != 0).then(|| Pending::chain(target_first, Owner::Removed(target.offset)));
        self.pending = held;
        self.run = Run::of(to, target.first, target.slot);
        let cleared = match self.put_bytes(target.offset, &[raw::ENTRY_FREE]).await {
            Ok(()) => self.clear_slots(to, target.first, target.slot).await,
            Err(err) => Err(err),
        };
        if let Err(err) = cleared {
            let _ = self.recover().await;
            return Err(err);
        }
        if let Err(err) = self
            .move_entry(from, src, to, new, &plan, grown, moved, dot_dot)
            .await
        {
            let _ = self.recover().await;
            return Err(err);
        }
        self.recover().await
    }

    async fn required_slot_offset(&mut self, walk: &mut DirWalk, slot: u32) -> FsResult<u64, D::Error> {
        rawio::slot_offset(&mut self.dev, &mut self.block, &self.fat, walk, slot)
            .await?
            .ok_or_else(|| ErrorKind::Corrupt.into())
    }

    /// Reads slots `saved.first..=last` of `dir`, at most one long name and
    /// its short entry, into `saved`.
    async fn save_run(&mut self, dir: DirStart, last: u32, saved: &mut SavedRun) -> FsResult<(), D::Error> {
        let len = last - saved.first + 1;
        if len as usize > saved.raw.len() {
            return Err(ErrorKind::Corrupt.into());
        }
        let mut walk = DirWalk::new(dir);
        for (slot, raw) in (saved.first..=last).zip(saved.raw.iter_mut()) {
            let at = self.required_slot_offset(&mut walk, slot).await?;
            read_bytes(&mut self.dev, &mut self.block, at, raw).await?;
        }
        saved.len = len;
        Ok(())
    }

    /// Stores `value` as the FAT entry of `cluster`, in the active copy
    /// first, then in the mirrors.
    async fn set_fat(&mut self, cluster: u32, value: u32) -> FsResult<(), D::Error> {
        let result = rawio::set(&mut self.dev, &mut self.block, &mut self.fat, cluster, value).await;
        self.note(result)
    }

    /// Allocates a chain of `count` clusters, zeroed when `zero` is set, and
    /// returns its first cluster. The chain stays pending, to be linked
    /// through `owner`; the caller clears `pending` once it is. Nothing is
    /// left allocated on failure.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat", level = "trace", skip_all, fields(count = count, zero = zero)))]
    async fn allocate_chain(&mut self, count: u32, zero: bool, owner: Owner) -> FsResult<u32, D::Error> {
        let pending = self.pending.insert(Pending::chain(0, owner));
        let allocated = if zero {
            self.allocate_zeroed(count).await
        } else {
            let result = rawio::allocate_run(
                &mut self.dev,
                &mut self.block,
                &mut self.fat,
                Some(&mut pending.held),
                count,
            )
            .await;
            self.note(result)
        };
        if allocated.is_err() {
            let _ = self.recover().await;
        }
        allocated
    }

    /// Allocates a chain of `count` zeroed clusters one by one, recording
    /// them in the pending allocation.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat", level = "trace", skip_all, fields(count = count)))]
    async fn allocate_zeroed(&mut self, count: u32) -> FsResult<u32, D::Error> {
        let (mut first, mut last) = (0, 0);
        for _ in 0..count {
            let held = self.pending.as_mut().map(|pending| &mut pending.held);
            let result = rawio::allocate(&mut self.dev, &mut self.block, &mut self.fat, held).await;
            let cluster = self.note(result)?;
            let at = self.fat.cluster_at(cluster)?;
            self.put_data(at, None, self.fat.geometry().cluster_size() as usize).await?;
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

    /// Frees the chain starting at `first`, which nothing links any more,
    /// and clears `pending`. What is left of the chain stays pending when
    /// that fails.
    async fn free_chain(&mut self, first: u32) -> FsResult<(), D::Error> {
        let held = self.pending.map_or(Held::NONE, |pending| pending.held);
        let pending = self.pending.insert(Pending { held, owner: Owner::None });
        let result =
            rawio::free_chain(&mut self.dev, &mut self.block, &mut self.fat, &mut pending.held, first).await;
        self.note(result)?;
        self.pending = None;
        Ok(())
    }

    /// Extends a file's chain to hold `end` bytes. The new clusters are
    /// linked but not zeroed, and stay pending until the caller has
    /// recorded the new size.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat", level = "trace", skip_all, fields(end = end)))]
    async fn cover(&mut self, state: &Node, end: u64) -> FsResult<Growth, D::Error> {
        let need = end.div_ceil(self.fat.geometry().cluster_size() as u64) as u32;
        let none = Growth { first: state.first, added: 0 };
        if need == 0 {
            return Ok(none);
        }
        if state.first == 0 {
            let first = self.allocate_chain(need, false, Owner::Entry(state.entry)).await?;
            return Ok(Growth { first, added: first });
        }
        let reached = rawio::walk(&mut self.dev, &mut self.block, &self.fat, state.first, state.hint, need - 1).await?;
        let (index, tail) = (reached.index(), reached.cluster());
        if index + 1 >= need {
            return Ok(none);
        }
        let count = need - 1 - index;
        let pending = self.pending.insert(Pending::chain(0, Owner::Tail(tail)));
        let result = rawio::allocate_run_after(&mut self.dev, &mut self.block, &mut self.fat, &mut pending.held, tail, count).await;
        let added = match self.note(result) {
            Ok(added) => added,
            Err(err) => {
                let _ = self.recover().await;
                return Err(err);
            }
        };
        Ok(Growth { first: state.first, added })
    }

    /// Frees what [`cover`](Self::cover) added, which is still pending.
    /// Best effort: on failure the clusters stay allocated.
    async fn undo_growth(&mut self, growth: Growth) {
        if growth.added != 0 {
            let _ = self.recover().await;
        }
    }

    /// Writes `len` bytes of `data`, or zeros, at byte `pos` of the chain at
    /// `first`, and returns a hint for the last cluster written. `fresh` means
    /// the whole chain was just allocated for this file, allowing unused bytes
    /// in an exclusive device block to be zeroed without reading them.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat", level = "trace", skip_all, fields(first = first, pos = pos, len = len)))]
    async fn fill(
        &mut self,
        first: u32,
        hint: ChainPos,
        fresh: bool,
        pos: u64,
        data: Option<&[u8]>,
        len: usize,
    ) -> FsResult<ChainPos, D::Error> {
        if len == 0 {
            return Ok(hint);
        }
        self.begin_write().await?;
        let cluster_size = self.fat.geometry().cluster_size() as u64;
        let mut hint = hint;
        let mut done = 0;
        while done < len {
            let at = pos + done as u64;
            let want = (at / cluster_size) as u32;
            hint = rawio::walk(&mut self.dev, &mut self.block, &self.fat, first, hint, want).await?;
            if hint.index() < want {
                return Err(ErrorKind::Corrupt.into());
            }
            let within = at % cluster_size;
            let offset = self.cluster_at(hint.cluster())? + within;
            let n = ((cluster_size - within) as usize).min(len - done);
            let n = rawio::run(&mut self.dev, &mut self.block, &self.fat, &mut hint, n, len - done).await?;
            let size = self.block.block_size();
            if fresh && within == 0 && cluster_size >= size as u64 && offset % size as u64 == 0 && n < size {
                self.invalidate_directory();
                let bytes = self.block.contents_mut();
                bytes.fill(0);
                if let Some(data) = data {
                    bytes[..n].copy_from_slice(&data[done..done + n]);
                }
                let result = rawio::store(&mut self.dev, &mut self.block, offset / size as u64).await;
                self.note(result)?;
            } else {
                self.put_data(offset, data.map(|data| &data[done..done + n]), n).await?;
            }
            done += n;
        }
        Ok(hint)
    }

    fn check_cluster(&self, cluster: u32) -> Result<u32, ErrorKind> {
        self.fat.check_cluster(cluster)
    }

    fn cluster_at(&self, cluster: u32) -> Result<u64, ErrorKind> {
        self.fat.cluster_at(cluster)
    }

    /// The pinned node whose short entry is at `offset`. Unless a pinned
    /// node has moved, its id is among the ids of the slot.
    fn pinned_at(&self, offset: u64) -> Option<NodeId> {
        let &id = self.ids_by_offset.get(&offset)?;
        self.nodes.get(id).map(|_| id)
    }

    fn allocate_id(&mut self) -> Result<NodeId, ErrorKind> {
        if self.next_id == RESERVED.get() {
            return Err(ErrorKind::LimitExceeded);
        }
        let id = node_id(self.next_id);
        self.next_id += 1;
        Ok(id)
    }

    fn record_id(&mut self, id: NodeId, mut slot: NodeSlot) {
        if let Some(previous) = self.ids_by_offset.insert(slot.offset, id)
            && previous != id
        {
            self.issued.remove(&previous);
        }
        if !slot.position.is_known()
            && let Some(previous) = self.issued.get(&id)
            && previous.dir == slot.dir
            && previous.slot == slot.slot
            && previous.offset == slot.offset
        {
            slot.position = previous.position;
        }
        self.issued.insert(id, slot);
    }

    fn invalidate_slot(&mut self, offset: u64) {
        if let Some(&id) = self.ids_by_offset.get(&offset) {
            self.issued.remove(&id);
            if self.nodes.get(id).is_none() {
                self.ids_by_offset.remove(&offset);
            }
        }
    }

    fn id_at(&mut self, offset: u64) -> Result<NodeId, ErrorKind> {
        match self.ids_by_offset.get(&offset) {
            Some(&id) if self.issued.contains_key(&id) || self.nodes.get(id).is_some() => Ok(id),
            _ => self.allocate_id(),
        }
    }

    fn intern(&mut self, slot: NodeSlot, entry: &ShortEntry) -> Result<NodeId, ErrorKind> {
        let id = self.id_at(slot.offset)?;
        if self.nodes.pin(id).is_none() {
            let node = Node::new(slot.offset, entry, self.fat.geometry().kind());
            self.nodes.insert(id, node, node.dir)?;
        }
        self.record_id(id, slot);
        Ok(id)
    }

    async fn unpinned(&mut self, id: NodeId) -> FsResult<(u64, ShortEntry), D::Error> {
        let slot = *self.issued.get(&id).ok_or(ErrorKind::InvalidHandle)?;
        // Directory growth only appends clusters. Slot retirement discards its position.
        let mut walk = DirWalk::resume(slot.dir, slot.position);
        sync_only! {
            let offset = rawio::slot_offset(&mut self.dev, &mut self.block, &self.fat, &mut walk, slot.slot)?;
        }
        async_only! {
            // Keep the chain walk out of callers' futures.
            let offset = alloc::boxed::Box::pin(
                rawio::slot_offset(&mut self.dev, &mut self.block, &self.fat, &mut walk, slot.slot)
            ).await?;
        }
        if offset != Some(slot.offset) {
            return Err(ErrorKind::InvalidHandle.into());
        }
        match rawio::read_slot(&mut self.dev, &mut self.block, slot.offset).await? {
            Slot::Short(entry)
                if entry.is_visible() && crate::names::plausible_entry(&entry, self.fat.geometry()) =>
            {
                if !slot.position.is_known()
                    && let Some(issued) = self.issued.get_mut(&id)
                {
                    issued.position = walk.pos();
                }
                Ok((slot.offset, entry))
            }
            _ => Err(ErrorKind::InvalidHandle.into()),
        }
    }

    /// The state of a pinned node, or of an unpinned id decoded from disk.
    async fn node(&mut self, id: NodeId) -> FsResult<Node, D::Error> {
        Ok(self.any_node(id).await?.1)
    }

    /// The node's state and its short entry.
    async fn node_entry(&mut self, id: NodeId) -> FsResult<(Node, ShortEntry), D::Error> {
        let node = self.node(id).await?;
        match rawio::read_slot(&mut self.dev, &mut self.block, node.entry).await? {
            Slot::Short(entry) => Ok((node, entry)),
            _ => Err(ErrorKind::Corrupt.into()),
        }
    }

    async fn dir_start(&mut self, dir: NodeId) -> FsResult<DirStart, D::Error> {
        if dir == ROOT {
            return Ok(self.fat.root());
        }
        let node = self.node(dir).await?;
        if !node.dir {
            return Err(ErrorKind::NotADirectory.into());
        }
        Ok(DirStart::Chain(self.check_cluster(node.first)?))
    }

    /// Scans `dir` for deleted entries and its unused allocated tail.
    ///
    /// The counts describe the directory at the time of the scan.
    ///
    /// # Errors
    /// Returns an error for invalid handles, non-directories, invalid directory
    /// chains, or device read failures.
    pub async fn directory_space(&mut self, dir: NodeId) -> FsResult<DirectorySpace, D::Error> {
        let mut walk = DirWalk::new(self.dir_start(dir).await?);
        let mut space = DirectorySpace::default();
        let mut slot = 0;
        let mut run = 0;
        while let Some(offset) = rawio::slot_offset(&mut self.dev, &mut self.block, &self.fat, &mut walk, slot).await? {
            if space.unused_tail_slots != 0 {
                space.unused_tail_slots += 1;
            } else {
                match rawio::read_slot(&mut self.dev, &mut self.block, offset).await? {
                    Slot::End => space.unused_tail_slots = 1,
                    Slot::Free => {
                        run += 1;
                        space.record_deleted(run);
                    }
                    _ => run = 0,
                }
            }
            slot += 1;
        }
        Ok(space)
    }



    /// Scans from `slot` to the next visible short entry, feeding long-name
    /// fragments to `long`, and leaves `slot` after it.
    async fn next_visible(
        &mut self,
        walk: &mut DirWalk,
        slot: &mut u32,
        long: &mut Assembler,
    ) -> FsResult<Option<Found>, D::Error> {
        let mut long_start = *slot;
        while let Some(offset) = rawio::slot_offset(&mut self.dev, &mut self.block, &self.fat, walk, *slot).await? {
            let at = *slot;
            match rawio::read_slot(&mut self.dev, &mut self.block, offset).await? {
                Slot::End => break,
                Slot::Free => long.reset(),
                Slot::Long(part) => {
                    if part.sequence() & raw::LFN_LAST_ENTRY != 0 {
                        long_start = at;
                    }
                    long.push(&part)
                }
                Slot::Short(entry) if entry.is_visible() => {
                    *slot = at + 1;
                    return Ok(Some(Found { slot: at, offset, entry, long_start }));
                }
                Slot::Short(_) => long.reset(),
            }
            *slot = at + 1;
        }
        Ok(None)
    }

}

impl<D: BlockDevice> FatFs<D> {

    /// What this volume supports: case-insensitive, case-preserving UTF-16
    /// names of up to 255 code units (765 bytes of UTF-8), two-second
    /// modification times, creation times, access dates, the DOS attributes
    /// and, through the read-only attribute, part of the permissions.
    /// Writable unless [`is_read_only`](FatFs::is_read_only).
    pub fn capabilities(&self) -> Capabilities {
        let caps = Capabilities::new(CaseRule::InsensitivePreserving, Charset::Unicode, lfn::MAX_UNITS * 3)
            .with_stored(Field::Created, Stored::Yes)
            .with_stored(Field::Modified, Stored::Yes)
            .with_stored(Field::Accessed, Stored::Partial)
            .with_stored(Field::Permissions, Stored::Partial)
            .with_stored(Field::Attributes, Stored::Yes)
            .with_timestamp_resolution_ns(2_000_000_000);
        if self.read_only { caps } else { caps.with_writable() }
    }

    /// The root directory. Always pinned.
    pub fn root(&self) -> NodeId {
        ROOT
    }

    /// Space usage in clusters. Free space comes from the FAT32 FSInfo
    /// sector when it is valid, and otherwise from one scan of the FAT,
    /// which is then kept. The FSInfo count is a hint: allocation scans the
    /// FAT regardless, and one that finds it wrong drops it.
    ///
    /// # Errors
    ///
    /// Returns allocation-metadata corruption or device read errors while obtaining an
    /// uncached free count.
    pub async fn statfs(&mut self) -> FsResult<FsStats, D::Error> {
        let free = match self.fat.free_clusters() {
            Some(free) => free,
            None => rawio::count_free(&mut self.dev, &mut self.block, &mut self.fat).await?,
        };
        let total = self.fat.geometry().max_cluster() - 1;
        Ok(FsStats::new(total as u64, free as u64, self.fat.geometry().cluster_size()))
    }

    /// The volume label from the label entry of the root directory, or
    /// `None` when it has none. The copy in the boot sector is not read.
    /// Bytes above `0x7F` are decoded through the mount's code page, as in
    /// short names.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::LimitExceeded`] when `buf` cannot hold the decoded label, or
    /// root-directory corruption and device read errors.
    pub async fn label<'b>(&mut self, buf: &'b mut [u8]) -> FsResult<Option<&'b str>, D::Error> {
        let Some((_, entry)) = self.find_label().await? else {
            return Ok(None);
        };
        let label = entry.name();
        let mut text = [0u8; short_name::DISPLAY_MAX];
        let len = short_name::display_label(&label, |byte| self.code_page.decode(byte), &mut text);
        let out = buf.get_mut(..len).ok_or(ErrorKind::LimitExceeded)?;
        out.copy_from_slice(&text[..len]);
        Ok(Some(core::str::from_utf8(out).map_err(|_| ErrorKind::Corrupt)?))
    }

    /// Finds `name` in `dir` and pins the result. Case is ignored, and the
    /// short name of an entry with a long name matches too.
    ///
    /// # Errors
    ///
    /// Returns name-validation errors, [`ErrorKind::NotADirectory`] for a file parent,
    /// [`ErrorKind::NotFound`] for a missing name, or node-capacity, corrupt-directory and
    /// device errors.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat", level = "trace", skip_all, fields(dir = ?dir)))]
    pub async fn lookup(&mut self, dir: NodeId, name: &Name) -> FsResult<NodeId, D::Error> {
        name.check()?;
        let start = self.dir_start(dir).await?;
        let Ok(query) = name.to_str() else {
            return Err(ErrorKind::NotFound.into());
        };
        let found = self.find_entry(start, query).await?.ok_or(ErrorKind::NotFound)?;
        Ok(self.intern(NodeSlot { dir: start, slot: found.slot, offset: found.offset, position: ChainPos::NONE }, &found.entry)?)
    }

    /// Drops `count` pins of a node. Unknown ids and the root are ignored.
    /// A node whose size is not yet written stays in the table until
    /// `close`, `fsync` or `sync`; a removed node leaves the table with its
    /// last pin.
    pub fn forget(&mut self, node: NodeId, count: u64) {
        let offset = self.nodes.get(node).map(|state| state.entry);
        self.nodes.forget(node, count);
        if let Some(offset) = offset
            && self.nodes.get(node).is_none()
            && !self.issued.contains_key(&node)
        {
            self.ids_by_offset.remove(&offset);
        }
    }

    /// The directory containing `dir`, pinned. The root is its own parent.
    ///
    /// Found through `..` entries: the parent's first cluster, then the
    /// grandparent, which is scanned for the parent's entry.
    ///
    /// # Errors
    ///
    /// Returns invalid-node, non-directory, node-capacity, corrupt-directory or device read
    /// errors while finding the parent.
    pub async fn parent(&mut self, dir: NodeId) -> FsResult<NodeId, D::Error> {
        if dir == ROOT {
            return Ok(ROOT);
        }
        let DirStart::Chain(first) = self.dir_start(dir).await? else {
            return Ok(ROOT);
        };
        let Some(up) = dirs::dot_dot(&mut self.dev, &mut self.block, &self.fat, first).await? else {
            return Ok(ROOT);
        };
        let grand = match dirs::dot_dot(&mut self.dev, &mut self.block, &self.fat, up).await? {
            Some(cluster) => DirStart::Chain(cluster),
            None => self.fat.root(),
        };
        let mut walk = DirWalk::new(grand);
        let mut slot = 0;
        let mut long = Assembler::new();
        while let Some(found) = self.next_visible(&mut walk, &mut slot, &mut long).await? {
            if found.entry.is_dir() && found.entry.first_cluster(self.fat.geometry().kind()) == up {
                return Ok(self.intern(NodeSlot { dir: grand, slot: found.slot, offset: found.offset, position: walk.pos() }, &found.entry)?);
            }
        }
        Err(ErrorKind::Corrupt.into())
    }

    /// Metadata of a pinned or listed node. Directories have length 0.
    /// An unpinned id must still refer to an issued directory slot.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidHandle`] for a stale id, [`ErrorKind::NotFound`] for a
    /// removed node, or corruption and device read errors.
    pub async fn stat(&mut self, node: NodeId) -> FsResult<Metadata, D::Error> {
        if node == ROOT {
            return Ok(Metadata::new(FileType::Dir, permissions(true, false)));
        }
        let (state, entry) = self.node_entry(node).await?;
        Ok(metadata(&state, &entry, self.zone))
    }

    /// The entry at or after `from`, or `None` at the end. `.`, `..`, the
    /// volume label and deleted entries are skipped. The raw cursor is the
    /// index of a directory slot. A directory whose cluster chain loops
    /// fails with [`ErrorKind::Corrupt`] once the walk comes back around.
    ///
    /// # Errors
    ///
    /// Returns invalid-directory, corrupt-entry or corrupt-chain errors, or device read
    /// errors. Cursors beyond the directory return `None`.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat", level = "trace", skip_all, fields(dir = ?dir)))]
    pub async fn readdir(&mut self, dir: NodeId, from: DirCursor) -> FsResult<Option<DirEntry>, D::Error> {
        let mut listed = self.listed_entry.take();
        let start = self.dir_start(dir).await?;
        let Ok(mut slot) = u32::try_from(from.into_raw()) else {
            return Ok(None);
        };
        let mut walk = DirWalk::resume(start, self.dir_hint(dir));
        let mut long = Assembler::new();
        let found = self.next_visible(&mut walk, &mut slot, &mut long).await?;
        if walk.pos().is_known() {
            self.set_dir_hint(dir, walk.pos());
        }
        let Some(found) = found else {
            return Ok(None);
        };
        let units = long.finish(found.entry.lfn_checksum());
        let mut name = NameBuf::new();
        write_name(&mut name, units.filter(|units| !units.is_empty()), &found.entry, self.code_page)?;
        let node = self.id_at(found.offset)?;
        let state = match self.pinned_at(found.offset).and_then(|id| self.nodes.get(id)) {
            Some(state) => *state,
            None => Node::new(found.offset, &found.entry, self.fat.geometry().kind()),
        };
        let name = name.as_name().ok_or(ErrorKind::Corrupt)?;
        let next = DirCursor::from_raw(found.slot as u64 + 1);
        let entry = DirEntry::new(name, node, metadata(&state, &found.entry, self.zone), next)
            .map_err(|_| ErrorKind::Corrupt)?
            .with_complete_metadata();
        self.record_id(node, NodeSlot { dir: start, slot: found.slot, offset: found.offset, position: walk.pos() });
        if self.directory_hint {
            let hint = ListedEntry {
                start,
                located: Located {
                    first: if units.is_some() { found.long_start } else { found.slot },
                    slot: found.slot,
                    offset: found.offset,
                    entry: found.entry,
                    hint: walk.pos(),
                    exact: false,
                },
                long: units.filter(|units| !units.is_empty()).map(Into::into),
            };
            if let Some(listed) = &mut listed {
                **listed = hint;
            } else {
                listed = Some(alloc::boxed::Box::new(hint));
            }
            self.listed_entry = listed;
        }
        Ok(Some(entry))
    }

    /// FAT has no symlinks: fails with [`ErrorKind::InvalidInput`] for any
    /// node that exists.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidInput`] because this format has no symbolic links, or an
    /// error validating the supplied node.
    pub async fn readlink<'b>(&mut self, node: NodeId, buf: &'b mut [u8]) -> FsResult<&'b [u8], D::Error> {
        let _ = buf;
        if node != ROOT {
            self.node(node).await?;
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

    /// Ends one `open` and writes the node's pending size and modification
    /// time to its directory entry. Preceding data is flushed first, but
    /// the directory entry itself is not made durable; use `fsync` or `sync`.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidHandle`] for a stale id, [`ErrorKind::NotFound`]
    /// for a removed node, or corruption or device errors publishing pending metadata.
    /// A returned error still consumes the open. Cancelling the async close before
    /// it finishes leaves the open for retry.
    pub async fn close(&mut self, node: NodeId) -> FsResult<(), D::Error> {
        let result = self.publish_node(node).await;
        self.nodes.close(node);
        result
    }

    /// Reads from a file at `offset`. Returns 0 at or past the end. A chain
    /// that ends before the file's size or loops fails with
    /// [`ErrorKind::Corrupt`].
    ///
    /// # Errors
    ///
    /// Returns invalid-node or directory errors, [`ErrorKind::Corrupt`] for an invalid,
    /// short or cyclic allocation chain, or device read errors. `buf` may be partly changed
    /// on failure.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat", level = "trace", skip_all, fields(node = ?node, offset = offset, bytes = buf.len())))]
    pub async fn read(&mut self, node: NodeId, offset: u64, buf: &mut [u8]) -> FsResult<usize, D::Error> {
        if node == ROOT {
            return Err(ErrorKind::IsADirectory.into());
        }
        let state = self.node(node).await?;
        if state.dir {
            return Err(ErrorKind::IsADirectory.into());
        }
        let size = state.size as u64;
        if offset >= size || buf.is_empty() {
            return Ok(0);
        }
        let count = (size - offset).min(buf.len() as u64) as usize;
        let cluster_size = self.fat.geometry().cluster_size() as u64;
        let mut hint = state.hint;
        let mut done = 0;
        while done < count {
            let pos = offset + done as u64;
            let want = (pos / cluster_size) as u32;
            hint = self.walk_file(node, &state, hint, want).await?;
            if hint.index() < want {
                return Err(ErrorKind::Corrupt.into());
            }
            let within = pos % cluster_size;
            let at = self.cluster_at(hint.cluster())? + within;
            let n = ((cluster_size - within) as usize).min(count - done);
            let n = rawio::run(&mut self.dev, &mut self.block, &self.fat, &mut hint, n, count - done).await?;
            read_bytes(&mut self.dev.inner, &mut self.block, at, &mut buf[done..done + n]).await?;
            done += n;
        }
        if let Some(state) = self.nodes.get_mut(node) {
            state.hint = hint;
        }
        Ok(count)
    }

    /// Changes attributes, times and permissions. Permissions are stored
    /// only as the read-only attribute, so only the values FAT reports (see
    /// `stat`) are accepted; others and an owner fail with
    /// [`ErrorKind::Unsupported`], as does any change to the root, which has
    /// no entry.
    /// A pending size is written too.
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
        let mut entry = self.read_short(state.entry).await?;
        if self.nodes.is_dirty(node) {
            self.touch(&mut entry, &state);
        }
        if let Some(attributes) = changes.attributes() {
            apply_attributes(&mut entry, attributes);
        }
        if let Some(read_only) = read_only {
            set_read_only(&mut entry, read_only);
        }
        if let Some(time) = changes.created() {
            let (date, time, tenths) = date::encode(time, self.zone);
            entry.set_created(date, time, tenths);
        }
        if let Some(time) = changes.modified() {
            let (date, time, _) = date::encode(time, self.zone);
            entry.set_modified(date, time);
        }
        if let Some(time) = changes.accessed() {
            entry.set_accessed_date(date::encode(time, self.zone).0);
        }
        self.put_data(state.entry, Some(&entry.encode()), ENTRY_SIZE as usize).await?;
        if let Some(id) = id {
            self.nodes.clean(id);
        }
        Ok(())
    }

    /// Writes to a file at `offset`, growing it and zero-filling any gap
    /// past the old end. Returns the bytes written, fewer than `buf.len()`
    /// only at the 4 GiB - 1 FAT size limit; an `offset` at or past it fails
    /// with [`ErrorKind::FileTooLarge`], and a volume without room for the
    /// new clusters fails with [`ErrorKind::NoSpace`] and changes nothing.
    ///
    /// The new size of a pinned file is written by `close`,
    /// `fsync` or `sync`, with the modification time and the archive
    /// attribute.
    ///
    /// # Errors
    ///
    /// Returns read-only, invalid-node or directory errors, [`ErrorKind::FileTooLarge`] for
    /// an unrepresentable end position, [`ErrorKind::NoSpace`] for exhausted allocation
    /// space, or corruption and device errors. Failure can leave partial data or metadata
    /// changes without reporting progress.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat", level = "trace", skip_all, fields(node = ?node, offset = offset, bytes = buf.len())))]
    pub async fn write(&mut self, node: NodeId, offset: u64, buf: &[u8]) -> FsResult<usize, D::Error> {
        self.prepare().await?;
        let (id, state) = self.file_node(node).await?;
        if buf.is_empty() {
            return Ok(0);
        }
        if offset >= MAX_FILE_SIZE {
            return Err(ErrorKind::FileTooLarge.into());
        }
        let count = (MAX_FILE_SIZE - offset).min(buf.len() as u64) as usize;
        let end = offset + count as u64;
        let growth = self.cover(&state, end).await?;
        let old = state.size as u64;
        let hint = if growth.first == state.first { state.hint } else { ChainPos::NONE };
        let filled = if offset > old {
            self.fill(growth.first, hint, state.first == 0, old, None, (offset - old) as usize).await
        } else {
            Ok(hint)
        };
        let written = match filled {
            Ok(hint) => self.fill(growth.first, hint, state.first == 0, offset, Some(&buf[..count]), count).await,
            Err(err) => Err(err),
        };
        let hint = match written {
            Ok(hint) => hint,
            Err(err) => {
                self.undo_growth(growth).await;
                return Err(err);
            }
        };
        let size = old.max(end) as u32;
        if let Err(err) = self.publish(id, &state, growth.first, size, hint).await {
            self.undo_growth(growth).await;
            return Err(err);
        }
        self.pending = None;
        Ok(count)
    }

    /// Truncates or extends a file. Growth reads as zeros. Shrinking writes
    /// the new size to the directory entry at once and frees the clusters
    /// past it. A changed size sets the archive attribute; the same size
    /// changes nothing. A length past 4 GiB - 1 fails with
    /// [`ErrorKind::FileTooLarge`].
    ///
    /// # Errors
    ///
    /// Returns read-only, invalid-node or directory errors, allocation-capacity errors, or
    /// corruption and device errors. A failure may follow a partial resize. Returns
    /// [`ErrorKind::FileTooLarge`] above the FAT file-size limit.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat", level = "trace", skip_all, fields(node = ?node, len = len)))]
    pub async fn truncate(&mut self, node: NodeId, len: u64) -> FsResult<(), D::Error> {
        self.prepare().await?;
        let (id, state) = self.file_node(node).await?;
        if len > MAX_FILE_SIZE {
            return Err(ErrorKind::FileTooLarge.into());
        }
        let old = state.size as u64;
        if len > old {
            let growth = self.cover(&state, len).await?;
            let hint = if growth.first == state.first { state.hint } else { ChainPos::NONE };
            let published = match self.fill(growth.first, hint, state.first == 0, old, None, (len - old) as usize).await {
                Ok(hint) => self.publish(id, &state, growth.first, len as u32, hint).await,
                Err(err) => Err(err),
            };
            if let Err(err) = published {
                self.undo_growth(growth).await;
                return Err(err);
            }
            self.pending = None;
            return Ok(());
        }
        if len == old {
            return Ok(());
        }
        let keep = len.div_ceil(self.fat.geometry().cluster_size() as u64) as u32;
        let first = if keep == 0 { 0 } else { state.first };
        if keep == 0 && state.first != 0 {
            self.pending = Some(Pending::chain(state.first, Owner::Entry(state.entry)));
        }
        let mut cut = None;
        if keep != 0 && state.first != 0 {
            let reached = rawio::walk(&mut self.dev, &mut self.block, &self.fat, state.first, ChainPos::NONE, keep - 1).await?;
            let last = reached.cluster();
            if reached.index() == keep - 1
                && let Some(next) = rawio::next(&mut self.dev, &mut self.block, &self.fat, last).await?
            {
                cut = Some((last, next));
            }
        }
        if let Some((tail, next)) = cut {
            let owner = Owner::Cut { entry: state.entry, size: len as u32, tail };
            self.pending = Some(Pending::chain(next, owner));
        }
        self.store(id, &state, first, len as u32, ChainPos::NONE).await?;
        if let Some((last, next)) = cut {
            self.pending = Some(Pending::chain(next, Owner::Tail(last)));
            self.set_fat(last, self.fat.geometry().kind().end_of_chain()).await?;
            return self.free_chain(next).await;
        }
        if keep == 0 && state.first != 0 {
            return self.free_chain(state.first).await;
        }
        Ok(())
    }

    /// Writes the node's pending size and modification time, then flushes
    /// the device.
    ///
    /// # Errors
    ///
    /// Returns corruption or device errors publishing pending file metadata or flushing the
    /// device. Earlier successful writes remain applied.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat", level = "trace", skip_all, fields(node = ?node)))]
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
    /// when a long or short name matches, [`ErrorKind::InvalidInput`] for a
    /// name FAT cannot hold (control characters, `"*/:<>?\|`, or a trailing
    /// dot or space, refused rather than stripped so a created name is the
    /// name listed), and [`ErrorKind::NoSpace`] when a FAT12/16 root
    /// directory is full or a directory would pass 65536 entries.
    ///
    /// # Errors
    ///
    /// Returns invalid-name or invalid-parent errors, [`ErrorKind::AlreadyExists`] for a
    /// matching name, capacity or read-only errors, or corruption and device errors. A
    /// failure may follow allocation or partial entry writes.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat", level = "trace", skip_all, fields(dir = ?dir)))]
    pub async fn create(&mut self, dir: NodeId, name: &Name, attrs: &SetAttr) -> FsResult<NodeId, D::Error> {
        self.create_node(dir, name, false, attrs).await
    }

    /// Creates the empty directory `name` in `dir` and pins it, as `create`
    /// does for a file.
    ///
    /// # Errors
    ///
    /// Returns the same name, parent, collision, capacity, read-only and device errors as
    /// [`create`](Self::create). Directory allocation may have begun before failure.
    pub async fn mkdir(&mut self, dir: NodeId, name: &Name, attrs: &SetAttr) -> FsResult<NodeId, D::Error> {
        self.create_node(dir, name, true, attrs).await
    }

    /// Removes the file `name` from `dir` and frees its clusters. Fails with
    /// [`ErrorKind::IsADirectory`] for a directory and with
    /// [`ErrorKind::Busy`] while the node is open. A node that is pinned but
    /// not open is removed; its id then answers [`ErrorKind::NotFound`]
    /// until its last `forget`.
    ///
    /// # Errors
    ///
    /// Returns invalid-name or invalid-parent errors, [`ErrorKind::NotFound`] for a missing
    /// name, [`ErrorKind::IsADirectory`] for a directory, [`ErrorKind::Busy`] for an open
    /// file, or read-only, corruption and device errors. A failure may follow entry
    /// deletion or partial reclamation.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat", level = "trace", skip_all, fields(dir = ?dir)))]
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
    /// attribute, as the FAT specification and Windows do; a directory
    /// keeps its attributes.
    ///
    /// An existing `to` is replaced unless `mode` is
    /// [`RenameMode::NoReplace`] ([`ErrorKind::AlreadyExists`]): a file by
    /// a file, an empty directory by a directory. The result is named `to`
    /// as given, even when `to` matches the target in another case or by its
    /// short alias, and the new name takes the target's slots when it fits
    /// them, so a full FAT12/16 root directory still allows the replace. A
    /// pinned target fails with [`ErrorKind::Busy`].
    /// Moving a directory into itself or below, or a `to` that `create`
    /// would refuse, fails with [`ErrorKind::InvalidInput`].
    ///
    /// While this driver remains mounted, the next mutation or `sync` resolves
    /// an interrupted rename: it restores an unpublished replacement target,
    /// or finishes removing the source after the destination is published.
    /// This recovery state is held in memory, not a persistent journal.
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
        from.check()?;
        to.check()?;
        let from_start = self.dir_start(from_dir).await?;
        let to_start = self.dir_start(to_dir).await?;
        let from_text = entry_name(from, ErrorKind::NotFound)?;
        let to_text = entry_name(to, ErrorKind::InvalidInput)?;
        let new = NewName::new(to_text, self.code_page, raw::fold_unicode)?;
        let src = self
            .find_entry(from_start, from_text)
            .await?
            .ok_or(ErrorKind::NotFound)?;
        let src_id = self.pinned_at(src.offset);
        let src_node = match src_id.and_then(|id| self.nodes.get(id)) {
            Some(node) => *node,
            None => Node::new(src.offset, &src.entry, self.fat.geometry().kind()),
        };
        if src_node.dir {
            self.check_cluster(src_node.first)?;
        }
        if src_node.dir && self.is_within(to_start, src_node.first).await? {
            return Err(ErrorKind::InvalidInput.into());
        }
        let mut moved = src.entry;
        moved.set_first_cluster(self.fat.geometry().kind(), src_node.first);
        if !src_node.dir {
            moved.set_size(src_node.size);
            moved.set_attributes(moved.attributes() | raw::ATTR_ARCHIVE);
        }
        let dot_dot = (src_node.dir && self.parent_cluster(from_start) != self.parent_cluster(to_start))
            .then(|| (src_node.first, self.parent_cluster(from_start), self.parent_cluster(to_start)));
        match self.find_entry(to_start, to_text).await? {
            Some(target) if target.offset == src.offset && target.exact => return Ok(()),
            Some(target) if target.offset != src.offset => {
                if mode == RenameMode::NoReplace {
                    return Err(ErrorKind::AlreadyExists.into());
                }
                return self
                    .replace_entry(from_start, &src, to_start, &target, to_text, &new, moved, dot_dot)
                    .await;
            }
            _ => {
                let skip = Skip {
                    entry: (from_start == to_start).then_some(src.offset),
                    run: None,
                    label: false,
                };
                let plan = self.plan(to_start, to_text, false, &new, skip).await?;
                let grown = self.grow(&plan).await?;
                self.move_entry(from_start, &src, to_start, &new, &plan, grown, moved, dot_dot)
                    .await?;
            }
        }
        Ok(())
    }

    /// Writes every pending size and modification time and the FAT32
    /// FSInfo free count, then flushes the device.
    ///
    /// A node whose short entry cannot be read any more does not stop the
    /// others: its pending size is dropped, the rest is written, and `sync`
    /// then fails with [`ErrorKind::Corrupt`].
    ///
    /// FAT16/32 is marked clean after these writes are flushed, unless it
    /// was dirty at mount or recovery encountered unrecoverable corruption
    /// and [`mark_clean`](Self::mark_clean) was not called since.
    ///
    /// A read-only volume is not written: a pending dirty-marker update
    /// also prevents a successful sync or unmount. `sync` fails with
    /// [`ErrorKind::ReadOnly`] when a refused write left pending sizes, or
    /// what an interrupted operation left, unwritten, and succeeds otherwise.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::ReadOnly`] for unwritable pending changes,
    /// [`ErrorKind::Corrupt`] when pending metadata or interrupted operations cannot be
    /// recovered, or device read, write and flush errors. Completed writes remain applied.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat", level = "trace", skip_all))]
    pub async fn sync(&mut self) -> FsResult<(), D::Error> {
        if self.read_only {
            return if self.unwritten() { Err(ErrorKind::ReadOnly.into()) } else { Ok(()) };
        }
        self.recover().await?;
        let mut corrupt = None;
        while let Some(id) = self.nodes.first_dirty() {
            match self.flush_node(id).await {
                Err(err) if err.kind() == ErrorKind::Corrupt => {
                    self.nodes.clean(id);
                    corrupt = Some(err);
                }
                other => other?,
            }
        }
        let written = rawio::write_fs_info(&mut self.dev, &mut self.block, &mut self.fat).await;
        self.note(written)?;
        if let Some(err) = corrupt {
            self.fat.preserve_dirty();
            let flushed = rawio::clear_dirty(&mut self.dev, &mut self.block, &mut self.fat).await;
            self.note(flushed)?;
            return Err(err);
        }
        let cleared = rawio::clear_dirty(&mut self.dev, &mut self.block, &mut self.fat).await;
        self.note(cleared)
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

filesystem_impl!(FatFs);

}
