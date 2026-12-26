use super::storage::BlockDevice;
use super::{Container, FileSystem};
use crate::types::filesystem::{self, DirectoryEntryRecord, FileExtentRecord, XattrRecord};
use crate::types::{ContainerSuperblock, InodeRecord, VolumeSuperblock};
use crate::{Detail, VolumeSelector};
use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::vec::Vec;
use hadris_fs::{
    Capabilities, CaseRule, Charset, DateTime, DirCursor, DirEntry, Error, ErrorKind, Field,
    FileType, FsResult, FsStats, Metadata, MountError, MountOptions, Name, NameError, NodeId,
    OpenMode, Owner, Permissions, Stored,
};
#[cfg(feature = "write")]
use hadris_fs::{RenameMode, SetAttr};

fn file_type<E>(inode: &InodeRecord) -> FsResult<FileType, E> {
    match inode.mode & 0o170000 {
        0o100000 => Ok(FileType::File),
        0o040000 => Ok(FileType::Dir),
        0o120000 => Ok(FileType::Symlink),
        0o020000 => Ok(FileType::CharDevice),
        0o060000 => Ok(FileType::BlockDevice),
        0o010000 => Ok(FileType::Fifo),
        0o140000 => Ok(FileType::Socket),
        _ => Err(Error::new(ErrorKind::Corrupt, "invalid APFS inode mode")),
    }
}

/// The directory entry type an inode's mode implies (`DT_*`).
const fn entry_type(kind: FileType) -> u16 {
    match kind {
        FileType::File => 8,
        FileType::Dir => 4,
        FileType::Symlink => 10,
        FileType::CharDevice => 2,
        FileType::BlockDevice => 6,
        FileType::Fifo => 1,
        FileType::Socket => 12,
        _ => 0,
    }
}

/// The metadata listed for an entry whose node cannot be described: the
/// type its directory record holds and nothing else.
fn damaged(flags: u16) -> Metadata {
    let kind = match flags & filesystem::DREC_TYPE_MASK {
        4 => FileType::Dir,
        10 => FileType::Symlink,
        2 => FileType::CharDevice,
        6 => FileType::BlockDevice,
        1 => FileType::Fifo,
        12 => FileType::Socket,
        _ => FileType::File,
    };
    Metadata::new(kind, Permissions::new(0))
}

fn timestamp<E>(nanoseconds: u64) -> FsResult<DateTime, E> {
    Ok(
        DateTime::from_unix_seconds((nanoseconds / 1_000_000_000) as i64)?
            .with_nanoseconds((nanoseconds % 1_000_000_000) as u32)?,
    )
}

fn selection_error<E>(kind: ErrorKind, message: &'static str) -> Error<E> {
    Error::new(kind, message).with_detail(Detail::VolumeSelection.code())
}

/// Whether an error reports a resource failure rather than a record that
/// cannot be used. Such an error reaches the caller instead of being reported
/// as a damaged node.
fn is_resource(kind: ErrorKind) -> bool {
    matches!(kind, ErrorKind::Io | ErrorKind::LimitExceeded)
}

/// One directory record; `name` holds the on-disk bytes.
#[derive(Debug)]
struct Entry {
    file_id: u64,
    flags: u16,
    name: Vec<u8>,
}

/// The reason a directory entry cannot describe the inode it names, or
/// `None`: the type the entry records must agree with the inode's mode, and a
/// directory's own parent must be the directory the entry appears in.
fn entry_damage(parent: u64, flags: u16, inode: &InodeRecord) -> Option<&'static str> {
    let Ok(kind) = file_type::<()>(inode) else {
        return None;
    };
    let recorded = flags & filesystem::DREC_TYPE_MASK;
    if recorded != 0 && recorded != entry_type(kind) {
        return Some("APFS directory entry type disagrees with inode");
    }
    if kind.is_dir() && (inode.parent_id != parent || inode.id == parent) {
        return Some("APFS directory parent disagrees with inode");
    }
    None
}

const RECENT_NODES: usize = 512;

#[derive(Debug, Default)]
struct Pins {
    lookups: u64,
    opens: u64,
    #[cfg(feature = "write")]
    removed: bool,
}

/// Node records read on demand and kept for the nodes in use.
///
/// A record that cannot be used damages only the node it describes: such a
/// node stays listed and fails `stat`, `read`, `open` and `readlink` with the
/// reason in `damaged`. `limit` caps how many nodes may be held at once; an
/// operation that needs one more fails with `LimitExceeded`.
#[derive(Debug, Default)]
struct Nodes {
    limit: Option<usize>,
    recent: VecDeque<u64>,
    pins: BTreeMap<u64, Pins>,
    inodes: BTreeMap<u64, InodeRecord>,
    damaged: BTreeMap<u64, &'static str>,
    directories: BTreeMap<u64, Vec<Entry>>,
    extents: BTreeMap<u64, Vec<FileExtentRecord>>,
    symlinks: BTreeMap<u64, Option<(u16, Vec<u8>)>>,
}

impl Nodes {
    fn new(limit: Option<usize>) -> Self {
        Self {
            limit,
            ..Self::default()
        }
    }

    fn touch(&mut self, node: u64) {
        if self.limit.is_some()
            || self.pins.contains_key(&node)
            || self.recent.back() == Some(&node)
        {
            return;
        }
        if let Some(index) = self.recent.iter().position(|&id| id == node) {
            self.recent.remove(index);
        } else if self.recent.len() == RECENT_NODES
            && let Some(oldest) = self.recent.pop_front()
        {
            self.release(oldest);
        }
        self.recent.push_back(node);
    }

    fn pin(&mut self, node: u64) -> &mut Pins {
        self.recent.retain(|&id| id != node);
        self.pins.entry(node).or_default()
    }

    fn forget(&mut self, node: u64, count: u64) {
        if count == 0 {
            return;
        }
        if let Some(pins) = self.pins.get_mut(&node) {
            pins.lookups = pins.lookups.saturating_sub(count);
            if pins.lookups != 0 || pins.opens != 0 {
                return;
            }
            self.pins.remove(&node);
        }
        self.release(node);
    }

    fn close(&mut self, node: u64) {
        if let Some(pins) = self.pins.get_mut(&node) {
            pins.opens = pins.opens.saturating_sub(1);
            if pins.lookups == 0 && pins.opens == 0 {
                self.pins.remove(&node);
                if self.limit.is_some() {
                    self.release(node);
                } else {
                    self.touch(node);
                }
            }
        }
    }

    /// Records why a node cannot be used.
    fn record(&mut self, node: u64, reason: &'static str) {
        self.touch(node);
        self.damaged.insert(node, reason);
    }

    /// Records why a node cannot be used and returns the error to report.
    fn damage<E>(&mut self, node: u64, reason: &'static str) -> Error<E> {
        self.record(node, reason);
        Error::new(ErrorKind::Corrupt, reason)
    }

    fn cached(&self, node: u64) -> bool {
        self.inodes.contains_key(&node) || self.damaged.contains_key(&node)
    }

    /// How many nodes count against `limit`: those with records held and
    /// those only pinned.
    fn held(&self) -> usize {
        let pinned = self.pins.keys().filter(|id| !self.cached(**id)).count();
        self.inodes.len() + self.damaged.len() + pinned
    }

    /// Fails with `LimitExceeded` when reading a node's records would hold
    /// more nodes than `limit` allows. A pinned node already has its place.
    fn reserve<E>(&mut self, node: u64) -> FsResult<(), E> {
        self.touch(node);
        if self.cached(node) || self.pins.contains_key(&node) {
            return Ok(());
        }
        match self.limit {
            Some(limit) if self.held() >= limit => Err(ErrorKind::LimitExceeded.into()),
            _ => Ok(()),
        }
    }

    #[cfg(feature = "write")]
    fn invalidate(&mut self, node: u64) {
        self.release(node);
    }

