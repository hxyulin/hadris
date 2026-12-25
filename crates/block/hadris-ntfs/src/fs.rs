use core::cmp::Ordering;

use hadris_fs::{
    Attributes, Capabilities, DirCursor, DirEntry, ErrorKind, FileType, FsResult, FsStats,
    Metadata, MountError, MountOptions, Name, NodeId, OpenMode, Permissions,
};

use super::FileSystem;
use super::storage::BlockDevice;
use crate::VolumeInfo;
use crate::error::{Detail, Error};
use crate::raw;
use crate::record::{
    self, Attr, Body, FileName, MAX_LIST_ENTRY, MAX_RECORD, RecordHeader, Run, Runs,
};
use crate::volume::{
    DirIndex, Extents, Geometry, Info, MAX_BLOCK, MftExtents, PAGE, Upcase, UpcaseExtents,
};

/// The raw cursor after the last entry.
const CURSOR_END: u64 = 1 << 56;
/// Bits of a cursor that hold the byte offset within an index node.
const CURSOR_SHIFT: u32 = 16;
/// Bytes of a UTF-16 attribute name.
const NAME_BYTES: usize = 510;
const COMPRESSION_FORMAT_MASK: u16 = 0x00FF;
const MAX_KEYED_NODES: usize = 64;
#[cfg(feature = "alloc")]
const MAX_CACHED_RUNS: usize = 128;
#[cfg(feature = "alloc")]
const CACHED_FILES: usize = 8;
#[cfg(feature = "alloc")]
const CACHED_DIRECTORIES: usize = 4;

/// A node id the caller gave that names nothing valid is an invalid handle,
/// unless the device failed or the volume is cut short. An id that names a
/// damaged record keeps the record's error; see `node_record`.
fn handle<E>(err: Error<E>) -> Error<E> {
    match (err.kind(), Detail::of(&err)) {
        (ErrorKind::Io, _) | (_, Some(Detail::OutsideVolume)) => err,
        (ErrorKind::Unsupported, _) => err,
        _ => ErrorKind::InvalidHandle.into(),
    }
}

/// The metadata listed for an entry whose record cannot be read: the type
/// its index entry records and nothing else.
fn damaged(flags: u32) -> Metadata {
    let file_type = if flags & raw::FILE_NAME_INDEX_PRESENT != 0 {
        FileType::Dir
    } else {
        FileType::File
    };
    Metadata::new(file_type, Permissions::new(0))
}

/// A parsing failure as a filesystem error.
fn fs<T, E>(result: Result<T, Detail>) -> FsResult<T, E> {
    result.map_err(Error::from)
}

/// A `$MFT` in more extents than the reader keeps.
fn unsupported_list<E>() -> Error<E> {
    Detail::AttributeList.error(ErrorKind::Unsupported)
}

/// POSIX permissions derived from the type and the DOS read-only bit.
fn permissions(file_type: FileType, attributes: Attributes) -> Permissions {
    let bits = match file_type {
        FileType::Symlink => 0o777,
        FileType::Dir => 0o755,
        _ => 0o644,
    };
    if attributes.contains(Attributes::READ_ONLY) {
        Permissions::new(bits & !0o222)
    } else {
        Permissions::new(bits)
    }
}

fn is_link_tag(tag: u32) -> bool {
    matches!(
        tag,
        raw::IO_REPARSE_TAG_SYMLINK | raw::IO_REPARSE_TAG_MOUNT_POINT
    )
}

/// How a stored name matches a query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Match {
    No,
    Exact,
    Folded,
}

impl Match {
    fn rank(self, reference: u64, name: &FileName<'_>) -> Option<u8> {
        let rank = match self {
            Self::No => return None,
            Self::Exact => 0,
            Self::Folded => 2,
        };
        Some(rank + u8::from(hidden(reference, name)))
    }
}

/// Whether a directory listing leaves an entry out: DOS aliases of long
/// names, and the metadata files, as other NTFS drivers do.
fn hidden(reference: u64, name: &FileName<'_>) -> bool {
    name.namespace == raw::FILE_NAME_DOS
        || record::reference_record(reference) < raw::RECORD_FIRST_USER
}

/// Where an attribute's value is.
#[derive(Debug, Clone, Copy)]
enum Place {
    /// Resident, at `Slot` in the base record or in the given extension
    /// record.
    Resident(Option<u64>, Slot),
    /// Non-resident, with every mapping pair in the base record.
    Base,
    /// Non-resident, in the extents an `$ATTRIBUTE_LIST` names.
    Listed,
}

/// An attribute's value: where it is, its flags and its sizes.
#[derive(Debug, Clone, Copy)]
struct Head {
    flags: u16,
    size: u64,
    initialized: u64,
    allocated: u64,
    compression_shift: u8,
    place: Place,
}

struct Stream<'a, D> {
    dev: &'a mut D,
    info: &'a Info,
    rec: &'a [u8],
    base: u64,
    kind: u32,
    name: &'a [u8],
}

#[cfg(feature = "alloc")]
#[derive(Debug)]
struct OpenRecord {
    node: NodeId,
    bytes: alloc::boxed::Box<[u8]>,
    data: Option<OpenData>,
}

#[cfg(feature = "alloc")]
#[derive(Debug)]
struct OpenData {
    head: Head,
    runs: Option<alloc::boxed::Box<[Run]>>,
    extensions: Option<alloc::boxed::Box<[ExtensionRecord; 2]>>,
}

#[cfg(feature = "alloc")]
impl OpenData {
    fn new(head: Head, record: &[u8]) -> Self {
        let runs = (matches!(head.place, Place::Base)
            && head.flags & (COMPRESSION_FORMAT_MASK | raw::ATTR_FLAG_ENCRYPTED) == 0)
            .then(|| Self::base_runs(record))
            .flatten();
        Self {
            head,
            runs,
            extensions: None,
        }
    }

    fn base_runs(record: &[u8]) -> Option<alloc::boxed::Box<[Run]>> {
        let attr = base_nonresident(record, raw::ATTR_DATA, &[]).ok()?;
        let mut decoded = alloc::vec::Vec::new();
        for run in Runs::new(attr.runs) {
            if decoded.len() == MAX_CACHED_RUNS {
                return None;
            }
            decoded.push(run.ok()?);
        }
        Some(decoded.into_boxed_slice())
    }
}

impl Head {
    fn of(attr: &Attr<'_>, record: Option<u64>, slot: Slot) -> Self {
        let place = match attr.body {
            Body::Resident(_) => Place::Resident(record, slot),
            Body::NonResident(_) if matches!(slot, Slot::Ordinal(_)) => Place::Base,
            Body::NonResident(_) => Place::Listed,
        };
        let (size, initialized, allocated, compression_shift) = match attr.body {
            Body::Resident(value) => (value.len() as u64, value.len() as u64, 0, 0),
            Body::NonResident(nr) => (
                nr.data_size,
                nr.initialized_size.min(nr.data_size),
                nr.allocated_size,
                nr.compression_shift,
            ),
        };
        Self {
            flags: attr.flags,
            size,
            initialized,
            allocated,
            compression_shift,
            place,
        }
    }
}

struct UnitCoverage {
    end: u64,
    seen: u64,
    stored: u64,
}

impl UnitCoverage {
    fn add<E>(
        &mut self,
        nr: &record::NonResident<'_>,
        geo: &Geometry,
        limit: u64,
    ) -> FsResult<(), E> {
        let mut start = nr
            .start_vcn
            .checked_mul(geo.cluster_size)
            .ok_or(Detail::DataRun)?;
        let end = self.end.min(limit);
        for run in Runs::new(nr.runs) {
            if self.seen >= end {
                break;
            }
            let run = run?;
            let next = run.end(start, geo.cluster_size)?;
            if next > self.seen {
                if start > self.seen {
                    return Err(Detail::DataRun.into());
                }
                let to = next.min(end);
                if run.lcn.is_some() {
                    if self.stored != self.seen {
                        return Err(Detail::CompressionData.into());
                    }
                    run.allocated(geo.total_clusters)?;
                    self.stored = to;
                }
                self.seen = to;
            }
            start = next;
        }
        Ok(())
    }
}

/// A directory's `$I30` index: its root, where its allocation and bitmap
/// are, and how many index blocks it has.
struct Index<'a> {
    root: DirIndex<'a>,
    allocation: Option<Head>,
    bitmap: Option<Head>,
    blocks: u64,
}

impl Index<'_> {
    fn node_bytes<'a>(&'a self, node: u64, block: &'a [u8]) -> (&'a [u8], usize) {
        if node == 0 {
            (self.root.root, 0x10)
        } else {
            (&block[..self.root.block_size], 0x18)
        }
    }
}

type IndexBlock = (u64, [u8; MAX_RECORD]);

#[derive(Debug, Default)]
struct ListingState {
    block: Option<IndexBlock>,
    metadata: [Option<(NodeId, Metadata)>; 16],
    next_metadata: usize,
}

impl ListingState {
    fn metadata(&self, node: NodeId) -> Option<Metadata> {
        self.metadata
            .iter()
            .flatten()
            .find_map(|&(id, meta)| (id == node).then_some(meta))
    }

    fn remember(&mut self, node: NodeId, meta: Metadata) {
        self.metadata[self.next_metadata] = Some((node, meta));
        self.next_metadata = (self.next_metadata + 1) % self.metadata.len();
    }
}

#[cfg(feature = "alloc")]
#[derive(Debug)]
struct DirectoryRead {
    node: NodeId,
    record: alloc::boxed::Box<[u8]>,
    root: alloc::boxed::Box<[u8]>,
    size: usize,
    allocation: Option<Head>,
    bitmap: Option<Head>,
    blocks: u64,
    state: ListingState,
}

enum KeyLookup {
    Found(u64),
    Missing,
    Scan,
}

/// Which attribute of a record an instance is.
#[derive(Debug, Clone, Copy)]
enum Slot {
    /// The position among the record's attributes, for a record without an
    /// `$ATTRIBUTE_LIST`.
    Ordinal(usize),
    /// The instance number an `$ATTRIBUTE_LIST` entry gives.
    Id(u16),
}

/// An attribute instance found in a record or its `$ATTRIBUTE_LIST`.
#[derive(Debug, Clone, Copy)]
struct Found {
    start_vcn: u64,
    /// The extension record that holds it, or `None` for the base record.
    record: Option<u64>,
    slot: Slot,
}

impl Found {
    fn offset(self, cluster_size: u64) -> Result<u64, Detail> {
        self.start_vcn
            .checked_mul(cluster_size)
            .ok_or(Detail::DataRun)
    }
}

struct ListedExtents<'a> {
    record: &'a [u8],
    base: u64,
    kind: u32,
    name: &'a [u8],
    pos: u64,
    following: Option<Found>,
}

enum OffsetOrder {
    CurrentFirst,
    LookAheadFirst,
}

type ListedSpan = (Found, u64, Option<u64>);

fn stream_bounds(size: u64, initialized: u64, offset: u64, capacity: usize) -> (usize, usize) {
    let len = size.saturating_sub(offset).min(capacity as u64) as usize;
    (
        len,
        initialized.saturating_sub(offset).min(len as u64) as usize,
    )
}

fn base_nonresident<'a>(
    rec: &'a [u8],
    kind: u32,
    name: &[u8],
) -> Result<record::NonResident<'a>, Detail> {
    let (_, attr) = record::first_instance(rec, kind, name)?.ok_or(Detail::Attribute)?;
    attr.body.non_resident(Detail::Attribute)
}

/// The first byte range within `[offset, limit)` that `runs`, mapping an
/// extent from byte `start`, store outside sparse runs. Runs that end
/// before `limit` are malformed, as reading the bytes past them fails.
fn stored_in_runs(
    runs: &[u8],
    cluster: u64,
    start: u64,
    offset: u64,
    limit: u64,
) -> Result<Option<(u64, u64)>, Detail> {
    let mut at = start;
    for run in Runs::new(runs) {
        if at >= limit {
            return Ok(None);
        }
        let run = run?;
        let end = run.end(at, cluster)?;
        let (from, to) = (at.max(offset), end.min(limit));
        if run.lcn.is_some() && from < to {
            return Ok(Some((from, to)));
        }
        at = end;
    }
    if at < limit {
        return Err(Detail::DataRun);
    }
    Ok(None)
}

