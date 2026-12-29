use core::ops::ControlFlow;

use hadris_fs::ErrorKind;
use hadris_io::ErrorType;
use hadris_storage::{BlockIndex, BlockSize};

use super::storage::BlockDevice;
use crate::codec::{self, Array, Logical, MAX_LOGICAL};
use crate::error::{Detail, Error};
use crate::raw::{RawGptEntry, RawGptHeader, RawMbr};
#[cfg(feature = "alloc")]
use crate::{Disk, DiskLayout, Gpt, Hybrid, Mbr, PartitionTable};
use crate::{GptCopy, MbrType, Partition, TableKind};

/// The largest block [`scan`] can read without an allocator.
const MAX_SCAN_BLOCK: usize = 4096;

/// A header and entry array that passed validation, or why they did not.
type Loaded = Result<(RawGptHeader, Array), Detail>;

/// A validated GPT copy.
struct Found {
    header: RawGptHeader,
    array: Array,
    damaged: Option<GptCopy>,
    /// The array block of the backup copy, when it is valid.
    backup_entries: Option<u64>,
}

fn geometry<D: TableSource>(dev: &D) -> Result<(BlockSize, u64), Error<D::Error>> {
    let size = dev.table_block_size();
    codec::check_block_size(size)?;
    Ok((size, dev.table_block_count()))
}

io_transform! {

trait TableSource: ErrorType {
    fn table_block_size(&self) -> BlockSize;
    fn table_block_count(&self) -> u64;
    async fn read_block(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), Error<Self::Error>>;
}

impl<D: BlockDevice> TableSource for D {
    fn table_block_size(&self) -> BlockSize {
        self.block_size()
    }
    fn table_block_count(&self) -> u64 {
        self.block_count()
    }
    async fn read_block(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), Error<Self::Error>> {
        self.read_blocks(BlockIndex::new(lba), buf).await
    }
}

#[cfg(feature = "alloc")]
struct ImageSectors<'a, D> {
    dev: &'a mut D,
    len: u64,
}

#[cfg(feature = "alloc")]
impl<D: BlockDevice> ErrorType for ImageSectors<'_, D> {
    type Error = D::Error;
}

#[cfg(feature = "alloc")]
impl<D: BlockDevice> TableSource for ImageSectors<'_, D> {
    fn table_block_size(&self) -> BlockSize {
        const { BlockSize::new(512).unwrap() }
    }
    fn table_block_count(&self) -> u64 {
        self.len / 512
    }
    async fn read_block(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), Error<Self::Error>> {
        let offset = lba.checked_mul(512).filter(|offset| {
            offset.checked_add(buf.len() as u64).is_some_and(|end| end <= self.len)
        }).ok_or_else(|| {
            Error::new(ErrorKind::InvalidInput, "block request past the end of the device")
                .with_location(hadris_io::Location::Block(lba))
        })?;
        super::storage::read_bytes(self.dev, offset, buf).await
    }
}

async fn read_apm_start<D: TableSource>(
    dev: &mut D,
    buf: &mut [u8],
    record: &RawMbr,
) -> Result<Option<u64>, Error<D::Error>> {
    let unit = u64::from(u16::from_be_bytes([buf[2], buf[3]]));
    if &buf[..2] != b"ER" || unit < 512 || !unit.is_power_of_two() {
        return Ok(None);
    }
    let stride = unit / u64::from(dev.table_block_size().get());
    if stride != 0 && stride < dev.table_block_count() {
        dev.read_block(stride, buf).await?;
        if &buf[..2] == b"PM" {
            return Ok(Some(stride));
        }
    }
    if codec::classify(record).is_ok() {
        return Ok(None);
    }
    Err(if stride == 0 { ErrorKind::Unsupported } else { ErrorKind::Corrupt }.into())
}

