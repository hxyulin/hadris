use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::convert::Infallible;
use core::ops::Range;

use hadris_fs::{
    Content, DeviceNumber, DirCursor, ErrorKind, Extent, FileType, Location, Metadata, MountError,
    MountOptions, Node, NodeId, PathError, Report, SetAttr, Tree, Warning, WarningKind,
};
use hadris_part::raw::{RawMbr, RawMbrEntry};
use hadris_part::{Disk, Gpt, GptEntry, Hybrid, HybridMbr, MbrType, PartitionKind, PartitionTable};
use hadris_storage::BlockSize;

use super::FileSystem;
use super::image::IsoFs;
use super::storage::BlockDevice;
use super::write::{check_block_size, check_contents, check_output, emit};
use crate::boot::{BootCatalog, Emulation, Platform};
use crate::error::{Detail, Error};
use crate::namespace::Namespace;
use crate::options::{BootInfo, IsoLevel, IsoOptions, SessionMode};
use crate::plan::{self, Base, InfoTable, Region};
use crate::volume_info::IsoId;
use hadris_iso_raw::{self as raw, SECTOR_SIZE};

const SECTOR: u64 = SECTOR_SIZE as u64;
/// The system area, the backup GPT region after the data, and the first
/// sectors of partitions that kept their size.
type Tables512 = (Vec<u8>, Option<Vec<u8>>, Vec<u64>);
/// The deepest directory a session reads, as `hadris_fs` tree walks allow.
const MAX_DEPTH: usize = 1024;
/// The longest symlink target `Session::open` allocates and reads.
const MAX_SYMLINK_LEN: usize = 64 * 1024;

fn text<const N: usize>(field: &raw::IsoStr<N>) -> Option<String> {
    let bytes = field.trimmed();
    (!bytes.is_empty()).then(|| String::from_utf8_lossy(bytes).into_owned())
}

/// The attributes a tree node keeps of `meta`. Permissions are kept only
/// when Rock Ridge stored them.
fn set_attr(meta: &Metadata, rock_ridge: bool) -> SetAttr {
    let mut attrs = SetAttr::new();
    if let Some(time) = meta.created() {
        attrs = attrs.with_created(time);
    }
    if let Some(time) = meta.modified() {
        attrs = attrs.with_modified(time);
    }
    if let Some(time) = meta.accessed() {
        attrs = attrs.with_accessed(time);
    }
    if rock_ridge {
        attrs = attrs.with_permissions(meta.permissions());
    }
    if let Some(owner) = meta.owner() {
        attrs = attrs.with_owner(owner);
    }
    attrs
}

/// The first byte and the total length of the file at `path` in `report`.
fn trim_slashes(path: &[u8]) -> &[u8] {
    let start = path.iter().position(|&b| b != b'/').unwrap_or(path.len());
    &path[start..]
}

fn span(report: &Report, path: &[u8]) -> Option<Extent> {
    let extents = report.extents(path)?;
    let first = extents.first()?;
    Some(Extent::new(
        first.offset(),
        extents.iter().map(Extent::len).sum(),
    ))
}

fn region_bytes(plan: &plan::Plan, at: u64) -> Option<&[u8]> {
    plan.regions.iter().find_map(|region| match region {
        Region::Bytes { block, data } if *block == at => Some(data.as_slice()),
        _ => None,
    })
}

/// The byte range a session write puts inside the old image: the system
/// area when `system` is set, and the descriptor set at block 16, which an
/// appended session copies from `descriptors`.
fn fixed_blocks(plan: &plan::Plan, descriptors: u64, system: bool) -> Range<u64> {
    let start = u64::from(raw::DESCRIPTOR_START) * SECTOR;
    let len = region_bytes(plan, descriptors).map_or(0, |bytes| bytes.len() as u64);
    (if system { 0 } else { start })..(start + len.div_ceil(SECTOR) * SECTOR)
}

fn covers(fixed: &Range<u64>, offset: u64, len: u64) -> bool {
    len > 0 && offset < fixed.end && fixed.start < offset.saturating_add(len)
}

/// A tree error while reading an image: the image holds what no tree can.
fn tree_error<E>(_: PathError) -> Error<E> {
    Error::new(
        ErrorKind::Corrupt,
        "the image's directories do not form a tree",
    )
}

/// An entry of a kept boot catalog whose boot image is a file of the tree.
#[derive(Debug, Clone)]
struct BootImage {
    /// The entry's byte offset in the catalog.
    at: usize,
    path: Vec<u8>,
    /// The image's length when the catalog was last written.
    len: u64,
    /// The boot information table the image holds.
    table: BootInfo,
}