io_transform! {

/// Reads `buf.len()` bytes from byte `offset` of `dev`, which holds `len`
/// bytes.
async fn read_bytes<D: BlockDevice>(
    dev: &mut D,
    len: u64,
    offset: u64,
    buf: &mut [u8],
) -> Result<(), Error<D::Error>> {
    if offset.checked_add(buf.len() as u64).is_none_or(|end| end > len) {
        return Err(Detail::OutsideVolume.into());
    }
    async_only! {
        #[cfg(feature = "alloc")]
        {
            let size = u64::from(dev.block_size().get());
            if buf.is_empty() {
                return Ok(());
            }
            if offset % size == 0 && buf.len() as u64 % size == 0 {
                let first = hadris_storage::BlockIndex::new(offset / size);
                return dev.read_blocks(first, buf).await;
            }
        }
    }
    let read = super::storage::read_bytes(dev, offset, buf);
    async_only! {
        #[cfg(feature = "alloc")]
        let read = alloc::boxed::Box::pin(read);
    }
    read.await
}

/// Reads `buf.len()` bytes from byte `offset` of the stream that `runs`
/// maps. Sparse runs read as zeros.
async fn read_runs<D: BlockDevice>(
    dev: &mut D,
    geo: &Geometry,
    runs: impl Iterator<Item = Result<Run, Detail>> + Send,
    offset: u64,
    buf: &mut [u8],
) -> Result<(), Error<D::Error>> {
    let end = offset.checked_add(buf.len() as u64).ok_or(Detail::DataRun)?;
    let mut start = 0u64;
    let mut filled = 0usize;
    for run in runs {
        if filled == buf.len() {
            break;
        }
        let run = run?;
        let run_end = run.end(start, geo.cluster_size)?;
        if run_end > offset && start < end {
            let from = offset.max(start);
            let to = end.min(run_end);
            let n = (to - from) as usize;
            let out = &mut buf[filled..filled + n];
            match run.allocated(geo.total_clusters)? {
                None => out.fill(0),
                Some(lcn) => {
                    let at = lcn
                        .checked_mul(geo.cluster_size)
                        .and_then(|at| at.checked_add(from - start))
                        .ok_or(Detail::DataRun)?;
                    read_bytes(dev, geo.volume_len, at, out).await?;
                }
            }
            filled += n;
        }
        start = run_end;
    }
    if filled < buf.len() {
        return Err(Detail::DataRun.into());
    }
    Ok(())
}

/// Reads from byte `offset` of a non-resident stream of `size` bytes whose
/// first `initialized` bytes are stored, and returns how many bytes it read.
async fn read_stream<D: BlockDevice>(
    dev: &mut D,
    geo: &Geometry,
    runs: impl Iterator<Item = Result<Run, Detail>> + Send,
    size: u64,
    initialized: u64,
    offset: u64,
    buf: &mut [u8],
) -> Result<usize, Error<D::Error>> {
    let (n, stored) = stream_bounds(size, initialized, offset, buf.len());
    if stored > 0 {
        read_runs(dev, geo, runs, offset, &mut buf[..stored]).await?;
    }
    buf[stored..n].fill(0);
    Ok(n)
}

/// The upper-case form of a UTF-16 code unit. A zero entry, as in a
/// sparse table, leaves the unit as it is.
async fn upper<D: BlockDevice>(
    dev: &mut D,
    geo: &Geometry,
    upcase: &mut Upcase,
    unit: u16,
) -> Result<u16, Error<D::Error>> {
    let page = unit / PAGE as u16;
    let within = usize::from(unit) % PAGE;
    let mapped = if page == 0 {
        upcase.low[within]
    } else {
        if upcase.page_index != Some(page) {
            load_page(dev, geo, &upcase.stream, page, &mut upcase.page).await?;
            upcase.page_index = Some(page);
        }
        upcase.page[within]
    };
    Ok(if mapped == 0 { unit } else { mapped })
}

/// How a stored UTF-16LE name matches `query`: exactly, only with case
/// folded through `$UpCase` (when `fold` allows it), or not at all.
async fn name_match<D: BlockDevice>(
    dev: &mut D,
    geo: &Geometry,
    upcase: &mut Upcase,
    stored: &[u8],
    query: &str,
    fold: bool,
) -> Result<Match, Error<D::Error>> {
    let mut left = record::utf16_chars(stored);
    let mut right = query.chars();
    let mut matched = Match::Exact;
    loop {
        match (left.next(), right.next()) {
            (None, None) => return Ok(matched),
            (Some(a), Some(b)) if a == b => {}
            (Some(a), Some(b)) => {
                let (Ok(a), Ok(b)) = (u16::try_from(u32::from(a)), u16::try_from(u32::from(b))) else {
                    return Ok(Match::No);
                };
                if !fold || upper(dev, geo, upcase, a).await? != upper(dev, geo, upcase, b).await? {
                    return Ok(Match::No);
                }
                matched = Match::Folded;
            }
            _ => return Ok(Match::No),
        }
    }
}

/// NTFS orders directory keys by upper-cased UTF-16 code units first.
/// Equal folded keys can hold different POSIX names, so lookup checks
/// the neighbors of a separator that folds to the requested name.
async fn folded_order<D: BlockDevice>(
    dev: &mut D, geo: &Geometry, upcase: &mut Upcase, stored: &[u8], query: &str,
) -> FsResult<Ordering, D::Error> {
    for (unit, query) in stored.chunks_exact(2).zip(query.encode_utf16()) {
        let unit = record::u16_at(unit, 0);
        if unit == query { continue; }
        let first = upper(dev, geo, upcase, unit).await?;
        let second = upper(dev, geo, upcase, query).await?;
        let order = first.cmp(&second);
        if order != Ordering::Equal { return Ok(order); }
    }
    Ok((stored.len() / 2).cmp(&query.encode_utf16().count()))
}

/// Reads from byte `offset` of a stream kept in `extents`, and returns how
/// many bytes it read.
async fn read_extents<D: BlockDevice, const N: usize, const S: usize>(
    dev: &mut D,
    geo: &Geometry,
    extents: &Extents<N, S>,
    offset: u64,
    buf: &mut [u8],
) -> Result<usize, Error<D::Error>> {
    let (n, stored) = stream_bounds(extents.size, extents.initialized, offset, buf.len());
    let end = offset + stored as u64;
    let mut done = offset;
    let mut index = 0;
    while done < end {
        let Some((vcn, runs)) = extents.span(index) else {
            return Err(Detail::DataRun.into());
        };
        let start = vcn.checked_mul(geo.cluster_size).ok_or(Detail::DataRun)?;
        let stop = match extents.span(index + 1) {
            Some((next, _)) => next.checked_mul(geo.cluster_size).ok_or(Detail::DataRun)?,
            None => u64::MAX,
        };
        index += 1;
        if start > done {
            return Err(Detail::DataRun.into());
        }
        let to = end.min(stop);
        if to > done {
            let part = &mut buf[(done - offset) as usize..(to - offset) as usize];
            read_runs(dev, geo, Runs::new(runs), done - start, part).await?;
            done = to;
        }
    }
    buf[stored..n].fill(0);
    Ok(n)
}

/// Reads MFT record `index` into `buf` and checks it.
async fn read_record<D: BlockDevice>(
    dev: &mut D,
    info: &Info,
    index: u64,
    buf: &mut [u8],
) -> Result<RecordHeader, Error<D::Error>> {
    let size = info.geo.mft_record_size;
    let buf = &mut buf[..size];
    let offset = index.checked_mul(size as u64).ok_or(Detail::Record)?;
    if offset.checked_add(size as u64).is_none_or(|end| end > info.mft.size) {
        return Err(Detail::Record.into());
    }
    match info.mft_mirror.filter(|_| index == raw::RECORD_MFT) {
        Some(mirror) => read_bytes(dev, info.geo.volume_len, mirror, buf).await?,
        None => { read_extents(dev, &info.geo, &info.mft, offset, buf).await?; }
    }
    Ok(record::file_record(buf)?)
}

fn base_reference(rec: &[u8], record: u64) -> u64 {
    record::reference_record(record) | u64::from(record::u16_at(rec, 0x10)) << 48
}

fn check_extension_base<E>(ext: &[u8], base: u64) -> FsResult<(), E> {
    let ext_base = record::u64_at(ext, 0x20);
    if ext_base == 0 || ext_base != base {
        return Err(Detail::AttributeList.into());
    }
    Ok(())
}

/// Reads the record a file reference names and checks its sequence number.
async fn read_reference<D: BlockDevice>(
    dev: &mut D,
    info: &Info,
    reference: u64,
    buf: &mut [u8],
) -> Result<RecordHeader, Error<D::Error>> {
    let header = read_record(dev, info, record::reference_record(reference), buf).await?;
    let sequence = record::reference_sequence(reference);
    if sequence != 0 && sequence != header.sequence {
        return Err(Detail::StaleReference.into());
    }
    Ok(header)
}

/// Reads an extension record and checks that it belongs to `base`.
async fn read_extension<D: BlockDevice>(
    dev: &mut D,
    info: &Info,
    base: u64,
    reference: u64,
    buf: &mut [u8],
) -> Result<RecordHeader, Error<D::Error>> {
    let header = read_reference(dev, info, reference, buf).await?;
    check_extension_base::<D::Error>(&buf[..info.geo.mft_record_size], base)?;
    Ok(header)
}

/// Finds the next attribute of `kind` that matches, in the record's
/// `$ATTRIBUTE_LIST` or, without one, in the record itself. `pos` starts at 0.
async fn next_attr<D: BlockDevice>(
    dev: &mut D,
    info: &Info,
    rec: &[u8],
    base: u64,
    kind: u32,
    pos: &mut u64,
    mut matches: impl FnMut(u64, &[u8]) -> bool + Send,
) -> Result<Option<Found>, Error<D::Error>> {
    let Some(list) = record::find_attr(rec, raw::ATTR_ATTRIBUTE_LIST, &[])? else {
        for (i, attr) in record::Attrs::new(rec)?.enumerate().skip(*pos as usize) {
            let attr = attr?;
            *pos = i as u64 + 1;
            let start_vcn = attr.body.start_vcn();
            if attr.kind != kind || !matches(start_vcn, attr.name) {
                continue;
            }
            return Ok(Some(Found {
                start_vcn,
                record: None,
                slot: Slot::Ordinal(i),
            }));
        }
        *pos = u64::MAX;
        return Ok(None);
    };
    let mut chunk = [0u8; MAX_LIST_ENTRY];
    loop {
        if *pos >= list.len() {
            return Ok(None);
        }
        let bytes = match list.body {
            Body::Resident(value) => &value[*pos as usize..],
            Body::NonResident(nr) => {
                let initialized = nr.initialized_size.min(nr.data_size);
                let n = read_stream(dev, &info.geo, Runs::new(nr.runs), nr.data_size, initialized, *pos, &mut chunk).await?;
                &chunk[..n]
            }
        };
        let entry = record::list_entry(bytes)?;
        *pos += entry.len as u64;
        if entry.kind != kind || !matches(entry.start_vcn, entry.name) {
            continue;
        }
        let base = base_reference(rec, base);
        let record = if record::reference_record(entry.reference) == record::reference_record(base) {
            let sequence = record::reference_sequence(entry.reference);
            if sequence != 0 && sequence != record::reference_sequence(base) {
                return Err(Detail::StaleReference.into());
            }
            None
        } else {
            Some(entry.reference)
        };
        return Ok(Some(Found {
            start_vcn: entry.start_vcn,
            record,
            slot: Slot::Id(entry.id),
        }));
    }
}

impl<'a> ListedExtents<'a> {
    fn new(record: &'a [u8], base: u64, kind: u32, name: &'a [u8]) -> Self {
        Self { record, base, kind, name, pos: 0, following: None }
    }

    async fn find<D: BlockDevice>(&mut self, dev: &mut D, info: &Info) -> FsResult<Option<Found>, D::Error> {
        next_attr(dev, info, self.record, self.base, self.kind, &mut self.pos, |_, name| name == self.name).await
    }

    /// Returns an extent and the byte offset of its successor, when present.
    async fn next<D: BlockDevice>(
        &mut self, dev: &mut D, info: &Info, order: OffsetOrder,
    ) -> FsResult<Option<ListedSpan>, D::Error> {
        let current = match self.following.take() {
            Some(found) => Some(found),
            None => self.find(dev, info).await?,
        };
        let Some(current) = current else { return Ok(None) };
        let start = current.offset(info.geo.cluster_size);
        if matches!(order, OffsetOrder::CurrentFirst) {
            start?;
        }
        self.following = self.find(dev, info).await?;
        let start = start?;
        let stop = self.following.map(|next| next.offset(info.geo.cluster_size)).transpose()?;
        if stop.is_some_and(|stop| stop <= start) {
            return Err(Detail::AttributeList.into());
        }
        Ok(Some((current, start, stop)))
    }
}

async fn next_stream<D: BlockDevice>(
    dev: &mut D, info: &Info, rec: &[u8], base: u64, pos: &mut u64, name: &mut [u8; NAME_BYTES],
) -> FsResult<Option<(Found, usize)>, D::Error> {
    let mut len = 0;
    let found = next_attr(dev, info, rec, base, raw::ATTR_DATA, pos, |vcn, raw| {
        if vcn != 0 || raw.is_empty() {
            return false;
        }
        len = raw.len();
        name[..len].copy_from_slice(raw);
        true
    }).await?;
    Ok(found.map(|found| (found, len)))
}

#[derive(Debug)]
struct ExtensionRecord {
    reference: Option<u64>,
    bytes: [u8; MAX_RECORD],
}

impl ExtensionRecord {
    fn new() -> Self {
        Self { reference: None, bytes: [0; MAX_RECORD] }
    }
}

/// The attribute instance `found` names, from `rec` or read into `ext`.
async fn load<'a, D: BlockDevice>(
    dev: &mut D,
    info: &Info,
    rec: &'a [u8],
    base: u64,
    ext: &'a mut [u8; MAX_RECORD],
    (kind, name): (u32, &[u8]),
    found: &Found,
) -> Result<Attr<'a>, Error<D::Error>> {
    let base = base_reference(rec, base);
    let source: &'a [u8] = match found.record {
        None => rec,
        Some(reference) => {
            read_extension(dev, info, base, reference, &mut ext[..]).await?;
            let ext: &'a [u8; MAX_RECORD] = ext;
            &ext[..info.geo.mft_record_size]
        }
    };
    attribute_from_record(source, kind, name, found)
}