    /// Drops everything held for `node`.
    fn release(&mut self, node: u64) {
        self.recent.retain(|&id| id != node);
        if let Some(inode) = self.inodes.remove(&node) {
            self.extents.remove(&inode.private_id);
        }
        self.directories.remove(&node);
        self.extents.remove(&node);
        self.symlinks.remove(&node);
        self.damaged.remove(&node);
    }

    fn entries(&self, dir: u64) -> &[Entry] {
        self.directories.get(&dir).map_or(&[], Vec::as_slice)
    }

    fn extents(&self, stream: u64) -> &[FileExtentRecord] {
        self.extents.get(&stream).map_or(&[], Vec::as_slice)
    }

    /// Returns a symlink target recorded for `inode`.
    fn target<E>(&self, inode: u64) -> FsResult<&[u8], E> {
        symlink_target(self.symlinks.get(&inode).and_then(Option::as_ref))
    }
}

/// The target a symlink's attribute holds.
fn symlink_target<E>(attribute: Option<&(u16, Vec<u8>)>) -> FsResult<&[u8], E> {
    let (flags, data) =
        attribute.ok_or_else(|| Error::new(ErrorKind::Corrupt, "APFS symlink target missing"))?;
    if flags & filesystem::XATTR_DATA_EMBEDDED == 0 {
        return Err(crate::ApfsError::Unsupported("symlink target stored in a data stream").into());
    }
    let target = data.strip_suffix(&[0]).unwrap_or(data);
    if target.contains(&0) {
        return Err(Error::new(
            ErrorKind::Corrupt,
            "APFS symlink target contains NUL",
        ));
    }
    Ok(target)
}

/// A file's size and the bytes its extents allocate.
fn extent_sizes<E>(inode: &InodeRecord, extents: &[FileExtentRecord]) -> FsResult<(u64, u64), E> {
    let allocated = extents
        .iter()
        .filter(|extent| extent.physical_block != 0)
        .try_fold(0u64, |total, extent| total.checked_add(extent.length))
        .ok_or(ErrorKind::Corrupt)?;
    Ok((filesystem::stream_size(inode, extents), allocated))
}

io_transform! {

/// APFS volume driver implementing the shared filesystem contract.
///
/// Node identifiers are stable APFS inode identifiers. The driver owns one
/// container and selects one volume from its newest checkpoint. It reads a
/// node's records when an operation first needs them and keeps them for the
/// nodes in use, so mounting a large volume does not read the whole
/// filesystem tree. File data is read with one APFS block of scratch space
/// regardless of file length. The default mount evicts old unpinned records
/// after 512 recently used nodes. `MountOptions::with_node_limit` caps how many
/// nodes may be held; an operation that needs one more fails with
/// `LimitExceeded`. Optional features enable compression and software-encrypted
/// volumes.
///
/// A record that cannot be used damages only its node: the entry is listed
/// with the type its directory record holds, and `stat`, `open`, `read` and
/// `readlink` on the node return the error. Names are exposed as their
/// on-disk bytes, without UTF-8 validation or a 255-byte limit.
///
/// The usual mount constructors remain read-only. With `write`, explicit
/// writable mounts validate the supported single-volume, unencrypted layout.
/// Each mutation publishes a durable checkpoint before returning.
#[non_exhaustive]
pub struct ApfsFs<D> {
    container: Container<D>,
    checkpoint: ContainerSuperblock,
    volume: VolumeSuperblock,
    nodes: Nodes,
    #[cfg(feature = "write")]
    writable: bool,
    #[cfg(feature = "write")]
    clock: core::panic::AssertUnwindSafe<&'static dyn hadris_fs::Clock>,
}

impl<D: core::fmt::Debug> core::fmt::Debug for ApfsFs<D> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut s = f.debug_struct("ApfsFs");
        s.field("container", &self.container)
            .field("checkpoint", &self.checkpoint)
            .field("volume", &self.volume)
            .field("nodes", &self.nodes);
        #[cfg(feature = "write")]
        s.field("writable", &self.writable);
        s.finish_non_exhaustive()
    }
}

impl<D: BlockDevice> ApfsFs<D> {
    /// Mounts the sole volume in the container's newest checkpoint.
    ///
    /// Containers with no volumes fail with `NotFound`; multiple volumes
    /// require [`Self::mount_volume`] and fail with `InvalidInput`. Container
    /// or selected-volume incompatible features this reader cannot read fail
    /// with `Unsupported` and [`Detail::Feature`]; see
    /// [`ContainerSuperblock::check_incompatible_features`] and
    /// [`VolumeSuperblock::check_incompatible_features`].
    /// Mount failures return the device for inspection or retry.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::NotFound`] for an empty container or
    /// [`ErrorKind::InvalidInput`] for ambiguous selection. Unsupported
    /// features, damaged metadata, node limits, and device failures also
    /// return errors. The device is retained in [`MountError`].
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::apfs", level = "trace", skip_all))]
    pub async fn mount(device: D, options: MountOptions) -> Result<Self, MountError<D, D::Error>> {
        Self::mount_selected(device, options, None, None, None, false).await
    }

    /// Mounts exactly one volume selected by index, object identifier, UUID or
    /// exact name. Missing selectors fail with `NotFound`; duplicate matches
    /// fail with `InvalidInput`. Names are case sensitive for selection.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::NotFound`] if the selector matches no volume,
    /// or [`ErrorKind::InvalidInput`] if it matches more than one. Other
    /// mount failures are as documented on [`mount`](Self::mount), and
    /// retain the device in [`MountError`].
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::apfs", level = "trace", skip_all))]
    pub async fn mount_volume(
        device: D,
        options: MountOptions,
        selector: VolumeSelector<'_>,
    ) -> Result<Self, MountError<D, D::Error>> {
        Self::mount_selected(device, options, Some(selector), None, None, false).await
    }

    /// Mounts a named snapshot or transaction of an unencrypted volume.
    ///
    /// With no volume selector, the container must have exactly one
    /// volume. Subsequent lookups and reads use the snapshot's transaction.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::NotFound`] for a missing volume or snapshot,
    /// [`ErrorKind::InvalidInput`] for ambiguous volume selection, or
    /// [`ErrorKind::Unsupported`] for dataless or encrypted snapshots.
    /// Damaged metadata and device failures also return errors.
    /// All failures retain the device in [`MountError`].
    pub async fn mount_snapshot(
        device: D, options: MountOptions, selector: Option<VolumeSelector<'_>>, snapshot: crate::SnapshotSelector<'_>,
    ) -> Result<Self, MountError<D, D::Error>> {
        Self::mount_selected(device, options, selector, None, Some(snapshot), false).await
    }

    /// Mounts the sole supported volume for experimental existing-volume writes.
    ///
    /// Unsupported container layouts fail before any writes. `read_only`
    /// options are rejected rather than silently granting write access.
    ///
    /// Callers must ensure exclusive access to the backing storage for the
    /// lifetime of a writable mount: concurrent writable mounts of the same
    /// image will hold stale cached checkpoints and corrupt the container.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidInput`] for `read_only` options or ambiguous
    /// selection, [`ErrorKind::ReadOnly`] for a read-only device,
    /// [`ErrorKind::Unsupported`] for unsupported container/volume layouts, or
    /// any mount/device error. Failures retain the device in [`MountError`].
    #[cfg(feature = "write")]
    pub async fn mount_writable(
        device: D,
        options: MountOptions,
    ) -> Result<Self, MountError<D, D::Error>> {
        Self::mount_selected(device, options, None, None, None, true).await
    }

    /// Mounts an explicitly selected volume for experimental writes.
    ///
    /// # Errors
    ///
    /// Returns the selection errors documented on
    /// [`mount_volume`](Self::mount_volume) and the writable-mount errors
    /// documented on [`mount_writable`](Self::mount_writable). All failures
    /// retain the device in [`MountError`].
    #[cfg(feature = "write")]
    pub async fn mount_volume_writable(
        device: D,
        options: MountOptions,
        selector: VolumeSelector<'_>,
    ) -> Result<Self, MountError<D, D::Error>> {
        Self::mount_selected(device, options, Some(selector), None, None, true).await
    }