async fn scan_apm<D: TableSource>(
    dev: &mut D,
    buf: &mut [u8],
    stride: u64,
    mut visit: impl FnMut(Partition) -> ControlFlow<()>,
) -> Result<(), Error<D::Error>> {
    let size = dev.table_block_size();
    let blocks = dev.table_block_count() / stride;
    let mut count = 1;
    let mut slot = 0;
    while slot < count {
        if slot != 0 {
            dev.read_block((slot + 1) * stride, buf).await?;
        }
        let field = |at| {
            u64::from(u32::from_be_bytes(
                buf[at..at + 4].try_into().expect("APM field"),
            ))
        };
        if slot == 0 {
            count = field(4);
            if count > 4096 {
                return Err(ErrorKind::LimitExceeded.into());
            }
        }
        let start = field(8);
        let len = field(12);
        if &buf[..2] != b"PM"
            || count == 0
            || count >= blocks
            || field(4) != count
            || start == 0
            || len == 0
            || start + len > blocks
        {
            return Err(Error::new(
                ErrorKind::Corrupt,
                "invalid Apple Partition Map entry",
            ));
        }
        if visit(Partition::from_apm(
            slot as usize,
            start * stride,
            len * stride,
            size,
            buf,
        ))
        .is_break()
        {
            break;
        }
        slot += 1;
    }
    Ok(())
}

async fn read_record<D: TableSource>(
    dev: &mut D,
    lba: u64,
    buf: &mut [u8],
) -> Result<RawMbr, Error<D::Error>> {
    dev.read_block(lba, buf).await?;
    Ok(bytemuck::pod_read_unaligned(&buf[..size_of::<RawMbr>()]))
}

/// The header and array at `lba` when both pass validation, the reason when
/// they do not, and `Err` only when the device fails.
async fn load_copy<D: TableSource>(
    dev: &mut D,
    lba: u64,
    block_count: u64,
    buf: &mut [u8],
) -> Result<Loaded, Error<D::Error>> {
    if lba == 0 || lba >= block_count {
        return Ok(Err(Detail::GptHeader));
    }
    dev.read_block(lba, buf).await?;
    let size = dev.table_block_size();
    let (header, array) = match codec::check_header(buf, lba, block_count, size) {
        Ok(found) => found,
        Err(detail) => return Ok(Err(detail)),
    };
    let mut crc = crate::raw::Crc32::new();
    let mut left = array.bytes;
    for block in 0..array.blocks {
        dev.read_block(array.lba + block, buf).await?;
        let take = left.min(buf.len() as u64) as usize;
        crc.update(&buf[..take]);
        left -= take as u64;
    }
    if crc.finish() != header.partition_entry_array_crc32() {
        return Ok(Err(Detail::GptEntriesCrc));
    }
    Ok(Ok((header, array)))
}

/// Finds a valid GPT copy, preferring the primary.
async fn find_gpt<D: TableSource>(
    dev: &mut D,
    block_count: u64,
    buf: &mut [u8],
) -> Result<Found, Error<D::Error>> {
    let primary = load_copy(dev, 1, block_count, buf).await?;
    let backup_lba = match &primary {
        Ok((header, _)) => header.alternate_lba(),
        Err(_) => block_count.saturating_sub(1),
    };
    let backup = load_copy(dev, backup_lba, block_count, buf).await?;
    match (primary, backup) {
        (Ok((header, array)), backup) => {
            let backup_entries = match backup {
                Ok((other, other_array)) if codec::same_table(&header, &other) => {
                    Some(other_array.lba)
                }
                _ => None,
            };
            Ok(Found {
                header,
                array,
                damaged: backup_entries.is_none().then_some(GptCopy::Backup),
                backup_entries,
            })
        }
        (Err(_), Ok((header, array))) => Ok(Found {
            header,
            array,
            damaged: Some(GptCopy::Primary),
            backup_entries: Some(array.lba),
        }),
        (Err(detail), Err(_)) => Err(Detail::corrupt(detail)),
    }
}

/// Passes each entry of a validated array to `f`, with its slot.
async fn visit_entries<D: TableSource>(
    dev: &mut D,
    array: &Array,
    buf: &mut [u8],
    mut extensions: &mut [u8],
    mut f: impl FnMut(usize, RawGptEntry) -> ControlFlow<()>,
) -> Result<(), Error<D::Error>> {
    let block = buf.len() as u64;
    let size = u64::from(array.entry_size);
    let mut loaded = None;
    for slot in 0..array.count {
        let offset = u64::from(slot) * size;
        let index = offset / block;
        if loaded != Some(index) {
            dev.read_block(array.lba + index, buf).await?;
            loaded = Some(index);
        }
        let at = (offset % block) as usize;
        let entry = bytemuck::pod_read_unaligned(&buf[at..at + size_of::<RawGptEntry>()]);
        if !extensions.is_empty() {
            let (tail, rest) = extensions.split_at_mut(size as usize - size_of::<RawGptEntry>());
            extensions = rest;
            let start = at + size_of::<RawGptEntry>();
            let (here, following) = tail.split_at_mut(tail.len().min(buf.len() - start));
            here.copy_from_slice(&buf[start..start + here.len()]);
            // Both sizes are powers of two, so any remaining blocks are whole.
            for (i, bytes) in following.chunks_exact_mut(buf.len()).enumerate() {
                dev.read_block(array.lba + index + 1 + i as u64, bytes).await?;
            }
        }
        if f(slot as usize, entry).is_break() {
            break;
        }
    }
    Ok(())
}