fn attribute_from_record<'a, E>(
    source: &'a [u8],
    kind: u32,
    name: &[u8],
    found: &Found,
) -> FsResult<Attr<'a>, E> {
    let attr = match found.slot {
        Slot::Ordinal(i) => record::Attrs::new(source)?.nth(i).transpose()?.filter(|attr| attr.kind == kind),
        Slot::Id(id) => record::find_id(source, kind, id)?,
    };
    let attr = attr.ok_or(Detail::AttributeList)?;
    if attr.name != name || attr.body.start_vcn() != found.start_vcn {
        return Err(Detail::AttributeList.into());
    }
    Ok(attr)
}

impl<'a, D: BlockDevice> Stream<'a, D> {
    fn new(dev: &'a mut D, info: &'a Info, rec: &'a [u8], base: u64, kind: u32, name: &'a [u8]) -> Self {
        Self { dev, info, rec, base: base_reference(rec, base), kind, name }
    }

    fn extents(&self) -> ListedExtents<'a> {
        ListedExtents::new(self.rec, self.base, self.kind, self.name)
    }

    /// Finds the first extent or resident value of this stream.
    async fn head(&mut self) -> FsResult<Option<Head>, D::Error> {
        if record::find_attr(self.rec, raw::ATTR_ATTRIBUTE_LIST, &[])?.is_none() {
            return Ok(record::first_instance(self.rec, self.kind, self.name)?.map(|(ordinal, attr)| {
                Head::of(&attr, None, Slot::Ordinal(ordinal))
            }));
        }
        let listed = self.listed_head();
        async_only! {
            #[cfg(feature = "alloc")]
            let listed = alloc::boxed::Box::pin(listed);
        }
        listed.await
    }

    async fn listed_head(&mut self) -> FsResult<Option<Head>, D::Error> {
        let mut pos = 0;
        let Some(found) = next_attr(self.dev, self.info, self.rec, self.base, self.kind, &mut pos, |vcn, raw| vcn == 0 && raw == self.name).await? else {
            return Ok(None);
        };
        Ok(Some(self.head_at(&found).await?))
    }

    async fn head_at(&mut self, found: &Found) -> FsResult<Head, D::Error> {
        let mut ext = [0u8; MAX_RECORD];
        let attr = load(self.dev, self.info, self.rec, self.base, &mut ext, (self.kind, self.name), found).await?;
        Ok(Head::of(&attr, found.record, found.slot))
    }

    async fn read(&mut self, head: &Head, offset: u64, buf: &mut [u8]) -> FsResult<usize, D::Error> {
        if head.flags & raw::ATTR_FLAG_ENCRYPTED != 0 {
            return Err(Detail::Encrypted.into());
        }
        match head.flags & COMPRESSION_FORMAT_MASK {
            0 => {}
            raw::ATTR_FLAG_COMPRESSED if matches!(head.place, Place::Resident(..)) => {}
            raw::ATTR_FLAG_COMPRESSED if self.kind == raw::ATTR_DATA => {
                let compressed = self.read_compressed(head, offset, buf);
                async_only! {
                    #[cfg(feature = "alloc")]
                    let compressed = alloc::boxed::Box::pin(compressed);
                }
                return compressed.await;
            }
            _ => return Err(Detail::Compressed.into()),
        }
        self.payload(head, offset, buf).await
    }

    async fn payload(&mut self, head: &Head, offset: u64, buf: &mut [u8]) -> FsResult<usize, D::Error> {
        match head.place {
            Place::Resident(record, slot) => {
                let mut ext = [0u8; MAX_RECORD];
                let found = Found {
                    start_vcn: 0,
                    record,
                    slot,
                };
                let attr = load(self.dev, self.info, self.rec, self.base, &mut ext, (self.kind, self.name), &found).await?;
                let Body::Resident(value) = attr.body else {
                    return Err(Detail::Attribute.into());
                };
                let Some(rest) = usize::try_from(offset).ok().and_then(|at| value.get(at..)) else {
                    return Ok(0);
                };
                let n = rest.len().min(buf.len());
                buf[..n].copy_from_slice(&rest[..n]);
                Ok(n)
            }
            Place::Base => {
                let nr = base_nonresident(self.rec, self.kind, self.name)?;
                read_stream(self.dev, &self.info.geo, Runs::new(nr.runs), head.size, head.initialized, offset, buf).await
            }
            Place::Listed => self.listed_payload(head, offset, buf, &mut [ExtensionRecord::new()]).await,
        }
    }

    async fn listed_payload(
        &mut self,
        head: &Head, offset: u64, buf: &mut [u8], extensions: &mut [ExtensionRecord],
    ) -> FsResult<usize, D::Error> {
        let (n, stored) = stream_bounds(head.size, head.initialized, offset, buf.len());
        if stored > 0 {
            let read = self.read_listed(head.flags, offset, &mut buf[..stored], extensions);
            async_only! {
                #[cfg(feature = "alloc")]
                let read = alloc::boxed::Box::pin(read);
            }
            read.await?;
        }
        buf[stored..n].fill(0);
        Ok(n)
    }

    async fn read_compressed(&mut self, head: &Head, mut offset: u64, out: &mut [u8]) -> FsResult<usize, D::Error> {
        let cluster = self.info.geo.cluster_size;
        let unit_size = (1u64.checked_shl(u32::from(head.compression_shift)))
            .and_then(|clusters| clusters.checked_mul(cluster))
            .filter(|&size| size <= 65536 && head.compression_shift != 0)
            .ok_or(Detail::Compressed)?;
        if head.allocated < head.initialized || head.allocated % cluster != 0 {
            return Err(Detail::CompressionData.into());
        }
        let (count, mut initialized) = stream_bounds(head.size, head.initialized, offset, out.len());
        let mut done = 0;
        let payload = Head { size: head.allocated, initialized: head.allocated, ..*head };
        while initialized > 0 {
            let start = offset / unit_size * unit_size;
            let end = start.saturating_add(unit_size).min(head.allocated);
            let mut coverage = UnitCoverage { end, seen: start, stored: start };
            self.compressed_runs(head.place, &mut coverage).await?;
            if coverage.seen != end { return Err(Detail::DataRun.into()); }
            let take = (end - offset).min(initialized as u64) as usize;
            let chunk = &mut out[done..done + take];
            if coverage.stored == start {
                chunk.fill(0);
            } else if coverage.stored == end {
                let read = self.payload(&payload, offset, chunk).await?;
                if read != take { return Err(Detail::DataRun.into()); }
            } else {
                self.read_lznt1_unit(&payload, start, coverage.stored, offset - start, chunk).await?;
            }
            initialized -= take;
            done += take;
            offset += take as u64;
        }
        out[done..count].fill(0);
        Ok(count)
    }

    async fn compressed_runs(&mut self, place: Place, unit: &mut UnitCoverage) -> FsResult<(), D::Error> {
        if matches!(place, Place::Base) {
            let nr = base_nonresident(self.rec, self.kind, self.name)?;
            return unit.add(&nr, &self.info.geo, unit.end);
        }
        let mut entries = self.extents();
        let mut ext = [0; MAX_RECORD];
        while let Some((current, _, stop)) = entries.next(self.dev, self.info, OffsetOrder::CurrentFirst).await? {
            let limit = stop.unwrap_or(unit.end);
            if limit > unit.seen {
                let attr = load(self.dev, self.info, self.rec, self.base, &mut ext, (self.kind, self.name), &current).await?;
                check_extent_flags::<D::Error>(attr.flags, raw::ATTR_FLAG_COMPRESSED)?;
                let nr = attr.body.non_resident(Detail::AttributeList)?;
                unit.add(&nr, &self.info.geo, limit)?;
            }
            if unit.seen == unit.end || stop.is_none() { break; }
        }
        Ok(())
    }

    async fn read_lznt1_unit(
        &mut self, payload: &Head,
        mut input: u64, stored_end: u64, offset: u64, out: &mut [u8],
    ) -> FsResult<(), D::Error> {
        use crate::lznt1::{CHUNK_BYTES, Chunk};
        let end = offset + out.len() as u64;
        let mut logical = 0;
        let mut encoded = [0; CHUNK_BYTES];
        let mut decoded = [0; CHUNK_BYTES];
        let mut window = [0; 512];
        // Bound header read-ahead to the current device block and mapping cluster.
        let width = (window.len() as u64).min(u64::from(self.dev.block_size().get())).min(self.info.geo.cluster_size);
        let mut window_start = input;
        let mut window_end = input;
        out.fill(0);
        while logical < end && stored_end - input >= 2 {
            if input + 2 > window_end {
                let len = (width - input % width).max(2).min(stored_end - input) as usize;
                let read = self.payload(payload, input, &mut window[..len]).await?;
                if read != len { return Err(Detail::CompressionData.into()); }
                window_start = input;
                window_end = input + len as u64;
            }
            let at = (input - window_start) as usize;
            let header = record::u16_at(&window, at);
            input += 2;
            let Some(chunk) = Chunk::header(header)? else { break };
            let next = input.checked_add(chunk.len as u64).ok_or(Detail::CompressionData)?;
            if next > stored_end { return Err(Detail::CompressionData.into()); }
            let after = logical + CHUNK_BYTES as u64;
            if after > offset {
                let raw = &mut encoded[..chunk.len];
                let cached = ((window_end - input) as usize).min(raw.len());
                let at = (input - window_start) as usize;
                raw[..cached].copy_from_slice(&window[at..at + cached]);
                let rest = &mut raw[cached..];
                if !rest.is_empty() {
                    let read = self.payload(payload, input + cached as u64, rest).await?;
                    if read != rest.len() { return Err(Detail::CompressionData.into()); }
                }
                chunk.decode(raw, &mut decoded)?;
                let from = logical.max(offset);
                let to = after.min(end);
                out[(from - offset) as usize..(to - offset) as usize]
                    .copy_from_slice(&decoded[(from - logical) as usize..(to - logical) as usize]);
            }
            input = next;
            logical = after;
        }
        Ok(())
    }

    /// The first byte range within `[offset, end)` of a value `head`
    /// found that is stored on disk: below its initialized size and outside
    /// sparse runs. The bytes between such ranges read as zeros.
    async fn stored_range(&mut self, head: &Head, offset: u64, end: u64) -> FsResult<Option<(u64, u64)>, D::Error> {
        if head.flags & COMPRESSION_FORMAT_MASK != 0 {
            return Err(Detail::Compressed.into());
        }
        if head.flags & raw::ATTR_FLAG_ENCRYPTED != 0 {
            return Err(Detail::Encrypted.into());
        }
        let limit = head.initialized.min(end);
        if offset >= limit {
            return Ok(None);
        }
        let cluster = self.info.geo.cluster_size;
        match head.place {
            Place::Resident(..) => Ok(Some((offset, limit))),
            Place::Base => {
                let nr = base_nonresident(self.rec, self.kind, self.name)?;
                Ok(stored_in_runs(nr.runs, cluster, 0, offset, limit)?)
            }
            Place::Listed => {
                let mut entries = self.extents();
                let mut ext = [0u8; MAX_RECORD];
                while let Some((current, start, stop)) = entries.next(self.dev, self.info, OffsetOrder::CurrentFirst).await? {
                    if stop.is_none_or(|stop| stop > offset) {
                        let attr = load(self.dev, self.info, self.rec, self.base, &mut ext, (self.kind, self.name), &current).await?;
                        let nr = attr.body.non_resident(Detail::AttributeList)?;
                        if let Some(range) = stored_in_runs(nr.runs, cluster, start, offset, limit.min(stop.unwrap_or(u64::MAX)))? {
                            return Ok(Some(range));
                        }
                    }
                    if stop.is_none_or(|stop| stop >= limit) {
                        break;
                    }
                }
                Ok(None)
            }
        }
    }

    /// Reads `buf.len()` bytes from byte `offset` of a non-resident value whose
    /// extents an `$ATTRIBUTE_LIST` names, reading only the extension records
    /// of the extents the range touches.
    async fn read_listed(&mut self, flags: u16, offset: u64, buf: &mut [u8], extensions: &mut [ExtensionRecord]) -> FsResult<(), D::Error> {
        let end = offset.checked_add(buf.len() as u64).ok_or(Detail::DataRun)?;
        let mut entries = self.extents();
        let mut done = offset;
        while let Some((current, start, stop)) = entries.next(self.dev, self.info, OffsetOrder::LookAheadFirst).await? {
            let to = end.min(stop.unwrap_or(u64::MAX));
            if to > done {
                if start > done {
                    return Err(Detail::DataRun.into());
                }
                let source = if let Some(reference) = current.record {
                    let extension = if let Some(index) = extensions.iter().position(|record| record.reference == Some(reference)) {
                        &extensions[index]
                    } else {
                        extensions.rotate_left(1);
                        let extension = extensions.last_mut().ok_or(Detail::AttributeList)?;
                        extension.reference = None;
                        read_extension(self.dev, self.info, self.base, reference, &mut extension.bytes).await?;
                        extension.reference = Some(reference);
                        extension
                    };
                    let bytes = &extension.bytes[..self.info.geo.mft_record_size];
                    check_extension_base::<D::Error>(bytes, self.base)?;
                    bytes
                } else {
                    self.rec
                };
                let attr = attribute_from_record(source, self.kind, self.name, &current)?;
                check_extent_flags::<D::Error>(attr.flags, flags)?;
                let nr = attr.body.non_resident(Detail::AttributeList)?;
                let part = &mut buf[(done - offset) as usize..(to - offset) as usize];
                read_runs(self.dev, &self.info.geo, Runs::new(nr.runs), done - start, part).await?;
                done = to;
            }
            if done >= end || stop.is_none() {
                break;
            }
        }
        if done < end {
            return Err(Detail::DataRun.into());
        }
        Ok(())
    }
}