    /// Mounts the sole software-encrypted, single-key volume using a password.
    ///
    /// `crypto_user` selects a crypto-user UUID, or `None` searches supported
    /// password records. Wrong credentials return `InvalidInput` with
    /// [`Detail::Credentials`], preserving
    /// the device. Passwords are borrowed only during mounting. See
    /// [`Container::unlock_volume`] for supported encryption and resource limits.
    ///
    /// # Errors
    ///
    /// Returns the selection and mount errors documented on
    /// [`mount`](Self::mount). Credential failures return
    /// [`ErrorKind::InvalidInput`] with [`Detail::Credentials`]; unsupported
    /// encryption returns [`ErrorKind::Unsupported`]. All failures retain
    /// the device in [`MountError`].
    #[cfg(feature = "encryption")]
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::apfs", level = "trace", skip_all))]
    pub async fn mount_with_password(
        device: D,
        options: MountOptions,
        password: &[u8],
        crypto_user: Option<[u8; 16]>,
    ) -> Result<Self, MountError<D, D::Error>> {
        Self::mount_selected(device, options, None, Some((password, crypto_user)), None, false).await
    }

    /// Mounts an explicitly selected software-encrypted volume using a password.
    ///
    /// Volume selection is independent of the optional crypto-user UUID.
    /// Credentials and limits behave as in [`Self::mount_with_password`].
    ///
    /// # Errors
    ///
    /// Returns the selection errors documented on
    /// [`mount_volume`](Self::mount_volume), and the credential and mount
    /// errors documented on [`mount_with_password`](Self::mount_with_password).
    /// All failures retain the device in [`MountError`].
    #[cfg(feature = "encryption")]
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::apfs", level = "trace", skip_all))]
    pub async fn mount_volume_with_password(
        device: D,
        options: MountOptions,
        selector: VolumeSelector<'_>,
        password: &[u8],
        crypto_user: Option<[u8; 16]>,
    ) -> Result<Self, MountError<D, D::Error>> {
        Self::mount_selected(device, options, Some(selector), Some((password, crypto_user)), None, false).await
    }

    async fn mount_selected(
        device: D,
        options: MountOptions,
        selector: Option<VolumeSelector<'_>>,
        credentials: Option<(&[u8], Option<[u8; 16]>)>,
        snapshot: Option<crate::SnapshotSelector<'_>>,
        writable: bool,
    ) -> Result<Self, MountError<D, D::Error>> {
        if writable && options.is_read_only() {
            return Err(MountError::new(ErrorKind::InvalidInput.into(), device));
        }
        let mut container = Container::open(device).await?;
        let selected = match Self::select_volume(&mut container, selector, credentials).await {
            Ok(selected) => selected,
            Err(error) => return Err(MountError::new(error, container.into_inner())),
        };
        let (checkpoint, volume) = selected;
        let volume = if let Some(snapshot) = snapshot {
            match container.snapshot_superblock(&volume, snapshot).await {
                Ok(volume) => volume,
                Err(error) => return Err(MountError::new(error, container.into_inner())),
            }
        } else { volume };
        let mut fs = Self {
            container,
            checkpoint,
            volume,
            nodes: Nodes::new(options.node_limit()),
            #[cfg(feature = "write")]
            writable,
            #[cfg(feature = "write")]
            clock: core::panic::AssertUnwindSafe(options.clock()),
        };
        let _ = writable;
        #[cfg(feature = "write")]
        if fs.writable {
            if let Err(error) = fs.container.validate_write(&fs.checkpoint, &fs.volume).await {
                return Err(MountError::new(error, fs.container.into_inner()));
            }
        }
        match fs.check_root().await {
            Ok(()) => Ok(fs),
            Err(error) => Err(MountError::new(error, fs.container.into_inner())),
        }
    }

    async fn select_volume(
        container: &mut Container<D>,
        selector: Option<VolumeSelector<'_>>,
        credentials: Option<(&[u8], Option<[u8; 16]>)>,
    ) -> FsResult<(ContainerSuperblock, VolumeSuperblock), D::Error> {
        let checkpoint = container.latest_superblock().await?;
        checkpoint.check_incompatible_features()?;
        let volumes = container.volume_superblocks(&checkpoint).await?;
        let mut selected = None;
        for volume in volumes {
            let matches = match selector {
                None => true,
                Some(VolumeSelector::Index(index)) => volume.fs_index == index,
                Some(VolumeSelector::ObjectId(oid)) => volume.object.identifier == oid,
                Some(VolumeSelector::Uuid(uuid)) => volume.volume_id == uuid,
                Some(VolumeSelector::Name(name)) => volume.name()? == name,
            };
            if matches {
                if selected.is_some() {
                    return Err(selection_error(ErrorKind::InvalidInput, "APFS volume selection is ambiguous"));
                }
                selected = Some(volume);
            }
        }
        let volume = selected.ok_or_else(|| selection_error(ErrorKind::NotFound, "APFS volume not found"))?;
        volume.check_incompatible_features()?;
        if checkpoint.flags & 4 != 0 && volume.flags & crate::types::volume::APFS_FS_UNENCRYPTED == 0 {
            if volume.flags & crate::types::volume::APFS_FS_ONEKEY == 0 {
                return Err(crate::ApfsError::Unsupported("APFS per-file-key encryption").into());
            }
            if credentials.is_none() {
                return Err(crate::ApfsError::Unsupported("encrypted APFS volume requires credentials").into());
            }
        }
        if let Some((password, crypto_user)) = credentials {
            #[cfg(feature = "encryption")]
            container.unlock_selected(&checkpoint, &volume, password, crypto_user).await?;
            #[cfg(not(feature = "encryption"))]
            {
                let _ = (password, crypto_user);
                return Err(ErrorKind::Unsupported.into());
            }
        }
        Ok((checkpoint, volume))
    }

    /// Reads the root inode and the directory entries that name it, so that a
    /// volume whose root cannot be read fails at mount.
    async fn check_root(&mut self) -> FsResult<(), D::Error> {
        let root = self.root();
        let inode = match self.inode(root).await {
            Ok(inode) => inode,
            Err(error) if error.kind() == ErrorKind::InvalidHandle => {
                return Err(Error::new(ErrorKind::Corrupt, "APFS root inode missing"));
            }
            Err(error) => return Err(error),
        };
        if !file_type::<D::Error>(&inode)?.is_dir() {
            return Err(Error::new(ErrorKind::Corrupt, "APFS root is not a directory"));
        }
        Ok(())
    }

    /// The selected volume superblock, including its UUID, name and slot.
    /// On a snapshot mount, its object map address is taken from the live
    /// volume and resolved at the snapshot's transaction.
    pub const fn volume_superblock(&self) -> &VolumeSuperblock {
        &self.volume
    }

    /// The checkpoint from which the selected volume was opened.
    pub const fn checkpoint(&self) -> &ContainerSuperblock {
        &self.checkpoint
    }

    /// The container reader for native metadata inspection.
    pub const fn container(&self) -> &Container<D> {
        &self.container
    }

    /// Borrows the container reader for native metadata inspection.
    pub fn container_mut(&mut self) -> &mut Container<D> {
        &mut self.container
    }

    /// Returns the container for continued native inspection.
    pub fn into_container(self) -> Container<D> {
        self.container
    }

    /// Returns the owned device without issuing I/O.
    pub fn into_inner(self) -> D {
        self.container.into_inner()
    }

    /// Unmounts the driver and returns its device after flushing a writable mount.
    ///
    /// # Errors
    ///
    /// Returns any flush error together with the device in [`MountError`].
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::apfs", level = "trace", skip_all))]
    pub async fn unmount(mut self) -> Result<D, MountError<D, D::Error>> {
        if let Err(error) = self.sync().await {
            return Err(MountError::new(error, self.container.into_inner()));
        }
        Ok(self.container.into_inner())
    }

