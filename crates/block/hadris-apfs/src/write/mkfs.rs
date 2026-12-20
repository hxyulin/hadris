//! Layout and encoding of a new single-volume APFS container.
//!
//! Block 0 and the checkpoint descriptor and data areas come first, then the
//! internal pool with its ring of bitmap slots, then file data, the volume's
//! trees and the object maps, with everything at transaction 1.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use hadris_fs::{DateTime, ErrorKind};

use super::tree::{self, ApfsNode};
use super::{
    BLOCK, FREE_SLOT_END, WRITER, btree, object, omap, omap_entry, seal, timestamp, w16, w32, w64,
};
use crate::types::OwnedEntry;
use crate::{ApfsError, Result};

const XID: u64 = 1;
const DESC_BASE: u64 = 1;
const DESC_BLOCKS: u32 = 8;
const DATA_BLOCKS: u32 = 52;
const DATA_BASE: u64 = DESC_BASE + DESC_BLOCKS as u64;
const FIRST_FREE: u64 = DATA_BASE + DATA_BLOCKS as u64;

const OID_SPACEMAN: u64 = 0x400;
const OID_REAPER: u64 = 0x401;
const OID_VOLUME: u64 = 0x402;
const OID_FS_ROOT: u64 = 0x403;

const INCOMPAT_NORMALIZATION_INSENSITIVE: u64 = 8;

const OBJ_PHYSICAL: u32 = 0x4000_0000;
const OBJ_EPHEMERAL: u32 = 0x8000_0000;

const BLOCKS_PER_CHUNK: u64 = (BLOCK * 8) as u64;
const CHUNKS_PER_CIB: u64 = ((BLOCK - 40) / 32) as u64;
const SPACEMAN_STRUCT_SIZE: usize = 2520;
const SPACEMAN_IP_FQ_NODE_LIMIT_OFFSET: usize = 224;
const SPACEMAN_MAIN_FQ_NODE_LIMIT_OFFSET: usize = 264;
const SPACEMAN_VERSIONED: u32 = 1;
const IP_BITMAP_COPIES: u64 = 16;
const IP_COPIES: u64 = 3;
const BLOCKS_PER_VOLUME: u64 = (512 << 20) / BLOCK as u64;

const NX_EPHEMERAL_INFO_OFFSET: usize = 1312;
const NX_EPH_INFO_VERSION_1: u64 = 1;
const NX_MAX_FILE_SYSTEM_EPH_STRUCTS: u64 = 4;
const NX_EPH_MIN_BLOCK_COUNT: u64 = 8;
const CONTAINER_128_MIB_BLOCKS: u64 = (128 * 1024 * 1024) / BLOCK as u64;

fn main_fq_node_limit(blocks: u64) -> u16 {
    const BLKS_1GB: u64 = 0x40000;
    const BLKS_4GB: u64 = 0x100000;
    let limit = if blocks < BLKS_1GB {
        1 + (blocks - 1) / 4544
    } else if blocks < BLKS_4GB {
        116 + (blocks - 261_281) / 2272
    } else {
        512
    };
    if limit == 2 { 3 } else { limit as u16 }
}

fn ip_fq_node_limit(chunks: u64) -> u16 {
    let limit = 3 * (chunks + 751) / 1127 - 1;
    if limit == 2 { 3 } else { limit as u16 }
}

/// The fewest blocks a container can have: the fixed areas and the internal
/// pool, plus room for the trees and a few blocks to write into.
pub(crate) const MIN_BLOCKS: u64 = FIRST_FREE + IP_BITMAP_COPIES + IP_COPIES * 2 + 32;

/// The internal pool, which holds the chunk-info blocks and chunk bitmaps, and
/// where the space manager keeps the arrays that describe it.
#[derive(Debug, Clone, Copy)]
struct Pool {
    cibs: u64,
    blocks: u64,
    /// Blocks in one copy of the pool's own bitmap.
    bitmap_size: u64,
    bitmap_slots: u64,
    current_offset: usize,
    next_offset: usize,
    cib_offset: usize,
}

impl Pool {
    fn new(chunks: u64) -> core::result::Result<Self, ErrorKind> {
        let cibs = chunks.div_ceil(CHUNKS_PER_CIB);
        let blocks = IP_COPIES * (chunks + cibs);
        let bitmap_size = blocks.div_ceil(BLOCKS_PER_CHUNK);
        let bitmap_slots = IP_BITMAP_COPIES * bitmap_size;
        let current_offset = SPACEMAN_STRUCT_SIZE as u64 + 8 * bitmap_size;
        let next_offset = current_offset + (2 * bitmap_size).next_multiple_of(8);
        let cib_offset = next_offset + (2 * bitmap_slots).next_multiple_of(8);
        if cib_offset + 8 * cibs > BLOCK as u64 {
            return Err(ErrorKind::LimitExceeded);
        }
        Ok(Self {
            cibs,
            blocks,
            bitmap_size,
            bitmap_slots,
            current_offset: current_offset as usize,
            next_offset: next_offset as usize,
            cib_offset: cib_offset as usize,
        })
    }
}