io_transform! {

/// An existing image read into a [`Tree`] to be written back.
///
/// Every file of the image becomes a tree entry whose content is its
/// extents on the device ([`Content::stored`]), with Rock Ridge names,
/// modes, owners, times, symlinks, device nodes, FIFOs, sockets and hard
/// links when the image has them, Joliet or enhanced names otherwise. Change the tree, then
/// [`write`](Self::write) it back: unchanged files keep their extents, new
/// content goes after the old data. Use [`export`](Self::export) to stream
/// the edited tree to a separate image instead.
///
/// ```rust,no_run
/// # #[cfg(all(feature = "sync", feature = "std"))]
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use hadris_iso::{SessionMode, sync::Session};
/// use hadris_fs::{Content, Node};
/// # let dev = hadris_storage::MemDevice::new(vec![0; 1024 * 1024], hadris_storage::BlockSize::new(2048).unwrap());
/// let mut session = Session::open(dev)?;
/// session.tree_mut().insert("new.txt", Node::file(Content::bytes("hi")))?;
/// session.tree_mut().remove("old.txt")?;
/// let options = session.options();
/// let report = session.write(&options, SessionMode::Append)?;
/// # Ok(())
/// # }
/// # #[cfg(not(all(feature = "sync", feature = "std")))]
/// # fn main() {}
/// ```
#[derive(Debug)]
pub struct Session<D> {
    dev: D,
    tree: Tree,
    volume_blocks: u64,
    catalog: Option<u32>,
    /// The entries of the kept catalog whose boot images are files of the
    /// tree.
    boot: Vec<BootImage>,
    options: IsoOptions,
}

impl<D: BlockDevice> Session<D> {
    /// Reads the image on `dev` into a tree.
    ///
    /// Reads the newest descriptor set, at logical sector 16, and walks the
    /// most capable tree.
    ///
    /// # Errors
    ///
    /// Returns the device in [`MountError`] on failure. Fails like
    /// [`IsoFs::mount`], and with
    /// [`ErrorKind::Unsupported`] for logical blocks other than 2048 bytes.
    /// A directory listed twice, as in a cycle, fails with
    /// [`ErrorKind::Corrupt`], and one more than 1024 levels deep or a symlink
    /// target longer than 64 KiB fails with [`ErrorKind::LimitExceeded`], all
    /// with [`Detail::DirectoryRecord`].
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::iso", level = "trace", skip_all))]
    pub async fn open(dev: D) -> Result<Self, MountError<D, D::Error>> {
        let mut iso = IsoFs::mount(dev, MountOptions::new().read_only()).await?;
        if iso.info().block_size() != SECTOR_SIZE as u32 {
            let err: Error<D::Error> = ErrorKind::Unsupported.into();
            return Err(MountError::new(err, iso.into_inner()));
        }
        match read_session(&mut iso).await {
            Ok((tree, options)) => {
                let volume_blocks = u64::from(iso.info().volume_space_size());
                let catalog = iso.catalog_block();
                let mut session = Self {
                    dev: iso.into_inner(),
                    tree,
                    volume_blocks,
                    catalog,
                    boot: Vec::new(),
                    options,
                };
                match session.map_boot_images().await {
                    Ok(()) => Ok(session),
                    Err(err) => Err(MountError::new(err, session.dev)),
                }
            }
            Err(err) => Err(MountError::new(err, iso.into_inner())),
        }
    }

    /// The editable tree, with existing file data represented as stored extents.
    /// Use [`export`](Self::export) to write it to another device.
    pub fn tree(&self) -> &Tree {
        &self.tree
    }

    /// The tree, for changes.
    pub fn tree_mut(&mut self) -> &mut Tree {
        &mut self.tree
    }

    /// Options that write the tree back as the image has it: its volume
    /// identifiers, Joliet level, Rock Ridge and enhanced tree, at Level 3.
    /// El Torito is left out: without it in the options, the image's boot
    /// catalog is kept, and its entries follow their boot images (see
    /// [`write`](Self::write)).
    pub fn options(&self) -> IsoOptions {
        self.options.clone()
    }

    /// The number of blocks the image's volume descriptors declare.
    pub fn volume_blocks(&self) -> u64 {
        self.volume_blocks
    }

    /// Writes the edited tree as a fresh image on a separate device.
    ///
    /// Stored file extents are streamed from this session's device using a
    /// bounded buffer; new content is read normally. The session and its
    /// stored extents remain usable for subsequent exports or writes.
    /// `out` must not alias the source device, including through another
    /// handle to the same backing file.
    ///
    /// `opts` specifies the new image, including boot and partition tables.
    /// Existing boot catalogs and partition tables are not preserved
    /// automatically. [`options`](Self::options) preserves volume identifiers
    /// and namespaces but omits boot configuration.
    ///
    /// # Errors
    ///
    /// Returns planning, output-capacity, and content-mode errors before
    /// writing. Source-read, output-write, and flush failures can leave a
    /// partial output image. File read errors carry [`PathError::path`].
    /// An owned `out` is dropped on return; pass `&mut output` to retain it.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::iso", level = "trace", skip_all))]
    pub async fn export<O: BlockDevice>(&mut self, mut out: O, opts: &IsoOptions) -> Result<Report, PathError> {
        check_block_size(&out)?;
        let mut contents = plan::measure(&self.tree, true)?;
        for content in contents.values_mut() {
            content.stored = None;
        }
        let plan = plan::lay_out(&self.tree, opts, &contents, Base::image())?;
        check_output(&out, &plan)?;
        let source_len = self.dev.block_count().saturating_mul(u64::from(self.dev.block_size().get()));
        check_contents(&self.tree, &plan, Some(source_len))?;
        super::write::emit_from(&mut out, &self.tree, &plan, Some(&mut self.dev)).await?;
        Ok(plan.report)
    }

    /// Exports a new session to byte zero of a separate device.
    ///
    /// `start_lba` is the session's absolute address in 2048-byte sectors
    /// on the medium. Existing file extents remain references to the source
    /// image. Descriptors and new extents use absolute disc addresses.
    /// [`Report::size`] is the size of the session payload, while the file
    /// extents in the report use absolute disc byte offsets.
    ///
    /// The source and edited tree remain available for another export.
    /// `out` must not alias the source. Set El Torito options explicitly
    /// to write a new boot catalog.
    ///
    /// # Errors
    ///
    /// Rejects a start LBA that overlaps the previous volume or its
    /// partitions, and rejects hybrid partition options. Layout, capacity
    /// and content errors are returned before writing. An I/O or content
    /// read failure during emission can leave a partial session.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::iso", level = "trace", skip_all))]
    pub async fn export_session<O: BlockDevice>(
        &mut self, mut out: O, opts: &IsoOptions, start_lba: u64,
    ) -> Result<Report, PathError> {
        check_block_size(&out)?;
        if opts.hybrid().is_some() {
            return Err(Detail::HybridBoot.invalid::<Infallible>().into());
        }
        let old = self.volume_blocks;
        let tables = self.partition_tables(old, false).await?;
        let floor = tables.as_ref().map_or(old, |tables| old.max(tables.floor).max(tables.backup_end.div_ceil(4)));
        if start_lba < floor {
            return Err(Detail::Session.invalid::<Infallible>().into());
        }
        let descriptors = start_lba.checked_add(u64::from(raw::DESCRIPTOR_START))
            .filter(|&block| block <= u64::from(u32::MAX))
            .ok_or_else(|| Detail::ImageTooLarge.invalid::<Infallible>())?;
        let mut contents = plan::measure(&self.tree, true)?;
        if let Some(boot) = opts.el_torito() {
            for entry in boot.entries() {
                if entry.boot_info() == BootInfo::None { continue; }
                if let Some(file) = entry.image().and_then(|path| self.tree.entry(path)) {
                    if let Some(content) = contents.get_mut(&file.id()) {
                        content.stored = None;
                    }
                }
            }
        }
        let source_len = self.dev.block_count().saturating_mul(u64::from(self.dev.block_size().get()));
        let old_end = source_len.min(start_lba * SECTOR);
        for (path, entry) in self.tree.leaf_paths() {
            if let Some(extents) = contents.get(&entry.id()).and_then(|info| info.stored.as_deref()) {
                for extent in extents.iter().filter(|extent| !extent.is_empty()) {
                    if extent.offset() % SECTOR != 0 {
                        return Err(PathError::from(Detail::StoredContent.invalid::<Infallible>()).with_path(path));
                    }
                    if extent.offset().checked_add(extent.len()).is_none_or(|end| end > old_end) {
                        return Err(PathError::from(Detail::OutsideImage.corrupt::<Infallible>()).with_path(path));
                    }
                }
            }
        }
        let mut plan = plan::lay_out(&self.tree, opts, &contents, Base {
            descriptors,
            first_block: start_lba,
            fill_gaps: true,
            system_area: false,
            keep_catalog: None,
            gpt_backup: false,
        })?;
        plan.output_start = start_lba;
        plan.report.set_size((plan.total_blocks - start_lba) * SECTOR);
        check_output(&out, &plan)?;
        check_contents(&self.tree, &plan, Some(source_len))?;
        super::write::emit_from(&mut out, &self.tree, &plan, Some(&mut self.dev)).await?;
        Ok(plan.report)
    }

    /// Writes the tree back as `mode` says and returns the [`Report`].
    ///
    /// Without El Torito in `opts`, the image's boot catalog is kept, and
    /// its entries follow the tree paths of their boot images: an entry
    /// whose image was replaced points at the new content, in place in the
    /// old catalog, and one whose image was removed fails with
    /// [`ErrorKind::InvalidInput`] and [`Detail::BootImage`]. A replaced
    /// no-emulation image that the entry loaded whole is loaded whole again:
    /// its load size follows the new length. One that the entry loaded only
    /// in part keeps the load size, cut to the new length. A replaced image
    /// whose old image held a boot information table (`-boot-info-table`)
    /// gets one too, with the 40 reserved bytes when the old table had them
    /// zeroed; an image shorter than 64 bytes then fails with
    /// [`Detail::BootInfoTable`]. With El Torito in `opts`, a new catalog is
    /// written and kept by subsequent writes without El Torito in `opts`.
    ///
    /// New data goes after the old volume, its partitions and any extended
    /// MBR container appended after the ISO data. The system area is
    /// written only by [`SessionMode::Rewrite`]: with hybrid boot in `opts`,
    /// new partition tables replace the old ones; without, the old tables
    /// are kept and their partitions that ended with the old volume grow
    /// with it, unless that would overlap another partition.
    /// If the default BIOS boot image moves, the retained MBR bootstrap's
    /// boot image address is updated when it matches the isohybrid or GRUB2
    /// convention. If the address cannot be updated, the rewrite fails with
    /// [`Detail::HybridBoot`] before writing.
    /// [`SessionMode::Append`] never writes the system area; it warns when
    /// `opts` has hybrid boot or the image has partition tables, which
    /// then still describe the previous session.
    ///
    /// Both modes write the descriptor set at block 16. Files there, or in
    /// a system area that is written, are copied after the old data first;
    /// a kept boot catalog there fails with [`ErrorKind::NoSpace`] and
    /// [`Detail::Session`] before anything is written.
    ///
    /// Afterwards the tree's new files point at their new extents, so the
    /// session can be written again.
    ///
    /// # Errors
    ///
    /// Returns planning, content, boot-catalog, partition-table, or device
    /// errors. Preflight errors leave the image unchanged; an I/O failure
    /// after writing starts can leave an incomplete session without rollback.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::iso", level = "trace", skip_all))]
    pub async fn write(&mut self, opts: &IsoOptions, mode: SessionMode) -> Result<Report, PathError> {
        check_block_size(&self.dev)?;
        let source_len = self.dev.block_count().saturating_mul(u64::from(self.dev.block_size().get()));
        let mut contents = plan::measure(&self.tree, true)?;
        let mut moved = false;
        if let Some(boot) = opts.el_torito() {
            for entry in boot.entries() {
                if entry.boot_info() == BootInfo::None { continue; }
                if let Some(file) = entry.image().and_then(|path| self.tree.entry(path)) {
                    if let Some(content) = contents.get_mut(&file.id()) {
                        if content.stored.take().is_some() {
                            moved = true;
                        }
                    }
                }
            }
        }
        for (path, entry) in self.tree.leaf_paths() {
            if let Some(extents) = contents.get(&entry.id()).and_then(|info| info.stored.as_deref()) {
                for extent in extents.iter().filter(|extent| !extent.is_empty()) {
                    if extent.offset() % SECTOR != 0 {
                        return Err(PathError::from(Detail::StoredContent.invalid::<Infallible>()).with_path(path));
                    }
                    if extent.offset().checked_add(extent.len()).is_none_or(|end| end > source_len) {
                        return Err(PathError::from(Detail::OutsideImage.corrupt::<Infallible>()).with_path(path));
                    }
                }
            }
        }
        let old = self.volume_blocks;
        let append = mode == SessionMode::Append;
        let keep_tables = mode == SessionMode::Rewrite && opts.hybrid().is_none();
        let existing = self.partition_tables(old, keep_tables).await?;
        let has_tables = existing.is_some();
        let mut floor = existing.as_ref().map_or(old, |tables| tables.floor.max(old));
        if append {
            floor = floor.max(existing.as_ref().map_or(0, |tables| tables.backup_end.div_ceil(4)));
        }
        let tables = if keep_tables { existing } else { None };
        let keep_catalog = match opts.el_torito() {
            Some(_) => None,
            None => self.catalog,
        };
        if keep_catalog.is_some() {
            self.check_boot_images()?;
        }
        let descriptors = u64::from(raw::DESCRIPTOR_START) + if append { floor } else { 0 };
        let base = Base {
            descriptors,
            first_block: floor,
            fill_gaps: false,
            system_area: !append && opts.hybrid().is_some(),
            keep_catalog,
            gpt_backup: tables.as_ref().is_some_and(|tables| tables.gpt),
        };
        let rewrites_system = base.system_area || tables.is_some();
        let mut plan = plan::lay_out(&self.tree, opts, &contents, base.clone())?;
        let fixed = fixed_blocks(&plan, descriptors, rewrites_system);
        if keep_catalog.is_some_and(|block| covers(&fixed, u64::from(block) * SECTOR, SECTOR)) {
            return Err(Detail::Session.error::<Infallible>(ErrorKind::NoSpace).into());
        }
        let mut relocated = false;
        for info in contents.values_mut() {
            if info.stored.as_ref().is_some_and(|extents| extents.iter().any(|extent| covers(&fixed, extent.offset(), extent.len()))) {
                info.stored = None;
                relocated = true;
                moved = true;
            }
        }
        if relocated {
            plan = plan::lay_out(&self.tree, opts, &contents, base)?;
        }
        check_output(&self.dev, &plan)?;
        check_contents(&self.tree, &plan, Some(source_len))?;
        if append {
            if let Some(bytes) = region_bytes(&plan, descriptors) {
                plan.regions.push(Region::Bytes {
                    block: u64::from(raw::DESCRIPTOR_START),
                    data: bytes.to_vec(),
                });
            }
            if opts.hybrid().is_some() {
                plan.report.push_warning(Warning::new(
                    WarningKind::Boot,
                    "an appended session does not write the system area; the hybrid boot options were not applied",
                ));
            }
            if has_tables {
                plan.report.push_warning(Warning::new(
                    WarningKind::Boot,
                    "the partition tables still describe the previous session",
                ));
            }
        }
        let mut patched_catalog_range = None;
        if let Some(block) = keep_catalog {
            self.add_info_tables(&mut plan.regions)?;
            if let Some(region) = self.patched_catalog(block, &plan.report).await? {
                let start = region.block() * SECTOR;
                patched_catalog_range = Some(start..start + region.blocks() * SECTOR);
                plan.regions.push(region);
            }
        }
        if let Some(tables) = tables {
            let (system, tail, kept) = self.updated_tables(tables, &plan, &fixed).await?;
            plan.regions.push(Region::Bytes { block: 0, data: system });
            if let Some(tail) = tail {
                plan.regions.push(Region::Bytes {
                    block: plan.end_blocks,
                    data: tail,
                });
            }
            if !kept.is_empty() {
                plan.report.push_warning(
                    Warning::new(
                        WarningKind::Boot,
                        "a partition that ended with the volume keeps its size: growing it over the new data would overlap another partition",
                    )
                    .with_count(kept.len() as u64),
                );
            }
        }
        plan.regions.sort_by_key(Region::block);
        for (path, entry) in self.tree.leaf_paths() {
            if let Some(extents) = contents.get(&entry.id()).and_then(|info| info.stored.as_deref()) {
                for extent in extents.iter().filter(|extent| !extent.is_empty()) {
                    for region in &plan.regions {
                        let start = region.block() * SECTOR;
                        let range = start..start + region.blocks() * SECTOR;
                        if patched_catalog_range.as_ref() == Some(&range) {
                            continue;
                        }
                        if covers(&range, extent.offset(), extent.len()) {
                            return Err(PathError::from(Detail::Session.invalid::<Infallible>()).with_path(path));
                        }
                    }
                }
            }
        }
        if moved {
            let (early, rest): (Vec<_>, Vec<_>) = core::mem::take(&mut plan.regions).into_iter().partition(|region| match region {
                Region::File { path, .. } => self.tree.get(path).and_then(Node::content).is_some_and(|content| content.stored_extents().is_some()),
                _ => false,
            });
            for region in &early {
                let Region::File { path, .. } = region else { continue };
                let Some(extents) = self.tree.get(path).and_then(Node::content).and_then(Content::stored_extents) else {
                    continue;
                };
                for extent in extents.iter().filter(|extent| !extent.is_empty()) {
                    for target in &early {
                        let start = target.block() * SECTOR;
                        let range = start..start + target.blocks() * SECTOR;
                        if covers(&range, extent.offset(), extent.len()) {
                            return Err(PathError::from(Detail::Session.invalid::<Infallible>()).with_path(path));
                        }
                    }
                }
            }
            plan.regions = early;
            emit(&mut self.dev, &self.tree, &plan).await?;
            plan.regions = rest;
        }
        emit(&mut self.dev, &self.tree, &plan).await?;
        self.volume_blocks = plan.total_blocks;
        self.store_new_files(&plan.report, &contents)?;
        self.catalog = plan.catalog;
        self.map_boot_images().await?;
        Ok(plan.report)
    }

    /// Returns the device.
    pub fn into_inner(self) -> D {
        self.dev
    }

    /// Points the files written as new content at their extents, keeping
    /// every name of a hard link on one node.
    fn store_new_files(&mut self, report: &Report, contents: &BTreeMap<usize, plan::ContentInfo>) -> Result<(), PathError> {
        let mut groups: BTreeMap<usize, Vec<Vec<u8>>> = BTreeMap::new();
        for (path, entry) in self.tree.leaf_paths() {
            if contents.get(&entry.id()).is_some_and(|info| info.stored.is_none() && info.len > 0) {
                groups.entry(entry.id()).or_default().push(path);
            }
        }
        for names in groups.into_values() {
            let Some(first) = names.first() else { continue };
            let (Some(extents), Some(node)) = (report.extents(first), self.tree.get(first)) else {
                continue;
            };
            let node = Node::file(Content::stored(extents.to_vec())?).with_attrs(*node.attrs());
            if self.tree.replace(first, node).is_err() {
                continue;
            }
            for name in &names[1..] {
                if self.tree.remove(name).is_ok() {
                    let _ = self.tree.link(first, name);
                }
            }
        }
        Ok(())
    }

    /// Records, for each entry of the kept boot catalog, the tree path of
    /// its boot image: the file whose first extent it loads.
    async fn map_boot_images(&mut self) -> Result<(), Error<D::Error>> {
        self.boot.clear();
        let Some(block) = self.catalog else {
            return Ok(());
        };
        let bytes = self.read_catalog(block).await?;
        let mut entries = BootCatalog::new(block, &bytes).entries();
        let mut firsts = BTreeMap::new();
        for (path, entry) in self.tree.leaf_paths() {
            let Some(content) = entry.node().content() else { continue };
            if let Some(first) = content.stored_extents().and_then(|extents| extents.first()) {
                firsts.entry(first.offset()).or_insert((path, content.len()));
            }
        }
        let len = self.dev.block_count().saturating_mul(u64::from(self.dev.block_size().get()));
        while let Some((at, entry)) = entries.next_with_offset() {
            let rba = entry.load_block();
            let offset = u64::from(rba) * SECTOR;
            let Some((path, image_len)) = firsts.get(&offset) else {
                continue;
            };
            let mut head = [0u8; 64];
            let mut table = if *image_len >= 64 && super::image::read_bytes(&mut self.dev, len, offset, &mut head).await.is_ok() {
                info_table_of(&head, rba, *image_len)
            } else {
                BootInfo::None
            };
            let mut grub2 = [0u8; 8];
            if table == BootInfo::Table
                && *image_len >= BootInfo::Grub2.min_len()
                && super::image::read_bytes(&mut self.dev, len, offset + super::write::GRUB2_BOOT_INFO, &mut grub2).await.is_ok()
                && u64::from_le_bytes(grub2) == u64::from(rba) * 4 + 5
            {
                table = BootInfo::Grub2;
            }
            self.boot.push(BootImage {
                at,
                path: path.clone(),
                len: *image_len,
                table,
            });
        }
        Ok(())
    }

    /// Gives the replaced boot images that held a boot information table a
    /// new one.
    fn add_info_tables(&self, regions: &mut [Region]) -> Result<(), PathError> {
        for boot in &self.boot {
            if boot.table == BootInfo::None {
                continue;
            }
            let want = trim_slashes(&boot.path);
            for region in regions.iter_mut() {
                let Region::File { block, path, len, info } = region else {
                    continue;
                };
                if trim_slashes(path) != want {
                    continue;
                }
                *info = Some(InfoTable::new(boot.table, *block, *len).map_err(|detail| {
                    PathError::from(detail.invalid::<Infallible>()).with_path(&boot.path)
                })?);
            }
        }
        Ok(())
    }

    /// Fails when a boot image the kept catalog loads is gone from the tree.
    fn check_boot_images(&self) -> Result<(), PathError> {
        for boot in &self.boot {
            match self.tree.get(&boot.path).and_then(Node::content) {
                Some(content) if !content.is_empty() => {}
                _ => return Err(PathError::from(Detail::BootImage.invalid::<Infallible>()).with_path(&boot.path)),
            }
        }
        Ok(())
    }

    /// The sectors of the catalog at `block` that hold its entries.
    async fn read_catalog(&mut self, block: u32) -> Result<Vec<u8>, Error<D::Error>> {
        let len = self.dev.block_count().saturating_mul(u64::from(self.dev.block_size().get()));
        let offset = u64::from(block) * SECTOR;
        use crate::boot::CatalogParser;

        let mut parser = CatalogParser::new();
        let mut bytes = Vec::new();
        while !parser.is_done() {
            let start = bytes.len();
            bytes.resize(start + SECTOR_SIZE, 0);
            let sector = &mut bytes[start..];
            super::image::read_bytes(&mut self.dev, len, offset + start as u64, sector).await?;
            parser.consume(sector).map_err(|()| Detail::BootCatalog.corrupt())?;
        }
        Ok(bytes)
    }

    /// The kept catalog at `block` with each entry pointing at where its
    /// boot image is now, or `None` when none moved.
    async fn patched_catalog(&mut self, block: u32, report: &Report) -> Result<Option<Region>, Error<D::Error>> {
        if self.boot.is_empty() {
            return Ok(None);
        }
        let mut bytes = self.read_catalog(block).await?;
        let mut changed = false;
        for boot in &self.boot {
            let at = boot.at;
            let extent = span(report, &boot.path).ok_or(Detail::BootImage.invalid())?;
            let rba = u32::try_from(extent.offset() / SECTOR).map_err(|_| Detail::ImageTooLarge.invalid())?;
            if bytes[at + 8..at + 12] == rba.to_le_bytes() {
                continue;
            }
            bytes[at + 8..at + 12].copy_from_slice(&rba.to_le_bytes());
            if bytes[at + 1] & 0x0F == Emulation::NoEmulation.media_type() {
                let old = u16::from_le_bytes([bytes[at + 6], bytes[at + 7]]);
                let sectors = |len: u64| u16::try_from(len.div_ceil(512)).unwrap_or(u16::MAX);
                let load = if old >= sectors(boot.len) {
                    sectors(extent.len())
                } else {
                    old.min(sectors(extent.len()))
                };
                bytes[at + 6..at + 8].copy_from_slice(&load.to_le_bytes());
            }
            changed = true;
        }
        if !changed {
            return Ok(None);
        }
        let used = self.boot.iter().map(|boot| boot.at + 32).max().unwrap_or(0);
        bytes.truncate(used.div_ceil(SECTOR_SIZE) * SECTOR_SIZE);
        Ok(Some(Region::Bytes {
            block: u64::from(block),
            data: bytes,
        }))
    }

    /// The partition table of the image, when it has one.
    async fn partition_tables(&mut self, old: u64, keep_tables: bool) -> Result<Option<Tables>, Error<D::Error>> {
        let len = self.dev.block_count().saturating_mul(u64::from(self.dev.block_size().get()));
        if keep_tables {
            let mut bytes = [0; 512];
            super::image::read_bytes(&mut self.dev, len, 0, &mut bytes).await?;
            let mbr: RawMbr = bytemuck::pod_read_unaligned(&bytes);
            if mbr.has_signature()
                && !mbr.entries.iter().any(|entry| MbrType::new(entry.kind).is_protective())
                && let Some(slot) = mbr.entries.iter().position(|entry| {
                    MbrType::new(entry.kind).is_extended()
                        && u64::from(entry.start_lba()) + u64::from(entry.sector_count()) > len / 512
                })
            {
                let offset = core::mem::offset_of!(RawMbr, entries) + slot * size_of::<RawMbrEntry>();
                return Err(Error::new(ErrorKind::InvalidInput, "extended MBR partition ends past the device")
                    .with_detail(Detail::HybridBoot.code())
                    .with_location(Location::Byte(offset as u64)));
            }
        }
        let Ok(disk) = super::part::read_512(&mut self.dev, len).await else {
            return Ok(None);
        };
        let mut floor = disk
            .partitions()
            .map(|partition| partition.end().div_ceil(4))
            .max()
            .unwrap_or(0);
        let gpt = !matches!(disk.table(), PartitionTable::Mbr(_));
        let (iso_end, backup_end) = match disk.table() {
            PartitionTable::Mbr(mbr) => {
                if let Some(extended) = mbr.extended()
                    && extended.start() >= old * 4
                    && extended.end() <= disk.block_count()
                {
                    floor = floor.max(extended.end().div_ceil(4));
                }
                (old * 4, 0)
            }
            PartitionTable::Gpt(gpt) => (backup_array(gpt).min(old * 4), gpt.backup_lba() + 1),
            PartitionTable::Hybrid(hybrid) => (
                backup_array(hybrid.gpt()).min(old * 4),
                hybrid.gpt().backup_lba() + 1,
            ),
            _ => (old * 4, 0),
        };
        Ok(Some(Tables { disk, floor, gpt, iso_end, backup_end }))
    }

    async fn updated_bootstrap(
        &mut self,
        mut bootstrap: [u8; 446],
        plan: &plan::Plan,
    ) -> Result<[u8; 446], Error<D::Error>> {
        let Some(catalog) = self.catalog.filter(|_| bootstrap[..440].iter().any(|&byte| byte != 0)) else {
            return Ok(bootstrap);
        };
        let Some(old) = default_bios_image(&self.read_catalog(catalog).await?) else {
            return Ok(bootstrap);
        };
        let new = plan.catalog.and_then(|block| {
            region_bytes(plan, u64::from(block)).map_or(Some(old), default_bios_image)
        });
        if new == Some(old) {
            return Ok(bootstrap);
        }
        let error = || {
            Error::new(ErrorKind::InvalidInput, "cannot update the boot image address in the retained MBR bootstrap")
                .with_detail(Detail::HybridBoot.code())
        };
        let address = u64::from_le_bytes(bootstrap[432..440].try_into().unwrap());
        let old_sector = u64::from(old) * 4;
        let bias = address
            .checked_sub(old_sector)
            .filter(|bias| matches!(bias, 0 | 4))
            .ok_or_else(error)?;
        let new_sector = u64::from(new.ok_or_else(error)?) * 4 + bias;
        bootstrap[432..440].copy_from_slice(&new_sector.to_le_bytes());
        Ok(bootstrap)
    }

    /// The system area with the tables moved to the new size, the backup
    /// GPT region after the data, and the first sectors of partitions that
    /// ended with the old volume but cannot grow with it.
    async fn updated_tables(
        &mut self,
        tables: Tables,
        plan: &plan::Plan,
        fixed: &Range<u64>,
    ) -> Result<Tables512, Error<D::Error>> {
        let bad = |_| Detail::HybridBoot.invalid();
        let end = plan.end_blocks;
        let total = plan.total_blocks;
        let new_iso_end = end * 4;
        let spans: Vec<(u64, u64)> = tables
            .disk
            .partitions()
            .map(|partition| (partition.start(), partition.end()))
            .collect();
        let ends_with_volume = |start: u64, len: u64| {
            let last = start + len;
            last <= tables.iso_end && last + 4 >= tables.iso_end
        };
        let extended = tables.extended();
        let fits = |start: u64| {
            extended.is_none_or(|part| part.end() <= start || part.start() >= new_iso_end)
                && spans
                    .iter()
                    .all(|&(other, other_end)| other == start || other_end <= start || other >= new_iso_end)
        };
        let kept: Vec<u64> = spans
            .iter()
            .filter(|&&(start, end)| ends_with_volume(start, end - start) && !fits(start))
            .map(|&(start, _)| start)
            .collect();
        let extends = |start: u64, len: u64| ends_with_volume(start, len) && fits(start);
        let block_count = tables.disk.block_count();
        let bootstrap = self.updated_bootstrap(*tables.disk.bootstrap(), plan).await?;
        let mut disk = match tables.disk.into_table() {
            PartitionTable::Mbr(mut mbr) => {
                mbr.set_block_count(block_count.max(total * 4)).map_err(bad)?;
                let resize: Vec<(usize, u64)> = mbr
                    .partitions()
                    .filter(|p| extends(p.start(), p.len()))
                    .map(|p| (p.slot(), new_iso_end - p.start()))
                    .collect();
                for (index, len) in resize {
                    mbr.resize(index, len).map_err(bad)?;
                }
                Disk::new(mbr)
            }
            PartitionTable::Gpt(gpt) => Disk::new(regrow(&gpt, total * 4, new_iso_end, &extends).map_err(bad)?.0),
            PartitionTable::Hybrid(hybrid) => {
                let (gpt, slots) = regrow(hybrid.gpt(), total * 4, new_iso_end, &extends).map_err(bad)?;
                let mut config = HybridMbr::new();
                for mirror in hybrid.mbr_partitions() {
                    let PartitionKind::Mbr(kind) = mirror.kind() else {
                        continue;
                    };
                    if let Some(&(_, index)) = slots.iter().find(|(start, _)| *start == mirror.start()) {
                        config.add_mirrored(index, kind, mirror.flags()).map_err(bad)?;
                    }
                }
                Disk::new(Hybrid::new(gpt, &config).map_err(bad)?)
            }
            _ => return Err(Detail::HybridBoot.invalid()),
        };
        disk.set_bootstrap(&bootstrap).map_err(bad)?;
        let mut system = vec![0u8; 16 * SECTOR_SIZE];
        let len = self.dev.block_count().saturating_mul(u64::from(self.dev.block_size().get()));
        super::image::read_bytes(&mut self.dev, len, 0, &mut system).await?;
        let mut tail = vec![0u8; ((total - end) * SECTOR) as usize];
        for run in disk.runs() {
            let offset = run.lba() * 512;
            let bytes = run.bytes();
            // Only primary entries can grow. Leave the existing EBR chain in place.
            if !tables.gpt && run.lba() != 0 {
                if offset >= system.len() as u64 && covers(fixed, offset, bytes.len() as u64) {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        "the ISO descriptors would overwrite an extended boot record",
                    )
                    .with_detail(Detail::HybridBoot.code())
                    .with_location(Location::Byte(offset)));
                }
                continue;
            }
            if offset + bytes.len() as u64 <= system.len() as u64 {
                system[offset as usize..offset as usize + bytes.len()].copy_from_slice(bytes);
            } else if offset >= end * SECTOR {
                let at = (offset - end * SECTOR) as usize;
                tail.get_mut(at..at + bytes.len())
                    .ok_or(Detail::HybridBoot.invalid())?
                    .copy_from_slice(bytes);
            } else {
                return Err(Detail::HybridBoot.invalid());
            }
        }
        Ok((system, (!tail.is_empty()).then_some(tail), kept))
    }
}

