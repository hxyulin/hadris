use super::paths;
use crate::{
    Capabilities, DirCursor, DirEntry, ErrorKind, FsResult, FsStats, Metadata, Name, NodeId,
    OpenMode, RenameMode, Resolve, SetAttr,
};

io_transform! {

/// A mounted filesystem: node ids, no paths, no lock.
///
/// Every format implements it, and every method takes `&mut self`, so a
/// kernel, a FUSE layer or a format tool calls it directly and shares a
/// volume through `Volume` only when it wants to. The read half is
/// required; the write half defaults to [`ErrorKind::ReadOnly`], and `sync`
/// and `fsync` succeed by default on a read-only mount, so a read-only format
/// implements only the read half and gains writes later by overriding them.
/// A driver or wrapper with writes must implement `sync`.
///
/// `&mut F` and, with `alloc`, `Box<F>` forward to the underlying filesystem.
///
/// The contract:
///
/// - `lookup`, `parent`, `resolve`, `create` and `mkdir` pin the node they
///   return; `forget(node, count)` drops `count` pins, as FUSE
///   `forget(nlookup)`. The root is always pinned, and forgetting it does
///   nothing. `forget` never fails, never blocks and does no I/O.
/// - A pin never blocks a removal. A removed pinned node keeps its id until
///   its last `forget`, and every other method answers
///   [`ErrorKind::NotFound`] for it. `open` and `close` bracket reads and
///   writes; removing the last name of an open node fails with
///   [`ErrorKind::Busy`] unless the filesystem can keep the node readable
///   until its last `close`. No 3.0 driver can; one that does will say so in
///   [`Capabilities`].
/// - An [`OpenMode`], [`RenameMode`] or [`Resolve`] the driver does not know
///   fails with [`ErrorKind::Unsupported`]. Match these enums and reject the
///   `_` arm: a newer `hadris-fs` can add variants.
/// - `open` fails with [`ErrorKind::IsADirectory`] for a directory, with
///   [`ErrorKind::Symlink`] for a symlink, and with
///   [`ErrorKind::ReadOnly`] for [`OpenMode::Write`] on a read-only mount.
///   After that the caller's open mode is trusted.
/// - `close` publishes the node's size and times. `fsync` writes one
///   node's pending changes and flushes the device. `sync` writes every piece of cached
///   metadata and flushes the device. On a read-only mount both succeed
///   when there is nothing to write, and fail with [`ErrorKind::ReadOnly`]
///   when changes the mount refused to write are still pending.
/// - `readdir` returns the entry at or after `from`, or `None` at the end;
///   the caller continues from the entry's `next_cursor`. `.` and `..` are
///   never listed, and every cursor stays at or below
///   [`DirCursor::MAX_RAW`]. Entries are not pinned, but a listed id equals
///   what `lookup` of that name returns until the directory changes.
/// - Names that are empty, `.` or `..`, or contain `/` or NUL fail with
///   [`ErrorKind::InvalidInput`]. `lookup` follows the format's rules for
///   case and aliases, and `create` and `mkdir` fail with
///   [`ErrorKind::AlreadyExists`] when any name matches.
/// - A directory has one id however it is reached.
/// - `create` and `mkdir` ignore the fields of `attrs` the format cannot
///   store. `setattr` succeeds when the value the format would report after
///   storing it equals what was asked, after rounding to the field's
///   resolution and deriving dependent bits, and fails with
///   [`ErrorKind::Unsupported`] for a field the format does not store.
/// - `read` is short at the end of a file and returns zeros for unwritten
///   ranges; `write` past the end fills the gap with zeros. `rename` keeps
///   the moved node's id.
/// - Reads never change times. Drivers validate arguments and known
///   read-only or unsupported operations before mutation. These preflight
///   rejections leave logical contents and metadata unchanged.
/// - Mutation is not transactional. An I/O failure, a device becoming
///   read-only, or cancellation after mutation starts may leave partial
///   changes in memory and on disk. An error kind alone does not establish
///   whether mutation started; rollback is not guaranteed. A driver may
///   also enter read-only mode after a device refusal.
/// - `write` reports confirmed progress only through `Ok(n)`. An `Err`
///   carries no byte count and must not be treated as proof that no bytes
///   were written. Durability still requires `fsync` or `sync`.
/// - In the async mode a call whose future is dropped before it completes
///   leaves no newly acquired pin. A failed or cancelled `open` acquires no
///   open handle. A completed `close` consumes one open even on error.
///   A cancelled `close` leaves that open for retry. These guarantees do not imply
///   rollback of filesystem changes. Compound helpers may have completed
///   earlier operations before a later one fails.
///
/// # Adding methods
///
/// Methods added after 3.0 take `&mut self` and have a default body, with a
/// matching [`Capabilities`] flag when callers need to ask first. The body
/// composes existing methods, or fails with `Unsupported`. For a write on a
/// filesystem whose capabilities are not writable it fails with `ReadOnly`.
///
/// A wrapper that forwards `capabilities` but predates a method answers with
/// the default, so `Unsupported` from the method overrules the flag. A type
/// that implements both this trait and `SendFileSystem` overrides a new
/// method in both.
pub trait FileSystem {
    /// The device's own error, returned inside [`Error`](crate::Error).
    type DeviceError: core::error::Error + Send + Sync + 'static;

    /// What this filesystem supports, for this mount.
    fn capabilities(&self) -> Capabilities;

    /// The root directory. Always pinned.
    fn root(&self) -> NodeId;

    /// Space usage.
    ///
    /// # Errors
    ///
    /// Returns an error if space usage cannot be read from the filesystem.
    async fn statfs(&mut self) -> FsResult<FsStats, Self::DeviceError>;

    /// Writes the volume label into `buf` as UTF-8 and returns it, or `None`
    /// when the volume has none. 765 bytes hold every supported label, including 255
    /// three-byte HFS+ characters. Returns
    /// [`ErrorKind::LimitExceeded`] if `buf` is too small.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::LimitExceeded`] if `buf` is too small, or an
    /// error if the volume label cannot be read.
    async fn label<'b>(&mut self, buf: &'b mut [u8]) -> FsResult<Option<&'b str>, Self::DeviceError>;

    /// Finds `name` in `dir` and pins the result.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidInput`] for an invalid name,
    /// [`ErrorKind::NotADirectory`] if `dir` is not a directory, or
    /// [`ErrorKind::NotFound`] if the name does not exist. Filesystem and
    /// device failures are propagated.
    async fn lookup(&mut self, dir: NodeId, name: &Name) -> FsResult<NodeId, Self::DeviceError>;

    /// Drops `count` pins of `node`. Never fails, never blocks and does no
    /// I/O, so `Drop` can call it.
    fn forget(&mut self, node: NodeId, count: u64);

    /// The directory containing `dir`, pinned. The root is its own parent.
    ///
    /// # Errors
    ///
    /// Returns an error if `dir` is missing, is not a directory, or its
    /// parent cannot be read.
    async fn parent(&mut self, dir: NodeId) -> FsResult<NodeId, Self::DeviceError>;

    /// Resolves `path` from the root with the policy `how` and pins the
    /// result. The default composes `lookup`, `stat`, `parent` and
    /// `readlink`; a driver overrides it only to resolve faster.
    ///
    /// # Errors
    ///
    /// Returns an error if a component is invalid or missing, traversal
    /// fails, or the resolution policy rejects a symbolic link. Pins
    /// acquired during resolution are released on failure.
    async fn resolve(&mut self, path: &[u8], how: Resolve) -> FsResult<NodeId, Self::DeviceError> {
        paths::resolve(self, path, how).await
    }

    /// Metadata of a pinned node, or of an entry just listed by `readdir`.
    ///
    /// # Errors
    ///
    /// Returns an error if the node is missing or its metadata cannot be read.
    async fn stat(&mut self, node: NodeId) -> FsResult<Metadata, Self::DeviceError>;

    /// The entry of `dir` at or after `from`, or `None` at the end.
    ///
    /// # Errors
    ///
    /// Returns an error if `dir` is missing, is not a directory, or its
    /// entries cannot be read.
    async fn readdir(&mut self, dir: NodeId, from: DirCursor) -> FsResult<Option<DirEntry>, Self::DeviceError>;

    /// Writes a symlink's target to the start of `buf` and returns that part.
    /// [`ErrorKind::LimitExceeded`] if `buf` is too small, and
    /// [`ErrorKind::InvalidInput`] if `node` is not a symlink.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidInput`] for a node that is not a symlink,
    /// [`ErrorKind::LimitExceeded`] if `buf` is too small, or an error if
    /// the target cannot be read.
    async fn readlink<'b>(&mut self, node: NodeId, buf: &'b mut [u8]) -> FsResult<&'b [u8], Self::DeviceError>;

    /// Opens a pinned file for `mode`. The caller keeps its pin while the
    /// file is open. A failed or cancelled call acquires no open handle.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::IsADirectory`] for a directory,
    /// [`ErrorKind::Symlink`] for a symlink, or [`ErrorKind::ReadOnly`]
    /// for write access on a read-only mount. Missing nodes and filesystem
    /// or device failures also return errors.
    async fn open(&mut self, node: NodeId, mode: OpenMode) -> FsResult<(), Self::DeviceError>;

    /// Ends one `open` and publishes the node's size and times, without
    /// flushing the device. In async mode, a close cancelled before completion
    /// leaves the open for the caller to close again. Metadata updates may
    /// already have reached the device.
    ///
    /// # Errors
    ///
    /// Returns an error if the pending size or timestamps cannot be published.
    /// A completed call consumes one open even on error. Do not retry it.
    async fn close(&mut self, node: NodeId) -> FsResult<(), Self::DeviceError>;

    /// Reads from an open file at `offset`. Returns 0 at or past the end.
    ///
    /// # Errors
    ///
    /// Returns an error if the node is unavailable or reading fails.
    /// An error may leave `buf` partly modified.
    async fn read(&mut self, node: NodeId, offset: u64, buf: &mut [u8]) -> FsResult<usize, Self::DeviceError>;

    /// Changes times, permissions, owner or attributes.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::ReadOnly`] on a read-only mount or
    /// [`ErrorKind::Unsupported`] when a requested field cannot be stored.
    /// Invalid values and filesystem or device failures also return errors.
    async fn setattr(&mut self, node: NodeId, changes: &SetAttr) -> FsResult<(), Self::DeviceError> {
        let _ = (node, changes);
        Err(ErrorKind::ReadOnly.into())
    }

    /// Writes to an open file at `offset`, growing it as needed.
    ///
    /// `Ok(n)` reports bytes written; a short write is allowed. On `Err`,
    /// data or metadata may already have changed and progress is unknown.
    /// Retrying the whole request is not guaranteed to be safe.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::ReadOnly`] on a read-only mount, or an error
    /// if the offset, capacity, filesystem state, or device prevents writing.
    async fn write(&mut self, node: NodeId, offset: u64, buf: &[u8]) -> FsResult<usize, Self::DeviceError> {
        let _ = (node, offset, buf);
        Err(ErrorKind::ReadOnly.into())
    }

    /// Truncates or extends a file.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::ReadOnly`] on a read-only mount, or an error
    /// if the new length cannot be represented or stored.
    async fn truncate(&mut self, node: NodeId, len: u64) -> FsResult<(), Self::DeviceError> {
        let _ = (node, len);
        Err(ErrorKind::ReadOnly.into())
    }

    /// Makes one node durable: writes its pending data and metadata, then
    /// flushes the device. The default calls [`sync`](Self::sync).
    ///
    /// The changes survive a power cut only if the device's `flush` is durable.
    /// A plain writable `StreamDevice` only flushes its stream.
    ///
    /// # Errors
    ///
    /// Returns an error if pending changes cannot be written or the device
    /// cannot be flushed.
    async fn fsync(&mut self, node: NodeId) -> FsResult<(), Self::DeviceError> {
        let _ = node;
        self.sync().await
    }

    /// Creates the empty file `name` in `dir` with `attrs` and pins it.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::ReadOnly`] on a read-only mount,
    /// [`ErrorKind::InvalidInput`] for an invalid name, or
    /// [`ErrorKind::AlreadyExists`] when the name or an alias exists.
    /// An invalid parent, exhausted capacity, and I/O failures also return errors.
    async fn create(&mut self, dir: NodeId, name: &Name, attrs: &SetAttr) -> FsResult<NodeId, Self::DeviceError> {
        let _ = (dir, name, attrs);
        Err(ErrorKind::ReadOnly.into())
    }

    /// Creates the empty directory `name` in `dir` with `attrs` and pins it.
    ///
    /// # Errors
    ///
    /// Returns the same name, parent, capacity, and read-only errors as
    /// [`create`](Self::create), and propagates filesystem and device failures.
    async fn mkdir(&mut self, dir: NodeId, name: &Name, attrs: &SetAttr) -> FsResult<NodeId, Self::DeviceError> {
        let _ = (dir, name, attrs);
        Err(ErrorKind::ReadOnly.into())
    }

    /// Removes `name` from `dir`. A directory fails with
    /// [`ErrorKind::IsADirectory`], and the last name of an open node with
    /// [`ErrorKind::Busy`] unless the filesystem keeps it until `close`.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::ReadOnly`] on a read-only mount,
    /// [`ErrorKind::IsADirectory`] for a directory, or [`ErrorKind::Busy`]
    /// for the last name of an open node. Invalid or missing names and
    /// filesystem or device failures also return errors.
    async fn unlink(&mut self, dir: NodeId, name: &Name) -> FsResult<(), Self::DeviceError> {
        let _ = (dir, name);
        Err(ErrorKind::ReadOnly.into())
    }

    /// Removes the empty directory `name` from `dir`. Anything but a
    /// directory fails with [`ErrorKind::NotADirectory`], a directory with
    /// entries with [`ErrorKind::DirectoryNotEmpty`].
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::ReadOnly`] on a read-only mount,
    /// [`ErrorKind::NotADirectory`] for a non-directory, or
    /// [`ErrorKind::DirectoryNotEmpty`] for a directory with entries.
    /// Invalid or missing names and filesystem or device failures also return errors.
    async fn rmdir(&mut self, dir: NodeId, name: &Name) -> FsResult<(), Self::DeviceError> {
        let _ = (dir, name);
        Err(ErrorKind::ReadOnly.into())
    }

    /// Moves `from` in `from_dir` to `to` in `to_dir`. The moved node keeps
    /// its id. Replacing an existing `to` removes it as `unlink` or `rmdir`
    /// would, so an open target fails with [`ErrorKind::Busy`] under the same
    /// rule. An unknown `mode` fails with [`ErrorKind::Unsupported`].
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::ReadOnly`] on a read-only mount or an error if
    /// the names, parents, replacement policy, or directory relationship
    /// prevent the move. Filesystem and device failures may leave partial changes.
    async fn rename(
        &mut self,
        from_dir: NodeId,
        from: &Name,
        to_dir: NodeId,
        to: &Name,
        mode: RenameMode,
    ) -> FsResult<(), Self::DeviceError> {
        let _ = (from_dir, from, to_dir, to, mode);
        Err(ErrorKind::ReadOnly.into())
    }

    /// Writes every piece of cached metadata and flushes the device. The
    /// default succeeds when [`Capabilities::writable`] is false, since there
    /// is nothing to write.
    ///
    /// As for [`fsync`](Self::fsync), durability depends on the device's `flush`.
    ///
    /// # Errors
    ///
    /// Returns an error if pending metadata cannot be written or the device
    /// cannot be flushed. The default fails with [`ErrorKind::Unsupported`]
    /// on a writable filesystem, whose changes it cannot make durable.
    async fn sync(&mut self) -> FsResult<(), Self::DeviceError> {
        if self.capabilities().writable() {
            return Err(ErrorKind::Unsupported.into());
        }
        Ok(())
    }
}

