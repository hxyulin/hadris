use hadris_fs::{ErrorKind, FsResult};

use super::block_io::new_block;
use super::rawio;
use super::storage::BlockDevice;
use hadris_fat_raw::layout::{self, BootFields, Layout, LayoutError, Request};
use hadris_fat_raw::{FatKind, Geometry};

use crate::FatOptions;
use crate::options::serial;

fn layout_error(err: LayoutError) -> ErrorKind {
    match err {
        LayoutError::TooSmall => ErrorKind::NoSpace,
        LayoutError::TooLarge => ErrorKind::LimitExceeded,
        LayoutError::Invalid(_) => ErrorKind::InvalidInput,
        _ => ErrorKind::InvalidInput,
    }
}

pub(crate) fn sector_size(requested: Option<u32>, block_size: u32) -> Result<u32, ErrorKind> {
    match requested.unwrap_or(match block_size {
        512 | 1024 | 2048 | 4096 => block_size,
        _ => 512,
    }) {
        size @ (512 | 1024 | 2048 | 4096) => Ok(size),
        _ => Err(ErrorKind::InvalidInput),
    }
}

/// The bytes of the volume `options` asks for on a device of `block_count`
/// blocks of `block_size` bytes that can grow to `max_block_count`.
pub(crate) fn volume_bytes(
    size: Option<u64>,
    block_size: u64,
    block_count: u64,
    max_block_count: u64,
) -> Result<u64, ErrorKind> {
    let device = block_count.saturating_mul(block_size);
    match size {
        None => Ok(device),
        Some(size) if size <= device || size <= max_block_count.saturating_mul(block_size) => {
            Ok(size)
        }
        Some(_) => Err(ErrorKind::NoSpace),
    }
}

/// The sectors before the volume on its disk: `offset` bytes, or the
/// device's `disk_offset`.
pub(crate) fn offset_sectors(offset: u64, sector_size: u64) -> Result<u64, ErrorKind> {
    if offset % sector_size != 0 {
        return Err(ErrorKind::InvalidInput);
    }
    Ok(offset / sector_size)
}

/// The least default alignment of FAT16 and FAT32, the page size of common
/// flash storage. FAT12 keeps the standard floppy layouts.
const DEFAULT_ALIGNMENT: u32 = 4096;

/// Plans the layout, with the data region on a multiple of
/// `options.alignment` from the volume start. Without an explicit alignment
/// or reserved sector count, it aligns the data region to the larger of
/// [`DEFAULT_ALIGNMENT`] and the device's `physical` block size, from the
/// start of the disk, which lies `offset` bytes before the volume. A volume
/// without room for that stays unaligned.
fn plan(
    request: Request,
    sector_size: u32,
    physical: u32,
    offset: u64,
    options: &FatOptions,
) -> Result<Layout, ErrorKind> {
    let layout = layout::plan(&request).map_err(layout_error)?;
    if let Some(align) = options.alignment {
        if !align.is_power_of_two() || align < sector_size {
            return Err(ErrorKind::InvalidInput);
        }
        return aligned(request, sector_size, layout, align, 0);
    }
    if options.reserved_sectors.is_some() {
        return Ok(layout);
    }
    let mut align = sector_size;
    if physical.is_power_of_two() {
        align = align.max(physical);
    }
    if layout.kind() != FatKind::Fat12 {
        align = align.max(DEFAULT_ALIGNMENT);
    }
    match aligned(request, sector_size, layout, align, offset) {
        Ok(better) if better.kind() == layout.kind() => Ok(better),
        _ => Ok(layout),
    }
}

/// Adds reserved sectors to `layout` until its data region starts on a
/// multiple of `align` from `base` bytes before the volume.
fn aligned(
    request: Request,
    sector_size: u32,
    mut layout: Layout,
    align: u32,
    base: u64,
) -> Result<Layout, ErrorKind> {
    let align = align as u64;
    for _ in 0..8 {
        let short = (align - (base + layout.data_start()) % align) % align;
        if short == 0 {
            return Ok(layout);
        }
        let reserved = layout.reserved_sectors() as u64 + short / sector_size as u64;
        let reserved = u16::try_from(reserved).map_err(|_| ErrorKind::LimitExceeded)?;
        layout = layout::plan(&request.with_reserved_sectors(reserved)).map_err(layout_error)?;
    }
    Err(ErrorKind::LimitExceeded)
}

pub(crate) struct Prepared {
    pub(crate) layout: Layout,
    fields: BootFields,
}