/// Reads the image's tree and the options that write it back.
async fn read_session<D: BlockDevice>(iso: &mut IsoFs<D>) -> Result<(Tree, IsoOptions), Error<D::Error>> {
    let pvd = iso.primary_descriptor().await?;
    let namespaces = iso.namespaces();
    let mut options = IsoOptions::new()
        .with_id(IsoId::Volume, text(&pvd.volume_identifier).as_deref().unwrap_or(""))
        .with_level(IsoLevel::L3);
    let ids = [
        (IsoId::System, text(&pvd.system_identifier)),
        (IsoId::VolumeSet, text(&pvd.volume_set_identifier)),
        (IsoId::Publisher, text(&pvd.publisher_identifier)),
        (IsoId::Preparer, text(&pvd.preparer_identifier)),
        (IsoId::Application, text(&pvd.application_identifier)),
        (IsoId::CopyrightFile, text(&pvd.copyright_file_identifier)),
        (IsoId::AbstractFile, text(&pvd.abstract_file_identifier)),
        (IsoId::BibliographicFile, text(&pvd.bibliographic_file_identifier)),
    ];
    for (id, value) in ids {
        if let Some(value) = value {
            options = options.with_id(id, &value);
        }
    }
    if namespaces.joliet_level().is_some() {
        options = options.with_joliet();
    }
    if namespaces.contains(Namespace::RockRidge) {
        options = options.with_rock_ridge();
    }
    if namespaces.contains(Namespace::Enhanced) {
        options = options.with_iso1999();
    }
    let view = iso;
    let dev_len = view.device().block_count().saturating_mul(u64::from(view.device().block_size().get()));
    let mut tree = Tree::new();
    let root = view.root();
    let rock_ridge = view.namespace() == Namespace::RockRidge;
    let meta = view.stat(root).await?;
    tree.replace("", Node::dir().with_attrs(set_attr(&meta, rock_ridge))).map_err(tree_error)?;
    let mut links: BTreeMap<NodeId, Vec<u8>> = BTreeMap::new();
    let mut pending: Vec<(NodeId, Vec<u8>, usize)> = vec![(root, Vec::new(), 0)];
    let mut visited = BTreeSet::from([root]);
    while let Some((dir, prefix, depth)) = pending.pop() {
        let mut cursor = DirCursor::START;
        while let Some(entry) = view.readdir(dir, cursor).await? {
            cursor = entry.next_cursor();
            let mut path = prefix.clone();
            path.push(b'/');
            path.extend_from_slice(entry.name().as_bytes());
            let node = entry.node();
            if !entry.has_complete_metadata() {
                return Err(Detail::SystemUse.corrupt());
            }
            let meta = *entry.metadata();
            if meta.file_type() != FileType::Dir {
                if let Some(target) = links.get(&node) {
                    tree.link(target, &path).map_err(tree_error)?;
                    continue;
                }
            }
            let attrs = set_attr(&meta, rock_ridge);
            let new = match meta.file_type() {
                FileType::Dir => {
                    if !visited.insert(node) {
                        return Err(Detail::DirectoryRecord.corrupt());
                    }
                    if depth >= MAX_DEPTH {
                        return Err(Detail::DirectoryRecord.error(ErrorKind::LimitExceeded));
                    }
                    pending.push((node, path.clone(), depth + 1));
                    Node::dir()
                }
                FileType::File => {
                    let mut extents = Vec::new();
                    view.walk_extents(node, &mut |extent| {
                        if !extent.is_empty() {
                            extents.push(Extent::new(extent.offset(), extent.len()));
                        }
                        true
                    })
                    .await?;
                    Node::file(match meta.len() {
                        0 => Content::empty(),
                        _ => Content::stored(extents).map_err(tree_error)?,
                    })
                }
                FileType::Symlink => {
                    let len = usize::try_from(meta.len())
                        .ok()
                        .filter(|&len| len <= MAX_SYMLINK_LEN)
                        .ok_or_else(|| Detail::DirectoryRecord.error(ErrorKind::LimitExceeded))?;
                    if !view.rock_ridge(node).await?.is_some_and(|rr| rr.is_symlink()) {
                        let mut outside = false;
                        view.walk_extents(node, &mut |extent| {
                            if extent.offset().checked_add(extent.len()).is_none_or(|end| end > dev_len) {
                                outside = true;
                                return false;
                            }
                            true
                        })
                        .await?;
                        if outside {
                            return Err(Detail::OutsideImage.corrupt());
                        }
                    }
                    let mut target = Vec::new();
                    target.try_reserve_exact(len)
                        .map_err(|_| Detail::DirectoryRecord.error(ErrorKind::LimitExceeded))?;
                    target.resize(len, 0);
                    let len = view.readlink(node, &mut target).await?.len();
                    Node::symlink(&target[..len])
                }
                kind @ (FileType::CharDevice | FileType::BlockDevice) => {
                    let number = view
                        .rock_ridge(node)
                        .await?
                        .and_then(|rr| rr.device())
                        .unwrap_or(DeviceNumber::new(0, 0));
                    Node::special(kind, Some(number))
                }
                kind @ (FileType::Fifo | FileType::Socket) => Node::special(kind, None),
                _ => continue,
            };
            tree.insert(&path, new.with_attrs(attrs)).map_err(tree_error)?;
            if meta.file_type() != FileType::Dir {
                links.insert(node, path);
            }
        }
    }
    Ok((tree, options))
}

}

