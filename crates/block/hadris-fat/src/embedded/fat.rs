use core::ops::ControlFlow;

use hadris_fat_raw::io::{BlockBuf, ChainPos, DirStart, DirWalk, Fat as Volume, Held};
use hadris_fat_raw::lfn::Assembler;
use hadris_fat_raw::{self as raw, RootLocation, ShortEntry, Slot, date};
use hadris_fs::{
    DateTime, DirCursor, ErrorKind, Extent, FsResult, FsStats, Metadata, MountError, OpenOptions,
    SeekFrom, SetAttr,
};

use super::dirs::{Plan, Run, SlotUse};
use super::rawio;
use super::storage::BlockDevice;
use super::{dirs, mutation};
use crate::embedded::{
    BLOCK, Dir, Entry, FLAG_APPEND, FLAG_CLOSED, FLAG_DIRTY, FLAG_READ, FLAG_WRITE, File, FileSlot,
    MAX_DEPTH, MAX_FILE_SIZE, MountToken, Node, Options, Owner, Pending, short_units,
};
use crate::names::{
    NewName, is_exact, matches, new_entry, read_only_bit, stamp_label, update_entry,
};
use crate::{FatKind, Geometry, RenamePhase, VolumeLabel};

/// An empty block buffer of the embedded block size.
const EMPTY_BLOCK: BlockBuf<[u8; BLOCK]> = match BlockBuf::new(BLOCK) {
    Some(block) => block,
    None => panic!("BLOCK fits"),
};

/// An entry and the slots its name occupies.
struct Located {
    /// The first slot of the entry: its first long-name fragment when it
    /// has a valid long name.
    first: u32,
    slot: u32,
    offset: u64,
    entry: ShortEntry,
    /// Whether the query equals the entry's name exactly.
    exact: bool,
}

#[derive(Clone, Copy)]
struct Rename {
    source: Run,
    source_offset: u64,
    /// The entry the move replaces, in the destination directory, removed
    /// once the move is published.
    target: Target,
    destination: u64,
    directory: u32,
    parent: u32,
    expected: [u8; 32],
    old_end: u64,
    new_end: u64,
    phase: RenamePhase,
}

/// A replaced entry: its short entry's offset, 0 for none, its first
/// cluster and the slots of its name.
#[derive(Clone, Copy)]
struct Target {
    offset: u64,
    cluster: u32,
    first: u16,
    short: u16,
}

/// Entries a new name may take the name of.
#[derive(Clone, Copy, Default)]
struct Skip {
    /// Offsets of short entries whose names do not count as taken; 0 for
    /// none.
    entries: [u64; 2],
    /// No name counts as taken: the entry planned is a volume label.
    label: bool,
}

impl Skip {
    fn covers(&self, offset: u64) -> bool {
        self.label || self.entries.contains(&offset)
    }
}

/// What a directory scan looks for.
#[derive(Clone, Copy)]
enum Query<'q> {
    /// An entry with this name.
    Name(&'q str),
    /// Any visible entry.
    Any,
    /// The subdirectory starting at this cluster.
    Dir(u32),
}

/// A name of one path component: not empty, and without `/` or NUL.
fn check_name(name: &str) -> Result<(), ErrorKind> {
    if name.is_empty() || name.contains(['/', '\0']) {
        return Err(ErrorKind::InvalidInput);
    }
    Ok(())
}

/// A name that is neither `.` nor `..`.
fn check_entry_name(name: &str) -> Result<(), ErrorKind> {
    check_name(name)?;
    match name {
        "." | ".." => Err(ErrorKind::InvalidInput),
        _ => Ok(()),
    }
}

io_transform! {

/// A FAT12, FAT16 or FAT32 volume for firmware, with `FILES` file slots.
///
/// See the [module docs](crate::embedded) for the model. A `Fat` holds the
/// device, one 512-byte block buffer, the geometry, the [`Options`] and the
/// file slots, and needs no allocator. Methods that change the volume fail
/// with [`ErrorKind::ReadOnly`] on a read-only mount, and a device that
/// refuses a write makes the mount read-only.
pub struct Fat<'mount, D, const FILES: usize = 4> {
    owner: &'mount MountToken,
    dev: D,
    fat: Volume,
    block: BlockBuf<[u8; BLOCK]>,
    options: Options,
    files: [FileSlot; FILES],
    pending: Pending,
    run: Option<Run>,
    rename: Option<Rename>,
    next_generation: u16,
    listing_generation: u64,
    read_only: bool,
    was_dirty: bool,
}

impl<D, const FILES: usize> core::fmt::Debug for Fat<'_, D, FILES> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Fat")
            .field("kind", &self.fat.geometry().kind())
            .field("cluster_size", &self.fat.geometry().cluster_size())
            .field("read_only", &self.read_only)
            .finish_non_exhaustive()
    }
}

impl<'mount, D: BlockDevice, const FILES: usize> Fat<'mount, D, FILES> {
    /// Mounts the volume on `dev` with [`Options::new`], reserving `owner`
    /// until the volume and all its files are no longer used.
    ///
    /// # Errors
    ///
    /// Returns the same unsupported-device, invalid-volume and device read errors as
    /// [`mount_with`](Self::mount_with). The [`MountError`] returns ownership of `dev`.
    pub async fn mount(dev: D, owner: &'mount mut MountToken) -> Result<Self, MountError<D, D::Error>> {
        Self::mount_with(dev, owner, Options::new()).await
    }

    /// Mounts the volume on `dev`.
    ///
    /// `FILES` must not exceed 255; larger capacities fail to compile.
    ///
    /// # Errors
    ///
    /// Fails with [`ErrorKind::Unsupported`] when the device's blocks are
    /// not 512 bytes, with [`ErrorKind::NotRecognized`] when the first
    /// sector has no FAT BIOS parameter block, and with
    /// [`ErrorKind::Corrupt`] when the boot sector is not a valid FAT12,
    /// FAT16 or FAT32 boot sector or describes a volume larger than the
    /// device. The [`MountError`] gives `dev` back.
    /// Device errors reading the boot sector, clean bit or FSInfo propagate.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat::embedded", level = "trace", skip_all))]
    pub async fn mount_with(mut dev: D, owner: &'mount mut MountToken, options: Options) -> Result<Self, MountError<D, D::Error>> {
        const { assert!(FILES <= u8::MAX as usize, "at most 255 file slots") };
        if dev.block_size().get() as usize != BLOCK {
            return Err(MountError::new(ErrorKind::Unsupported.into(), dev));
        }
        let mut block = EMPTY_BLOCK;
        let geo = match rawio::read_geometry(&mut dev, &mut block).await {
            Ok(geo) => geo,
            Err(error) => return Err(MountError::new(error, dev)),
        };
        let fat = match rawio::read_fat(&mut dev, &mut block, geo).await {
            Ok(fat) => fat.with_durability(options.durability()),
            Err(error) => return Err(MountError::new(error, dev)),
        };
        let was_dirty = fat.was_dirty();
        Ok(Self {
            owner,
            read_only: options.is_read_only() || !dev.writable(),
            dev,
            fat,
            block,
            options,
            files: [FileSlot::FREE; FILES],
            pending: Pending::NONE,
            run: None,
            rename: None,
            next_generation: 0,
            listing_generation: 0,
            was_dirty,
        })
    }

    /// Syncs the volume and gives the device back. When the sync fails
    /// the [`MountError`] holds its error and the device.
    ///
    /// A volume mounted read-only has nothing to write. One that became
    /// read-only because the device refused a write fails with
    /// [`ErrorKind::ReadOnly`] while it still holds file sizes, or what an
    /// interrupted operation left, that can no longer be written.
    ///
    /// # Errors
    ///
    /// Returns the error from [`sync`](Self::sync), including unwritable pending changes,
    /// with the device in [`MountError`]. The consumed driver no longer retains pending
    /// recovery state.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat::embedded", level = "trace", skip_all))]
    pub async fn unmount(mut self) -> Result<D, MountError<D, D::Error>> {
        match self.sync().await {
            Ok(()) => Ok(self.dev),
            Err(error) => Err(MountError::new(error, self.dev)),
        }
    }

    /// Gives the device back without syncing.
    pub fn into_inner(self) -> D {
        self.dev
    }

    /// The geometry from the boot sector.
    pub fn info(&self) -> &Geometry {
        self.fat.geometry()
    }

    /// The options the volume was mounted with.
    pub fn options(&self) -> &Options {
        &self.options
    }

    /// Whether the volume is read-only: mounted so, on a device that is
    /// not writable, or after the device refused a write.
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Whether the volume was not cleanly unmounted: the clean bit of FAT
    /// entry 1 was clear at mount. Always false on FAT12.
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
    /// Returns [`ErrorKind::ReadOnly`] when the mount or device refuses writes.
    pub fn mark_clean(&mut self) -> FsResult<(), D::Error> {
        self.writable()?;
        self.fat.mark_clean();
        Ok(())
    }

    /// The root directory.
    pub fn root(&self) -> Dir {
        Dir::ROOT
    }