/// Options for formatting a new APFS container.
///
/// The container holds one unencrypted volume that stores directory entries
/// as normalization-insensitive hashed keys by default.
#[derive(Debug, Clone)]
pub struct ApfsOptions {
    pub(crate) label: String,
    pub(crate) size: Option<u64>,
    pub(crate) time: DateTime,
    pub(crate) seed: Option<u64>,
    pub(crate) container_uuid: Option<[u8; 16]>,
    pub(crate) volume_uuid: Option<[u8; 16]>,
    pub(crate) normalization_insensitive: bool,
    pub(crate) root: ApfsNode,
}

impl Default for ApfsOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl ApfsOptions {
    /// Options for a volume named `Untitled` that fills the device, stamped
    /// with the Unix epoch and with identifiers derived from them.
    pub fn new() -> Self {
        Self {
            label: String::from("Untitled"),
            size: None,
            time: DateTime::UNIX_EPOCH,
            seed: None,
            container_uuid: None,
            volume_uuid: None,
            normalization_insensitive: true,
            root: ApfsNode::directory(),
        }
    }

    /// Sets the volume name: 1 to 255 bytes of UTF-8 without a NUL.
    pub fn with_label(mut self, label: &str) -> Self {
        self.label = String::from(label);
        self
    }

    /// Sets the container size in bytes instead of filling the device. It
    /// must be a multiple of 4096. A device that cannot hold it fails the
    /// format with `ErrorKind::NoSpace`, unless it grows when written past
    /// its end.
    pub const fn with_size(mut self, bytes: u64) -> Self {
        self.size = Some(bytes);
        self
    }

    /// Sets the time the volume, its root directory and its checkpoint are
    /// stamped with. It must not be before 1970.
    pub const fn with_time(mut self, time: DateTime) -> Self {
        self.time = time;
        self
    }

    /// Sets the seed the container and volume UUIDs derive from.
    ///
    /// Without a seed or explicit UUIDs they derive from the time, label and
    /// size, so formatting twice with the same options gives the same
    /// identifiers. Give volumes that must stay distinguishable distinct
    /// seeds or UUIDs.
    pub const fn with_seed(mut self, seed: u64) -> Self {
        self.seed = Some(seed);
        self
    }

    /// Sets the container UUID instead of deriving it.
    pub const fn with_container_uuid(mut self, uuid: [u8; 16]) -> Self {
        self.container_uuid = Some(uuid);
        self
    }

    /// Sets the volume UUID instead of deriving it.
    pub const fn with_volume_uuid(mut self, uuid: [u8; 16]) -> Self {
        self.volume_uuid = Some(uuid);
        self
    }

    /// Chooses how the volume compares names. On, the default, the volume is
    /// normalization-insensitive and stores directory entries under hashed
    /// keys; off, it is normalization-sensitive and uses plain keys. Both are
    /// case-sensitive.
    pub const fn with_normalization_insensitive(mut self, insensitive: bool) -> Self {
        self.normalization_insensitive = insensitive;
        self
    }

    /// Fills the volume with the files, directories and symbolic links of
    /// `root`, which must be a directory and becomes the volume's root
    /// directory, with its own mode, owner and flags. The container is built
    /// in one pass, with every file stored in a single contiguous extent, and
    /// it can be as full as the container allows.
    /// A file built with [`ApfsNode::file_from`] is read from its source as
    /// the format writes it, so the tree holds no file's bytes.
    /// A format fails with `NoSpace` when the tree does not fit,
    /// `InvalidInput` when the root is not a directory or a symbolic link
    /// target is empty, over 1024 bytes or holds a NUL, `Corrupt` or `Io`
    /// when a source does not deliver the bytes it promised, and
    /// `AlreadyExists` when a directory holds two names the volume compares
    /// equal.
    pub fn with_root(mut self, root: ApfsNode) -> Self {
        self.root = root;
        self
    }
}

/// What `format` created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Formatted {
    /// The container's size in 4096-byte blocks.
    pub block_count: u64,
    /// The container UUID.
    pub container_uuid: [u8; 16],
    /// The volume UUID.
    pub volume_uuid: [u8; 16],
}