fn check_extent_flags<E>(flags: u16, expected: u16) -> FsResult<(), E> {
    if flags & raw::ATTR_FLAG_ENCRYPTED != 0 {
        return Err(Detail::Encrypted.into());
    }
    if (flags ^ expected) & COMPRESSION_FORMAT_MASK != 0 {
        return Err(Detail::Compressed.into());
    }
    Ok(())
}

async fn load_page<D: BlockDevice>(
    dev: &mut D,
    geo: &Geometry,
    stream: &UpcaseExtents,
    page: u16,
    out: &mut [u16; PAGE],
) -> Result<(), Error<D::Error>> {
    let mut bytes = [0u8; PAGE * 2];
    let offset = u64::from(page) * (PAGE * 2) as u64;
    read_extents(dev, geo, stream, offset, &mut bytes).await?;
    for (unit, pair) in out.iter_mut().zip(bytes.chunks_exact(2)) {
        *unit = u16::from_le_bytes([pair[0], pair[1]]);
    }
    Ok(())
}

async fn mft_base<D: BlockDevice>(
    dev: &mut D,
    geo: &Geometry,
    offset: u64,
    record: &mut [u8],
) -> FsResult<MftExtents, D::Error> {
    read_bytes(dev, geo.volume_len, offset, record).await?;
    let header = fs(record::file_record(record))?;
    if header.is_dir() || record::u64_at(record, 0x20) != 0 {
        return Err(Detail::Record.into());
    }
    match record::first_instance(record, raw::ATTR_DATA, &[])? {
        Some((_, Attr { flags: 0, body: Body::NonResident(nr), .. })) if nr.initialized_size >= record.len() as u64 => {
            let clusters = Runs::new(nr.runs).try_fold(0u64, |clusters, run| {
                let run = run?;
                run.allocated(geo.total_clusters)?.ok_or(Detail::DataRun)?;
                clusters.checked_add(run.len).ok_or(Detail::DataRun)
            })?;
            if clusters < (record.len() as u64).div_ceil(geo.cluster_size) {
                return Err(Detail::DataRun.into());
            }
            MftExtents::new(&nr).ok_or_else(|| Detail::Attribute.into())
        }
        _ => Err(Detail::Attribute.into()),
    }
}

async fn volume_dirty<D: BlockDevice>(dev: &mut D, info: &Info, buf: &mut [u8]) -> Option<bool> {
    read_record(dev, info, raw::RECORD_VOLUME, buf).await.ok()?;
    let attr = record::find_attr(&buf[..info.geo.mft_record_size], raw::ATTR_VOLUME_INFORMATION, &[]).ok()??;
    let Body::Resident(value) = attr.body else { return None };
    (value.len() >= 12).then(|| record::u16_at(value, 10) & 1 != 0)
}

async fn load_dir_index<'a, D: BlockDevice>(
    dev: &mut D,
    info: &Info,
    rec: &'a [u8],
    base: u64,
    ext: &'a mut [u8; MAX_RECORD],
) -> Result<Index<'a>, Error<D::Error>> {
    let base = base_reference(rec, base);
    let root = match record::find_attr(rec, raw::ATTR_INDEX_ROOT, &raw::I30)? {
        Some(attr) => attr,
        None => {
            let mut pos = 0;
            let found = next_attr(dev, info, rec, base, raw::ATTR_INDEX_ROOT, &mut pos, |_, name| name == raw::I30)
                .await?.ok_or(Detail::Index)?;
            load(dev, info, rec, base, ext, (raw::ATTR_INDEX_ROOT, &raw::I30), &found).await?
        }
    };
    let root = DirIndex::new(&root)?;
    let allocation = Stream::new(dev, info, rec, base, raw::ATTR_INDEX_ALLOCATION, &raw::I30).head().await?;
    let bitmap = Stream::new(dev, info, rec, base, raw::ATTR_BITMAP, &raw::I30).head().await?;
    if root.is_internal() && (allocation.is_none() || bitmap.is_none()) {
        return Err(Detail::Index.into());
    }
    root.validate_block_size()?;
    let blocks = match allocation {
        Some(head) => root.blocks(head.size)?,
        None => 0,
    };
    Ok(Index {
        root,
        allocation,
        bitmap,
        blocks,
    })
}

/// Reads the volume structures.
async fn mount<D: BlockDevice>(dev: &mut D) -> Result<Info, Error<D::Error>> {
    let block = dev.block_size().get() as usize;
    if block > MAX_BLOCK {
        return Err(Detail::BlockSize.into());
    }
    let device_len = dev
        .block_count()
        .checked_mul(block as u64)
        .ok_or(Detail::OutsideVolume)?;
    let mut sector = [0u8; 512];
    if device_len < 512 {
        return Err(Detail::BootSector.into());
    }
    read_bytes(dev, device_len, 0, &mut sector).await?;
    let boot: raw::BootSector = bytemuck::pod_read_unaligned(&sector);
    let geo = Geometry::new(&boot, device_len)?;

    let size = geo.mft_record_size;
    let mut record = [0u8; MAX_RECORD];
    let rec = &mut record[..size];
    let (mft, mft_mirror) = match mft_base(dev, &geo, geo.mft_offset, rec).await {
        Ok(mft) => (mft, None),
        Err(primary) => {
            let cluster = u64::from_le_bytes(boot.mft_mirror_lcn);
            if cluster == 0 || cluster >= geo.total_clusters {
                return Err(primary);
            }
            let offset = cluster * geo.cluster_size;
            if offset == geo.mft_offset {
                return Err(primary);
            }
            let mft = mft_base(dev, &geo, offset, rec).await.map_err(|_| primary)?;
            (mft, Some(offset))
        }
    };
    let mut info = Info {
        geo,
        mft,
        mft_mirror,
        dirty: None,
        hibernated: None,
        upcase: Upcase {
            stream: UpcaseExtents::empty(),
            low: [0; PAGE],
            page: [0; PAGE],
            page_index: None,
        },
        root_sequence: 0,
        free_clusters: None,
    };
    if record::find_attr(rec, raw::ATTR_ATTRIBUTE_LIST, &[])?.is_some() {
        let mut pos = 0;
        let mut ext = [0u8; MAX_RECORD];
        let mft_base_ref = base_reference(rec, raw::RECORD_MFT);
        while let Some(found) = next_attr(dev, &info, rec, mft_base_ref, raw::ATTR_DATA, &mut pos, |vcn, name| {
            vcn != 0 && name.is_empty()
        }).await? {
            let attr = load(dev, &info, rec, mft_base_ref, &mut ext, (raw::ATTR_DATA, &[]), &found).await?;
            let nr = attr.body.non_resident(Detail::AttributeList)?;
            info.mft.push(&nr).ok_or(unsupported_list())?;
        }
    }

    let mut buf = [0u8; MAX_RECORD];
    let root = read_record(dev, &info, raw::RECORD_ROOT, &mut buf).await?;
    if !root.is_dir() {
        return Err(Detail::Record.into());
    }
    info.root_sequence = root.sequence;
    load_dir_index(dev, &info, &buf[..size], raw::RECORD_ROOT, &mut record).await?;

    read_record(dev, &info, raw::RECORD_UPCASE, &mut buf).await?;
    const UPCASE_BYTES: u64 = 65536 * 2;
    info.upcase.stream = match record::first_instance(&buf[..size], raw::ATTR_DATA, &[])? {
        Some((_, Attr { body: Body::NonResident(nr), .. })) if nr.data_size == UPCASE_BYTES => {
            UpcaseExtents::new(&nr).ok_or(Detail::Upcase)?
        }
        _ => return Err(Detail::Upcase.into()),
    };
    let Info { upcase, .. } = &mut info;
    load_page(dev, &geo, &upcase.stream, 0, &mut upcase.low).await?;
    info.dirty = volume_dirty(dev, &info, &mut buf).await;
    Ok(info)
}