    /// Opens the subdirectory `name` of `parent`. `.` is `parent` and `..`
    /// its parent. Fails with [`ErrorKind::NotFound`] or
    /// [`ErrorKind::NotADirectory`].
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidInput`] for an invalid name, [`ErrorKind::NotFound`] for
    /// a missing entry, [`ErrorKind::NotADirectory`] for a file, or a corrupt-
    /// directory/device error.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat::embedded", level = "trace", skip_all))]
    pub async fn open_dir(&mut self, parent: Dir, name: &str) -> FsResult<Dir, D::Error> {
        let start = self.start(parent).await?;
        match name {
            "." => return Ok(parent),
            ".." if parent.is_root() => return Ok(Dir::ROOT),
            ".." => {
                let cluster = dirs::dot_dot(&mut self.dev, &mut self.block, &self.fat, parent.first()).await?;
                return Ok(cluster.map_or(Dir::ROOT, Dir::new));
            }
            _ => {}
        }
        check_name(name)?;
        let found = self.find(start, Query::Name(name)).await?.ok_or(ErrorKind::NotFound)?;
        if !found.entry.is_dir() {
            return Err(ErrorKind::NotADirectory.into());
        }
        self.child(&found.entry)
    }

    /// Lists `dir` from `from` (`DirCursor::START` for the beginning),
    /// calling `each` with every entry but `.` and `..` until it returns
    /// `ControlFlow::Break`. Continue a listing from the
    /// [`next_cursor`](Entry::next_cursor) of the last entry seen.
    ///
    /// # Errors
    ///
    /// Returns a corrupt-directory or device read error while following the directory chain
    /// or reading its slots. Entries delivered to `each` before failure remain delivered.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat::embedded", level = "trace", skip_all))]
    pub async fn list(
        &mut self,
        dir: Dir,
        from: DirCursor,
        mut each: impl FnMut(&Entry<'_, 'mount>) -> ControlFlow<()>,
    ) -> FsResult<(), D::Error> {
        let start = self.start(dir).await?;
        let Ok(mut slot) = u32::try_from(from.into_raw()) else {
            return Ok(());
        };
        let code_page = self.options.code_page();
        let zone = self.options.utc_offset();
        let mut walk = DirWalk::new(start);
        let mut long = Assembler::new();
        let mut short = [0u16; 24];
        while let Some(found) = dirs::next_visible(&mut self.dev, &mut self.block, &self.fat, &mut walk, &mut slot, &mut long).await? {
            let name = match long.finish(found.entry.lfn_checksum()) {
                Some(units) if !units.is_empty() => units,
                _ => {
                    let len = short_units(&found.entry, code_page, &mut short);
                    &short[..len]
                }
            };
            let node = Node { owner: self.owner, dir: start, slot: found.slot, generation: self.listing_generation };
            let entry = Entry::new(node, name, found.entry, zone);
            if each(&entry).is_break() {
                break;
            }
        }
        Ok(())
    }

    /// Opens the file `name` in `dir` in a free slot. `options` follow
    /// `std::fs::OpenOptions`: `create` and `create_new` create the file
    /// with the options' [`attr`](OpenOptions::attr), `truncate` empties
    /// it, and `append` makes every write go to the end.
    ///
    /// Fails with [`ErrorKind::LimitExceeded`] when every slot is taken,
    /// [`ErrorKind::IsADirectory`] for a directory,
    /// [`ErrorKind::InvalidInput`] for contradictory options, and as
    /// `create_dir` does for a name FAT cannot hold.
    ///
    /// # Errors
    ///
    /// Returns the option, name, slot-limit and file-type errors described above,
    /// [`ErrorKind::NotFound`] for a missing file without creation, or
    /// [`ErrorKind::AlreadyExists`] with `create_new`. Write access can fail with
    /// [`ErrorKind::ReadOnly`]; creation and truncation propagate allocation and device
    /// errors and may leave changes.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat::embedded", level = "trace", skip_all))]
    pub async fn open(&mut self, dir: Dir, name: &str, options: OpenOptions) -> FsResult<File<'mount>, D::Error> {
        options.validate().map_err(ErrorKind::from)?;
        if options.is_write() {
            self.writable()?;
        }
        let index = self.free_slot()?;
        let start = self.start(dir).await?;
        check_entry_name(name)?;
        let (offset, entry) = match self.find(start, Query::Name(name)).await? {
            Some(_) if options.is_create_new() => return Err(ErrorKind::AlreadyExists.into()),
            Some(found) => (found.offset, found.entry),
            None if options.is_create() || options.is_create_new() => {
                self.prepare().await?;
                self.create_entry(start, name, false, options.attr()).await?
            }
            None => return Err(ErrorKind::NotFound.into()),
        };
        self.open_entry(index, offset, &entry, options).await
    }

    /// Opens a listed file without a name lookup. A token from before a
    /// removal or rename, or from another mount, fails with
    /// [`ErrorKind::InvalidHandle`].
    /// `create_new` fails with [`ErrorKind::AlreadyExists`].
    ///
    /// # Errors
    ///
    /// Returns the stale-node and `create_new` errors described above, invalid-option or
    /// exhausted-slot errors, or directory/device errors. Write access can fail with
    /// [`ErrorKind::ReadOnly`]; truncation may have changed the file before a later
    /// failure.
    pub async fn open_node(&mut self, node: Node<'_>, options: OpenOptions) -> FsResult<File<'mount>, D::Error> {
        options.validate().map_err(ErrorKind::from)?;
        if options.is_create_new() {
            return Err(ErrorKind::AlreadyExists.into());
        }
        if options.is_write() {
            self.writable()?;
        }
        if !core::ptr::eq(node.owner, self.owner) || node.generation != self.listing_generation || node.generation == u64::MAX {
            return Err(ErrorKind::InvalidHandle.into());
        }
        let index = self.free_slot()?;
        let mut walk = DirWalk::new(node.dir);
        let offset = rawio::slot_offset(&mut self.dev, &mut self.block, &self.fat, &mut walk, node.slot)
            .await?
            .ok_or(ErrorKind::InvalidHandle)?;
        let entry = self.visible_at(offset).await?.ok_or(ErrorKind::InvalidHandle)?;
        if !crate::names::plausible_entry(&entry, self.fat.geometry()) {
            return Err(ErrorKind::InvalidHandle.into());
        }
        self.open_entry(index, offset, &entry, options).await
    }

    /// Reads from the file's position and advances it. Returns 0 at the
    /// end. Fails with [`ErrorKind::InvalidInput`] when the file was not
    /// opened for reading.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidHandle`] for a stale or foreign file,
    /// [`ErrorKind::InvalidInput`] if reading was not enabled, or corrupt-chain/device
    /// errors. `buf` may be partly filled on failure.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat::embedded", level = "trace", skip_all, fields(bytes = buf.len())))]
    pub async fn read(&mut self, file: &File<'_>, buf: &mut [u8]) -> FsResult<usize, D::Error> {
        let index = self.slot(file)?;
        let state = self.files[index];
        if !state.has(FLAG_READ) {
            return Err(ErrorKind::InvalidInput.into());
        }
        let (pos, size) = (state.pos, state.size);
        if pos >= size || buf.is_empty() {
            return Ok(0);
        }
        let count = ((size - pos) as u64).min(buf.len() as u64) as usize;
        let mut hint = state.at;
        let mut done = 0;
        while done < count {
            let at = pos + done as u32;
            let (offset, n) = mutation::fat_span(&mut self.dev, &mut self.block, &self.fat, state.first, &mut hint, at, count - done).await?;
            rawio::read_bytes(&mut self.dev, &mut self.block, offset, &mut buf[done..done + n]).await?;
            done += n;
        }
        let slot = &mut self.files[index];
        slot.pos = pos + count as u32;
        slot.at = hint;
        Ok(count)
    }

    /// Writes at the file's position, or at its end in append mode, and
    /// advances the position. A gap past the end reads as zeros. Returns
    /// the bytes written, fewer than `buf.len()` only at the 4 GiB - 1
    /// FAT size limit; a position at the limit fails with
    /// [`ErrorKind::FileTooLarge`], and a full volume with
    /// [`ErrorKind::NoSpace`]. The new size reaches the directory entry at
    /// `flush`, `close`, `sync` or `unmount`.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidHandle`] for a stale or foreign file,
    /// [`ErrorKind::InvalidInput`] without write access, or read-only, file-size, capacity,
    /// corrupt-chain or device errors. Failure can leave partial data or allocation changes
    /// without reporting progress.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat::embedded", level = "trace", skip_all, fields(bytes = buf.len())))]
    pub async fn write(&mut self, file: &File<'_>, buf: &[u8]) -> FsResult<usize, D::Error> {
        let index = self.slot(file)?;
        if !self.files[index].has(FLAG_WRITE) {
            return Err(ErrorKind::InvalidInput.into());
        }
        self.prepare().await?;
        let state = self.files[index];
        let pos = if state.has(FLAG_APPEND) { state.size } else { state.pos } as u64;
        if buf.is_empty() {
            return Ok(0);
        }
        if pos >= MAX_FILE_SIZE {
            return Err(ErrorKind::FileTooLarge.into());
        }
        let count = (MAX_FILE_SIZE - pos).min(buf.len() as u64) as usize;
        self.write_at(index, pos, Some(&buf[..count]), count).await?;
        self.files[index].pos = (pos + count as u64) as u32;
        Ok(count)
    }

    /// Moves the file's position and returns it. A position before the
    /// start fails with [`ErrorKind::InvalidInput`], one past the 4 GiB - 1
    /// limit with [`ErrorKind::FileTooLarge`].
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidHandle`] for a stale or foreign file,
    /// [`ErrorKind::InvalidInput`] for a negative or overflowing position, or
    /// [`ErrorKind::FileTooLarge`] past the FAT file-size limit.
    pub fn seek(&mut self, file: &File<'_>, pos: SeekFrom) -> FsResult<u64, D::Error> {
        let index = self.slot(file)?;
        let state = self.files[index];
        let pos = pos.resolve(state.pos as u64, state.size as u64).ok_or(ErrorKind::InvalidInput)?;
        if pos > MAX_FILE_SIZE {
            return Err(ErrorKind::FileTooLarge.into());
        }
        self.files[index].pos = pos as u32;
        Ok(pos)
    }

    /// Truncates or extends the file; growth reads as zeros. Shrinking
    /// writes the new size to the entry at once and frees the clusters
    /// past it. Fails with [`ErrorKind::InvalidInput`] when the file was
    /// not opened for writing and [`ErrorKind::FileTooLarge`] past
    /// 4 GiB - 1.
    ///
    /// # Errors
    ///
    /// Returns invalid-handle or write-access errors, [`ErrorKind::FileTooLarge`] past the
    /// FAT limit, or read-only, allocation, corrupt-chain or device errors. A failure can
    /// follow a partial resize.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat::embedded", level = "trace", skip_all, fields(len = len)))]
    pub async fn set_len(&mut self, file: &File<'_>, len: u64) -> FsResult<(), D::Error> {
        let index = self.slot(file)?;
        if !self.files[index].has(FLAG_WRITE) {
            return Err(ErrorKind::InvalidInput.into());
        }
        if len > MAX_FILE_SIZE {
            return Err(ErrorKind::FileTooLarge.into());
        }
        self.prepare().await?;
        self.resize(index, len).await
    }

    /// Writes the file's size and modification time to its entry and
    /// flushes the device.
    ///
    /// # Errors
    ///
    /// Returns invalid-handle errors or errors publishing the directory entry and flushing
    /// the device. Earlier data or metadata writes are not rolled back.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat::embedded", level = "trace", skip_all))]
    pub async fn flush(&mut self, file: &File<'_>) -> FsResult<(), D::Error> {
        let index = self.slot(file)?;
        self.publish(index).await?;
        mutation::flush_device(&mut self.dev, &mut self.read_only).await
    }

    /// Closes the file: writes its size and modification time to its
    /// entry, flushing preceding data but not the final metadata write,
    /// and frees its slot. When the
    /// write fails or the close is cancelled during I/O, the slot stays
    /// taken until a `sync` writes it.
    ///
    /// # Errors
    ///
    /// Returns invalid-handle errors or errors publishing the directory entry. The file
    /// handle is consumed on failure; its slot remains pending until synchronization
    /// succeeds.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat::embedded", level = "trace", skip_all))]
    pub async fn close(&mut self, file: File<'_>) -> FsResult<(), D::Error> {
        let index = self.slot(&file)?;
        self.files[index].flags |= FLAG_CLOSED;
        self.publish(index).await?;
        self.files[index] = FileSlot::FREE;
        Ok(())
    }

    /// Creates the directory `name` in `dir`. Fails with
    /// [`ErrorKind::AlreadyExists`] when a long or short name matches,
    /// [`ErrorKind::InvalidInput`] for a name FAT cannot hold (control
    /// characters, `"*/:<>?\|`, or a trailing dot or space),
    /// [`ErrorKind::NameTooLong`] past 255 UTF-16 units, and
    /// [`ErrorKind::NoSpace`] when a FAT12/16 root directory is full.
    ///
    /// # Errors
    ///
    /// Returns the name, collision and capacity errors described above, or read-only,
    /// corrupt-directory and device errors. Allocation or entry writes may have started
    /// before failure.
    pub async fn create_dir(&mut self, dir: Dir, name: &str) -> FsResult<Dir, D::Error> {
        self.prepare().await?;
        let start = self.start(dir).await?;
        check_entry_name(name)?;
        let (_, entry) = self.create_entry(start, name, true, &SetAttr::new()).await?;
        Ok(Dir::new(entry.first_cluster(self.kind())))
    }

    /// Opens or creates each directory of `path`, a `/`-separated path
    /// relative to `dir`, and returns the last. Empty and `.` components
    /// are skipped; `..` fails with [`ErrorKind::InvalidInput`], and a file
    /// on the way with [`ErrorKind::NotADirectory`].
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidInput`] for a `..` component,
    /// [`ErrorKind::NotADirectory`] for a file in the path, or errors from creating a
    /// missing directory. Earlier directories remain created on failure.
    pub async fn create_dir_all(&mut self, dir: Dir, path: &str) -> FsResult<Dir, D::Error> {
        let mut current = dir;
        for part in path.split('/').filter(|part| !part.is_empty() && *part != ".") {
            check_entry_name(part)?;
            let start = self.start(current).await?;
            current = match self.find(start, Query::Name(part)).await? {
                Some(found) if found.entry.is_dir() => self.child(&found.entry)?,
                Some(_) => return Err(ErrorKind::NotADirectory.into()),
                None => {
                    self.prepare().await?;
                    let (_, entry) = self.create_entry(start, part, true, &SetAttr::new()).await?;
                    Dir::new(entry.first_cluster(self.kind()))
                }
            };
        }
        Ok(current)
    }

    /// The metadata of `name` in `dir`. An open file's size is the one its
    /// slots hold.
    ///
    /// # Errors
    ///
    /// Returns invalid-name, missing-entry, corrupt-directory or device read errors.
    pub async fn metadata(&mut self, dir: Dir, name: &str) -> FsResult<Metadata, D::Error> {
        let start = self.start(dir).await?;
        let found = self.lookup(start, name).await?;
        let size = self
            .open_slot(found.offset)
            .map_or(found.entry.size(), |index| self.files[index].size);
        Ok(crate::names::metadata(&found.entry, found.entry.is_dir(), size as u64, self.options.utc_offset()))
    }

    /// Changes the attributes, times and read-only permission of `name` in
    /// `dir`. Permissions other than those FAT reports and an owner fail
    /// with [`ErrorKind::Unsupported`].
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::ReadOnly`] when writes are refused, [`ErrorKind::Unsupported`]
    /// for an owner or unsupported permissions, or invalid-name, missing-entry, corruption
    /// or device errors. Pending file metadata may already be published on failure.
    pub async fn set_attr(&mut self, dir: Dir, name: &str, changes: &SetAttr) -> FsResult<(), D::Error> {
        self.prepare().await?;
        if changes.owner().is_some() {
            return Err(ErrorKind::Unsupported.into());
        }
        let start = self.start(dir).await?;
        let found = self.lookup(start, name).await?;
        let read_only = match changes.permissions() {
            Some(wanted) => Some(read_only_bit(found.entry.is_dir(), wanted).ok_or(ErrorKind::Unsupported)?),
            None => None,
        };
        self.publish_entry(found.offset).await?;
        let mut entry = dirs::read_short(&mut self.dev, &mut self.block, found.offset).await?;
        update_entry(&mut entry, changes, read_only, None, self.options.utc_offset());
        self.put(found.offset, &entry.encode()).await
    }

    /// Removes the file `name` from `dir` and frees its clusters. Fails
    /// with [`ErrorKind::IsADirectory`] for a directory and
    /// [`ErrorKind::Busy`] while the file is open.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::IsADirectory`] for a directory, [`ErrorKind::Busy`] for an open
    /// file, or invalid-name, missing-entry, read-only, corruption or device errors.
    /// Failure may follow entry deletion or partial cluster reclamation.
    pub async fn remove_file(&mut self, dir: Dir, name: &str) -> FsResult<(), D::Error> {
        self.prepare().await?;
        let start = self.start(dir).await?;
        let found = self.lookup(start, name).await?;
        if found.entry.is_dir() {
            return Err(ErrorKind::IsADirectory.into());
        }
        self.remove_located(start, &found).await
    }

    /// Removes the empty directory `name` from `dir`. Fails with
    /// [`ErrorKind::NotADirectory`] for a file and
    /// [`ErrorKind::DirectoryNotEmpty`] for a directory with entries.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::NotADirectory`] for a file, [`ErrorKind::DirectoryNotEmpty`]
    /// for a nonempty directory, or invalid-name, missing-entry, read-only, corruption or
    /// device errors. Earlier writes are not rolled back.
    pub async fn remove_dir(&mut self, dir: Dir, name: &str) -> FsResult<(), D::Error> {
        self.prepare().await?;
        let start = self.start(dir).await?;
        let found = self.lookup(start, name).await?;
        if !found.entry.is_dir() {
            return Err(ErrorKind::NotADirectory.into());
        }
        self.ensure_empty_dir(&found.entry).await?;
        self.remove_located(start, &found).await
    }

    /// Removes the directory `name` from `dir` with everything in it,
    /// without a stack: it descends to the deepest directory, empties it,
    /// and climbs back through `..`. Fails with
    /// [`ErrorKind::LimitExceeded`] past 1024 levels and with
    /// [`ErrorKind::Busy`] at an open file, having removed what it reached
    /// before.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::LimitExceeded`] past the depth limit, [`ErrorKind::Busy`] for
    /// an open file, [`ErrorKind::NotADirectory`] for a file, or name, lookup, read-only,
    /// corruption or device errors. Earlier removals remain applied.
    pub async fn remove_dir_all(&mut self, dir: Dir, name: &str) -> FsResult<(), D::Error> {
        self.prepare().await?;
        let start = self.start(dir).await?;
        let top = self.lookup(start, name).await?;
        if !top.entry.is_dir() {
            return Err(ErrorKind::NotADirectory.into());
        }
        let kind = self.kind();
        let top_first = self.fat.check_cluster(top.entry.first_cluster(kind))?;
        let mut current = top_first;
        let mut depth = 0;
        loop {
            match self.find(DirStart::Chain(current), Query::Any).await? {
                Some(child) if child.entry.is_dir() => {
                    depth += 1;
                    if depth > MAX_DEPTH {
                        return Err(ErrorKind::LimitExceeded.into());
                    }
                    current = self.fat.check_cluster(child.entry.first_cluster(kind))?;
                }
                Some(child) => self.remove_located(DirStart::Chain(current), &child).await?,
                None if current == top_first => break,
                None => {
                    let parent = dirs::dot_dot(&mut self.dev, &mut self.block, &self.fat, current).await?.ok_or(ErrorKind::Corrupt)?;
                    let entry = self
                        .find(DirStart::Chain(parent), Query::Dir(current))
                        .await?
                        .ok_or(ErrorKind::Corrupt)?;
                    self.remove_located(DirStart::Chain(parent), &entry).await?;
                    current = parent;
                    depth -= 1;
                }
            }
        }
        self.remove_located(start, &top).await
    }

    /// Moves `from` in `from_dir` to `to` in `to_dir`. Open files follow
    /// the move. An existing `to` is replaced, as the hosted driver does: a
    /// file by a file, an empty directory by a directory. Replacing a
    /// directory by a file fails with [`ErrorKind::IsADirectory`], a file by
    /// a directory with [`ErrorKind::NotADirectory`], a directory with
    /// entries with [`ErrorKind::DirectoryNotEmpty`] and an open file with
    /// [`ErrorKind::Busy`]. Fails with [`ErrorKind::InvalidInput`] when a
    /// directory would move into itself. A change of case only is allowed.
    ///
    /// The new entry is written to free slots before a replaced target is
    /// removed, so a move that fails leaves both the source and the target
    /// in place. A replace therefore needs room for the new name besides
    /// the target's slots, and fails with [`ErrorKind::NoSpace`] in a full
    /// FAT12/16 root directory.
    ///
    /// While this driver remains alive, the next mutation or `sync` completes
    /// a published move, removing the target, or rolls back an incomplete
    /// destination after interruption.
    ///
    /// # Errors
    ///
    /// Returns the replacement, name, ancestry and capacity errors described above, or
    /// missing-entry, read-only, corrupt-directory and device errors. An interrupted move
    /// retains recovery state for the next mutation or synchronization.
    pub async fn rename(&mut self, from_dir: Dir, from: &str, to_dir: Dir, to: &str) -> FsResult<(), D::Error> {
        self.prepare().await?;
        let from_start = self.start(from_dir).await?;
        let to_start = self.start(to_dir).await?;
        check_entry_name(from)?;
        check_entry_name(to)?;
        let new = NewName::new(to, self.options.code_page(), self.options.fold())?;
        let src = self.find(from_start, Query::Name(from)).await?.ok_or(ErrorKind::NotFound)?;
        self.publish_entry(src.offset).await?;
        let mut moved = dirs::read_short(&mut self.dev, &mut self.block, src.offset).await?;
        let kind = self.kind();
        let is_dir = moved.is_dir();
        if is_dir {
            let first = self.fat.check_cluster(moved.first_cluster(kind))?;
            if self.is_within(to_start, first).await? {
                return Err(ErrorKind::InvalidInput.into());
            }
        }
        let mut replaced = Target { offset: 0, cluster: 0, first: 0, short: 0 };
        match self.find(to_start, Query::Name(to)).await? {
            Some(target) if target.offset == src.offset && target.exact => return Ok(()),
            Some(target) if target.offset != src.offset => {
                if self.open_slot(target.offset).is_some() {
                    return Err(ErrorKind::Busy.into());
                }
                match (is_dir, target.entry.is_dir()) {
                    (true, false) => return Err(ErrorKind::NotADirectory.into()),
                    (false, true) => return Err(ErrorKind::IsADirectory.into()),
                    (true, true) => self.ensure_empty_dir(&target.entry).await?,
                    (false, false) => {}
                }
                replaced = Target {
                    offset: target.offset,
                    cluster: target.entry.first_cluster(kind),
                    first: target.first as u16,
                    short: target.slot as u16,
                };
            }
            _ => {}
        }
        let skip = Skip {
            entries: [
                if from_start == to_start && new.is_short_form(src.entry.name()) { src.offset } else { 0 },
                replaced.offset,
            ],
            label: false,
        };
        let plan = self.plan(to_start, to, false, &new, skip).await?;
        self.grow(&plan).await?;
        moved.set_name(plan.short);
        moved.set_nt_case(plan.nt_case);
        if !is_dir {
            moved.set_attributes(moved.attributes() | raw::ATTR_ARCHIVE);
        }
        let mut walk = DirWalk::new(to_start);
        let mut old_end = 0;
        let mut destination = 0;
        for slot in plan.start..plan.start + plan.slots {
            destination = rawio::slot_offset(&mut self.dev, &mut self.block, &self.fat, &mut walk, slot)
                .await?
                .ok_or(ErrorKind::Corrupt)?;
            if old_end == 0 && matches!(rawio::read_slot(&mut self.dev, &mut self.block, destination).await?, Slot::End) {
                old_end = destination;
            }
        }
        let new_end = if old_end != 0 {
            rawio::slot_offset(&mut self.dev, &mut self.block, &self.fat, &mut walk, plan.start + plan.slots).await?.unwrap_or(0)
        } else { 0 };
        let (old_parent, new_parent) = (dirs::parent_cluster(&self.fat, from_start), dirs::parent_cluster(&self.fat, to_start));
        self.invalidate_listings();
        self.run = Some(Run { dir: to_start, first: plan.start, short: plan.short_slot() });
        self.rename = Some(Rename {
            source: Run { dir: from_start, first: src.first, short: src.slot },
            source_offset: src.offset,
            target: replaced,
            destination,
            directory: if is_dir && old_parent != new_parent { moved.first_cluster(kind) } else { 0 },
            parent: new_parent,
            expected: moved.encode(),
            old_end,
            new_end,
            phase: RenamePhase::Inserting,
        });
        if new_end != 0 {
            self.put(new_end, &[raw::ENTRY_END]).await?;
        }
        self.put(destination, &[raw::ENTRY_FREE]).await?;
        self.insert_entry(to_start, &new, &plan, &moved).await?;
        self.finish_rename().await
    }

    /// The volume label from the label entry of the root directory, or
    /// `None` when it has none, decoded through the code page into `buf`.
    /// Fails with [`ErrorKind::LimitExceeded`] when `buf` is too short.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::LimitExceeded`] when `buf` cannot hold the decoded label, or
    /// corrupt-directory/device read errors.
    pub async fn label<'b>(&mut self, buf: &'b mut [u8]) -> FsResult<Option<&'b str>, D::Error> {
        let Some((_, entry)) = dirs::find_label(&mut self.dev, &mut self.block, &self.fat).await? else {
            return Ok(None);
        };
        Ok(Some(crate::names::decode_label(&entry, self.options.code_page(), buf)?))
    }

    /// Sets the volume label, or removes it with `None`, as the hosted
    /// driver does: the label entry of the root directory is rewritten,
    /// created in a free slot (the FAT32 root grows when it has none) or
    /// deleted, then the copy in the boot sector, and on FAT32 in the backup
    /// boot sector, is set, to `NO NAME` when removed. A boot sector without
    /// an extended boot signature of `0x29` has no copy.
    ///
    /// # Errors
    ///
    /// Returns read-only, directory-capacity, corruption or device errors while changing
    /// the root entry or boot copies. A failure can leave the label copies inconsistent.
    pub async fn set_label(&mut self, label: Option<VolumeLabel>) -> FsResult<(), D::Error> {
        self.prepare().await?;
        match (dirs::find_label(&mut self.dev, &mut self.block, &self.fat).await?, label) {
            (Some((offset, _)), None) => self.put(offset, &[raw::ENTRY_FREE]).await?,
            (Some((offset, mut entry)), Some(label)) => {
                entry.set_name(*label.as_bytes());
                stamp_label(&mut entry, self.now(), self.options.utc_offset());
                self.put(offset, &entry.encode()).await?;
            }
            (None, Some(label)) => {
                let mut entry = ShortEntry::new(*label.as_bytes(), raw::ATTR_VOLUME_ID);
                stamp_label(&mut entry, self.now(), self.options.utc_offset());
                let root = self.fat.root();
                let new = NewName::new("LABEL", self.options.code_page(), self.options.fold())?;
                let plan = self.plan(root, "LABEL", false, &new, Skip { label: true, ..Skip::default() }).await?;
                self.grow(&plan).await?;
                self.insert_entry(root, &new, &plan, &entry).await?;
            }
            (None, None) => {}
        }
        let serial_at = crate::names::bpb_serial_offset(self.kind());
        let mut signature = [0u8];
        rawio::read_bytes(&mut self.dev, &mut self.block, serial_at - 1, &mut signature).await?;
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
    /// Returns [`ErrorKind::Unsupported`] without a serial field, or read-only and device
    /// errors writing the boot copies. An earlier copy may already contain the new serial.
    pub async fn set_volume_serial(&mut self, serial: u32) -> FsResult<(), D::Error> {
        self.prepare().await?;
        if self.fat.geometry().volume_serial().is_none() {
            return Err(ErrorKind::Unsupported.into());
        }
        self.put_boot(crate::names::bpb_serial_offset(self.kind()), &serial.to_le_bytes()).await?;
        self.fat.set_volume_serial(serial);
        Ok(())
    }

    /// The metadata of an open file, with the size its slot holds.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidHandle`] for a stale or foreign file, or device errors
    /// reading its directory entry.
    pub async fn stat(&mut self, file: &File<'_>) -> FsResult<Metadata, D::Error> {
        let state = self.files[self.slot(file)?];
        let entry = dirs::read_short(&mut self.dev, &mut self.block, state.entry).await?;
        Ok(crate::names::metadata(&entry, false, state.size as u64, self.options.utc_offset()))
    }

    /// Maps an open file to the device, FIEMAP style, as the hosted
    /// driver's `extents` does: fills `out` with the runs of consecutive
    /// clusters that hold its bytes from file offset `from` on, and returns
    /// how many it filled. A run is whole clusters, except that the last
    /// ends with the file. Call again from the end of the last run for
    /// more; 0 means there are none. Fails with [`ErrorKind::Corrupt`] when
    /// the chain leaves the data clusters or is longer than the volume.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidHandle`] for a stale or foreign file,
    /// [`ErrorKind::Corrupt`] for invalid or cyclic chains, or device read errors. Earlier
    /// entries in `out` may already be filled.
    pub async fn extents(&mut self, file: &File<'_>, from: u64, out: &mut [Extent]) -> FsResult<usize, D::Error> {
        let state = self.files[self.slot(file)?];
        if state.first == 0 || out.is_empty() {
            return Ok(0);
        }
        let len = u64::from(state.size);
        let size = u64::from(self.fat.geometry().cluster_size());
        let mut cluster = self.fat.check_cluster(state.first)?;
        let mut runs = crate::ExtentRuns::new(out, from, len, len);
        for index in 0..len.div_ceil(size) {
            if runs.add_cluster(index, self.fat.cluster_at(cluster)?, size, self.fat.geometry().max_cluster())? {
                break;
            }
            let Some(next) = rawio::next(&mut self.dev, &mut self.block, &self.fat, cluster).await? else { break };
            cluster = next;
        }
        Ok(runs.finish())
    }

    /// Total and free clusters. The free count comes from FSInfo or one
    /// scan of the FAT, and is kept from then on.
    ///
    /// # Errors
    ///
    /// Propagates device read errors scanning the allocation table when the free count is
    /// unknown.
    pub async fn stats(&mut self) -> FsResult<FsStats, D::Error> {
        let free = match self.fat.free_clusters() {
            Some(free) => free,
            None => rawio::count_free(&mut self.dev, &mut self.block, &mut self.fat).await?,
        };
        let total = self.fat.geometry().max_cluster() - 1;
        Ok(FsStats::new(total as u64, free as u64, self.fat.geometry().cluster_size()))
    }

    /// Finishes what an interrupted operation left, writes the sizes of
    /// open and dropped files and the FAT32 FSInfo free count, and flushes
    /// the device. The slot of a file whose `close` failed is freed once its
    /// size is written.
    ///
    /// FAT16/32 is marked clean after these writes are flushed, unless it
    /// was dirty at mount or recovery encountered unrecoverable corruption
    /// and [`mark_clean`](Self::mark_clean) was not called since.
    ///
    /// A read-only volume is not written: a pending dirty-marker update
    /// also prevents a successful sync or unmount. `sync` fails with
    /// [`ErrorKind::ReadOnly`] when a refused write left file sizes, or
    /// what an interrupted operation left, unwritten, and succeeds otherwise.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::ReadOnly`] for pending changes on an unwritable mount, or
    /// corruption and device errors recovering interrupted operations, publishing files,
    /// updating FSInfo or flushing markers. Completed writes are not rolled back.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat::embedded", level = "trace", skip_all))]
    pub async fn sync(&mut self) -> FsResult<(), D::Error> {
        if self.read_only {
            return if self.unwritten() { Err(ErrorKind::ReadOnly.into()) } else { Ok(()) };
        }
        self.recover().await?;
        for index in 0..FILES {
            self.publish(index).await?;
            if self.files[index].has(FLAG_CLOSED) {
                self.files[index] = FileSlot::FREE;
            }
        }
        mutation::sync_fat(&mut self.dev, &mut self.block, &mut self.fat, &mut self.read_only, false).await
    }

    /// Writes `bytes` at `offset` in the boot sector, and first in the
    /// FAT32 backup boot sector when that is valid and within the reserved
    /// sectors.
    async fn put_boot(&mut self, offset: u64, bytes: &[u8]) -> FsResult<(), D::Error> {
        if let Some(backup) = mutation::backup_boot(&mut self.dev, &mut self.block, self.fat.geometry()).await {
            self.put(backup + offset, bytes).await?;
        }
        self.put(offset, bytes).await
    }

    fn kind(&self) -> FatKind {
        self.fat.geometry().kind()
    }

    fn now(&self) -> DateTime {
        (self.options.clock())()
    }

    fn writable(&self) -> Result<(), ErrorKind> {
        if self.read_only { Err(ErrorKind::ReadOnly) } else { Ok(()) }
    }

    /// Whether a file's size, or what an interrupted operation left, is not
    /// yet written.
    fn unwritten(&self) -> bool {
        self.fat.needs_sync()
            || !self.pending.is_none()
            || self.run.is_some()
            || self.rename.is_some()
            || self.fat.unmirrored().is_some()
            || self.files.iter().any(|slot| !slot.is_free() && slot.has(FLAG_DIRTY))
    }

    /// The slot `file` names, or [`ErrorKind::InvalidHandle`].
    fn slot(&self, file: &File<'_>) -> Result<usize, ErrorKind> {
        if !file.belongs_to(self.owner) {
            return Err(ErrorKind::InvalidHandle);
        }
        match self.files.get(file.slot()) {
            Some(slot) if !slot.is_free() && slot.generation == file.generation() => Ok(file.slot()),
            _ => Err(ErrorKind::InvalidHandle),
        }
    }

    fn free_slot(&self) -> Result<usize, ErrorKind> {
        self.files.iter().position(FileSlot::is_free).ok_or(ErrorKind::LimitExceeded)
    }

    /// A slot open on the entry at `offset`.
    fn open_slot(&self, offset: u64) -> Option<usize> {
        self.files.iter().position(|slot| !slot.is_free() && slot.entry == offset)
    }

    /// Where `dir`'s slots are. A subdirectory whose first cluster does
    /// not begin with its own `.` entry was removed, and `dir` fails with
    /// [`ErrorKind::InvalidHandle`].
    async fn start(&mut self, dir: Dir) -> FsResult<DirStart, D::Error> {
        if dir.is_root() {
            return Ok(self.fat.root());
        }
        match self.dot_entry(dir.first()).await? {
            Some(_) => Ok(DirStart::Chain(dir.first())),
            None => Err(ErrorKind::InvalidHandle.into()),
        }
    }

    /// Marks the `.` entry of the directory at `first`, which nothing links
    /// any more, deleted, so that a [`Dir`] still naming it fails.
    async fn retire_dir(&mut self, first: u32) -> FsResult<(), D::Error> {
        match self.dot_entry(first).await? {
            Some(at) => self.put(at, &[raw::ENTRY_FREE]).await,
            None => Ok(()),
        }
    }

    /// The offset of the `.` entry the directory at cluster `first` begins
    /// with, if it begins with one.
    async fn dot_entry(&mut self, first: u32) -> FsResult<Option<u64>, D::Error> {
        let at = self.fat.cluster_at(first)?;
        let kind = self.kind();
        Ok(match rawio::read_slot(&mut self.dev, &mut self.block, at).await? {
            Slot::Short(entry) if entry.name() == *b".          " && entry.is_dir() && entry.first_cluster(kind) == first => Some(at),
            _ => None,
        })
    }

    /// The directory a subdirectory entry names.
    fn child(&self, entry: &ShortEntry) -> FsResult<Dir, D::Error> {
        let first = self.fat.check_cluster(entry.first_cluster(self.kind()))?;
        if self.fat.geometry().root() == RootLocation::Cluster(first) {
            return Err(ErrorKind::Corrupt.into());
        }
        Ok(Dir::new(first))
    }

    async fn lookup(&mut self, start: DirStart, name: &str) -> FsResult<Located, D::Error> {
        check_entry_name(name)?;
        Ok(self.find(start, Query::Name(name)).await?.ok_or(ErrorKind::NotFound)?)
    }

    async fn open_entry(&mut self, index: usize, offset: u64, entry: &ShortEntry, options: OpenOptions) -> FsResult<File<'mount>, D::Error> {
        if entry.is_dir() {
            return Err(ErrorKind::IsADirectory.into());
        }
        let mut flags = 0;
        for (on, flag) in [(options.is_read(), FLAG_READ), (options.is_write(), FLAG_WRITE), (options.is_append(), FLAG_APPEND)] {
            if on {
                flags |= flag;
            }
        }
        let mut slot = FileSlot {
            entry: offset,
            first: entry.first_cluster(self.kind()),
            size: entry.size(),
            pos: 0,
            at: ChainPos::NONE,
            generation: self.next_generation,
            flags,
        };
        if let Some(other) = self.open_slot(offset) {
            let other = self.files[other];
            slot.first = other.first;
            slot.size = other.size;
            slot.flags |= other.flags & FLAG_DIRTY;
        }
        self.next_generation = self.next_generation.wrapping_add(1);
        self.files[index] = slot;
        if options.is_truncate() && slot.size != 0 {
            self.files[index].flags |= FLAG_CLOSED;
            let truncated = match self.prepare().await {
                Ok(()) => self.resize(index, 0).await,
                Err(err) => Err(err),
            };
            if let Err(err) = truncated {
                self.files[index] = FileSlot::FREE;
                return Err(err);
            }
            self.files[index].flags &= !FLAG_CLOSED;
        }
        Ok(File::new(self.owner, index as u8, slot.generation))
    }

    /// Records a file's new first cluster, size and chain position in
    /// every slot open on it.
    fn record(&mut self, index: usize, first: u32, size: u32, at: ChainPos) {
        let entry = self.files[index].entry;
        for slot in self.files.iter_mut() {
            if !slot.is_free() && slot.entry == entry {
                if slot.first != first {
                    slot.at = ChainPos::NONE;
                }
                slot.first = first;
                slot.size = size;
                slot.flags |= FLAG_DIRTY;
            }
        }
        self.files[index].at = at;
    }

    /// Writes the size, first cluster and modification time a slot holds
    /// to its entry, when the entry lacks them.
    async fn publish(&mut self, index: usize) -> FsResult<(), D::Error> {
        if !self.files[index].has(FLAG_DIRTY) {
            return Ok(());
        }
        self.writable()?;
        if matches!(self.pending.owner, Owner::Truncate(_) | Owner::Cut { .. }) {
            self.recover().await?;
        }
        let state = self.files[index];
        if !state.has(FLAG_DIRTY) {
            return Ok(());
        }
        let mut entry = dirs::read_short(&mut self.dev, &mut self.block, state.entry).await?;
        entry.set_size(state.size);
        entry.set_first_cluster(self.kind(), state.first);
        let (date, time, _) = date::encode(self.now(), self.options.utc_offset());
        entry.set_modified(date, time);
        entry.set_accessed_date(date);
        entry.set_attributes(entry.attributes() | raw::ATTR_ARCHIVE);
        self.put(state.entry, &entry.encode()).await?;
        for slot in self.files.iter_mut() {
            if !slot.is_free() && slot.entry == state.entry {
                slot.flags &= !FLAG_DIRTY;
            }
        }
        Ok(())
    }

    /// Publishes the slots open on the entry at `offset`.
    async fn publish_entry(&mut self, offset: u64) -> FsResult<(), D::Error> {
        match self.open_slot(offset) {
            Some(index) => self.publish(index).await,
            None => Ok(()),
        }
    }

    /// Writes `count` bytes of `data`, or zeros, at `pos` of the file in
    /// slot `index`, growing it and zero-filling a gap past its end.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat::embedded", level = "trace", skip_all, fields(index = index, pos = pos, count = count)))]
    async fn write_at(&mut self, index: usize, pos: u64, data: Option<&[u8]>, count: usize) -> FsResult<(), D::Error> {
        let state = self.files[index];
        let end = pos + count as u64;
        let (first, mut hint) = self.cover(&state, end).await?;
        let old = state.size as u64;
        for (at, len, data) in mutation::write_regions(old, pos, count as u64, data) {
            match self.fill(first, hint, at, data, len as usize).await {
                Ok(last) => hint = last,
                Err(err) => {
                    let _ = self.recover().await;
                    return Err(err);
                }
            }
        }
        self.record(index, first, old.max(end) as u32, hint);
        self.pending = Pending::NONE;
        Ok(())
    }

    /// Changes the size of the file in slot `index` to `len`.
    async fn resize(&mut self, index: usize, len: u64) -> FsResult<(), D::Error> {
        debug_assert!(len <= MAX_FILE_SIZE);
        let state = self.files[index];
        let old = state.size as u64;
        if len > old {
            return self.write_at(index, old, None, (len - old) as usize).await;
        }
        if len == old {
            return Ok(());
        }
        let cluster_size = self.fat.geometry().cluster_size();
        let bytes = len as u32;
        let keep = (bytes >> self.fat.geometry().cluster_shift()) + u32::from(bytes & (cluster_size - 1) != 0);
        let first = if keep == 0 { 0 } else { state.first };
        if keep == 0 && state.first != 0 {
            self.pending = Pending::chain(state.first, Owner::Truncate(state.entry));
        }
        let cut = mutation::fat_chain_cut(&mut self.dev, &mut self.block, &self.fat, state.first, keep).await?;
        let mut entry = dirs::read_short(&mut self.dev, &mut self.block, state.entry).await?;
        entry.set_size(len as u32);
        entry.set_first_cluster(self.kind(), first);
        let (date, time, _) = date::encode(self.now(), self.options.utc_offset());
        entry.set_modified(date, time);
        entry.set_accessed_date(date);
        entry.set_attributes(entry.attributes() | raw::ATTR_ARCHIVE);
        if let Some((tail, next)) = cut {
            self.pending = Pending::chain(next, Owner::Cut { entry: state.entry, size: len as u32, tail });
        }
        self.put(state.entry, &entry.encode()).await?;
        if let Some((last, next)) = cut {
            self.pending = Pending::chain(next, Owner::Tail(last));
        }
        self.record_shrink(state.entry, first, bytes);
        if state.first == 0 {
            self.pending = Pending::NONE;
            return Ok(());
        }
        if let Some((last, next)) = cut {
            let end = self.kind().end_of_chain();
            self.set_fat(last, end).await?;
            return self.free_chain(next).await;
        }
        if keep == 0 {
            return self.free_chain(state.first).await;
        }
        Ok(())
    }

    /// Extends a file's chain to hold `end` bytes, linking the new
    /// clusters, which stay pending until the caller records the size.
    /// Returns the first cluster and a position for writing.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat::embedded", level = "trace", skip_all, fields(end = end)))]
    async fn cover(&mut self, state: &FileSlot, end: u64) -> FsResult<(u32, ChainPos), D::Error> {
        debug_assert!(end <= MAX_FILE_SIZE);
        let cluster_size = self.fat.geometry().cluster_size();
        let bytes = end as u32;
        let need = (bytes >> self.fat.geometry().cluster_shift()) + u32::from(bytes & (cluster_size - 1) != 0);
        if need == 0 {
            return Ok((state.first, state.at));
        }
        if state.first == 0 {
            self.pending = Pending::chain(0, Owner::First(state.entry));
            let head = self.allocate(need).await?;
            let linked = match dirs::read_short(&mut self.dev, &mut self.block, state.entry).await {
                Ok(mut entry) => {
                    entry.set_first_cluster(self.kind(), head);
                    self.put(state.entry, &entry.encode()).await
                }
                Err(err) => Err(err),
            };
            if let Err(err) = linked {
                let _ = self.recover().await;
                return Err(err);
            }
            return Ok((head, ChainPos::NONE));
        }
        let reached = rawio::walk(&mut self.dev, &mut self.block, &self.fat, state.first, state.at, need - 1).await?;
        if reached.index() + 1 >= need {
            return Ok((state.first, reached));
        }
        let tail = reached.cluster();
        self.pending = Pending::chain(0, Owner::Tail(tail));
        let count = need - 1 - reached.index();
        if count == 1 {
            let result = rawio::allocate_after(&mut self.dev, &mut self.block, &mut self.fat, &mut self.pending.held, tail).await;
            if let Err(err) = self.note(result) {
                let _ = self.recover().await;
                return Err(err);
            }
        } else {
            let added = self.allocate(count).await?;
            if let Err(err) = self.set_fat(tail, added).await {
                let _ = self.recover().await;
                return Err(err);
            }
        }
        Ok((state.first, reached))
    }

    /// Allocates a chain of `count` clusters into the pending chain and
    /// returns its first cluster. On failure what was taken is freed.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat::embedded", level = "trace", skip_all, fields(count = count)))]
    async fn allocate(&mut self, count: u32) -> FsResult<u32, D::Error> {
        let result = rawio::allocate_run(&mut self.dev, &mut self.block, &mut self.fat, Some(&mut self.pending.held), count).await;
        match self.note(result) {
            Ok(head) => Ok(head),
            Err(err) => {
                let _ = self.recover().await;
                Err(err)
            }
        }
    }

    /// Allocates a chain of `count` zeroed clusters one by one into the
    /// pending chain and returns its first cluster.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat::embedded", level = "trace", skip_all, fields(count = count)))]
    async fn allocate_zeroed(&mut self, count: u32) -> FsResult<u32, D::Error> {
        let result = mutation::allocate_zeroed(
            &mut self.dev, &mut self.block, &mut self.fat, &mut self.pending.held, count, None::<fn()>,
        ).await;
        self.note(result)
    }

    /// Frees the chain at `first`, which nothing links any more, and
    /// clears the pending chain.
    async fn free_chain(&mut self, first: u32) -> FsResult<(), D::Error> {
        self.pending.owner = Owner::None;
        let result = rawio::free_chain(&mut self.dev, &mut self.block, &mut self.fat, &mut self.pending.held, first).await;
        self.note(result)?;
        self.pending = Pending::NONE;
        Ok(())
    }

    /// Writes `len` bytes of `data`, or zeros, at byte `pos` of the chain at
    /// `first`, and returns the position of the last cluster written.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::fat::embedded", level = "trace", skip_all, fields(first = first, pos = pos, len = len)))]
    async fn fill(&mut self, first: u32, hint: ChainPos, pos: u64, data: Option<&[u8]>, len: usize) -> FsResult<ChainPos, D::Error> {
        if len == 0 {
            return Ok(hint);
        }
        self.begin_write().await?;
        let mut hint = hint;
        let mut done = 0;
        while done < len {
            let at = (pos + done as u64) as u32;
            let (offset, n) = mutation::fat_span(&mut self.dev, &mut self.block, &self.fat, first, &mut hint, at, len - done).await?;
            let result = match data {
                Some(data) => rawio::write_bytes(&mut self.dev, &mut self.block, offset, &data[done..done + n]).await,
                None => rawio::write_zeros(&mut self.dev, &mut self.block, offset, n).await,
            };
            self.note(result)?;
            done += n;
        }
        Ok(hint)
    }

    /// Creates the entry `text` in `dir`: a directory's zeroed cluster with
    /// `.` and `..` first, then the name. Returns the short entry and its
    /// offset.
    async fn create_entry(
        &mut self,
        dir: DirStart,
        text: &str,
        is_dir: bool,
        attrs: &SetAttr,
    ) -> FsResult<(u64, ShortEntry), D::Error> {
        let new = NewName::new(text, self.options.code_page(), self.options.fold())?;
        let plan = self.plan(dir, text, true, &new, Skip::default()).await?;
        let now = self.now();
        let kind = self.kind();
        let mut entry = new_entry(plan.short, plan.nt_case, is_dir, attrs, now, self.options.utc_offset());
        self.grow(&plan).await?;
        let last = plan.short_slot();
        let mut walk = DirWalk::new(dir);
        let offset = rawio::slot_offset(&mut self.dev, &mut self.block, &self.fat, &mut walk, last)
            .await?
            .ok_or(ErrorKind::Corrupt)?;
        if is_dir {
            self.pending = Pending::chain(0, Owner::Entry(offset));
            let made = match self.allocate_zeroed(1).await {
                Ok(first) => {
                    entry.set_first_cluster(kind, first);
                    let raw = dirs::dot_entries(entry, kind, dirs::parent_cluster(&self.fat, dir));
                    match self.fat.cluster_at(first) {
                        Ok(at) => self.put(at, &raw).await,
                        Err(kind) => Err(kind.into()),
                    }
                }
                Err(err) => Err(err),
            };
            if let Err(err) = made {
                let _ = self.recover().await;
                return Err(err);
            }
        }
        if let Err(err) = self.insert_entry(dir, &new, &plan, &entry).await {
            let _ = self.recover().await;
            return Err(err);
        }
        self.pending = Pending::NONE;
        Ok((offset, entry))
    }

    outline! {
        /// Finds room for `new` in `dir` and picks its short name. With
        /// `check_exists`, an entry matching `text` fails with
        /// [`ErrorKind::AlreadyExists`]. The short names `skip` covers do
        /// not count as taken.
        async fn plan(&mut self, dir: DirStart, text: &str, check_exists: bool, new: &NewName<'_>, skip: Skip) -> FsResult<Plan, D::Error> {
            let (code_page, fold) = (self.options.code_page(), self.options.fold());
            let (plan, _, _) = dirs::plan(
                &mut self.dev, &mut self.block, &self.fat, dir, text, new, code_page, fold,
                |_, offset| if skip.covers(offset) { SlotUse::IgnoreName } else { SlotUse::CheckName },
                &mut (),
                |(), _, entry, units| {
                    if check_exists && entry.is_visible() && matches(text, units, entry, code_page, fold) {
                        return Err(ErrorKind::AlreadyExists);
                    }
                    Ok(())
                },
                |(), _, _, _, _| {},
            ).await?;
            Ok(plan)
        }
    }

    /// Appends the zeroed clusters `plan` needs to its directory.
    async fn grow(&mut self, plan: &Plan) -> FsResult<(), D::Error> {
        if plan.grow == 0 {
            return Ok(());
        }
        self.pending = Pending::chain(0, Owner::Cluster(plan.tail));
        let grown = match self.allocate_zeroed(plan.grow).await {
            Ok(grown) => self.set_fat(plan.tail, grown).await,
            Err(err) => Err(err),
        };
        if let Err(err) = grown {
            let _ = self.recover().await;
            return Err(err);
        }
        self.pending = Pending::NONE;
        Ok(())
    }

    /// Writes `entry` and the long name of `new` into the run `plan` found
    /// and returns the short entry's offset.
    async fn insert_entry(&mut self, dir: DirStart, new: &NewName<'_>, plan: &Plan, entry: &ShortEntry) -> FsResult<u64, D::Error> {
        let last = plan.short_slot();
        let mut walk = DirWalk::new(dir);
        let offset = rawio::slot_offset(&mut self.dev, &mut self.block, &self.fat, &mut walk, last)
            .await?
            .ok_or(ErrorKind::Corrupt)?;
        self.run = Some(Run { dir, first: plan.start, short: last });
        let mut walk = DirWalk::new(dir);
        let mut written = 0;
        self.begin_write().await?;
        let rename = &mut self.rename;
        let result = dirs::write_name(
            &mut self.dev, &mut self.block, &self.fat, &mut walk, plan, (new, entry),
            (&mut written, rename.as_mut().map(|rename| &mut rename.phase)),
        ).await;
        self.note(result)?;
        self.run = None;
        Ok(offset)
    }

    async fn ensure_empty_dir(&mut self, entry: &ShortEntry) -> FsResult<(), D::Error> {
        let first = self.fat.check_cluster(entry.first_cluster(self.kind()))?;
        if !dirs::is_empty(&mut self.dev, &mut self.block, &self.fat, DirStart::Chain(first)).await? {
            return Err(ErrorKind::DirectoryNotEmpty.into());
        }
        Ok(())
    }

    /// Removes an entry and frees its clusters: the short entry first,
    /// then its long name, then the chain.
    async fn remove_located(&mut self, dir: DirStart, found: &Located) -> FsResult<(), D::Error> {
        if self.open_slot(found.offset).is_some() {
            return Err(ErrorKind::Busy.into());
        }
        self.invalidate_listings();
        let first = found.entry.first_cluster(self.kind());
        if first != 0 {
            let owner = if found.entry.is_dir() { Owner::RemovedDir(found.offset) } else { Owner::Entry(found.offset) };
            self.pending = Pending::chain(first, owner);
        }
        self.run = Some(Run { dir, first: found.first, short: found.slot });
        self.put(found.offset, &[raw::ENTRY_FREE]).await?;
        self.clear(dir, found.first, found.slot).await?;
        self.run = None;
        if first != 0 {
            if found.entry.is_dir() {
                self.retire_dir(first).await?;
            }
            self.free_chain(first).await?;
        }
        Ok(())
    }

    outline! {
        /// Marks the short entry at `offset` and the slots of `run` before
        /// it deleted.
        async fn clear_entry(&mut self, offset: u64, run: Run) -> FsResult<(), D::Error> {
            self.put(offset, &[raw::ENTRY_FREE]).await?;
            self.clear(run.dir, run.first, run.short).await
        }
    }

    /// Marks slots `from..to` of `dir` deleted.
    async fn clear(&mut self, dir: DirStart, from: u32, to: u32) -> FsResult<(), D::Error> {
        if from < to {
            self.begin_write().await?;
        }
        let result = rawio::clear_slots(&mut self.dev, &mut self.block, &self.fat, dir, from, to).await;
        self.note(result)
    }

    async fn set_dot_dot(&mut self, dir: u32, parent: u32) -> FsResult<(), D::Error> {
        let (at, mut entry) = dirs::dot_dot_entry(&mut self.dev, &mut self.block, &self.fat, dir).await?;
        entry.set_first_cluster(self.kind(), parent);
        self.put(at, &entry.encode()).await
    }

    /// Whether `dir` is the directory starting at `ancestor` or below it.
    async fn is_within(&mut self, dir: DirStart, ancestor: u32) -> FsResult<bool, D::Error> {
        dirs::is_within(&mut self.dev, &mut self.block, &self.fat, dir, ancestor,
            MAX_DEPTH, ErrorKind::LimitExceeded).await
    }

    /// The first entry of `start` that `query` matches.
    async fn find(&mut self, start: DirStart, query: Query<'_>) -> FsResult<Option<Located>, D::Error> {
        let (code_page, fold, kind) = (self.options.code_page(), self.options.fold(), self.kind());
        let mut walk = DirWalk::new(start);
        let mut slot = 0;
        let mut long = Assembler::new();
        while let Some(found) = dirs::next_visible(&mut self.dev, &mut self.block, &self.fat, &mut walk, &mut slot, &mut long).await? {
            let units = long.finish(found.entry.lfn_checksum());
            let named = units.is_some();
            let units = units.filter(|units| !units.is_empty());
            let (hit, exact) = match query {
                Query::Name(name) => (
                    matches(name, units, &found.entry, code_page, fold),
                    is_exact(name, units, &found.entry, code_page),
                ),
                Query::Any => (true, false),
                Query::Dir(first) => (found.entry.is_dir() && found.entry.first_cluster(kind) == first, false),
            };
            if hit {
                return Ok(Some(Located {
                    first: if named { found.long_start } else { found.slot },
                    slot: found.slot,
                    offset: found.offset,
                    entry: found.entry,
                    exact,
                }));
            }
        }
        Ok(None)
    }

    /// The short entry at `offset`, unless the slot holds something else,
    /// the volume label or a `.` or `..` entry.
    async fn visible_at(&mut self, offset: u64) -> FsResult<Option<ShortEntry>, D::Error> {
        dirs::visible_short(&mut self.dev, &mut self.block, offset).await
    }

    async fn put(&mut self, offset: u64, data: &[u8]) -> FsResult<(), D::Error> {
        if !data.is_empty() {
            self.begin_write().await?;
            mutation::fat_barrier(&mut self.dev, &self.fat, &mut self.read_only).await?;
        }
        let result = rawio::write_bytes(&mut self.dev, &mut self.block, offset, data).await;
        self.note(result)
    }

    async fn set_fat(&mut self, cluster: u32, value: u32) -> FsResult<(), D::Error> {
        let result = rawio::set(&mut self.dev, &mut self.block, &mut self.fat, cluster, value).await;
        self.note(result)
    }

    async fn begin_write(&mut self) -> FsResult<(), D::Error> {
        let result = rawio::begin_write(&mut self.dev, &mut self.block, &mut self.fat).await;
        self.note(result)
    }

    /// Marks the volume read-only when the device refused a write.
    fn note<R>(&mut self, result: FsResult<R, D::Error>) -> FsResult<R, D::Error> {
        crate::note_refusal(&mut self.read_only, result)
    }

    /// Checks that the volume is writable and finishes what an interrupted
    /// operation left.
    async fn prepare(&mut self) -> FsResult<(), D::Error> {
        self.writable()?;
        self.recover().await
    }

    /// Copies FAT entries an interrupted write did not mirror, clears
    /// long-name slots it left without their short entry, and frees the
    /// clusters it held unless it linked them where they stay. What cannot
    /// be finished because the volume is corrupt is dropped.
    async fn recover(&mut self) -> FsResult<(), D::Error> {
        match self.finish_interrupted().await {
            Err(err) if err.kind() == ErrorKind::Corrupt => {
                self.fat.preserve_dirty();
                self.fat.forget_unmirrored();
                self.run = None;
                self.rename = None;
                self.pending = Pending::NONE;
                Ok(())
            }
            other => other,
        }
    }

    async fn finish_interrupted(&mut self) -> FsResult<(), D::Error> {
        if self.fat.unmirrored().is_some() {
            let mirrored = rawio::mirror(&mut self.dev, &mut self.block, &mut self.fat).await;
            self.note(mirrored)?;
        }
        self.finish_rename().await?;
        if let Some(run) = self.run {
            if dirs::unpublished_short(&mut self.dev, &mut self.block, &self.fat, run).await?.is_some() {
                self.clear(run.dir, run.first, run.short).await?;
            }
            self.run = None;
        }
        if self.pending.is_none() {
            self.pending = Pending::NONE;
            return Ok(());
        }
        let pending = self.pending;
        let head = pending.held.head();
        let linked = head != 0 && self.links(pending.owner, head).await?;
        let keep = match pending.owner {
            Owner::Cluster(_) | Owner::Entry(_) => linked,
            Owner::Truncate(entry) => !self.shrunk(entry, 0).await?,
            Owner::RemovedDir(_) => {
                if !linked {
                    self.retire_dir(head).await?;
                }
                linked
            }
            Owner::Tail(tail) | Owner::Cut { tail, .. } => {
                let landed = match pending.owner {
                    Owner::Cut { entry, size, .. } => self.shrunk(entry, size).await?,
                    _ => true,
                };
                if landed && linked {
                    let end = self.kind().end_of_chain();
                    self.set_fat(tail, end).await?;
                }
                !landed
            }
            Owner::First(offset) => {
                if linked {
                    let mut entry = dirs::read_short(&mut self.dev, &mut self.block, offset).await?;
                    entry.set_first_cluster(self.kind(), 0);
                    self.put(offset, &entry.encode()).await?;
                }
                false
            }
            Owner::None => false,
        };
        if !keep {
            self.pending.owner = Owner::None;
            self.reclaim(pending.held).await?;
        }
        self.pending = Pending::NONE;
        Ok(())
    }

    fn invalidate_listings(&mut self) {
        self.listing_generation = self.listing_generation.saturating_add(1);
    }

    async fn finish_rename(&mut self) -> FsResult<(), D::Error> {
        let Some(mut rename) = self.rename else { return Ok(()); };
        self.invalidate_listings();
        rename.phase = dirs::recover_rename(
            &mut self.dev, &mut self.block, rename.phase, rename.destination, &rename.expected,
        ).await?;
        self.rename = Some(rename);
        if rename.phase == RenamePhase::RollingBack {
            if let Some(run) = self.run {
                self.clear(run.dir, run.first, run.short + 1).await?;
            }
            if rename.old_end != 0 {
                self.put(rename.old_end, &[raw::ENTRY_END]).await?;
            }
            self.run = None;
            self.rename = None;
            return Ok(());
        }
        if rename.new_end != 0 {
            self.put(rename.new_end, &[raw::ENTRY_END]).await?;
        }
        if rename.directory != 0 {
            self.set_dot_dot(rename.directory, rename.parent).await?;
        }
        for slot in self.files.iter_mut() {
            if !slot.is_free() && slot.entry == rename.source_offset {
                slot.entry = rename.destination;
            }
        }
        let target = rename.target;
        let destination = match rename.parent {
            0 => self.fat.root(),
            parent => DirStart::Chain(parent),
        };
        if target.offset != 0 {
            self.clear_entry(target.offset, Run { dir: destination, first: target.first as u32, short: target.short as u32 }).await?;
        }
        self.clear_entry(rename.source_offset, rename.source).await?;
        self.run = None;
        self.rename = None;
        if target.cluster != 0 {
            self.pending = Pending::chain(target.cluster, Owner::None);
            if self.fat.is_cluster(target.cluster) && rename.expected[11] & raw::ATTR_DIRECTORY != 0 {
                self.pending.owner = Owner::RemovedDir(target.offset);
                self.retire_dir(target.cluster).await?;
                self.pending.owner = Owner::None;
            }
            self.reclaim(self.pending.held).await?;
            self.pending = Pending::NONE;
        }
        Ok(())
    }

    /// Whether the short entry at `offset` records the `size` an
    /// interrupted shrink wrote. The open files of that entry then take it,
    /// as the shrink would have given them.
    async fn shrunk(&mut self, offset: u64, size: u32) -> FsResult<bool, D::Error> {
        let Some(entry) = self.visible_at(offset).await? else { return Ok(false) };
        let first = entry.first_cluster(self.kind());
        if entry.size() != size || (size == 0 && first != 0) {
            return Ok(false);
        }
        self.record_shrink(offset, first, size);
        Ok(true)
    }

    fn record_shrink(&mut self, offset: u64, first: u32, size: u32) {
        for slot in &mut self.files {
            if !slot.is_free() && slot.entry == offset {
                slot.first = first;
                slot.size = size;
                slot.flags &= !FLAG_DIRTY;
                slot.at = ChainPos::NONE;
            }
        }
    }

    /// Whether `owner` links the chain at `head` on disk.
    async fn links(&mut self, owner: Owner, head: u32) -> FsResult<bool, D::Error> {
        let kind = self.kind();
        Ok(match owner {
            Owner::None | Owner::Truncate(_) => false,
            Owner::Cluster(prev) | Owner::Tail(prev) | Owner::Cut { tail: prev, .. } => {
                self.fat.is_cluster(prev)
                    && rawio::get(&mut self.dev, &mut self.block, &self.fat, prev).await? & kind.mask() == head
            }
            Owner::Entry(offset) | Owner::First(offset) | Owner::RemovedDir(offset) => {
                self.visible_at(offset).await?.is_some_and(|entry| entry.first_cluster(kind) == head)
            }
        })
    }

    /// Frees the clusters of a chain from `head` for as long as they are
    /// allocated. `keep` stays pending once the chain ends.
    async fn reclaim(&mut self, held: Held) -> FsResult<(), D::Error> {
        mutation::reclaim(
            &mut self.dev, &mut self.block, mutation::Allocation::Fat(&mut self.fat),
            &mut self.read_only, held, |held| self.pending = Pending { held, owner: Owner::None },
        ).await
    }
}

}