    /// Returns a node's inode record, reading it and the directory entries
    /// that name it on first use. A record that cannot be used damages the
    /// node, which fails here from then on.
    async fn inode(&mut self, node: NodeId) -> FsResult<InodeRecord, D::Error> {
        #[cfg(feature = "encryption")]
        self.container.check_unlocked_volume(&self.volume)?;
        let id = node.get();
        self.nodes.touch(id);
        #[cfg(feature = "write")]
        if self.nodes.pins.get(&id).is_some_and(|pins| pins.removed) {
            return Err(ErrorKind::NotFound.into());
        }
        if let Some(reason) = self.nodes.damaged.get(&id) {
            return Err(Error::new(ErrorKind::Corrupt, reason));
        }
        if let Some(inode) = self.nodes.inodes.get(&id) {
            return Ok(*inode);
        }
        #[cfg(feature = "write")]
        if self.writable {
            if let Some(result) = self.container.cached_write_inode(id) {
                let inode = result?;
                self.nodes.reserve(id)?;
                self.nodes.inodes.insert(id, inode);
                return Ok(inode);
            }
        }
        self.nodes.reserve(id)?;
        let inode = self.read_inode(id).await?;
        if let Some(reason) = self.entry_damage(inode.parent_id, id, &inode).await? {
            return Err(self.nodes.damage(id, reason));
        }
        self.nodes.inodes.insert(id, inode);
        Ok(inode)
    }

    /// The reason a directory entry in `parent` cannot describe `inode`, as
    /// the mount reported for every record at once; see [`entry_damage`].
    async fn entry_damage(
        &mut self,
        parent: u64,
        id: u64,
        inode: &InodeRecord,
    ) -> FsResult<Option<&'static str>, D::Error> {
        Ok(self
            .directory_entries(parent)
            .await?
            .iter()
            .filter(|entry| entry.file_id == id)
            .find_map(|entry| entry_damage(parent, entry.flags, inode)))
    }

    /// Reads a directory's entries in key order on first use, skipping records
    /// that do not parse and names the entry type cannot carry.
    async fn directory_entries(&mut self, dir: u64) -> FsResult<&[Entry], D::Error> {
        self.nodes.touch(dir);
        if !self.nodes.directories.contains_key(&dir) {
            self.nodes.reserve(dir)?;
            let layout = self.volume.directory_key_layout();
            let mut entries = alloc::vec::Vec::new();
            for entry in self
                .container
                .filesystem_records(&self.volume, dir, filesystem::FS_TYPE_DIRECTORY_RECORD)
                .await?
            {
                let Ok(record) = DirectoryEntryRecord::parse(&entry.key, &entry.value, layout)
                else {
                    continue;
                };
                if Name::new(record.name).check().is_err() {
                    continue;
                }
                entries.push(Entry {
                    file_id: record.file_id,
                    flags: record.flags,
                    name: record.name.to_vec(),
                });
            }
            self.nodes.directories.insert(dir, entries);
        }
        Ok(self.nodes.entries(dir))
    }

    /// Reads a data stream's extents and checks them, as the mount did for
    /// every stream at once. A stream that fails damages the node the
    /// extents belong to.
    async fn read_extents(&mut self, inode: &InodeRecord) -> FsResult<alloc::vec::Vec<FileExtentRecord>, D::Error> {
        let mut reason = None;
        let extents = self
            .container
            .collect_file_extents(&self.volume, inode.private_id, |_| {
                reason = Some("damaged APFS file extents");
                Ok(())
            })
            .await?;
        let block_size = u64::from(self.checkpoint.block_size);
        let mut end = 0;
        for extent in &extents {
            let Some(extent_end) = extent.logical_address.checked_add(extent.length) else {
                reason = Some("damaged APFS file extents");
                continue;
            };
            if extent.logical_address < end {
                reason = Some("damaged APFS file extents");
            }
            end = extent_end;
            if !extent.fits_container(block_size, self.checkpoint.block_count) {
                reason = Some("APFS file extent outside container");
            }
        }
        if let Some(reason) = reason {
            return Err(self.nodes.damage(inode.id, reason));
        }
        Ok(extents)
    }

    /// Reads a data stream's extents on first use and holds them for the node.
    async fn load_extents(&mut self, inode: &InodeRecord) -> FsResult<(), D::Error> {
        if self.nodes.extents.contains_key(&inode.private_id) {
            return Ok(());
        }
        #[cfg(feature = "write")]
        if self.writable {
            if let Some(extents) = self.container.cached_write_extents(inode.private_id) {
                self.nodes.extents.insert(inode.private_id, extents);
                return Ok(());
            }
        }
        let extents = self.read_extents(inode).await?;
        self.nodes.extents.insert(inode.private_id, extents);
        Ok(())
    }

    /// Reads a symlink's target attribute. A duplicated target damages the
    /// node.
    async fn read_symlink(&mut self, inode: u64) -> FsResult<Option<(u16, Vec<u8>)>, D::Error> {
        let target = self.container.find_xattr(&self.volume, inode, filesystem::SYMLINK_XATTR_NAME, || {
            self.nodes.damage(inode, "duplicate APFS symlink target")
        }).await?;
        target.map(|entry| {
            let target = XattrRecord::parse(&entry.key, &entry.value)?;
            Ok((target.flags, target.data.to_vec()))
        }).transpose()
    }

    /// Reads a symlink's target attribute on first use and holds it for the
    /// node.
    async fn load_symlink(&mut self, inode: u64) -> FsResult<(), D::Error> {
        if self.nodes.symlinks.contains_key(&inode) {
            return Ok(());
        }
        self.nodes.reserve(inode)?;
        let target = self.read_symlink(inode).await?;
        self.nodes.symlinks.insert(inode, target);
        Ok(())
    }

    async fn directory(&mut self, node: NodeId) -> FsResult<InodeRecord, D::Error> {
        let inode = self.inode(node).await?;
        if !file_type::<D::Error>(&inode)?.is_dir() {
            return Err(ErrorKind::NotADirectory.into());
        }
        Ok(inode)
    }

    async fn file_inode(&mut self, node: NodeId) -> FsResult<InodeRecord, D::Error> {
        let inode = self.inode(node).await?;
        match file_type::<D::Error>(&inode)? {
            FileType::File => Ok(inode),
            FileType::Dir => Err(ErrorKind::IsADirectory.into()),
            FileType::Symlink => Err(ErrorKind::Symlink.into()),
            _ => Err(ErrorKind::Unsupported.into()),
        }
    }

    /// Reads a node's inode record without holding it. A record that cannot
    /// be used damages the node.
    async fn read_inode(&mut self, id: u64) -> FsResult<InodeRecord, D::Error> {
        let records = self
            .container
            .filesystem_records(&self.volume, id, filesystem::FS_TYPE_INODE)
            .await?;
        match records.len() {
            0 => Err(ErrorKind::InvalidHandle.into()),
            1 => InodeRecord::parse(&records[0].key, &records[0].value)
                .map_err(|_| self.nodes.damage(id, "malformed APFS inode record")),
            _ => Err(self.nodes.damage(id, "duplicate APFS inode")),
        }
    }

    /// The metadata of a child a listing reports. A node already held uses
    /// its records; any other is read and dropped, so listing a directory
    /// neither fills the node limit nor keeps every child's records.
    async fn listed_metadata(&mut self, dir: u64, id: u64, flags: u16) -> FsResult<Metadata, D::Error> {
        let node = NodeId::new(id).ok_or(ErrorKind::Corrupt)?;
        let held = self.nodes.inodes.contains_key(&id) || self.nodes.damaged.contains_key(&id);
        let inode = if held {
            self.inode(node).await?
        } else {
            self.read_inode(id).await?
        };
        if let Some(reason) = entry_damage(dir, flags, &inode) {
            return Err(self.nodes.damage(id, reason));
        }
        self.metadata(&inode, held).await
    }

    /// Builds a node's metadata. With `keep`, the extents or symlink target
    /// it reads stay held for the node; without, they are dropped.
    async fn metadata(&mut self, inode: &InodeRecord, keep: bool) -> FsResult<Metadata, D::Error> {
        let kind = file_type::<D::Error>(inode)?;
        let mut metadata = Metadata::new(kind, Permissions::new(u32::from(inode.mode & 0o7777)))
            .with_owner(Owner::new(inode.owner, inode.group))
            .with_created(timestamp::<D::Error>(inode.create_time_ns)?)
            .with_modified(timestamp::<D::Error>(inode.modification_time_ns)?)
            .with_changed(timestamp::<D::Error>(inode.change_time_ns)?)
            .with_accessed(timestamp::<D::Error>(inode.access_time_ns)?)
            .with_nlink(if kind.is_dir() { 1 } else { u64::try_from(inode.link_or_child_count).map_err(|_| ErrorKind::Corrupt)?.max(1) });
        if kind.is_file() && inode.is_compressed() {
            let (header, _) = self.container.compression_attribute(&self.volume, inode.id).await?;
            metadata = metadata.with_len(header.size);
        } else if kind.is_file() {
            let (len, allocated) = if keep {
                self.load_extents(inode).await?;
                extent_sizes(inode, self.nodes.extents(inode.private_id))?
            } else {
                let extents = self.read_extents(inode).await?;
                extent_sizes(inode, &extents)?
            };
            metadata = metadata.with_len(len).with_allocated(allocated);
        } else if kind.is_symlink() {
            let len = if keep {
                self.load_symlink(inode.id).await?;
                self.nodes.target::<D::Error>(inode.id)?.len()
            } else {
                let attribute = self.read_symlink(inode.id).await?;
                symlink_target::<D::Error>(attribute.as_ref())?.len()
            };
            metadata = metadata.with_len(len as u64);
        }
        Ok(metadata)
    }
}