/// An NTFS volume on a block device, read-only.
///
/// It reads the boot sector, the location of `$MFT` and the first page of
/// `$UpCase` when opened, and needs no allocator. It implements
/// `hadris_fs` `FileSystem` read-only: node ids are file references (the
/// MFT record number, with the sequence number in the top 16 bits), so they
/// are stable and `forget` does nothing. Hard links share one id. Write
/// methods fail with [`ErrorKind::ReadOnly`].
///
/// Listings leave out DOS 8.3 aliases and the metadata files (MFT records
/// below 16, such as `$MFT`), which `lookup` still finds.
/// Names in the Win32 namespace compare case-insensitively through the
/// volume's `$UpCase` table, names in the POSIX namespace exactly.
///
/// ```rust,no_run
/// # #[cfg(all(feature = "sync", feature = "std"))]
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use hadris_ntfs::sync::NtfsFs;
/// use hadris_fs::sync::FileSystem;
/// use hadris_fs::{MountOptions, Resolve};
/// # let dev = hadris_storage::MemDevice::new(vec![0; 1024 * 1024], hadris_storage::BlockSize::new(512).unwrap());
/// let mut ntfs = NtfsFs::mount(dev, MountOptions::new())?;
/// let node = ntfs.resolve(b"/docs/readme.txt", Resolve::Lexical)?;
/// let mut buf = [0; 64];
/// let n = ntfs.read(node, 0, &mut buf)?;
/// # Ok(())
/// # }
/// # #[cfg(not(all(feature = "sync", feature = "std")))]
/// # fn main() {}
/// ```
#[derive(Debug)]
pub struct NtfsFs<D> {
    dev: D,
    info: Info,
    #[cfg(feature = "alloc")]
    opened: alloc::vec::Vec<OpenRecord>,
    #[cfg(feature = "alloc")]
    listings: alloc::collections::VecDeque<alloc::boxed::Box<DirectoryRead>>,
}

impl<D: BlockDevice> NtfsFs<D> {
    /// Mounts the volume on `dev`, read-only. NTFS reads only the primary
    /// boot sector, so [`MountOptions::backup_boot`] and the other options
    /// do not apply.
    /// The mount can recover MFT record zero from `$MFTMirr`. See
    /// [`info`](Self::info) for diagnostics recorded at mount time.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::NotRecognized`] if the device has no NTFS boot
    /// sector. Fails with [`ErrorKind::Corrupt`] when the boot sector, `$MFT`, the
    /// root directory or `$UpCase` are invalid, and with
    /// [`ErrorKind::Unsupported`] for device blocks or records above 4096
    /// bytes, or a `$MFT` in more than 32 extents. The device comes back in
    /// the [`MountError`].
    // @hadris-spec NTFS:Master-File-Table
    // @hadris-compliance partial
    // @hadris-tests read::open_blank_volume, crafted::open_rejects_bad_boot_sectors, crafted::fragmented_mft_is_followed, crafted::mount_falls_back_to_the_mft_mirror
    // @hadris-fuzz ntfs_read
    // @hadris-note Reads `$MFT` from its base record and extension records, checks file references and can recover record zero from `$MFTMirr`.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::ntfs", level = "trace", skip_all))]
    pub async fn mount(mut dev: D, options: MountOptions) -> Result<Self, MountError<D, D::Error>> {
        let _ = options;
        match mount(&mut dev).await {
            Ok(info) => {
                let mut fs = Self {
                    dev,
                    info,
                    #[cfg(feature = "alloc")]
                    opened: alloc::vec::Vec::new(),
                    #[cfg(feature = "alloc")]
                    listings: alloc::collections::VecDeque::new(),
                };
                fs.info.hibernated = fs.detect_hibernation().await;
                Ok(fs)
            }
            Err(err) => Err(MountError::new(err, dev)),
        }
    }

    /// Gives the device back. The volume is read-only, so there is nothing
    /// to sync and this never fails.
    ///
    /// # Errors
    ///
    /// This read-only driver always returns `Ok` without accessing the device.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::ntfs", level = "trace", skip_all))]
    pub async fn unmount(self) -> Result<D, MountError<D, D::Error>> {
        Ok(self.dev)
    }

    /// Returns a snapshot of the mounted volume's geometry and diagnostics.
    ///
    /// This does no I/O and the result does not borrow the filesystem.
    pub const fn info(&self) -> VolumeInfo {
        VolumeInfo::new(&self.info)
    }

    async fn detect_hibernation(&mut self) -> Option<bool> {
        let node = match self.lookup(self.info.root(), Name::new("hiberfil.sys")).await {
            Ok(node) => node,
            Err(error) if error.kind() == ErrorKind::NotFound => return Some(false),
            Err(_) => return None,
        };
        let mut header = [0u8; 4096];
        let count = self.read(node, 0, &mut header).await.ok()?;
        if count >= 4 && matches!(&header[..4], b"hibr" | b"HIBR") {
            Some(true)
        } else if count == header.len() && header.iter().all(|&byte| byte == 0) {
            Some(false)
        } else {
            None
        }
    }

    /// The volume serial number, also available through [`info`](Self::info).
    pub fn volume_serial(&self) -> u64 {
        self.info.geo.serial
    }

    /// Bytes per sector.
    pub fn sector_size(&self) -> u32 {
        self.info.geo.sector_size
    }

    /// Bytes per cluster.
    pub fn cluster_size(&self) -> u64 {
        self.info.geo.cluster_size
    }

    /// Sectors in the volume.
    pub fn total_sectors(&self) -> u64 {
        self.info.geo.total_sectors
    }

    /// Bytes per MFT record.
    pub fn mft_record_size(&self) -> u32 {
        self.info.geo.mft_record_size as u32
    }

    /// Bytes per index record, as the boot sector gives it.
    pub fn index_record_size(&self) -> u32 {
        self.info.geo.index_record_size as u32
    }

    async fn count_free(&mut self) -> Result<u64, Error<D::Error>> {
        let mut rec = [0u8; MAX_RECORD];
        read_record(&mut self.dev, &self.info, raw::RECORD_BITMAP, &mut rec).await?;
        let rec = &rec[..self.info.geo.mft_record_size];
        let total = self.info.geo.total_clusters;
        let mut stream = Stream::new(&mut self.dev, &self.info, rec, raw::RECORD_BITMAP, raw::ATTR_DATA, &[]);
        let head = stream.head().await?.ok_or(Detail::Attribute)?;
        let mut used = 0u64;
        let mut chunk = [0u8; 512];
        let mut offset = 0u64;
        while offset * 8 < total {
            let n = stream.read(&head, offset, &mut chunk).await?;
            if n == 0 {
                return Err(Detail::Attribute.into());
            }
            for (i, byte) in chunk[..n].iter().enumerate() {
                let first = (offset + i as u64) * 8;
                if first >= total {
                    break;
                }
                let bits = (total - first).min(8) as u32;
                let mask = if bits == 8 { 0xFF } else { (1u8 << bits) - 1 };
                used += u64::from((byte & mask).count_ones());
            }
            offset += n as u64;
        }
        Ok(total.saturating_sub(used))
    }

    /// Borrows the device.
    pub fn device(&self) -> &D {
        &self.dev
    }

    /// Returns the device.
    pub fn into_inner(self) -> D {
        self.dev
    }