fn fnv(mut hash: u64, bytes: &[u8]) -> u64 {
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// A version-4-shaped UUID derived from `material` and distinguished by `tag`.
fn derive_uuid(material: &[u8], tag: u8) -> [u8; 16] {
    let low = fnv(0xcbf2_9ce4_8422_2325 ^ u64::from(tag), material);
    let high = fnv(0x8422_2325_cbf2_9ce4 ^ (u64::from(tag) << 32), material);
    let mut uuid = [0; 16];
    uuid[..8].copy_from_slice(&low.to_le_bytes());
    uuid[8..].copy_from_slice(&high.to_le_bytes());
    uuid[6] = (uuid[6] & 0x0f) | 0x40;
    uuid[8] = (uuid[8] & 0x3f) | 0x80;
    uuid
}

const EXHAUSTED: &str = "APFS format container is full";

fn plan_error(error: ApfsError) -> ErrorKind {
    if error == ApfsError::InvalidValue(EXHAUSTED) {
        ErrorKind::NoSpace
    } else {
        ErrorKind::LimitExceeded
    }
}

/// Hands out blocks in order, stepping over the two blocks whose numbers are
/// the ephemeral object identifiers of the space manager and the reaper, so a
/// reader that falls back to a physical read of those never finds an object.
struct Alloc {
    next: u64,
    limit: u64,
    skipped: Vec<(u64, u64)>,
}

impl Alloc {
    fn data(&mut self, count: u64) -> Result<u64> {
        let end = self
            .next
            .checked_add(count)
            .filter(|end| *end <= self.limit)
            .ok_or(ApfsError::InvalidValue(EXHAUSTED))?;
        let at = self.next;
        self.next = end;
        Ok(at)
    }

    fn meta(&mut self, count: u64) -> Result<u64> {
        let mut next = self.next;
        loop {
            let end = next.saturating_add(count);
            match [OID_SPACEMAN, OID_REAPER]
                .iter()
                .find(|oid| (next..end).contains(*oid))
            {
                Some(oid) => next = oid + 1,
                None => break,
            }
        }
        if next > self.next {
            self.skipped.push((self.next, next.min(self.limit)));
            self.next = next;
        }
        self.data(count)
    }

    fn node(&mut self) -> Result<(u64, u64)> {
        let block = self.meta(1)?;
        Ok((block, block))
    }
}

/// Where a nonempty file's data goes, with its planned length in bytes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FileData<'a> {
    pub(crate) block: u64,
    pub(crate) len: u64,
    pub(crate) content: &'a tree::Content,
}

/// Where every block of a new container goes, and the bytes that go there.
pub(crate) struct Plan<'a> {
    block_count: u64,
    chunk_count: u64,
    pool: Pool,
    pool_bitmaps: u64,
    pool_start: u64,
    cont_omap: u64,
    /// Blocks `0..end` are allocated, except for the `skipped` ranges.
    end: u64,
    skipped: Vec<(u64, u64)>,
    next_oid: u64,
    container_uuid: [u8; 16],
    volume_uuid: [u8; 16],
    files: Vec<FileData<'a>>,
    metadata: Vec<(u64, Vec<u8>)>,
}