impl<D: BlockDevice> ApfsFs<D> {

    /// Reports the selected volume's case rules, name limits, and metadata support.
    pub fn capabilities(&self) -> Capabilities {
        let case = if self.volume.is_case_insensitive() { CaseRule::InsensitivePreserving } else { CaseRule::Sensitive };
        let max_name = match self.volume.directory_key_layout() {
            filesystem::DirectoryKeyLayout::Hashed => 0x3ff - 1,
            filesystem::DirectoryKeyLayout::Plain => u16::MAX as usize - 1,
        };
        let mut capabilities = Capabilities::new(case, Charset::Unicode, max_name)
            .with_symlinks().with_hard_links().with_timestamp_resolution_ns(1);
        for field in [Field::Created, Field::Modified, Field::Changed, Field::Accessed, Field::Permissions, Field::Owner] {
            capabilities = capabilities.with_stored(field, Stored::Yes);
        }
        #[cfg(feature = "write")]
        if self.writable {
            capabilities = capabilities.with_writable();
        }
        capabilities
    }

    /// Returns the root inode of the selected volume.
    pub fn root(&self) -> NodeId {
        const ROOT: NodeId = match NodeId::new(filesystem::INODE_ROOT_DIRECTORY) {
            Some(root) => root,
            None => panic!("the APFS root inode number must be nonzero"),
        };
        ROOT
    }

    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::apfs", level = "trace", skip_all))]
    /// Reports block counts from the container and file counts from the selected volume.
    ///
    /// # Errors
    ///
    /// Returns an error for inconsistent free-block or file counts, unsupported
    /// Fusion storage, or an unreadable or malformed space-manager summary. Device
    /// errors propagate.
    pub async fn statfs(&mut self) -> FsResult<FsStats, D::Error> {
        #[cfg(feature = "encryption")]
        self.container.check_unlocked_volume(&self.volume)?;
        let summary = self.container.space_manager_summary(&self.checkpoint).await?;
        if summary.main_device.free_count > summary.main_device.block_count {
            return Err(Error::new(ErrorKind::Corrupt, "APFS free count exceeds container"));
        }
        if summary.tier2_device.is_some() {
            return Err(Error::new(ErrorKind::Unsupported, "APFS Fusion containers"));
        }
        let files = self.volume.number_files.checked_add(self.volume.number_directories)
            .and_then(|count| count.checked_add(self.volume.number_symlinks)).ok_or(ErrorKind::Corrupt)?;
        Ok(FsStats::new(summary.main_device.block_count, summary.main_device.free_count, self.checkpoint.block_size)
            .with_file_count(files))
    }