pub(crate) fn prepare<D: BlockDevice>(
    dev: &D,
    options: &FatOptions,
) -> Result<Prepared, ErrorKind> {
    let block_size = dev.block_size().get() as usize;
    if block_size > super::block_io::MAX_BLOCK_SIZE {
        return Err(ErrorKind::Unsupported);
    }
    if !matches!(options.media, 0xF0 | 0xF8..=0xFF) {
        return Err(ErrorKind::InvalidInput);
    }
    let sector_size = sector_size(options.sector_size, block_size as u32)?;
    let bytes = volume_bytes(
        options.size,
        block_size as u64,
        dev.block_count(),
        dev.max_block_count(),
    )?;
    let mut request = Request::new(sector_size, bytes / sector_size as u64)
        .with_fat_count(options.fat_count)
        .with_root_entries(options.root_entries);
    if let Some(kind) = options.kind {
        request = request.with_kind(kind);
    }
    if let Some(bytes) = options.cluster_size {
        request = request.with_cluster_size(bytes);
    }
    if let Some(sectors) = options.reserved_sectors {
        request = request.with_reserved_sectors(sectors);
    }
    let hidden = offset_sectors(
        options.partition_offset.unwrap_or(dev.disk_offset()),
        sector_size as u64,
    )?;
    let hidden = u32::try_from(hidden).map_err(|_| ErrorKind::LimitExceeded)?;
    let layout = plan(
        request,
        sector_size,
        dev.physical_block_size().get(),
        hidden as u64 * sector_size as u64,
        options,
    )?;
    let mut fields = BootFields::new()
        .with_oem_name(options.oem_name)
        .with_media(options.media)
        .with_hidden_sectors(hidden)
        .with_volume_id(
            options
                .serial
                .unwrap_or_else(|| serial(options.time, options.seed)),
        );
    if let Some(label) = options.label {
        fields = fields.with_label(*label.as_bytes());
    }
    Ok(Prepared { layout, fields })
}

io_transform! {

/// Formats `dev` as a FAT12, FAT16 or FAT32 volume and returns its
/// geometry. Needs no allocator; mount the volume with
/// [`FatFs::mount`](super::FatFs::mount) and the options of your choice.
///
/// The volume fills the device unless [`FatOptions::with_size`] asks for
/// another size; pass a `hadris_storage` `Partition` to format a partition.
/// Everything before the data region is written: the boot sector, on FAT32
/// the FSInfo sector and their backups, the FATs, the root directory and
/// its label entry. The data region is left as it is, except that a
/// growable device is grown to the volume's end. The device is flushed.
///
/// # Errors
///
/// Fails with [`ErrorKind::InvalidInput`] when an option is out of range,
/// with [`ErrorKind::NoSpace`] when the device is too small for the size,
/// any layout or the variant asked for, with [`ErrorKind::LimitExceeded`]
/// when the volume is too large for that variant or has more than
/// `u32::MAX` sectors, with [`ErrorKind::Unsupported`] when the device's
/// blocks are larger than 4096 bytes, and with [`ErrorKind::ReadOnly`] when
/// it refuses writes. Nothing is written unless the options are valid; a
/// format that fails later, or is interrupted, leaves a device that does
/// not mount.
#[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat", level = "trace", skip_all))]
pub async fn format<D: BlockDevice>(dev: &mut D, options: &FatOptions) -> FsResult<Geometry, D::Error> {
    Ok(format_prepared(dev, options, prepare(dev, options)?).await?.0)
}

pub(crate) async fn format_prepared<D: BlockDevice>(dev: &mut D, options: &FatOptions, prepared: Prepared) -> FsResult<(Geometry, u64), D::Error> {
    let Prepared { layout, fields } = prepared;
    let mut block = new_block(dev.block_size().get() as usize)?;
    let volume = layout.total_sectors() as u64 * u64::from(layout.sector_size());
    let geometry = rawio::mkfs(dev, &mut block, &layout, &fields, options.time).await?;
    finish_format(dev, &mut block, volume).await?;
    Ok((geometry, volume))
}

/// Writes the last block if needed to grow the device, then flushes it.
pub(crate) async fn finish_format<D: BlockDevice>(
    dev: &mut D,
    block: &mut hadris_fat_raw::io::BlockBuf,
    volume: u64,
) -> FsResult<(), D::Error> {
    let size = dev.block_size().get() as u64;
    if dev.block_count().saturating_mul(size) < volume {
        let last = volume.div_ceil(size) * size - size;
        rawio::write_zeros(dev, block, last, size as usize).await?;
    }
    dev.flush().await
}

}