impl<'a> Plan<'a> {
    /// Plans a container of `bytes` bytes, allocating the internal pool first,
    /// then file data and then the trees. Nothing is written.
    pub(crate) fn new(
        options: &'a ApfsOptions,
        bytes: u64,
    ) -> core::result::Result<Self, ErrorKind> {
        if bytes % BLOCK as u64 != 0 {
            return Err(ErrorKind::InvalidInput);
        }
        let block_count = bytes / BLOCK as u64;
        if block_count < MIN_BLOCKS {
            return Err(ErrorKind::NoSpace);
        }
        let label = options.label.as_bytes();
        if label.is_empty() || label.len() > 255 || label.contains(&0) {
            return Err(ErrorKind::InvalidInput);
        }
        let time_ns = timestamp::<core::convert::Infallible>(options.time)
            .map_err(|_| ErrorKind::InvalidInput)?;
        let chunk_count = block_count.div_ceil(BLOCKS_PER_CHUNK);
        let pool = Pool::new(chunk_count)?;

        let hashed = options.normalization_insensitive;
        let mut flat = tree::flatten(&options.root, hashed)?;

        let mut alloc = Alloc {
            next: FIRST_FREE,
            limit: block_count,
            skipped: Vec::new(),
        };
        let pool_bitmaps = alloc.meta(pool.bitmap_slots).map_err(plan_error)?;
        let pool_start = alloc.meta(pool.blocks).map_err(plan_error)?;
        let mut data_blocks = 0;
        let mut files = Vec::new();
        for inode in &mut flat {
            let count = inode.data_blocks();
            if let tree::Kind::File(content) = &inode.node.kind
                && count > 0
            {
                inode.data_block = alloc.data(count).map_err(plan_error)?;
                data_blocks += count;
                files.push(FileData {
                    block: inode.data_block,
                    len: inode.size(),
                    content,
                });
            }
        }
        let cont_omap = alloc.meta(1).map_err(plan_error)?;
        let apsb = alloc.meta(1).map_err(plan_error)?;
        let vol_omap = alloc.meta(1).map_err(plan_error)?;

        let built = tree::records(&flat, time_ns, hashed);
        let extentref = btree::build(&built.refs, XID, 15, true, None, &mut || alloc.node())
            .map_err(plan_error)?;
        let snapmeta =
            btree::build(&[], XID, 16, true, None, &mut || alloc.node()).map_err(plan_error)?;
        let mut next_oid = OID_FS_ROOT;
        let fs = btree::build(&built.fs, XID, 14, false, None, &mut || {
            let (_, block) = alloc.node()?;
            let oid = next_oid;
            next_oid += 1;
            Ok((oid, block))
        })
        .map_err(plan_error)?;
        let mappings: Vec<OwnedEntry> = fs
            .mappings
            .iter()
            .map(|&(oid, block)| omap_entry(oid, block, XID))
            .collect();
        let vol_tree = btree::build(&mappings, XID, 11, true, Some((16, 16)), &mut || {
            alloc.node()
        })
        .map_err(plan_error)?;
        let cont_tree = btree::build(
            &[omap_entry(OID_VOLUME, apsb, XID)],
            XID,
            11,
            true,
            Some((16, 16)),
            &mut || alloc.node(),
        )
        .map_err(plan_error)?;

        let mut material = Vec::new();
        material.extend_from_slice(&options.seed.unwrap_or(0).to_le_bytes());
        material.extend_from_slice(&time_ns.to_le_bytes());
        material.extend_from_slice(&block_count.to_le_bytes());
        material.extend_from_slice(label);
        let container_uuid = options
            .container_uuid
            .unwrap_or_else(|| derive_uuid(&material, 1));
        let volume_uuid = options
            .volume_uuid
            .unwrap_or_else(|| derive_uuid(&material, 2));

        let volume_blocks = data_blocks
            + 1
            + (extentref.nodes.len() + snapmeta.nodes.len() + fs.nodes.len() + vol_tree.nodes.len())
                as u64;
        let mut volume = object(OID_VOLUME, XID, 13, 0);
        volume[32..36].copy_from_slice(b"APSB");
        w64(
            &mut volume,
            56,
            if hashed {
                INCOMPAT_NORMALIZATION_INSENSITIVE
            } else {
                0
            },
        );
        w64(&mut volume, 88, volume_blocks);
        w16(&mut volume, 96, 5);
        w32(&mut volume, 104, 6);
        w16(&mut volume, 112, 1);
        w32(&mut volume, 116, 2);
        w32(&mut volume, 120, OBJ_PHYSICAL | 2);
        w32(&mut volume, 124, OBJ_PHYSICAL | 2);
        w64(&mut volume, 128, vol_omap);
        w64(&mut volume, 136, fs.root_oid);
        w64(&mut volume, 144, extentref.root_oid);
        w64(&mut volume, 152, snapmeta.root_oid);
        w64(&mut volume, 176, built.next_id);
        w64(&mut volume, 184, built.files);
        w64(&mut volume, 192, built.directories);
        w64(&mut volume, 200, built.symlinks);
        w64(&mut volume, 224, volume_blocks);
        volume[240..256].copy_from_slice(&volume_uuid);
        w64(&mut volume, 256, time_ns);
        w64(&mut volume, 264, 1);
        volume[272..272 + WRITER.len()].copy_from_slice(WRITER);
        w64(&mut volume, 272 + 32, time_ns);
        w64(&mut volume, 272 + 40, XID);
        volume[704..704 + label.len()].copy_from_slice(label);
        w32(&mut volume, 960, 3);
        seal(&mut volume);

        let vol_tree_root = vol_tree.root_block;
        let cont_tree_root = cont_tree.root_block;
        let mut metadata = Vec::new();
        for tree in [fs, extentref, snapmeta, vol_tree, cont_tree] {
            metadata.extend(tree.nodes);
        }
        metadata.push((vol_omap, omap(vol_omap, vol_tree_root, XID, 0)));
        metadata.push((cont_omap, omap(cont_omap, cont_tree_root, XID, 1)));
        metadata.push((apsb, volume));

        Ok(Self {
            block_count,
            chunk_count,
            pool,
            pool_bitmaps,
            pool_start,
            cont_omap,
            end: alloc.next,
            skipped: alloc.skipped,
            next_oid,
            container_uuid,
            volume_uuid,
            files,
            metadata,
        })
    }

    /// Every nonempty file's data, in tree order.
    pub(crate) fn files(&self) -> &[FileData<'a>] {
        &self.files
    }

    pub(crate) fn formatted(&self) -> Formatted {
        Formatted {
            block_count: self.block_count,
            container_uuid: self.container_uuid,
            volume_uuid: self.volume_uuid,
        }
    }