    /// Copies the volume name into `buf`, returning `None` for an empty name.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::LimitExceeded`] if `buf` is too small, or a corruption
    /// error if the volume name is not UTF-8.
    pub async fn label<'b>(&mut self, buf: &'b mut [u8]) -> FsResult<Option<&'b str>, D::Error> {
        #[cfg(feature = "encryption")]
        self.container.check_unlocked_volume(&self.volume)?;
        let name = self.volume.name()?;
        if name.is_empty() { return Ok(None); }
        let target = buf.get_mut(..name.len()).ok_or(ErrorKind::LimitExceeded)?;
        target.copy_from_slice(name.as_bytes());
        Ok(Some(core::str::from_utf8(target).map_err(|_| ErrorKind::Corrupt)?))
    }

    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::apfs", level = "trace", skip_all, fields(dir = ?dir)))]
    /// Finds a child of `dir` and pins its inode. Exact spelling takes precedence
    /// over equivalent spellings under the volume's name comparison rules.
    ///
    /// # Errors
    ///
    /// See [`FileSystem::lookup`] for common errors. Invalid inode identifiers and
    /// exhaustion of the mount's node limit also return errors.
    pub async fn lookup(&mut self, dir: NodeId, name: &Name) -> FsResult<NodeId, D::Error> {
        let (file_id, flags) = self.find_entry(dir, name).await?.ok_or(ErrorKind::NotFound)?;
        let node = NodeId::new(file_id).ok_or(ErrorKind::Corrupt)?;
        // Reading the node records the damage its entry implies, so that a
        // later `stat` fails for it without reading the directory again.
        match self.inode(node).await {
            Ok(inode) => {
                if let Some(reason) = entry_damage(dir.get(), flags, &inode) {
                    self.nodes.record(file_id, reason);
                }
            }
            Err(error) if error.kind() == ErrorKind::InvalidHandle => {
                self.nodes.record(file_id, "APFS directory entry inode missing");
            }
            Err(error) if is_resource(error.kind()) => return Err(error),
            Err(_) => {}
        }
        let pins = self.nodes.pin(file_id);
        pins.lookups = pins.lookups.saturating_add(1);
        Ok(node)
    }

    /// Releases lookup pins. A node with no pins or open handles stops counting
    /// against [`MountOptions::with_node_limit`].
    pub fn forget(&mut self, node: NodeId, count: u64) {
        self.nodes.forget(node.get(), count);
    }

    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::apfs", level = "trace", skip_all, fields(dir = ?dir)))]
    /// Pins the parent named by the directory inode. For the root, returns it
    /// without taking a pin.
    ///
    /// # Errors
    ///
    /// Returns an error if `dir` or its parent is missing, is not a directory, or has
    /// malformed metadata. Node-capacity and device read errors propagate.
    pub async fn parent(&mut self, dir: NodeId) -> FsResult<NodeId, D::Error> {
        let inode = self.directory(dir).await?;
        if dir == self.root() { return Ok(dir); }
        let parent = NodeId::new(inode.parent_id).ok_or(ErrorKind::Corrupt)?;
        self.directory(parent).await?;
        let pins = self.nodes.pin(parent.get());
        pins.lookups = pins.lookups.saturating_add(1);
        Ok(parent)
    }

    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::apfs", level = "trace", skip_all, fields(node = ?node)))]
    /// Reads inode metadata, including the data size or symlink length as applicable.
    ///
    /// # Errors
    ///
    /// Returns an error for an unavailable or damaged inode, unsupported metadata, or
    /// exhausted node capacity. Inode, extent, symlink, and device read errors
    /// propagate.
    pub async fn stat(&mut self, node: NodeId) -> FsResult<Metadata, D::Error> {
        let inode = self.inode(node).await?;
        self.metadata(&inode, true).await
    }

    /// Visits the names and value sizes in bytes of a node's extended attributes.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid node, malformed or duplicate attribute
    /// records, or a device failure. Previously visited attributes remain reported.
    pub async fn xattrs(&mut self, node: NodeId, mut visit: impl FnMut(&str, u64)) -> FsResult<(), D::Error> {
        self.inode(node).await?;
        let entries = self.container.filesystem_records(&self.volume, node.get(), filesystem::FS_TYPE_XATTR).await?;
        let mut names = BTreeSet::new();
        for entry in &entries {
            let attr = XattrRecord::parse(&entry.key, &entry.value)?;
            if !names.insert(attr.name) {
                return Err(crate::ApfsError::InvalidValue("duplicate extended attribute").into());
            }
            visit(attr.name, attr.len());
        }
        Ok(())
    }

    /// Reads an extended attribute at byte `offset`. Returns zero at EOF.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::NotFound`] if the node has no attribute with
    /// this exact name. Unreadable keys and values belonging to other names
    /// are skipped. A malformed value or duplicate record for the requested
    /// name, an invalid node, or a device failure returns an error.
    pub async fn read_xattr(&mut self, node: NodeId, name: &str, offset: u64, buf: &mut [u8]) -> FsResult<usize, D::Error> {
        self.inode(node).await?;
        let entry = self.container.xattr_entry(&self.volume, node.get(), name).await?.ok_or(ErrorKind::NotFound)?;
        let attr = XattrRecord::parse(&entry.key, &entry.value)?;
        self.container.read_xattr_value(&self.volume, &attr, offset, buf).await
    }

    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::apfs", level = "trace", skip_all, fields(dir = ?dir)))]
    /// Lists the next child in key order, with partial metadata for damaged inodes.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid cursor, an unavailable or non-directory
    /// parent, exhausted node capacity, or an invalid entry name or identifier.
    /// Directory read errors propagate.
    pub async fn readdir(&mut self, dir: NodeId, from: DirCursor) -> FsResult<Option<DirEntry>, D::Error> {
        self.directory(dir).await?;
        if from.into_raw() > DirCursor::MAX_RAW { return Err(ErrorKind::InvalidInput.into()); }
        let index = usize::try_from(from.into_raw()).map_err(|_| ErrorKind::InvalidInput)?;
        let found = {
            let entries = self.directory_entries(dir.get()).await?;
            entries.get(index).map(|entry| (entry.file_id, entry.flags, entry.name.clone()))
        };
        let Some((file_id, flags, name)) = found else {
            return Ok(None);
        };
        let next = from.into_raw().checked_add(1).filter(|value| *value <= DirCursor::MAX_RAW)
            .ok_or(ErrorKind::LimitExceeded)?;
        let node = NodeId::new(file_id).ok_or(ErrorKind::Corrupt)?;
        let metadata = self.listed_metadata(dir.get(), file_id, flags).await;
        let (metadata, complete) = match metadata {
            Ok(metadata) => (metadata, true),
            Err(error) if is_resource(error.kind()) => return Err(error),
            Err(_) => (damaged(flags), false),
        };
        DirEntry::new(Name::new(&name), node, metadata, DirCursor::from_raw(next))
            .map(|entry| if complete { entry.with_complete_metadata() } else { entry })
            .map(Some)
            .map_err(|error| match error {
                NameError::TooLong => ErrorKind::NameTooLong.into(),
                error => error.into(),
            })
    }

    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::apfs", level = "trace", skip_all, fields(node = ?node, bytes = buf.len())))]
    /// Copies the symlink target bytes from the inode's extended attribute.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidInput`] for a non-symlink and
    /// [`ErrorKind::LimitExceeded`] if `buf` is too small. Inode, attribute, and
    /// device read errors propagate.
    pub async fn readlink<'b>(&mut self, node: NodeId, buf: &'b mut [u8]) -> FsResult<&'b [u8], D::Error> {
        let inode = self.inode(node).await?;
        if !file_type::<D::Error>(&inode)?.is_symlink() { return Err(ErrorKind::InvalidInput.into()); }
        self.load_symlink(node.get()).await?;
        let target = self.nodes.target::<D::Error>(node.get())?;
        let output = buf.get_mut(..target.len()).ok_or(ErrorKind::LimitExceeded)?;
        output.copy_from_slice(target);
        Ok(output)
    }

    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::apfs", level = "trace", skip_all, fields(node = ?node)))]
    /// Opens a regular file for reading and holds its inode until `close`.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::IsADirectory`] for a directory, [`ErrorKind::Symlink`]
    /// for a symlink, [`ErrorKind::ReadOnly`] for write access, or
    /// [`ErrorKind::Unsupported`] for unsupported compression or other file types. Inode and
    /// device read errors propagate.
    pub async fn open(&mut self, node: NodeId, mode: OpenMode) -> FsResult<(), D::Error> {
        let inode = self.file_inode(node).await?;
        match mode {
            OpenMode::Read => {}
            #[cfg(feature = "write")]
            OpenMode::Write => self.require_writable()?,
            #[cfg(not(feature = "write"))]
            OpenMode::Write => return Err(ErrorKind::ReadOnly.into()),
            _ => return Err(ErrorKind::Unsupported.into()),
        }
        if inode.is_compressed() {
            #[cfg(not(feature = "compression"))]
            return Err(crate::ApfsError::Unsupported("compressed file data").into());
            #[cfg(feature = "compression")]
            self.container.compression_attribute(&self.volume, inode.id).await?.0.encoding()?;
        }
        let pins = self.nodes.pin(node.get());
        pins.opens = pins.opens.saturating_add(1);
        Ok(())
    }

    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::apfs", level = "trace", skip_all, fields(node = ?node)))]
    /// Releases one open reference to the inode.
    ///
    /// # Errors
    ///
    /// Always succeeds without device I/O.
    pub async fn close(&mut self, node: NodeId) -> FsResult<(), D::Error> {
        self.nodes.close(node.get());
        Ok(())
    }

    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::apfs", level = "trace", skip_all, fields(node = ?node, offset = offset, bytes = buf.len())))]
    /// Reads file data at `offset`. Holes in the file read as zeros.
    ///
    /// # Errors
    ///
    /// Returns an error for unavailable or unsupported file data, malformed extents,
    /// or an encryption key that does not belong to this volume. Inode and device
    /// read errors propagate; `buf` may be partly modified.
    pub async fn read(&mut self, node: NodeId, offset: u64, buf: &mut [u8]) -> FsResult<usize, D::Error> {
        let inode = self.file_inode(node).await?;
        if inode.is_compressed() {
            #[cfg(not(feature = "compression"))]
            return Err(crate::ApfsError::Unsupported("compressed file data").into());
            #[cfg(feature = "compression")]
            {
                let (header, entry) = self.container.compression_attribute(&self.volume, inode.id).await?;
                return self.container.read_compressed_at(&self.volume, inode.id, header, &entry, offset, buf).await;
            }
        }
        self.load_extents(&inode).await?;
        let extents = self.nodes.extents(inode.private_id);
        // `load_extents` checked these extents, so only the range is read.
        self.container
            .read_checked_extents_at(extents, filesystem::stream_size(&inode, extents), offset, buf)
            .await
    }
}