/// The partition table an image has, and what `Rewrite` needs to extend it.
struct Tables {
    disk: Disk,
    /// The first block after every partition.
    floor: u64,
    gpt: bool,
    /// The 512-byte sector after the old ISO data.
    iso_end: u64,
    /// The 512-byte sector after the backup GPT, or 0 for an MBR.
    backup_end: u64,
}

impl Tables {
    fn extended(&self) -> Option<hadris_part::Partition> {
        match self.disk.table() {
            PartitionTable::Mbr(mbr) => mbr.extended(),
            _ => None,
        }
    }
}

fn default_bios_image(bytes: &[u8]) -> Option<u32> {
    let entry = BootCatalog::new(0, bytes).entries().next()?;
    (entry.section().is_none() && entry.platform() == Platform::X86 && entry.is_bootable())
        .then(|| entry.load_block())
}

/// Whether the first 64 bytes `head` of the boot image at `rba`, `len`
/// bytes long, hold a boot information table.
fn info_table_of(head: &[u8; 64], rba: u32, len: u64) -> BootInfo {
    let word = |at: usize| u32::from_le_bytes([head[at], head[at + 1], head[at + 2], head[at + 3]]);
    if word(12) != rba || u64::from(word(16)) != len {
        BootInfo::None
    } else {
        BootInfo::Table
    }
}