    /// The last block of the container, which a growable device must reach.
    pub(crate) fn last_block(&self) -> u64 {
        self.block_count - 1
    }

    /// How many leading chunks have an allocated block. Later ones have no bitmap.
    fn used_chunks(&self) -> u64 {
        self.end.div_ceil(BLOCKS_PER_CHUNK)
    }

    /// How many blocks of `range` are allocated.
    fn used_in(&self, range: core::ops::Range<u64>) -> u64 {
        let overlap =
            |start: u64, end: u64| end.min(range.end).saturating_sub(start.max(range.start));
        let skipped: u64 = self
            .skipped
            .iter()
            .map(|&(start, end)| overlap(start, end))
            .sum();
        overlap(0, self.end) - skipped
    }

    fn cib_start(&self) -> u64 {
        self.pool_start
    }

    fn bitmap_start(&self) -> u64 {
        self.pool_start + self.pool.cibs
    }

    /// The checkpoint descriptor and data areas, which a format zeroes so
    /// that no older checkpoint survives in them.
    pub(crate) fn areas(&self) -> core::ops::Range<u64> {
        DESC_BASE..FIRST_FREE
    }

    /// The block holding the container superblock of the one checkpoint.
    pub(crate) fn checkpoint_block(&self) -> u64 {
        DESC_BASE + 1
    }

    /// APFS allows one volume for every 512 MiB, up to 100.
    fn max_volumes(&self) -> u32 {
        self.block_count.div_ceil(BLOCKS_PER_VOLUME).min(100) as u32
    }

    fn ephemeral_info(&self) -> u64 {
        let min_block_count = if self.block_count < CONTAINER_128_MIB_BLOCKS {
            u64::from(main_fq_node_limit(self.block_count))
        } else {
            NX_EPH_MIN_BLOCK_COUNT
        };
        (min_block_count << 32)
            | ((NX_MAX_FILE_SYSTEM_EPH_STRUCTS & 0xffff) << 16)
            | NX_EPH_INFO_VERSION_1
    }

    /// The container superblock of the one checkpoint.
    pub(crate) fn superblock(&self) -> Vec<u8> {
        let mut nx = object(1, XID, OBJ_EPHEMERAL | 1, 0);
        nx[32..36].copy_from_slice(b"NXSB");
        w32(&mut nx, 36, BLOCK as u32);
        w64(&mut nx, 40, self.block_count);
        w64(&mut nx, 64, 0x2);
        nx[72..88].copy_from_slice(&self.container_uuid);
        w64(&mut nx, 88, self.next_oid);
        w64(&mut nx, 96, XID + 1);
        w32(&mut nx, 104, DESC_BLOCKS);
        w32(&mut nx, 108, DATA_BLOCKS);
        w64(&mut nx, 112, DESC_BASE);
        w64(&mut nx, 120, DATA_BASE);
        w32(&mut nx, 128, 2);
        w32(&mut nx, 132, 2);
        w32(&mut nx, 136, 0);
        w32(&mut nx, 140, 2);
        w32(&mut nx, 144, 0);
        w32(&mut nx, 148, 2);
        w64(&mut nx, 152, OID_SPACEMAN);
        w64(&mut nx, 160, self.cont_omap);
        w64(&mut nx, 168, OID_REAPER);
        w32(&mut nx, 180, self.max_volumes());
        w64(&mut nx, 184, OID_VOLUME);
        w64(&mut nx, NX_EPHEMERAL_INFO_OFFSET, self.ephemeral_info());
        seal(&mut nx);
        nx
    }

    /// The allocation bitmap of `chunk`.
    fn bitmap(&self, chunk: u64) -> Vec<u8> {
        let start = chunk * BLOCKS_PER_CHUNK;
        let mut bitmap = vec![0; BLOCK];
        let end = self.end.saturating_sub(start).min(BLOCKS_PER_CHUNK);
        set_bits(&mut bitmap, 0, end);
        for &(from, to) in &self.skipped {
            for block in from.max(start)..to.min(start + BLOCKS_PER_CHUNK) {
                let bit = (block - start) as usize;
                bitmap[bit / 8] &= !(1 << (bit % 8));
            }
        }
        bitmap
    }