impl<P: super::FileSystemPointer<Target: FileSystem>> FileSystem for P {
    type DeviceError = <P::Target as FileSystem>::DeviceError;

    fn capabilities(&self) -> Capabilities {
        (**self).capabilities()
    }
    fn root(&self) -> NodeId {
        (**self).root()
    }
    async fn statfs(&mut self) -> FsResult<FsStats, Self::DeviceError> {
        (**self).statfs().await
    }
    async fn label<'b>(&mut self, buf: &'b mut [u8]) -> FsResult<Option<&'b str>, Self::DeviceError> {
        (**self).label(buf).await
    }
    async fn lookup(&mut self, dir: NodeId, name: &Name) -> FsResult<NodeId, Self::DeviceError> {
        (**self).lookup(dir, name).await
    }
    fn forget(&mut self, node: NodeId, count: u64) {
        (**self).forget(node, count)
    }
    async fn parent(&mut self, dir: NodeId) -> FsResult<NodeId, Self::DeviceError> {
        (**self).parent(dir).await
    }
    async fn resolve(&mut self, path: &[u8], how: Resolve) -> FsResult<NodeId, Self::DeviceError> {
        (**self).resolve(path, how).await
    }
    async fn stat(&mut self, node: NodeId) -> FsResult<Metadata, Self::DeviceError> {
        (**self).stat(node).await
    }
    async fn readdir(&mut self, dir: NodeId, from: DirCursor) -> FsResult<Option<DirEntry>, Self::DeviceError> {
        (**self).readdir(dir, from).await
    }
    async fn readlink<'b>(&mut self, node: NodeId, buf: &'b mut [u8]) -> FsResult<&'b [u8], Self::DeviceError> {
        (**self).readlink(node, buf).await
    }
    async fn open(&mut self, node: NodeId, mode: OpenMode) -> FsResult<(), Self::DeviceError> {
        (**self).open(node, mode).await
    }
    async fn close(&mut self, node: NodeId) -> FsResult<(), Self::DeviceError> {
        (**self).close(node).await
    }
    async fn read(&mut self, node: NodeId, offset: u64, buf: &mut [u8]) -> FsResult<usize, Self::DeviceError> {
        (**self).read(node, offset, buf).await
    }
    async fn setattr(&mut self, node: NodeId, changes: &SetAttr) -> FsResult<(), Self::DeviceError> {
        (**self).setattr(node, changes).await
    }
    async fn write(&mut self, node: NodeId, offset: u64, buf: &[u8]) -> FsResult<usize, Self::DeviceError> {
        (**self).write(node, offset, buf).await
    }
    async fn truncate(&mut self, node: NodeId, len: u64) -> FsResult<(), Self::DeviceError> {
        (**self).truncate(node, len).await
    }
    async fn fsync(&mut self, node: NodeId) -> FsResult<(), Self::DeviceError> {
        (**self).fsync(node).await
    }
    async fn create(&mut self, dir: NodeId, name: &Name, attrs: &SetAttr) -> FsResult<NodeId, Self::DeviceError> {
        (**self).create(dir, name, attrs).await
    }
    async fn mkdir(&mut self, dir: NodeId, name: &Name, attrs: &SetAttr) -> FsResult<NodeId, Self::DeviceError> {
        (**self).mkdir(dir, name, attrs).await
    }
    async fn unlink(&mut self, dir: NodeId, name: &Name) -> FsResult<(), Self::DeviceError> {
        (**self).unlink(dir, name).await
    }
    async fn rmdir(&mut self, dir: NodeId, name: &Name) -> FsResult<(), Self::DeviceError> {
        (**self).rmdir(dir, name).await
    }
    async fn rename(
        &mut self,
        from_dir: NodeId,
        from: &Name,
        to_dir: NodeId,
        to: &Name,
        mode: RenameMode,
    ) -> FsResult<(), Self::DeviceError> {
        (**self).rename(from_dir, from, to_dir, to, mode).await
    }
    async fn sync(&mut self) -> FsResult<(), Self::DeviceError> {
        (**self).sync().await
    }
}

}