    /// Reads the record of `node` into `buf`. An id whose sequence number
    /// is that of an in-use record names it, as every id a listing hands
    /// out does, so damage to that record keeps its error and detail; any
    /// other failure is an invalid handle.
    async fn node_record<'a>(&mut self, node: NodeId, buf: &'a mut [u8]) -> FsResult<(RecordHeader, &'a [u8]), D::Error> {
        let raw_id = node.get();
        let sequence = record::reference_sequence(raw_id);
        let header = match read_record(&mut self.dev, &self.info, record::reference_record(raw_id), buf).await {
            Ok(header) if sequence != 0 && sequence != header.sequence => Err(ErrorKind::InvalidHandle.into()),
            Ok(header) => Ok(header),
            Err(err) if sequence != 0 && record::names_record(buf, sequence) => Err(err),
            Err(err) => Err(handle(err)),
        }?;
        Ok((header, &buf[..self.info.geo.mft_record_size]))
    }

    async fn dir_record<'a>(&mut self, node: NodeId, buf: &'a mut [u8]) -> FsResult<&'a [u8], D::Error> {
        let (header, rec) = self.node_record(node, buf).await?;
        if !header.is_dir() {
            return Err(ErrorKind::NotADirectory.into());
        }
        if record::find_attr(rec, raw::ATTR_REPARSE_POINT, &[])?.is_some()
            || record::find_attr(rec, raw::ATTR_ATTRIBUTE_LIST, &[])?.is_some()
        {
            let reparse = self.reparse(node, rec);
            async_only! {
                #[cfg(feature = "alloc")]
                let reparse = alloc::boxed::Box::pin(reparse);
            }
            if reparse.await?.is_some_and(|(tag, _)| is_link_tag(tag)) {
                return Err(ErrorKind::NotADirectory.into());
            }
        }
        Ok(rec)
    }

    async fn reparse(&mut self, node: NodeId, rec: &[u8]) -> FsResult<Option<(u32, Head)>, D::Error> {
        let base = record::reference_record(node.get());
        let mut stream = Stream::new(&mut self.dev, &self.info, rec, base, raw::ATTR_REPARSE_POINT, &[]);
        let Some(head) = stream.head().await? else {
            return Ok(None);
        };
        let mut bytes = [0; 4];
        if stream.read(&head, 0, &mut bytes).await? != bytes.len() {
            return Err(Detail::ReparseLink.into());
        }
        Ok(Some((u32::from_le_bytes(bytes), head)))
    }

    async fn link_chars(
        &mut self, node: NodeId, rec: &[u8], tag: u32, head: &Head, relative_only: bool,
        mut visit: impl FnMut(char) -> FsResult<(), D::Error>,
    ) -> FsResult<(), D::Error> {
        if head.size > record::MAX_REPARSE as u64 || head.size > head.initialized {
            return Err(Detail::ReparseLink.into());
        }
        let base = record::reference_record(node.get());
        let mut stream = Stream::new(&mut self.dev, &self.info, rec, base, raw::ATTR_REPARSE_POINT, &[]);
        let mut value = [0; 512];
        let n = stream.read(head, 0, &mut value[..20]).await?;
        let link = record::ReparseLink::parse(&value[..n], head.size as usize, tag)?;
        if relative_only && !link.relative {
            return Err(ErrorKind::Unsupported.into());
        }
        let mut at = link.target.start;
        while at < link.target.end {
            let count = (link.target.end - at).min(value.len());
            let mut n = stream.read(head, at as u64, &mut value[..count]).await?;
            if n != count {
                return Err(Detail::ReparseLink.into());
            }
            if at + n < link.target.end && (0xD800..=0xDBFF).contains(&record::u16_at(&value, n - 2)) {
                n -= 2;
            }
            for c in record::ReparseLink::chars(&value[..n]) {
                visit(c?)?;
            }
            at += n;
        }
        Ok(())
    }

    /// The index root, allocation and bitmap of the directory whose record
    /// `rec` is record `base`, and its number of index blocks. An index
    /// root in an extension record is read into `ext`.
    async fn dir_index<'a>(
        &mut self,
        rec: &'a [u8],
        base: u64,
        ext: &'a mut [u8; MAX_RECORD],
    ) -> Result<Index<'a>, Error<D::Error>> {
        load_dir_index(&mut self.dev, &self.info, rec, base, ext).await
    }

    /// The first index block at or after `from`, below `blocks`, that the
    /// directory's bitmap marks in use. Bitmap bytes that are not stored
    /// read as zeros and are skipped without being read; a bitmap with
    /// fewer bits than `blocks` is malformed once the scan passes its end.
    /// The bitmap is read `chunk.len()` bytes at a time.
    async fn next_block(&mut self, rec: &[u8], base: u64, index: &Index<'_>, from: u64, chunk: &mut [u8]) -> Result<Option<u64>, Error<D::Error>> {
        let blocks = index.blocks;
        if from >= blocks {
            return Ok(None);
        }
        let head = index.bitmap.ok_or(Detail::Index)?;
        let mut stream = Stream::new(&mut self.dev, &self.info, rec, base, raw::ATTR_BITMAP, &raw::I30);
        let covered = blocks.min(head.size.saturating_mul(8));
        let mut block = from;
        while block < covered {
            let byte = block / 8;
            let Some((start, end)) = stream.stored_range(&head, byte, covered.div_ceil(8)).await? else {
                break;
            };
            if start > byte {
                block = start.saturating_mul(8);
                continue;
            }
            let want = (end - byte).min(chunk.len() as u64) as usize;
            let n = stream.read(&head, byte, &mut chunk[..want]).await?;
            if n == 0 {
                break;
            }
            for (i, &bits) in chunk[..n].iter().enumerate() {
                let set = if i == 0 { bits & 0xFF << (block % 8) } else { bits };
                if set != 0 {
                    let found = (byte + i as u64) * 8 + u64::from(set.trailing_zeros());
                    if found < covered {
                        return Ok(Some(found));
                    }
                    break;
                }
            }
            block = (byte + n as u64) * 8;
        }
        if blocks > covered {
            return Err(Detail::Index.into());
        }
        Ok(None)
    }

    /// Reads index block `block` into `buf` and checks it.
    async fn index_block(
        &mut self,
        rec: &[u8],
        base: u64,
        index: &Index<'_>,
        block: u64,
        buf: &mut [u8],
    ) -> Result<(), Error<D::Error>> {
        let size = index.root.block_size;
        let head = index.allocation.ok_or(Detail::Index)?;
        let buf = &mut buf[..size];
        let offset = block * size as u64;
        let mut stream = Stream::new(&mut self.dev, &self.info, rec, base, raw::ATTR_INDEX_ALLOCATION, &raw::I30);
        let n = stream.read(&head, offset, buf).await?;
        if n != size || &buf[..4] != b"INDX" {
            return Err(Detail::Record.into());
        }
        record::apply_fixups(buf)?;
        Ok(())
    }

    /// Loads the first index node at or after `node`. Node 0 is the resident root.
    async fn scan_index_node(
        &mut self, rec: &[u8], base: u64, index: &Index<'_>, mut node: u64,
        block: &mut [u8; MAX_RECORD], state: Option<&mut ListingState>,
    ) -> FsResult<Option<u64>, D::Error> {
        if node == 0 || node > index.blocks {
            return Ok((node == 0).then_some(0));
        }
        let cached = state.as_deref().and_then(|state| state.block.as_ref());
        if cached.is_none_or(|(prior, _)| *prior != node) {
            let Some(used) = self.next_block(rec, base, index, node - 1, block).await? else { return Ok(None) };
            node = used + 1;
        }
        if let Some((_, bytes)) = cached.filter(|(prior, _)| *prior == node) {
            let size = index.root.block_size;
            block[..size].copy_from_slice(&bytes[..size]);
        } else {
            self.index_block(rec, base, index, node - 1, block).await?;
            if let Some(state) = state {
                state.block = Some((node, *block));
            }
        }
        Ok(Some(node))
    }

    async fn keyed_lookup(
        &mut self, rec: &[u8], base: u64, index: &Index<'_>, query: &str, block: &mut [u8; MAX_RECORD],
    ) -> FsResult<KeyLookup, D::Error> {
        let mut pending = [0; MAX_KEYED_NODES];
        let mut queued = 0;
        let mut visited = [0; MAX_KEYED_NODES];
        let mut count = 0;
        let mut ordinal = 0;
        let mut best = None;
        let mut failure = None;
        loop {
            let (buf, header) = index.node_bytes(ordinal, block);
            let (saved_queued, saved_best) = (queued, best);
            let parse_error = 'entries: {
                let area = match record::index_node(buf, header) {
                    Ok(area) => area,
                    Err(error) => break 'entries Some(error),
                };
                let internal = buf[header + 12] & 1 != 0;
                for entry in area.entries(buf, 0) {
                    let entry = match entry {
                        Ok(entry) => entry,
                        Err(error) => break 'entries Some(error),
                    };
                    if internal != entry.child_vcn.is_some() {
                        break 'entries Some(Detail::Index);
                    }
                    let order = if let Some((reference, name)) = entry.entry {
                        let Info { geo, upcase, .. } = &mut self.info;
                        let Ok(order) = folded_order(&mut self.dev, geo, upcase, name.name, query).await else {
                            return Ok(KeyLookup::Scan);
                        };
                        if order == Ordering::Equal {
                            let fold = name.namespace != raw::FILE_NAME_POSIX;
                            let Ok(found) = name_match(&mut self.dev, geo, upcase, name.name, query, fold).await else {
                                return Ok(KeyLookup::Scan);
                            };
                            if let Some(rank) = found.rank(reference, &name) {
                                if rank == 0 {
                                    return Ok(KeyLookup::Found(reference));
                                }
                                if best.is_none_or(|(held, node, _)| (rank, ordinal) < (held, node)) {
                                    best = Some((rank, ordinal, reference));
                                }
                            }
                        }
                        order
                    } else {
                        Ordering::Greater
                    };
                    if order != Ordering::Less {
                        if let Some(vcn) = entry.child_vcn {
                            let Some(next) = pending.get_mut(queued) else { return Ok(KeyLookup::Scan) };
                            *next = vcn;
                            queued += 1;
                        }
                    }
                    if order == Ordering::Greater { break 'entries None; }
                }
                None
            };
            if let Some(error) = parse_error {
                if ordinal == 0 {
                    return Err(error.into());
                }
                queued = saved_queued;
                best = saved_best;
                failure.get_or_insert_with(|| error.into());
            }
            loop {
                if queued == 0 {
                    if let Some(error) = failure { return Err(error); }
                    return Ok(best.map_or(KeyLookup::Missing, |(_, _, reference)| KeyLookup::Found(reference)));
                }
                queued -= 1;
                let vcn = pending[queued];
                if visited[..count].contains(&vcn) {
                    return Err(Detail::Index.into());
                }
                let Some(seen) = visited.get_mut(count) else { return Ok(KeyLookup::Scan) };
                *seen = vcn;
                count += 1;
                match self.keyed_child(rec, base, index, vcn, block).await {
                    Ok(child) => {
                        ordinal = child + 1;
                        break;
                    }
                    Err(error) => { failure.get_or_insert(error); }
                }
            }
        }
    }

    async fn keyed_child(
        &mut self, rec: &[u8], base: u64, index: &Index<'_>, vcn: u64, block: &mut [u8; MAX_RECORD],
    ) -> FsResult<u64, D::Error> {
        let size = index.root.validate_block_size()?;
        let unit = if self.info.geo.cluster_size <= size {
            self.info.geo.cluster_size
        } else {
            record::FIXUP_STRIDE as u64
        };
        let bytes = vcn.checked_mul(unit).ok_or(Detail::Index)?;
        let child = bytes / size;
        if bytes % size != 0 || child >= index.blocks {
            return Err(Detail::Index.into());
        }
        let bitmap = index.bitmap.ok_or(Detail::Index)?;
        let mut bits = [0];
        let mut stream = Stream::new(&mut self.dev, &self.info, rec, base, raw::ATTR_BITMAP, &raw::I30);
        let read = stream.read(&bitmap, child / 8, &mut bits).await?;
        if read != 1 || bits[0] & (1 << (child % 8)) == 0 {
            return Err(Detail::Index.into());
        }
        self.index_block(rec, base, index, child, block).await?;
        if record::u64_at(block, 0x10) != vcn {
            return Err(Detail::Index.into());
        }
        Ok(child)
    }

    fn lookup_reference(&self, reference: u64) -> FsResult<NodeId, D::Error> {
        if record::reference_record(reference) == raw::RECORD_ROOT {
            return Ok(self.root());
        }
        Ok(NodeId::new(reference).ok_or(Detail::Index)?)
    }

    /// Calls `visit` with the name and length of each named data stream of
    /// a node, the alternate data streams.
    // @hadris-spec NTFS:Named-Streams
    // @hadris-compliance partial
    // @hadris-tests crafted::named_streams_are_listed_and_read, read::named_streams_read_back
    // @hadris-fuzz ntfs_read
    // @hadris-note Lists and reads named `$DATA` attributes; other attribute types are not exposed as streams.
    ///
    /// # Errors
    ///
    /// Returns an error if the node or its attribute list is invalid or a
    /// record cannot be read. Earlier calls to `visit` are not rolled back
    /// when a later stream fails to decode.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::ntfs", level = "trace", skip_all, fields(node = ?node)))]
    pub async fn streams(&mut self, node: NodeId, mut visit: impl FnMut(&str, u64)) -> FsResult<(), D::Error> {
        let mut rec = [0u8; MAX_RECORD];
        let (_, rec) = self.node_record(node, &mut rec).await?;
        let base = record::reference_record(node.get());
        let mut pos = 0;
        let mut found_name = [0u8; NAME_BYTES];
        let mut ext = [0u8; MAX_RECORD];
        let mut text = [0u8; 1024];
        while let Some((found, name_len)) = next_stream(&mut self.dev, &self.info, rec, base, &mut pos, &mut found_name).await? {
            let stream = &found_name[..name_len];
            let len = load(&mut self.dev, &self.info, rec, base, &mut ext, (raw::ATTR_DATA, stream), &found).await?.len();
            let n = record::utf16_to_utf8(stream, &mut text).ok_or(ErrorKind::LimitExceeded)?;
            let name = core::str::from_utf8(&text[..n]).map_err(|_| Error::<D::Error>::from(Detail::Attribute))?;
            visit(name, len);
        }
        Ok(())
    }

    /// Reads from the named data stream `stream` of a node at `offset`.
    /// Stream names compare case-insensitively. Returns zero at or past the
    /// end of the stream. Use [`read`](Self::read) for the unnamed stream.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::NotFound`] if the named stream is absent,
    /// [`ErrorKind::Unsupported`] for unsupported compression or encryption, or
    /// an error for invalid node references, malformed mapping pairs, or
    /// device failures.
    /// Failure may leave `buf` partly modified.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::ntfs", level = "trace", skip_all, fields(node = ?node, offset = offset, bytes = buf.len())))]
    pub async fn read_stream_at(
        &mut self,
        node: NodeId,
        stream: &str,
        offset: u64,
        buf: &mut [u8],
    ) -> FsResult<usize, D::Error> {
        let mut rec = [0u8; MAX_RECORD];
        let (_, rec) = self.node_record(node, &mut rec).await?;
        let base = record::reference_record(node.get());
        let mut pos = 0;
        let mut found_name = [0u8; NAME_BYTES];
        while let Some((found, name_len)) = next_stream(&mut self.dev, &self.info, rec, base, &mut pos, &mut found_name).await? {
            let stored = &found_name[..name_len];
            let Info { geo, upcase, .. } = &mut self.info;
            if name_match(&mut self.dev, geo, upcase, stored, stream, true).await? == Match::No {
                continue;
            }
            let mut stream = Stream::new(&mut self.dev, &self.info, rec, base, raw::ATTR_DATA, stored);
            let head = stream.head_at(&found).await?;
            return stream.read(&head, offset, buf).await;
        }
        Err(ErrorKind::NotFound.into())
    }
}