/// Follows the extended boot records of the extended partition
/// `ext_start..ext_end`, passing each logical partition to `f`.
async fn walk_ebr<D: TableSource>(
    dev: &mut D,
    ext_start: u64,
    ext_end: u64,
    buf: &mut [u8],
    mut f: impl FnMut(Logical) -> ControlFlow<()>,
) -> Result<(), Error<D::Error>> {
    let chain = || Detail::corrupt(Detail::EbrChain);
    let mut ebr = ext_start;
    for step in 0..MAX_LOGICAL {
        if ebr >= ext_end || ebr >= dev.table_block_count() {
            return Err(chain());
        }
        let record = read_record(dev, ebr, buf).await?;
        if !record.has_signature() {
            return if step == 0 { Ok(()) } else { Err(chain()) };
        }
        let [logical, link, ..] = record.entries;
        if (logical.boot_indicator | link.boot_indicator) & !crate::raw::MBR_ACTIVE != 0 {
            return Err(Detail::corrupt(Detail::MbrEntry));
        }
        if !logical.is_empty() {
            if MbrType::new(logical.kind).is_extended() {
                return Err(chain());
            }
            let found = Logical {
                ebr,
                start: ebr + u64::from(logical.start_lba()),
                len: u64::from(logical.sector_count()),
                kind: logical.kind,
                boot: logical.boot_indicator,
            };
            if f(found).is_break() {
                return Ok(());
            }
        }
        if link.is_empty() || !MbrType::new(link.kind).is_extended() {
            return Ok(());
        }
        let next = ext_start + u64::from(link.start_lba());
        if next <= ebr {
            return Err(chain());
        }
        ebr = next;
    }
    Err(chain())
}

/// Reads the partition table of `dev`, with the device's block size.
///
/// A GPT whose primary copy fails validation is read from the backup, and
/// the other way round; [`Gpt::damaged_copy`] names the copy that failed,
/// and [`write`](write()) repairs it. Logical partitions are read from the chain of
/// extended boot records. Apple Partition Maps use zero-based slots in
/// map order and are limited to 4096 entries.
///
/// # Errors
///
/// Returns [`ErrorKind::NotRecognized`] when block 0 has no boot signature,
/// [`ErrorKind::Corrupt`] when the MBR, the EBR chain or both GPT copies
/// are invalid, [`ErrorKind::Unsupported`] unless the block size is a power
/// of two of at least 512 bytes, and [`ErrorKind::Io`] when the device fails.
#[cfg(feature = "alloc")]
pub async fn read<D: BlockDevice>(dev: &mut D) -> Result<Disk, Error<D::Error>> {
    read_table(dev).await
}

/// Reads a partition table whose LBAs count 512-byte sectors, from an
/// image of `len` bytes on a device with any supported block size.
///
/// # Errors
///
/// Propagates the table validation errors of [`read`], device read errors,
/// and errors reading a sector outside the image.
#[doc(hidden)]
#[cfg(feature = "alloc")]
pub async fn read_512<D: BlockDevice>(dev: &mut D, len: u64) -> Result<Disk, Error<D::Error>> {
    read_table(&mut ImageSectors { dev, len }).await
}