    /// Every block except the container superblock, file data and the zeroed
    /// rest of the checkpoint areas. It hands over the trees the plan
    /// built, so it can be called once.
    pub(crate) fn blocks(&mut self) -> Result<Vec<(u64, Vec<u8>)>> {
        let mut out = core::mem::take(&mut self.metadata);

        for index in 0..self.pool.cibs {
            let first = index * CHUNKS_PER_CIB;
            let last = (first + CHUNKS_PER_CIB).min(self.chunk_count);
            let block = self.cib_start() + index;
            let mut cib = object(block, XID, OBJ_PHYSICAL | 7, 0);
            w32(&mut cib, 32, index as u32);
            w32(&mut cib, 36, (last - first) as u32);
            for (slot, chunk) in (first..last).enumerate() {
                let start = chunk * BLOCKS_PER_CHUNK;
                let count = (self.block_count - start).min(BLOCKS_PER_CHUNK);
                let used = self.used_in(start..start + count);
                let at = 40 + slot * 32;
                w64(&mut cib, at, XID);
                w64(&mut cib, at + 8, start);
                w32(&mut cib, at + 16, count as u32);
                w32(&mut cib, at + 20, (count - used) as u32);
                if chunk < self.used_chunks() {
                    w64(&mut cib, at + 24, self.bitmap_start() + chunk);
                }
            }
            seal(&mut cib);
            out.push((block, cib));
        }

        for chunk in 0..self.used_chunks() {
            out.push((self.bitmap_start() + chunk, self.bitmap(chunk)));
        }
        let live = self.pool.cibs + self.used_chunks();
        for index in 0..self.pool.bitmap_size {
            let mut bitmap = vec![0; BLOCK];
            let bits = live
                .saturating_sub(index * BLOCKS_PER_CHUNK)
                .min(BLOCKS_PER_CHUNK);
            set_bits(&mut bitmap, 0, bits);
            out.push((self.pool_bitmaps + index, bitmap));
        }
        out.push((DATA_BASE, self.spaceman()));

        let mut reaper = object(OID_REAPER, XID, OBJ_EPHEMERAL | 17, 0);
        w64(&mut reaper, 32, 1);
        w32(&mut reaper, 64, 1);
        w32(&mut reaper, 108, (BLOCK - 112) as u32);
        seal(&mut reaper);
        out.push((DATA_BASE + 1, reaper));

        let mut map = object(DESC_BASE, XID, OBJ_PHYSICAL | 12, 0);
        w32(&mut map, 32, 1);
        w32(&mut map, 36, 2);
        for (index, (kind, oid, block)) in [
            (OBJ_EPHEMERAL | 5, OID_SPACEMAN, DATA_BASE),
            (OBJ_EPHEMERAL | 17, OID_REAPER, DATA_BASE + 1),
        ]
        .into_iter()
        .enumerate()
        {
            let at = 40 + index * 40;
            w32(&mut map, at, kind);
            w32(&mut map, at + 8, BLOCK as u32);
            w64(&mut map, at + 24, oid);
            w64(&mut map, at + 32, block);
        }
        seal(&mut map);
        out.push((DESC_BASE, map));
        Ok(out)
    }

    fn spaceman(&self) -> Vec<u8> {
        let pool = &self.pool;
        let mut spaceman = object(OID_SPACEMAN, XID, OBJ_EPHEMERAL | 5, 0);
        w32(&mut spaceman, 32, BLOCK as u32);
        w32(&mut spaceman, 36, BLOCKS_PER_CHUNK as u32);
        w32(&mut spaceman, 40, CHUNKS_PER_CIB as u32);
        w32(&mut spaceman, 44, ((BLOCK - 40) / 8) as u32);
        w64(&mut spaceman, 48, self.block_count);
        w64(&mut spaceman, 56, self.chunk_count);
        w32(&mut spaceman, 64, pool.cibs as u32);
        w64(
            &mut spaceman,
            72,
            self.block_count - self.used_in(0..self.block_count),
        );
        w32(&mut spaceman, 80, pool.cib_offset as u32);
        w32(
            &mut spaceman,
            128,
            (pool.cib_offset + pool.cibs as usize * 8) as u32,
        );
        w32(&mut spaceman, 144, SPACEMAN_VERSIONED);
        w32(&mut spaceman, 148, IP_BITMAP_COPIES as u32);
        w64(&mut spaceman, 152, pool.blocks);
        w32(&mut spaceman, 160, pool.bitmap_size as u32);
        w32(&mut spaceman, 164, pool.bitmap_slots as u32);
        w64(&mut spaceman, 168, self.pool_bitmaps);
        w64(&mut spaceman, 176, self.pool_start);
        w16(
            &mut spaceman,
            SPACEMAN_IP_FQ_NODE_LIMIT_OFFSET,
            ip_fq_node_limit(self.chunk_count),
        );
        w16(
            &mut spaceman,
            SPACEMAN_MAIN_FQ_NODE_LIMIT_OFFSET,
            main_fq_node_limit(self.block_count),
        );
        w16(&mut spaceman, 320, pool.bitmap_size as u16);
        w16(&mut spaceman, 322, pool.bitmap_slots as u16 - 1);
        w32(&mut spaceman, 324, SPACEMAN_STRUCT_SIZE as u32);
        w32(&mut spaceman, 328, pool.current_offset as u32);
        w32(&mut spaceman, 332, pool.next_offset as u32);
        w32(&mut spaceman, 336, 1);
        w32(&mut spaceman, 340, SPACEMAN_STRUCT_SIZE as u32);
        for index in 0..pool.bitmap_size as usize {
            w64(&mut spaceman, SPACEMAN_STRUCT_SIZE + index * 8, XID);
            w16(&mut spaceman, pool.current_offset + index * 2, index as u16);
        }
        for slot in 0..pool.bitmap_slots {
            let next = if slot < pool.bitmap_size || slot + 1 == pool.bitmap_slots {
                FREE_SLOT_END
            } else {
                slot as u16 + 1
            };
            w16(&mut spaceman, pool.next_offset + slot as usize * 2, next);
        }
        for index in 0..pool.cibs {
            w64(
                &mut spaceman,
                pool.cib_offset + index as usize * 8,
                self.cib_start() + index,
            );
        }
        seal(&mut spaceman);
        spaceman
    }
}