impl<D: BlockDevice> NtfsFs<D> {

    /// Read-only, with hard links; names are UTF-16 and compared as Win32
    /// does.
    pub fn capabilities(&self) -> Capabilities {
        self.info.capabilities()
    }

    /// The root directory, MFT record 5.
    pub fn root(&self) -> NodeId {
        self.info.root()
    }

    /// Finds `name` in `dir`, including the metadata files and DOS aliases
    /// that listings leave out.
    ///
    /// A listed entry whose name is exactly `name` wins; otherwise the
    /// first entry that matches with case folded, as Windows does for
    /// Win32 and DOS names. POSIX names match only exactly. A `$UpCase`
    /// page that cannot be read fails the lookup only when no entry
    /// matches exactly.
    // @hadris-spec NTFS:Directory-Index
    // @hadris-compliance partial
    // @hadris-tests crafted::names_fold_case_through_upcase, read::large_directory_lists_every_entry, crafted::keyed_lookup_descends_only_the_relevant_index_blocks
    // @hadris-fuzz ntfs_read
    // @hadris-note Descends the file-name index by its folded key. Unlinked indexes and comparisons that cannot use the key fall back to the bitmap scan.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidInput`] for an invalid name,
    /// [`ErrorKind::NotFound`] when no name matches, or an error if the
    /// directory index or a required case-folding page cannot be read.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::ntfs", level = "trace", skip_all, fields(dir = ?dir)))]
    pub async fn lookup(&mut self, dir: NodeId, name: &Name) -> FsResult<NodeId, D::Error> {
        name.check()?;
        let Ok(query) = name.to_str() else {
            return Err(ErrorKind::NotFound.into());
        };
        let mut rec = [0u8; MAX_RECORD];
        let rec = self.dir_record(dir, &mut rec).await?;
        let base = record::reference_record(dir.get());
        let mut ext = [0u8; MAX_RECORD];
        let index = self.dir_index(rec, base, &mut ext).await?;
        let mut block = [0u8; MAX_RECORD];
        if index.root.root[0x1C] & 1 != 0
            && record::u32_at(index.root.root, 4) == 1
            && !query.contains(char::REPLACEMENT_CHARACTER)
        {
            match self.keyed_lookup(rec, base, &index, query, &mut block).await? {
                KeyLookup::Found(reference) => return self.lookup_reference(reference),
                KeyLookup::Missing => return Err(ErrorKind::NotFound.into()),
                KeyLookup::Scan => {}
            }
        }
        let mut best: Option<(u8, u64)> = None;
        let mut deferred = None;
        let mut next = 0;
        'nodes: while let Some(node) = self.scan_index_node(rec, base, &index, next, &mut block, None).await? {
            let (buf, header) = index.node_bytes(node, &block);
            for entry in fs(record::index_node(buf, header))?.entries(buf, 0) {
                let entry = fs(entry)?;
                let Some((reference, file_name)) = entry.entry else {
                    break;
                };
                let fold = file_name.namespace != raw::FILE_NAME_POSIX;
                let Info { geo, upcase, .. } = &mut self.info;
                let matched = match name_match(&mut self.dev, geo, upcase, file_name.name, query, fold).await {
                    Ok(matched) => matched,
                    Err(err) => {
                        deferred.get_or_insert(err);
                        continue;
                    }
                };
                let Some(rank) = matched.rank(reference, &file_name) else { continue };
                if best.is_none_or(|(held, _)| rank < held) {
                    best = Some((rank, reference));
                }
                if rank == 0 {
                    break 'nodes;
                }
            }
            next = node + 1;
        }
        if let Some(err) = deferred {
            if best.is_none_or(|(rank, _)| rank > 0) {
                return Err(err);
            }
        }
        match best {
            Some((_, reference)) => self.lookup_reference(reference),
            None => Err(ErrorKind::NotFound.into()),
        }
    }

    /// The entry at or after `from`, with the metadata `stat` gives. A
    /// cursor holds the index node and the byte offset of the next entry in
    /// it. An entry whose record cannot be read is listed with only the type
    /// its index entry records, and `stat` of it fails with the record's
    /// error.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid directory or cursor, malformed index
    /// entries, or failed device reads. A listed entry may still have damaged
    /// metadata; call [`stat`](Self::stat) to inspect its record.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::ntfs", level = "trace", skip_all, fields(dir = ?dir)))]
    pub async fn readdir(&mut self, dir: NodeId, from: DirCursor) -> FsResult<Option<DirEntry>, D::Error> {
        #[cfg(feature = "alloc")]
        {
            let cached = self.listings.iter().position(|listing| listing.node == dir);
            let mut listing = match cached.and_then(|index| self.listings.remove(index)) {
                Some(listing) => listing,
                None => {
                    let mut rec = [0u8; MAX_RECORD];
                    let record = self.dir_record(dir, &mut rec).await?;
                    let mut ext = [0u8; MAX_RECORD];
                    let index = self.dir_index(record, record::reference_record(dir.get()), &mut ext).await?;
                    alloc::boxed::Box::new(DirectoryRead {
                        node: dir, record: record.into(), root: index.root.root.into(),
                        size: index.root.block_size, allocation: index.allocation, bitmap: index.bitmap,
                        blocks: index.blocks, state: ListingState::default(),
                    })
                }
            };
            let index = Index {
                root: DirIndex { root: &listing.root, block_size: listing.size },
                allocation: listing.allocation, bitmap: listing.bitmap, blocks: listing.blocks,
            };
            let result = self.read_listing(dir, from, &listing.record, index, Some(&mut listing.state)).await;
            if result.as_ref().is_ok_and(Option::is_some) {
                if self.listings.len() == CACHED_DIRECTORIES {
                    self.listings.pop_front();
                }
                self.listings.push_back(listing);
            }
            result
        }
        #[cfg(not(feature = "alloc"))]
        {
            let mut rec = [0u8; MAX_RECORD];
            let rec = self.dir_record(dir, &mut rec).await?;
            let mut ext = [0u8; MAX_RECORD];
            let index = self.dir_index(rec, record::reference_record(dir.get()), &mut ext).await?;
            self.read_listing(dir, from, rec, index, None).await
        }
    }

    async fn read_listing(
        &mut self,
        dir: NodeId,
        from: DirCursor,
        rec: &[u8],
        index: Index<'_>,
        mut state: Option<&mut ListingState>,
    ) -> FsResult<Option<DirEntry>, D::Error> {
        let base = record::reference_record(dir.get());
        let mut block = [0u8; MAX_RECORD];
        let mut raw_cursor = from.into_raw();
        let mut name = [0u8; DirEntry::MAX_NAME];
        let (reference, flags, len, next) = 'found: loop {
            if raw_cursor >= CURSOR_END {
                return Ok(None);
            }
            let requested = raw_cursor >> CURSOR_SHIFT;
            let Some(node) = self.scan_index_node(rec, base, &index, requested, &mut block, state.as_deref_mut()).await? else {
                return Ok(None);
            };
            let (buf, header) = index.node_bytes(node, &block);
            let pos = if node == requested { (raw_cursor & ((1 << CURSOR_SHIFT) - 1)) as usize } else { 0 };
            for entry in fs(record::index_node(buf, header))?.entries(buf, pos) {
                let entry = fs(entry)?;
                let Some((reference, file_name)) = entry.entry else {
                    break;
                };
                if hidden(reference, &file_name) {
                    continue;
                }
                let len = record::utf16_to_utf8(file_name.name, &mut name).ok_or(Detail::FileName)?;
                break 'found (reference, file_name.flags, len, DirCursor::from_raw(node << CURSOR_SHIFT | entry.next as u64));
            }
            raw_cursor = (node + 1) << CURSOR_SHIFT;
        };
        let node = NodeId::new(reference).ok_or(Detail::Index)?;
        let (meta, complete) = if let Some(meta) = state.as_deref().and_then(|state| state.metadata(node)) {
            (meta, true)
        } else {
            match self.stat(node).await {
                Ok(meta) => {
                    if let Some(state) = state {
                        state.remember(node, meta);
                    }
                    (meta, true)
                }
                Err(err) if err.kind() == ErrorKind::Io => return Err(err),
                Err(_) => (damaged(flags), false),
            }
        };
        let entry = DirEntry::new(Name::new(&name[..len]), node, meta, next).map_err(|_| Detail::FileName)?;
        Ok(Some(if complete { entry.with_complete_metadata() } else { entry }))
    }

    /// Metadata of a node: type, size, the four times and the DOS
    /// attributes of `$STANDARD_INFORMATION`, and the number of names that
    /// are not DOS aliases. A directory's size is 0.
    ///
    /// # Errors
    ///
    /// Returns an error if the node reference is stale, its record or
    /// attributes are malformed, or the record cannot be read.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::ntfs", level = "trace", skip_all, fields(node = ?node)))]
    pub async fn stat(&mut self, node: NodeId) -> FsResult<Metadata, D::Error> {
        let mut rec = [0u8; MAX_RECORD];
        let (header, rec) = self.node_record(node, &mut rec).await?;
        let base = record::reference_record(node.get());
        let link = self.reparse(node, rec).await?.filter(|(tag, _)| is_link_tag(*tag));
        let file_type = if link.is_some() { FileType::Symlink } else if header.is_dir() { FileType::Dir } else { FileType::File };
        let mut meta = Metadata::new(file_type, permissions(file_type, Attributes::NONE));
        if let Some(Attr { body: Body::Resident(value), .. }) = fs(record::find_attr(rec, raw::ATTR_STANDARD_INFORMATION, &[]))? {
            if value.len() >= 0x24 {
                let bits = record::u32_at(value, 0x20);
                let mut attributes = Attributes::NONE;
                for (flag, attribute) in [
                    (raw::FILE_ATTRIBUTE_READONLY, Attributes::READ_ONLY),
                    (raw::FILE_ATTRIBUTE_HIDDEN, Attributes::HIDDEN),
                    (raw::FILE_ATTRIBUTE_SYSTEM, Attributes::SYSTEM),
                    (raw::FILE_ATTRIBUTE_ARCHIVE, Attributes::ARCHIVE),
                ] {
                    if bits & flag != 0 {
                        attributes |= attribute;
                    }
                }
                meta = Metadata::new(file_type, permissions(file_type, attributes)).with_attributes(attributes);
                let time = |at| record::nt_time(record::u64_at(value, at));
                if let Some(time) = time(0) {
                    meta = meta.with_created(time);
                }
                if let Some(time) = time(8) {
                    meta = meta.with_modified(time);
                }
                if let Some(time) = time(0x10) {
                    meta = meta.with_changed(time);
                }
                if let Some(time) = time(0x18) {
                    meta = meta.with_accessed(time);
                }
            }
        }
        let mut names = 0u64;
        let mut pos = 0;
        let mut ext = [0u8; MAX_RECORD];
        while let Some(found) = next_attr(&mut self.dev, &self.info, rec, base, raw::ATTR_FILE_NAME, &mut pos, |_, name| name.is_empty()).await? {
            let attr = load(&mut self.dev, &self.info, rec, base, &mut ext, (raw::ATTR_FILE_NAME, &[]), &found).await?;
            let Body::Resident(value) = attr.body else {
                return Err(Error::<D::Error>::from(Detail::FileName));
            };
            if fs(record::file_name(value))?.namespace != raw::FILE_NAME_DOS {
                names += 1;
            }
        }
        if let Some((tag, head)) = link {
            let mut len = 0;
            self.link_chars(node, rec, tag, &head, false, |c| {
                len += c.len_utf8();
                Ok(())
            }).await?;
            meta = meta.with_len(len as u64);
        } else if !header.is_dir() {
            let head = Stream::new(&mut self.dev, &self.info, rec, base, raw::ATTR_DATA, &[]).head().await?;
            meta = meta.with_len(head.ok_or(Error::<D::Error>::from(Detail::Attribute))?.size);
        }
        Ok(meta.with_nlink(names.max(1)))
    }

    /// Reads from the unnamed data stream of a file at `offset`. Bytes past
    /// the initialized size and sparse runs read as zeros. Directories fail
    /// with [`ErrorKind::IsADirectory`]. LZNT1 streams are decoded on read.
    /// Encrypted streams and content stored by WOF (CompactOS) or Data
    /// Deduplication return [`ErrorKind::Unsupported`].
    // @hadris-spec NTFS:Data-Stream
    // @hadris-compliance partial
    // @hadris-tests read::files_read_back, crafted::streams_past_the_volume_fail, crafted::attribute_lists_join_extension_records, crafted::lznt1_reads_compressed_sparse_and_stored_units_at_offsets, crafted::lznt1_units_can_span_attribute_list_extents
    // @hadris-fuzz ntfs_read
    // @hadris-note Reads resident, non-resident, sparse, partly initialized and LZNT1 streams across extension records. Encrypted, WOF and deduplicated streams are unsupported.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::IsADirectory`] for a directory,
    /// [`ErrorKind::Unsupported`] for content stored in an unsupported form,
    /// or an error for a stale node, malformed allocation, or device failure.
    /// Failure may leave `buf` partly modified.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::ntfs", level = "trace", skip_all, fields(node = ?node, offset = offset, bytes = buf.len())))]
    pub async fn read(&mut self, node: NodeId, offset: u64, buf: &mut [u8]) -> FsResult<usize, D::Error> {
        let base = record::reference_record(node.get());
        #[cfg(feature = "alloc")]
        if let Some(opened) = self.opened.iter_mut().find(|opened| opened.node == node) {
            let rec = &opened.bytes;
            let mut stream = Stream::new(&mut self.dev, &self.info, rec, base, raw::ATTR_DATA, &[]);
            let data = match &mut opened.data {
                Some(data) => data,
                None => {
                    let head = stream.head().await?.ok_or(Detail::Attribute)?;
                    opened.data.insert(OpenData::new(head, rec))
                }
            };
            if let Some(runs) = &data.runs {
                return read_stream(stream.dev, &stream.info.geo, runs.iter().copied().map(Ok), data.head.size, data.head.initialized, offset, buf).await;
            }
            if matches!(data.head.place, Place::Listed)
                && data.head.flags & (COMPRESSION_FORMAT_MASK | raw::ATTR_FLAG_ENCRYPTED) == 0
            {
                let extensions = data.extensions.get_or_insert_with(|| alloc::boxed::Box::new(core::array::from_fn(|_| ExtensionRecord::new())));
                return stream.listed_payload(&data.head, offset, buf, extensions.as_mut_slice()).await;
            }
            return stream.read(&data.head, offset, buf).await;
        }
        let mut rec = [0u8; MAX_RECORD];
        let (header, rec) = self.node_record(node, &mut rec).await?;
        if let Some((tag, _)) = self.reparse(node, rec).await? {
            if is_link_tag(tag) { return Err(ErrorKind::Symlink.into()); }
            if matches!(tag, raw::IO_REPARSE_TAG_WOF | raw::IO_REPARSE_TAG_DEDUP) {
                return Err(Detail::ReparseData.into());
            }
        }
        if header.is_dir() {
            return Err(ErrorKind::IsADirectory.into());
        }
        let mut stream = Stream::new(&mut self.dev, &self.info, rec, base, raw::ATTR_DATA, &[]);
        let head = stream.head().await?.ok_or(Detail::Attribute)?;
        stream.read(&head, offset, buf).await
    }

    /// The volume's clusters and the free ones, counted from `$Bitmap`
    /// once and then kept.
    ///
    /// # Errors
    ///
    /// Returns an error if the volume allocation bitmap is missing, malformed,
    /// or cannot be read.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::ntfs", level = "trace", skip_all))]
    pub async fn statfs(&mut self) -> FsResult<FsStats, D::Error> {
        let total = self.info.geo.total_clusters;
        let free = match self.info.free_clusters {
            Some(free) => free,
            None => {
                let free = self.count_free().await?;
                self.info.free_clusters = Some(free);
                free
            }
        };
        let block = u32::try_from(self.info.geo.cluster_size).map_err(|_| ErrorKind::LimitExceeded)?;
        Ok(FsStats::new(total, free, block))
    }

    /// Does nothing: NTFS node ids are stable.
    pub fn forget(&mut self, node: NodeId, count: u64) {
        let _ = (node, count);
    }

    /// The directory containing `dir`, from its `$FILE_NAME`. The root is
    /// its own parent.
    ///
    /// # Errors
    ///
    /// Returns an error if the directory or its parent reference is invalid
    /// or the required records cannot be read.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::ntfs", level = "trace", skip_all, fields(dir = ?dir)))]
    pub async fn parent(&mut self, dir: NodeId) -> FsResult<NodeId, D::Error> {
        let mut rec = [0u8; MAX_RECORD];
        let rec = self.dir_record(dir, &mut rec).await?;
        let base = record::reference_record(dir.get());
        if base == raw::RECORD_ROOT {
            return Ok(self.root());
        }
        let mut pos = 0;
        let mut ext = [0u8; MAX_RECORD];
        let Some(found) = next_attr(&mut self.dev, &self.info, rec, base, raw::ATTR_FILE_NAME, &mut pos, |_, name| name.is_empty()).await? else {
            return Err(Error::<D::Error>::from(Detail::FileName));
        };
        let attr = load(&mut self.dev, &self.info, rec, base, &mut ext, (raw::ATTR_FILE_NAME, &[]), &found).await?;
        let Body::Resident(value) = attr.body else {
            return Err(Error::<D::Error>::from(Detail::FileName));
        };
        let parent = fs(record::file_name(value))?.parent;
        if record::reference_record(parent) == raw::RECORD_ROOT {
            return Ok(self.root());
        }
        Ok(NodeId::new(parent).ok_or(Detail::FileName)?)
    }

    /// The `$VOLUME_NAME` of `$Volume`, or `None` when it is missing or
    /// empty.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::LimitExceeded`] if `buf` cannot hold the label.
    /// Malformed volume metadata and failed device reads also return errors.
    pub async fn label<'b>(&mut self, buf: &'b mut [u8]) -> FsResult<Option<&'b str>, D::Error> {
        let mut rec = [0u8; MAX_RECORD];
        read_record(&mut self.dev, &self.info, raw::RECORD_VOLUME, &mut rec).await?;
        let rec = &rec[..self.info.geo.mft_record_size];
        let mut stream = Stream::new(&mut self.dev, &self.info, rec, raw::RECORD_VOLUME, raw::ATTR_VOLUME_NAME, &[]);
        let Some(head) = stream.head().await? else {
            return Ok(None);
        };
        let mut name = [0u8; NAME_BYTES];
        let n = stream.read(&head, 0, &mut name).await?;
        let len = record::utf16_to_utf8(&name[..n & !1], buf).ok_or(ErrorKind::LimitExceeded)?;
        if len == 0 {
            return Ok(None);
        }
        Ok(Some(core::str::from_utf8(&buf[..len]).map_err(|_| Detail::Attribute)?))
    }

    /// Opens a file for reading. Directories fail with
    /// [`ErrorKind::IsADirectory`], writing with [`ErrorKind::ReadOnly`].
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::ReadOnly`] for write access,
    /// [`ErrorKind::IsADirectory`] for a directory, or an error if the
    /// node reference or its metadata is invalid.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::ntfs", level = "trace", skip_all, fields(node = ?node)))]
    pub async fn open(&mut self, node: NodeId, mode: OpenMode) -> FsResult<(), D::Error> {
        let mut rec = [0u8; MAX_RECORD];
        let (header, rec) = self.node_record(node, &mut rec).await?;
        let reparse = self.reparse(node, rec).await?;
        if reparse.is_some_and(|(tag, _)| is_link_tag(tag)) {
            return Err(ErrorKind::Symlink.into());
        }
        if header.is_dir() {
            return Err(ErrorKind::IsADirectory.into());
        }
        match mode {
            OpenMode::Read => {}
            OpenMode::Write => return Err(ErrorKind::ReadOnly.into()),
            _ => return Err(ErrorKind::Unsupported.into()),
        }
        #[cfg(feature = "alloc")]
        if reparse.is_none() {
            self.opened.retain(|opened| opened.node != node);
            if self.opened.len() == CACHED_FILES {
                self.opened.remove(0);
            }
            self.opened.push(OpenRecord { node, bytes: rec.into(), data: None });
        }
        Ok(())
    }

    /// Releases cached metadata for the file without accessing the device.
    ///
    /// # Errors
    ///
    /// This read-only implementation always succeeds.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::ntfs", level = "trace", skip_all, fields(node = ?node)))]
    pub async fn close(&mut self, node: NodeId) -> FsResult<(), D::Error> {
        let _ = node;
        #[cfg(feature = "alloc")]
        self.opened.retain(|opened| opened.node != node);
        Ok(())
    }

    /// Reads a Windows link target within the mounted volume, with `/` separators.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidInput`] for an ordinary file,
    /// [`ErrorKind::LimitExceeded`] if the buffer is too small, or
    /// [`ErrorKind::Unsupported`] for absolute Windows targets. Use
    /// [`read_windows_link`](Self::read_windows_link)
    /// to inspect those targets. Corruption and device errors also propagate.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::ntfs", level = "trace", skip_all, fields(node = ?node, bytes = buf.len())))]
    pub async fn readlink<'b>(&mut self, node: NodeId, buf: &'b mut [u8]) -> FsResult<&'b [u8], D::Error> {
        Ok(self.read_link(node, buf, true).await?.as_bytes())
    }

    /// Reads the original UTF-8 spelling of a symbolic link or junction,
    /// including Windows drive and namespace prefixes.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidInput`] for a non-link,
    /// [`ErrorKind::LimitExceeded`] if the buffer is too small, or an error
    /// for an invalid node, malformed target, or device failure.
    pub async fn read_windows_link<'b>(&mut self, node: NodeId, buf: &'b mut [u8]) -> FsResult<&'b str, D::Error> {
        self.read_link(node, buf, false).await
    }

    async fn read_link<'b>(&mut self, node: NodeId, buf: &'b mut [u8], normalize: bool) -> FsResult<&'b str, D::Error> {
        let mut rec = [0u8; MAX_RECORD];
        let (_, rec) = self.node_record(node, &mut rec).await?;
        let (tag, head) = self.reparse(node, rec).await?.filter(|(tag, _)| is_link_tag(*tag)).ok_or(ErrorKind::InvalidInput)?;
        let mut len = 0;
        self.link_chars(node, rec, tag, &head, normalize, |c| {
            if normalize && ((len == 0 && matches!(c, '\\' | '/')) || (len == 1 && c == ':')) {
                return Err(ErrorKind::Unsupported.into());
            }
            let c = if normalize && c == '\\' { '/' } else { c };
            let end = len + c.len_utf8();
            if let Some(slot) = buf.get_mut(len..end) {
                c.encode_utf8(slot);
            } else if !normalize {
                return Err(ErrorKind::LimitExceeded.into());
            }
            len = end;
            Ok(())
        }).await?;
        let target = buf.get(..len).ok_or(ErrorKind::LimitExceeded)?;
        core::str::from_utf8(target).map_err(|_| Detail::ReparseLink.into())
    }
}
hadris_fs::__forward_filesystem! {
    async fn NtfsFs<D: BlockDevice> as FileSystem { read }
}

send_filesystem! {
hadris_fs::__forward_filesystem! {
    async fn NtfsFs<D: hadris_storage::async_::SendBlockDevice> as hadris_fs::async_::SendFileSystem { read resolve write }
}
}

}