impl<D: BlockDevice> ApfsFs<D> {
    async fn find_entry(&mut self, dir: NodeId, name: &Name) -> FsResult<Option<(u64, u16)>, D::Error> {
        name.check()?;
        self.directory(dir).await?;
        let comparison = self.volume.name_comparison();
        let entries = self.directory_entries(dir.get()).await?;
        Ok(entries.iter().find(|entry| entry.name == name.as_bytes()).or_else(|| {
            let wanted = name.to_str().ok()?;
            entries.iter().find(|entry| {
                core::str::from_utf8(&entry.name)
                    .is_ok_and(|stored| comparison.matches(stored, wanted))
            })
        }).map(|entry| (entry.file_id, entry.flags)))
    }

    #[cfg(feature = "write")]
    /// Flushes the device on a writable mount; read-only mounts have no changes.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::ReadOnly`] if a previous write was interrupted, or
    /// propagates any device flush error.
    pub async fn sync(&mut self) -> FsResult<(), D::Error> {
        if self.writable {
            self.container.flush_write().await?;
        }
        Ok(())
    }
}

#[cfg(feature = "write")]
impl<D: BlockDevice> ApfsFs<D> {
    fn require_writable(&self) -> FsResult<(), D::Error> {
        if self.writable { Ok(()) } else { Err(ErrorKind::ReadOnly.into()) }
    }

    fn pin(&mut self, node: NodeId) -> FsResult<(), D::Error> {
        if node != self.root() {
            let pins = self.nodes.pin(node.get());
            pins.lookups = pins.lookups.checked_add(1).ok_or(ErrorKind::LimitExceeded)?;
        }
        Ok(())
    }

    fn reserve_created_node(&self) -> FsResult<(), D::Error> {
        let Some(limit) = self.nodes.limit else {
            return Ok(());
        };
        let held = self.nodes.held() + usize::from(!self.nodes.cached(self.root().get()));
        if held >= limit {
            return Err(ErrorKind::LimitExceeded.into());
        }
        Ok(())
    }

    fn mutation_name(&self, name: &Name) -> FsResult<(), D::Error> {
        name.check()?;
        name.to_str().map_err(|_| ErrorKind::InvalidInput)?;
        if name.as_bytes().len() > self.capabilities().max_name_bytes() {
            return Err(ErrorKind::NameTooLong.into());
        }
        Ok(())
    }

    fn check_removal(&self, inode: &InodeRecord) -> FsResult<(), D::Error> {
        if inode.link_or_child_count <= 1
            && self.nodes.pins.get(&inode.id).is_some_and(|pins| pins.opens != 0)
        {
            return Err(ErrorKind::Busy.into());
        }
        Ok(())
    }

    fn removed(&mut self, node: u64) {
        if let Some(pins) = self.nodes.pins.get_mut(&node) {
            if pins.lookups != 0 || pins.opens != 0 {
                pins.removed = true;
            } else {
                self.nodes.pins.remove(&node);
            }
        }
    }

    async fn mutate(&mut self, operation: crate::write::WriteOperation<'_>, invalidated: &[u64]) -> FsResult<Option<u64>, D::Error> {
        let now = crate::write::timestamp::<D::Error>(self.clock.0.now())?;
        let result = self.container.mutate(&mut self.checkpoint, &mut self.volume, now, operation).await?;
        for &node in invalidated {
            self.nodes.invalidate(node);
        }
        if let Some(created) = result {
            self.nodes.invalidate(created);
        }
        Ok(result)
    }

    async fn writable_file(&mut self, node: NodeId) -> FsResult<(), D::Error> {
        self.require_writable()?;
        let inode = self.inode(node).await?;
        match file_type::<D::Error>(&inode)? {
            FileType::File => {}
            FileType::Dir => return Err(ErrorKind::IsADirectory.into()),
            FileType::Symlink => return Err(ErrorKind::Symlink.into()),
            _ => return Err(ErrorKind::Unsupported.into()),
        }
        if inode.is_compressed() {
            return Err(crate::ApfsError::Unsupported("compressed file data").into());
        }
        Ok(())
    }

    /// Persists supported inode times, permissions and ownership.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::ReadOnly`] on a read-only mount,
    /// [`ErrorKind::Unsupported`] for unrepresentable attributes, or any
    /// inode/transaction/device error.
    pub async fn setattr(&mut self, node: NodeId, changes: &SetAttr) -> FsResult<(), D::Error> {
        self.require_writable()?;
        self.inode(node).await?;
        self.mutate(crate::write::WriteOperation::SetAttr { node: node.get(), attrs: changes }, &[node.get()]).await?;
        Ok(())
    }

    /// Writes file data, growing the file sparsely as needed.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::ReadOnly`] on a read-only mount,
    /// [`ErrorKind::IsADirectory`]/[`ErrorKind::Symlink`]/[`ErrorKind::Unsupported`]
    /// for non-regular or compressed files, [`ErrorKind::NoSpace`] when
    /// container space is exhausted, or any transaction/device error.
    pub async fn write(&mut self, node: NodeId, offset: u64, buf: &[u8]) -> FsResult<usize, D::Error> {
        self.writable_file(node).await?;
        let len = u64::try_from(buf.len()).map_err(|_| ErrorKind::LimitExceeded)?;
        offset.checked_add(len).ok_or(ErrorKind::LimitExceeded)?;
        if buf.is_empty() {
            return Ok(0);
        }
        self.mutate(crate::write::WriteOperation::Write { node: node.get(), offset, data: buf }, &[node.get()]).await?;
        Ok(buf.len())
    }

    /// Truncates or sparsely extends a file.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::ReadOnly`] on a read-only mount,
    /// [`ErrorKind::FileTooLarge`] if `len` exceeds APFS limits, or any
    /// file/transaction/device error.
    pub async fn truncate(&mut self, node: NodeId, len: u64) -> FsResult<(), D::Error> {
        self.writable_file(node).await?;
        self.mutate(crate::write::WriteOperation::Truncate { node: node.get(), len }, &[node.get()]).await?;
        Ok(())
    }

    /// Flushes a node's already-published checkpoint and the device. A
    /// read-only mount has nothing to flush and does not look at the node.
    ///
    /// # Errors
    ///
    /// Returns any inode lookup or device flush error.
    pub async fn fsync(&mut self, node: NodeId) -> FsResult<(), D::Error> {
        if !self.writable {
            return Ok(());
        }
        self.inode(node).await?;
        self.sync().await
    }

    async fn create_node(&mut self, dir: NodeId, name: &Name, attrs: &SetAttr, directory: bool) -> FsResult<NodeId, D::Error> {
        self.require_writable()?;
        self.mutation_name(name)?;
        if self.find_entry(dir, name).await?.is_some() {
            return Err(ErrorKind::AlreadyExists.into());
        }
        self.reserve_created_node()?;
        let id = self.mutate(crate::write::WriteOperation::Create {
            parent: dir.get(), name: name.as_bytes(), directory, attrs,
        }, &[dir.get()]).await?.ok_or(ErrorKind::Corrupt)?;
        let node = NodeId::new(id).ok_or(ErrorKind::Corrupt)?;
        self.pin(node)?;
        Ok(node)
    }

    /// Creates and pins an empty file. Attributes APFS cannot store are
    /// ignored.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::ReadOnly`] on a read-only mount,
    /// [`ErrorKind::AlreadyExists`] if `name` exists,
    /// [`ErrorKind::InvalidInput`]/[`ErrorKind::NameTooLong`] for invalid names,
    /// [`ErrorKind::LimitExceeded`] when the node limit is reached, or any
    /// transaction/device error.
    pub async fn create(&mut self, dir: NodeId, name: &Name, attrs: &SetAttr) -> FsResult<NodeId, D::Error> {
        self.create_node(dir, name, attrs, false).await
    }

    /// Creates and pins an empty directory.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`create`](Self::create).
    pub async fn mkdir(&mut self, dir: NodeId, name: &Name, attrs: &SetAttr) -> FsResult<NodeId, D::Error> {
        self.create_node(dir, name, attrs, true).await
    }