/// Sets bits `from..to` of `bitmap`.
fn set_bits(bitmap: &mut [u8], from: u64, to: u64) {
    for bit in from as usize..to as usize {
        bitmap[bit / 8] |= 1 << (bit % 8);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The most blocks whose chunk-info addresses fit in the space manager.
    const MAX_BLOCKS: u64 = 181 * CHUNKS_PER_CIB * BLOCKS_PER_CHUNK;

    fn plan(options: &ApfsOptions, blocks: u64) -> Plan<'_> {
        Plan::new(options, blocks * BLOCK as u64).unwrap()
    }

    fn u32_at(data: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
    }

    fn u64_at(data: &[u8], at: usize) -> u64 {
        u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
    }

    #[test]
    fn allocated_blocks_are_exactly_the_planned_ones() {
        let options = ApfsOptions::new();
        // The pool of the last size steps over the two avoided blocks.
        for size in [4096, 40_000, 1024 * BLOCKS_PER_CHUNK] {
            let mut plan = plan(&options, size);
            let blocks = plan.blocks().unwrap();
            assert!(blocks.iter().all(|(_, bytes)| bytes.len() == BLOCK));
            let mut planned: Vec<u64> = blocks.iter().map(|(block, _)| *block).collect();
            let emitted = planned.len();
            planned.sort_unstable();
            planned.dedup();
            assert_eq!(planned.len(), emitted, "a block is emitted twice");
            assert!(!planned.contains(&OID_SPACEMAN) && !planned.contains(&OID_REAPER));
            planned.push(0);
            planned.extend(plan.areas());
            planned.extend(plan.pool_bitmaps..plan.pool_bitmaps + plan.pool.bitmap_slots);
            planned.extend(plan.pool_start..plan.pool_start + plan.pool.blocks);
            planned.sort_unstable();
            planned.dedup();
            assert!(plan.end <= BLOCKS_PER_CHUNK);
            let bitmap = plan.bitmap(0);
            let marked: Vec<u64> = (0..BLOCKS_PER_CHUNK)
                .filter(|bit| bitmap[(bit / 8) as usize] & (1 << (bit % 8)) != 0)
                .collect();
            assert_eq!(marked, planned, "{size} blocks");
            assert_eq!(plan.used_in(0..size), planned.len() as u64);

            let cib = &blocks
                .iter()
                .find(|(block, _)| *block == plan.pool_start)
                .unwrap()
                .1;
            let chunk = size.min(BLOCKS_PER_CHUNK);
            assert_eq!(u64::from(u32_at(cib, 60)), chunk - planned.len() as u64);
            assert_eq!(u64_at(cib, 64), plan.bitmap_start());
            if plan.chunk_count > 1 {
                assert_eq!(u64_at(cib, 96), 0, "an untouched chunk has a bitmap");
            }
        }
    }

    #[test]
    fn the_pool_is_described_by_the_space_manager() {
        use crate::write::Pool as ParsedPool;
        let options = ApfsOptions::new();
        for size in [4096, 40_000, 130 * BLOCKS_PER_CHUNK, MAX_BLOCKS] {
            let mut plan = plan(&options, size);
            let spaceman = plan.spaceman();
            let mut parsed = ParsedPool::parse::<()>(&spaceman, size).unwrap();
            let blocks = plan.blocks().unwrap();
            for index in 0..parsed.bitmaps.len() {
                let at = parsed.bitmap_block(index);
                parsed.bitmaps[index].bytes = blocks
                    .iter()
                    .find(|(block, _)| *block == at)
                    .unwrap()
                    .1
                    .clone();
            }
            let live = (plan.pool_start..plan.bitmap_start() + plan.used_chunks()).collect();
            assert!(parsed.holds_exactly(&live), "{size} blocks");
            assert_eq!(plan.pool.blocks, 3 * (plan.chunk_count + plan.pool.cibs));
        }
    }

    #[test]
    fn rotating_the_pool_never_reuses_a_current_slot() {
        use crate::write::Pool as ParsedPool;
        let options = ApfsOptions::new();
        let size = 12_000 * BLOCKS_PER_CHUNK;
        let plan = plan(&options, size);
        assert_eq!(plan.pool.bitmap_size, 2);
        let with_slots = |slots: u16| {
            let mut spaceman = plan.spaceman();
            w32(&mut spaceman, 164, u32::from(slots));
            w16(&mut spaceman, 322, slots - 1);
            let last = plan.pool.next_offset + usize::from(slots - 1) * 2;
            w16(&mut spaceman, last, FREE_SLOT_END);
            let pool = ParsedPool::parse::<()>(&spaceman, size);
            (spaceman, pool)
        };
        assert!(with_slots(3).1.is_err());
        let (mut spaceman, pool) = with_slots(4);
        let mut pool = pool.unwrap();
        for bitmap in &mut pool.bitmaps {
            bitmap.bytes = vec![0; BLOCK];
        }
        let blocks = pool.blocks();
        for _ in 0..5 {
            let current = [pool.bitmap_block(0), pool.bitmap_block(1)];
            pool.free(blocks.start);
            pool.free(blocks.end - 1);
            let mut writes = Vec::new();
            pool.rotate(&mut spaceman, 2, &mut writes);
            assert_eq!(writes.len(), 2);
            assert!(writes.iter().all(|(block, _)| !current.contains(block)));
            ParsedPool::parse::<()>(&spaceman, size).unwrap();
        }
    }

    #[test]
    fn sizes_outside_the_supported_range_are_rejected() {
        let options = ApfsOptions::new();
        assert_eq!(
            Plan::new(&options, 4097).err(),
            Some(ErrorKind::InvalidInput)
        );
        assert_eq!(
            Plan::new(&options, (MIN_BLOCKS - 1) * BLOCK as u64).err(),
            Some(ErrorKind::NoSpace)
        );
        let too_big = (MAX_BLOCKS + 1) * BLOCK as u64;
        assert_eq!(
            Plan::new(&options, too_big).err(),
            Some(ErrorKind::LimitExceeded)
        );
        for label in ["", "a\0b", &"x".repeat(256)] {
            assert_eq!(
                Plan::new(&ApfsOptions::new().with_label(label), 4096 * 4096).err(),
                Some(ErrorKind::InvalidInput)
            );
        }
    }

    #[test]
    fn identifiers_derive_from_the_inputs() {
        let base = ApfsOptions::new();
        let a = plan(&base, 4096).formatted();
        assert_eq!(a, plan(&base, 4096).formatted());
        assert_ne!(a.container_uuid, a.volume_uuid);
        let seeded = plan(&base.clone().with_seed(7), 4096).formatted();
        assert_ne!(seeded.volume_uuid, a.volume_uuid);
        assert_eq!(a.volume_uuid[6] >> 4, 4);
        assert_eq!(a.volume_uuid[8] >> 6, 2);
        let fixed = plan(&base.with_volume_uuid([9; 16]), 4096).formatted();
        assert_eq!(fixed.volume_uuid, [9; 16]);
    }

    #[test]
    fn superblock_populates_ephemeral_info_and_spaceman_node_limit() {
        let options = ApfsOptions::new();
        for (blocks, expected_min_blocks, expected_fq_limit) in [
            (16_384, 4u64, 4u16),
            (32_768, 8u64, 8u16),
            (65_536, 8u64, 15u16),
        ] {
            let mut plan = plan(&options, blocks);
            let nx = plan.superblock();
            let info0 = u64::from_le_bytes(
                nx[NX_EPHEMERAL_INFO_OFFSET..NX_EPHEMERAL_INFO_OFFSET + 8]
                    .try_into()
                    .unwrap(),
            );
            assert_eq!(
                info0,
                (expected_min_blocks << 32)
                    | (NX_MAX_FILE_SYSTEM_EPH_STRUCTS << 16)
                    | NX_EPH_INFO_VERSION_1
            );
            for slot in 1..4 {
                let at = NX_EPHEMERAL_INFO_OFFSET + slot * 8;
                assert_eq!(&nx[at..at + 8], &[0; 8]);
            }
            let emitted = plan.blocks().unwrap();
            let spaceman = &emitted.iter().find(|(b, _)| *b == DATA_BASE).unwrap().1;
            let limit = u16::from_le_bytes(
                spaceman
                    [SPACEMAN_MAIN_FQ_NODE_LIMIT_OFFSET..SPACEMAN_MAIN_FQ_NODE_LIMIT_OFFSET + 2]
                    .try_into()
                    .unwrap(),
            );
            assert_eq!(limit, expected_fq_limit);
        }
    }
}