#[cfg(feature = "alloc")]
#[cfg_attr(feature = "tracing", tracing::instrument(name = "read", target = "hadris::part", level = "trace", skip_all))]
async fn read_table<D: TableSource>(dev: &mut D) -> Result<Disk, Error<D::Error>> {
    let (size, block_count) = geometry(dev)?;
    let mut buf = alloc::vec![0u8; size.get() as usize];
    let record = read_record(dev, 0, &mut buf).await?;
    if let Some(stride) = read_apm_start(dev, &mut buf, &record).await? {
        let mut entries = alloc::vec::Vec::new();
        scan_apm(dev, &mut buf, stride, |part| {
            entries.push(part);
            ControlFlow::Continue(())
        })
        .await?;
        let table = PartitionTable::Apm(crate::Apm {
            size,
            blocks: block_count,
            entries,
        });
        return Ok(Disk::from_disk(table, &record));
    }
    let kind = codec::classify(&record)?;
    let table = match kind {
        TableKind::Mbr => {
            let mut logical = alloc::vec::Vec::new();
            if let Some((start, end)) = codec::extended_range(&record.entries) {
                walk_ebr(dev, start, end, &mut buf, |l| {
                    logical.push(l);
                    ControlFlow::Continue(())
                })
                .await?;
            }
            PartitionTable::Mbr(Mbr::from_disk(&record, logical, block_count, size))
        }
        _ => {
            let found = find_gpt(dev, block_count, &mut buf).await?;
            let count = found.array.count as usize;
            let mut entries = alloc::vec::Vec::with_capacity(count);
            let extra = found.array.entry_size as usize - size_of::<RawGptEntry>();
            let mut extensions = alloc::vec![0; count * extra];
            visit_entries(dev, &found.array, &mut buf, &mut extensions, |_, entry| {
                entries.push(entry);
                ControlFlow::Continue(())
            })
            .await?;
            let gpt = Gpt::from_disk(
                &found.header,
                found.array,
                (entries, extensions),
                found.damaged,
                found.backup_entries,
                block_count,
                size,
            );
            if kind == TableKind::Hybrid {
                PartitionTable::Hybrid(Hybrid::from_disk(gpt, record.entries))
            } else {
                PartitionTable::Gpt(gpt)
            }
        }
    };
    Ok(Disk::from_disk(table, &record))
}

/// Lists the partitions of `dev` without an allocator, passing each to `f`
/// until it breaks, and returns the kind of table.
///
/// It validates as [`read`] does, including both GPT CRCs and the fallback
/// to the backup GPT, and lists partitions in the same order.
///
/// # Errors
///
/// Returns the validation and device errors described by [`read`].
/// Returns [`ErrorKind::Unsupported`] for blocks larger than 4096 bytes.
/// The callback may have received partitions before a later error.
#[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::part", level = "trace", skip_all))]
pub async fn scan<D: BlockDevice>(
    dev: &mut D,
    mut f: impl FnMut(Partition) -> ControlFlow<()>,
) -> Result<TableKind, Error<D::Error>> {
    let (size, block_count) = geometry(dev)?;
    let mut storage = [0u8; MAX_SCAN_BLOCK];
    let buf = storage
        .get_mut(..size.get() as usize)
        .ok_or(Detail::BlockSize.error(ErrorKind::Unsupported))?;
    let record = read_record(dev, 0, buf).await?;
    if let Some(stride) = read_apm_start(dev, buf, &record).await? {
        scan_apm(dev, buf, stride, f).await?;
        return Ok(TableKind::Apm);
    }
    let kind = codec::classify(&record)?;
    if kind == TableKind::Mbr {
        for (slot, entry) in record.entries.iter().enumerate() {
            let entry_kind = MbrType::new(entry.kind);
            if entry_kind.is_empty() || entry_kind.is_extended() {
                continue;
            }
            let partition = Partition::from_mbr(slot, u64::from(entry.start_lba()), entry, size);
            if f(partition).is_break() {
                return Ok(kind);
            }
        }
        if let Some((start, end)) = codec::extended_range(&record.entries) {
            let mut index = codec::FIRST_LOGICAL;
            walk_ebr(dev, start, end, buf, |l| {
                let partition = Partition::from_mbr(index, l.start, &l.entry(), size);
                index += 1;
                f(partition)
            })
            .await?;
        }
        return Ok(kind);
    }
    let found = find_gpt(dev, block_count, buf).await?;
    visit_entries(dev, &found.array, buf, &mut [], |slot, entry| {
        if entry.is_unused() {
            return ControlFlow::Continue(());
        }
        f(Partition::from_gpt(slot, &entry, size))
    })
    .await?;
    Ok(kind)
}