    async fn remove_node(&mut self, dir: NodeId, name: &Name, directory: bool) -> FsResult<(), D::Error> {
        self.require_writable()?;
        self.mutation_name(name)?;
        let (id, _) = self.find_entry(dir, name).await?.ok_or(ErrorKind::NotFound)?;
        let node = NodeId::new(id).ok_or(ErrorKind::Corrupt)?;
        let inode = self.inode(node).await?;
        let kind = file_type::<D::Error>(&inode)?;
        if directory {
            if !kind.is_dir() {
                return Err(ErrorKind::NotADirectory.into());
            }
            if !self.directory_entries(id).await?.is_empty() {
                return Err(ErrorKind::DirectoryNotEmpty.into());
            }
        } else if kind.is_dir() {
            return Err(ErrorKind::IsADirectory.into());
        }
        self.check_removal(&inode)?;
        self.mutate(crate::write::WriteOperation::Remove {
            parent: dir.get(), name: name.as_bytes(), directory,
        }, &[dir.get(), id]).await?;
        if directory || inode.link_or_child_count <= 1 {
            self.removed(id);
        }
        Ok(())
    }

    /// Removes a non-directory entry, refusing the last name of an open file.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::ReadOnly`] on a read-only mount,
    /// [`ErrorKind::NotFound`] if `name` is missing,
    /// [`ErrorKind::IsADirectory`] for a directory, [`ErrorKind::Busy`] for an
    /// open file, or any transaction/device error.
    pub async fn unlink(&mut self, dir: NodeId, name: &Name) -> FsResult<(), D::Error> {
        self.remove_node(dir, name, false).await
    }

    /// Removes an empty directory.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::ReadOnly`] on a read-only mount,
    /// [`ErrorKind::NotFound`] if `name` is missing,
    /// [`ErrorKind::NotADirectory`] for a non-directory,
    /// [`ErrorKind::DirectoryNotEmpty`] if non-empty, or any
    /// transaction/device error.
    pub async fn rmdir(&mut self, dir: NodeId, name: &Name) -> FsResult<(), D::Error> {
        self.remove_node(dir, name, true).await
    }

    /// Moves a node without changing its id, optionally replacing the target.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::ReadOnly`] on a read-only mount,
    /// [`ErrorKind::NotFound`] if `from` is missing,
    /// [`ErrorKind::AlreadyExists`] for `RenameMode::NoReplace`,
    /// [`ErrorKind::IsADirectory`]/[`ErrorKind::NotADirectory`]/[`ErrorKind::DirectoryNotEmpty`]/[`ErrorKind::Busy`]
    /// for incompatible or open targets, [`ErrorKind::InvalidInput`] for
    /// cyclic directory moves, or any transaction/device error.
    pub async fn rename(
        &mut self,
        from_dir: NodeId,
        from: &Name,
        to_dir: NodeId,
        to: &Name,
        mode: RenameMode,
    ) -> FsResult<(), D::Error> {
        self.require_writable()?;
        self.mutation_name(from)?;
        self.mutation_name(to)?;
        let replace = match mode {
            RenameMode::Replace => true,
            RenameMode::NoReplace => false,
            _ => return Err(ErrorKind::Unsupported.into()),
        };
        let (source, _) = self.find_entry(from_dir, from).await?.ok_or(ErrorKind::NotFound)?;
        let source_node = NodeId::new(source).ok_or(ErrorKind::Corrupt)?;
        let inode = self.inode(source_node).await?;
        let source_is_dir = file_type::<D::Error>(&inode)?.is_dir();
        let target = self.find_entry(to_dir, to).await?;
        let mut removed = None;
        if let Some((target, _)) = target {
            if !replace {
                return Err(ErrorKind::AlreadyExists.into());
            }
            if target != source {
                let target_inode = self.inode(NodeId::new(target).ok_or(ErrorKind::Corrupt)?).await?;
                let target_is_dir = file_type::<D::Error>(&target_inode)?.is_dir();
                if source_is_dir && !target_is_dir {
                    return Err(ErrorKind::NotADirectory.into());
                }
                if !source_is_dir && target_is_dir {
                    return Err(ErrorKind::IsADirectory.into());
                }
                if target_is_dir && !self.directory_entries(target).await?.is_empty() {
                    return Err(ErrorKind::DirectoryNotEmpty.into());
                }
                self.check_removal(&target_inode)?;
                if target_is_dir || target_inode.link_or_child_count <= 1 {
                    removed = Some(target);
                }
            } else if from_dir != to_dir || from.as_bytes() == to.as_bytes() {
                return Ok(());
            }
        }
        if source_is_dir {
            let mut ancestor = to_dir;
            let mut remaining = self.volume.number_directories.checked_add(1).ok_or(ErrorKind::Corrupt)?;
            loop {
                if ancestor == source_node {
                    return Err(ErrorKind::InvalidInput.into());
                }
                if ancestor == self.root() {
                    break;
                }
                if remaining == 0 {
                    return Err(ErrorKind::Corrupt.into());
                }
                remaining -= 1;
                let parent = self.directory(ancestor).await?.parent_id;
                ancestor = NodeId::new(parent).ok_or(ErrorKind::Corrupt)?;
            }
        }
        if let Some(target) = removed {
            self.mutate(crate::write::WriteOperation::Rename {
                from_parent: from_dir.get(), from: from.as_bytes(),
                to_parent: to_dir.get(), to: to.as_bytes(), replace,
            }, &[from_dir.get(), to_dir.get(), source, target]).await?;
            self.removed(target);
        } else {
            self.mutate(crate::write::WriteOperation::Rename {
                from_parent: from_dir.get(), from: from.as_bytes(),
                to_parent: to_dir.get(), to: to.as_bytes(), replace,
            }, &[from_dir.get(), to_dir.get(), source]).await?;
        }
        Ok(())
    }
}
#[cfg(not(feature = "write"))]
hadris_fs::__forward_filesystem! {
    async fn ApfsFs<D: BlockDevice> as FileSystem { read }
}
#[cfg(feature = "write")]
hadris_fs::__forward_filesystem! {
    async fn ApfsFs<D: BlockDevice> as FileSystem { read write }
}

send_filesystem! {
hadris_fs::__forward_filesystem! {
    async fn ApfsFs<D: hadris_storage::async_::SendBlockDevice> as hadris_fs::async_::SendFileSystem { read resolve write }
}
}

}

#[cfg(test)]
mod tests {
    use super::{Nodes, RECENT_NODES};

    #[test]
    fn default_retention_evicts_unpinned_records_and_keeps_open_nodes() {
        let mut nodes = Nodes::new(None);
        nodes.record(1, "pinned");
        nodes.pin(1).lookups = 2;
        nodes.record(2, "open");
        nodes.pin(2).opens = 1;
        for id in 3..=RECENT_NODES as u64 + 4 {
            nodes.record(id, "unpinned");
        }
        assert_eq!(nodes.recent.len(), RECENT_NODES);
        assert_eq!(nodes.damaged.len(), RECENT_NODES + 2);
        assert!(!nodes.damaged.contains_key(&3));
        nodes.forget(1, 1);
        nodes.forget(2, 1);
        assert_eq!(nodes.damaged.get(&1), Some(&"pinned"));
        assert_eq!(nodes.damaged.get(&2), Some(&"open"));
        nodes.forget(1, 1);
        nodes.close(2);
        assert!(!nodes.damaged.contains_key(&1));
        assert!(!nodes.pins.contains_key(&2));
        assert_eq!(nodes.damaged.len(), RECENT_NODES);
    }

    #[test]
    fn apfs_fs_preserves_unwind_safety() {
        fn assert_unwind_safe<T: core::panic::UnwindSafe + core::panic::RefUnwindSafe>() {}

        assert_unwind_safe::<super::ApfsFs<()>>();
    }
}