fn backup_array(gpt: &Gpt) -> u64 {
    let array = (u64::from(hadris_part::raw::GPT_DEFAULT_ENTRIES) * 128).div_ceil(512);
    gpt.backup_lba().saturating_sub(array)
}

/// A GPT for a disk of `blocks` 512-byte blocks with the partitions of
/// `old`, those `extends` names grown to end at `iso_end`. Returns the new
/// table and each partition's start and new index.
fn regrow(
    old: &Gpt,
    blocks: u64,
    iso_end: u64,
    extends: &dyn Fn(u64, u64) -> bool,
) -> Result<(Gpt, Vec<(u64, usize)>), hadris_part::TableError> {
    let block = BlockSize::new(512).unwrap_or(old.block_size());
    let mut gpt = Gpt::new(old.disk_guid(), blocks, block)?;
    let mut slots = Vec::new();
    for partition in old.partitions() {
        let PartitionKind::Gpt(kind) = partition.kind() else {
            continue;
        };
        let len = if extends(partition.start(), partition.len()) {
            iso_end - partition.start()
        } else {
            partition.len()
        };
        let mut entry = GptEntry::new(
            kind,
            partition
                .unique_guid()
                .unwrap_or(hadris_part::Guid::from_bytes([0; 16])),
            partition.start(),
            len,
        )
        .with_attributes(partition.attributes());
        if let Some(name) = partition.name() {
            entry = entry.with_name(*name);
        }
        let index = gpt.add(entry)?;
        slots.push((partition.start(), index));
    }
    Ok((gpt, slots))
}