/// Writes `disk` to `dev` and flushes it: every block [`Disk::runs`]
/// lists, block 0 last.
///
/// A GPT gets both copies with fresh CRCs, which repairs a damaged copy.
///
/// # Errors
///
/// Returns [`ErrorKind::InvalidInput`] when the block sizes differ,
/// [`ErrorKind::NoSpace`] when the disk has more blocks than the device or
/// a GPT copy would not fit beside the usable area (as on a truncated
/// image), [`ErrorKind::LimitExceeded`] when an MBR holds a logical
/// partition no extended boot record can express (only a table read from a
/// corrupt image can), and [`ErrorKind::ReadOnly`] for an Apple Partition Map
/// or a device that refuses writes.
/// Device errors propagate. I/O failures may leave part of the table written;
/// rollback is not guaranteed.
#[cfg(feature = "alloc")]
#[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::part", level = "trace", skip_all))]
pub async fn write<D: BlockDevice>(dev: &mut D, disk: &Disk) -> Result<(), Error<D::Error>> {
    if dev.block_size() != disk.block_size() {
        return Err(Detail::BlockSize.error(ErrorKind::InvalidInput));
    }
    let gpt = match disk.table() {
        PartitionTable::Apm(_) => return Err(ErrorKind::ReadOnly.into()),
        PartitionTable::Gpt(gpt) => Some(gpt),
        PartitionTable::Hybrid(hybrid) => Some(hybrid.gpt()),
        _ => None,
    };
    if let PartitionTable::Mbr(mbr) = disk.table() {
        mbr.validate()?;
    }
    let fits = gpt.is_none_or(|gpt| gpt.fits(dev.block_count()));
    if disk.block_count() > dev.block_count() || !fits {
        return Err(Detail::DiskTooSmall.error(ErrorKind::NoSpace));
    }
    for run in disk.runs() {
        dev.write_blocks(BlockIndex::new(run.lba()), run.bytes()).await?;
    }
    dev.flush().await?;
    Ok(())
}

/// Builds `layout` for the geometry of `dev`, writes it, and returns the
/// disk.
///
/// ```rust
/// # #[cfg(feature = "sync")]
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use hadris_part::gpt::types;
/// use hadris_part::{DiskLayout, Guid, PartitionSpec, Size};
/// use hadris_storage::{BlockSize, MemDevice};
///
/// let mut dev = MemDevice::new(vec![0u8; 8 << 20], BlockSize::new(512).unwrap());
/// let layout = DiskLayout::gpt(Guid::from_bytes([5; 16]))
///     .partition(PartitionSpec::new(types::EFI_SYSTEM, Size::MiB(4)).with_name("EFI"))
///     .partition(PartitionSpec::new(types::LINUX_FILESYSTEM, Size::Remaining));
/// let disk = hadris_part::sync::create(&mut dev, &layout)?;
/// let esp = disk.partition(0).unwrap();
/// let esp_dev = hadris_part::sync::open(&mut dev, &esp)?;
/// assert_eq!(hadris_storage::sync::BlockDevice::block_count(&esp_dev), 8192);
/// assert_eq!(hadris_part::sync::read(&mut dev)?, disk);
/// # Ok(())
/// # }
/// # #[cfg(not(feature = "sync"))]
/// # fn main() {}
/// ```
///
/// # Errors
///
/// Returns layout validation errors before writing. Write or flush
/// failures may leave a partially written table; see [`write()`].
#[cfg(feature = "alloc")]
#[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::part", level = "trace", skip_all))]
pub async fn create<D: BlockDevice>(
    dev: &mut D,
    layout: &DiskLayout,
) -> Result<Disk, Error<D::Error>> {
    let disk = layout.build(dev.block_count(), dev.block_size())?;
    write(dev, &disk).await?;
    Ok(disk)
}

} // io_transform!

/// A block device of `partition` on `dev`, the disk it was read from.
///
/// `dev` can be owned or `&mut`. An owned device is dropped on failure;
/// pass `&mut dev` to retain it.
///
/// # Errors
///
/// Returns [`ErrorKind::InvalidInput`] if block sizes differ, byte offsets
/// overflow, or the partition lies beyond the readable end of the device.
pub fn open<D: BlockDevice>(
    dev: D,
    partition: &Partition,
) -> Result<hadris_storage::Partition<D>, Error<D::Error>> {
    if dev.block_size() != partition.block_size() {
        return Err(Detail::BlockSize.error(ErrorKind::InvalidInput));
    }
    let size = u64::from(dev.block_size().get());
    let fits = partition
        .start()
        .checked_add(partition.len())
        .is_some_and(|end| end <= dev.block_count());
    match (
        fits,
        partition.start().checked_mul(size),
        partition.len().checked_mul(size),
    ) {
        (true, Some(offset), Some(len)) => Ok(hadris_storage::Partition::new(dev, offset, len)),
        _ => Err(Detail::OutOfBounds.error(ErrorKind::InvalidInput)),
    }
}