sync_only! {
    macro_rules! alloc_tree {
        ($($item:item)*) => { $(#[cfg(feature = "alloc")] $item)* };
    }
}
async_only! {
    macro_rules! alloc_tree {
        ($($item:item)*) => { $(#[cfg(all(feature = "alloc", target_has_atomic = "ptr"))] $item)* };
    }
}

alloc_tree! {
mod tree {
    use alloc::vec;
    use alloc::vec::Vec;

    use hadris_fs::{DateTime, FileType, Durability, MountOptions, PathError, Report, Tree};

    use super::super::FatFs;
    use super::super::fsapi::{ContentReader, FileSystem, copy_tree_with_default_time};
    use super::super::storage::BlockDevice;
    use super::{format_prepared, prepare};
    use crate::FatOptions;

    /// The seed a volume written from `tree` derives its serial from: the
    /// options' seed, or their time, mixed with the tree's fingerprint.
    pub(crate) fn tree_seed(time: DateTime, seed: Option<u64>, tree: &Tree) -> u64 {
        let base =
            seed.unwrap_or((time.unix_seconds() as u64) ^ (u64::from(time.nanoseconds()) << 32));
        base.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ tree.fingerprint()
    }

    pub(crate) fn check_contents(tree: &Tree) -> Result<(), PathError> {
        for (path, entry) in tree.leaf_paths() {
            if let Some(content) = entry.node().content() {
                ContentReader::check(content)
                    .map_err(|err| err.with_path(path.strip_prefix(b"/").unwrap_or(&path)))?;
            }
        }
        Ok(())
    }

    pub(crate) struct Capacity {
        pub(crate) cluster: u64,
        pub(crate) clusters: u64,
        pub(crate) root_slots: Option<u64>,
        pub(crate) root_entries: u64,
        pub(crate) subdir_entries: u64,
        pub(crate) max_dir_entries: u64,
        pub(crate) max_file: u64,
    }

    pub(crate) fn check_capacity(
        tree: &Tree,
        capacity: Capacity,
        slots: impl Fn(&str) -> Result<u32, hadris_fs::ErrorKind>,
    ) -> Result<(), PathError> {
        use alloc::collections::BTreeSet;
        use hadris_fs::ErrorKind;
        struct Frame<I> {
            children: I,
            entries: u64,
            path: Vec<u8>,
        }
        let no_space = || PathError::new(ErrorKind::NoSpace, "tree does not fit the volume");
        let mut stack = vec![Frame {
            children: tree.root().children(),
            entries: capacity.root_entries,
            path: Vec::new(),
        }];
        let mut copied = BTreeSet::new();
        let mut used = 0u64;
        while let Some(frame) = stack.last_mut() {
            let Some((name, entry)) = frame.children.next() else {
                let frame = stack.pop().unwrap();
                if let Some(limit) = capacity.root_slots.filter(|_| stack.is_empty()) {
                    if frame.entries > limit {
                        return Err(no_space());
                    }
                } else {
                    used = used
                        .checked_add((frame.entries * 32).div_ceil(capacity.cluster).max(1))
                        .ok_or_else(no_space)?;
                }
                if used > capacity.clusters {
                    return Err(no_space().with_path(&frame.path));
                }
                continue;
            };
            let kind = entry.node().file_type();
            if !matches!(kind, FileType::Dir | FileType::File)
                || (kind == FileType::File && entry.links() > 1 && !copied.insert(entry.id()))
            {
                continue;
            }
            let mut path = frame.path.clone();
            path.push(b'/');
            path.extend_from_slice(name.as_bytes());
            let text = name.to_str().map_err(|_| {
                PathError::new(ErrorKind::InvalidInput, "name is not UTF-8").with_path(&path)
            })?;
            frame.entries = frame
                .entries
                .checked_add(u64::from(slots(text).map_err(|kind| {
                    PathError::new(kind, "invalid target name").with_path(&path)
                })?))
                .ok_or_else(no_space)?;
            if frame.entries > capacity.max_dir_entries {
                return Err(no_space().with_path(&path));
            }
            if kind == FileType::Dir {
                stack.push(Frame {
                    children: entry.children(),
                    entries: capacity.subdir_entries,
                    path,
                });
            } else {
                let len = entry.node().content().map_or(0, |content| content.len());
                if len > capacity.max_file {
                    return Err(PathError::new(
                        ErrorKind::FileTooLarge,
                        "file exceeds target size limit",
                    )
                    .with_path(&path));
                }
                used = used
                    .checked_add(len.div_ceil(capacity.cluster))
                    .ok_or_else(no_space)?;
                if used > capacity.clusters {
                    return Err(no_space().with_path(&path));
                }
            }
        }
        Ok(())
    }

    io_transform! {

    pub(crate) async fn populate<F: FileSystem>(tree: &Tree, fs: F, time: DateTime) -> Result<(F, Report), PathError> {
        let root = fs.root();
        sync_only! {
            let mut fs = fs;
            let report = copy_tree_with_default_time(tree, &mut fs, root, Some(time)).await?;
        }
        async_only! {
            let volume = hadris_fs::async_::Volume::new(fs);
            let report = copy_tree_with_default_time(tree, &volume, root, Some(time)).await?;
            let fs = volume.into_inner().await.map_err(|_| PathError::new(hadris_fs::ErrorKind::Busy, "copy volume is still shared"))?;
        }
        Ok((fs, report))
    }

    /// Formats `out` as [`format`](super::format) does and copies `tree`
    /// into the new volume with `copy_tree`, then unmounts it.
    ///
    /// Nodes without times get the options' time, so the same tree and
    /// options give the same bytes. The serial derives from the tree's
    /// paths, sizes and times together with the seed, or the time without
    /// one, unless [`FatOptions::with_serial`] sets it. A growable device
    /// such as `Vec<u8>` needs [`FatOptions::with_size`], since it starts empty. Every file's
    /// content is checked to be readable in this mode before anything is
    /// written. The report has the volume's size and the warnings of
    /// `copy_tree`: symlinks, special files and extra hard-link names are
    /// skipped, and fields FAT does not store are dropped. Fails as
    /// `format` and `copy_tree` do, with the tree path of the node that
    /// failed. Dense ASCII 8.3 directories use a bounded insertion set with
    /// at most 2048 short names (22 KiB of name storage); other layouts use
    /// normal directory planning.
    ///
    /// Advertised file lengths and directory storage are checked against the
    /// prepared layout before formatting. A known oversized tree fails with
    /// `NoSpace` without changing the destination. Content is not opened during
    /// this check; changed sources or later I/O failures can still leave a
    /// partially formatted or copied volume.
    ///
    /// The copy uses [`Durability::Buffered`], so the number of device flushes
    /// does not grow with the tree. If the machine crashes during the copy, the
    /// output can be corrupt, not just incomplete: write it again.
    ///
    /// # Errors
    ///
    /// Returns option, name, content-mode or advertised-capacity errors before formatting.
    /// Later formatting, source-read, copy or unmount failures carry the failing tree path
    /// when available and may leave a partial volume.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat", level = "trace", skip_all))]
    ///
    /// The async mode requires pointer-sized atomics for cancellation cleanup.
    pub async fn write<D: BlockDevice>(mut out: D, tree: &Tree, options: &FatOptions) -> Result<Report, PathError> {
        let options = options.with_seed(tree_seed(options.time, options.seed, tree));
        check_contents(tree)?;
        let prepared = prepare(&out, &options)?;
        let layout = &prepared.layout;
        check_capacity(tree, Capacity {
            cluster: u64::from(layout.cluster_size()), clusters: u64::from(layout.clusters()),
            root_slots: (layout.kind() != crate::FatKind::Fat32).then_some(u64::from(layout.root_entries())),
            root_entries: u64::from(options.label.is_some()), subdir_entries: 2,
            max_dir_entries: u64::from(hadris_fat_raw::MAX_DIR_ENTRIES), max_file: u64::from(u32::MAX),
        }, |name| crate::names::NewName::new(name, MountOptions::new().code_page(), hadris_fat_raw::fold_unicode).map(|name| name.slots()))?;
        let (_, volume) = format_prepared(&mut out, &options, prepared).await?;
        let fs = FatFs::mount(out, MountOptions::new().with_durability(Durability::Buffered)).await?;
        let (fs, mut report) = populate(tree, fs, options.time).await?;
        fs.unmount().await?;
        report.set_size(volume);
        Ok(report)
    }

    }
}

}

alloc_tree! { pub use tree::write; }
alloc_tree! { pub(crate) use tree::{Capacity, check_capacity, check_contents, populate, tree_seed}; }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_alignment_never_refuses_a_size_or_changes_the_variant() {
        let kinds = [
            None,
            Some(FatKind::Fat12),
            Some(FatKind::Fat16),
            Some(FatKind::Fat32),
        ];
        // Every size up to 40 MiB in 7 KiB steps, then around the size where
        // the automatic choice moves to FAT32, and up to 64 GiB.
        let sizes = (32..40 << 10)
            .step_by(7)
            .chain((511 << 10..513 << 10).step_by(1))
            .chain((1..64).map(|gib| gib << 20));
        let mut unaligned = 0;
        for kib in sizes {
            for kind in kinds {
                for offset in [0, 63 * 512] {
                    let mut request = Request::new(512, kib * 2);
                    if let Some(kind) = kind {
                        request = request.with_kind(kind);
                    }
                    let options = FatOptions::new();
                    let Ok(natural) = layout::plan(&request) else {
                        continue;
                    };
                    let chosen = plan(request, 512, 512, offset, &options).unwrap();
                    assert_eq!(chosen.kind(), natural.kind(), "{kib} KiB {kind:?}");
                    if natural.kind() == FatKind::Fat12 {
                        assert_eq!(chosen, natural, "{kib} KiB");
                    } else if (offset + chosen.data_start()) % 4096 != 0 {
                        assert_eq!(chosen, natural, "{kib} KiB {kind:?}");
                        unaligned += 1;
                    }
                }
            }
        }
        assert!(unaligned < 20, "{unaligned} sizes stayed unaligned");
    }
}
