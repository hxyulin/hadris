use super::super::io;
use super::filesystem::FileSystem;
use super::volume::Volume;
use super::walk::Walk;
use crate::{
    DirCursor, DirEntry, Error, ErrorKind, FsResult, Metadata, NodeId, OpenOptions, SetAttr, WalkEntry,
};
use alloc::vec::Vec;
use hadris_io::SeekFrom;

io_transform! {

/// A volume pin that also owns an open when `CLOSE` is set.
pub(super) struct Pinned<F: FileSystem, const CLOSE: bool = false> {
    pub(super) vol: Volume<F>,
    node: Option<NodeId>,
}

impl<F: FileSystem, const CLOSE: bool> Pinned<F, CLOSE> {
    pub(super) fn new(vol: Volume<F>, node: NodeId) -> Self {
        Self { vol, node: Some(node) }
    }

    pub(super) fn node(&self) -> NodeId {
        self.node.expect("released pin")
    }
}

impl<F: FileSystem, const CLOSE: bool> Drop for Pinned<F, CLOSE> {
    fn drop(&mut self) {
        if let Some(node) = self.node {
            self.vol.release(node, CLOSE);
        }
    }
}

/// An open file of a [`Volume`], with its own position.
///
/// Several handles on one node see each other's writes and size at once,
/// and a handle keeps working after its file is renamed or moved. The file
/// is open while the handle lives, so removing its last name fails with
/// [`ErrorKind::Busy`].
///
/// [`close`](Self::close) publishes the file's size and times and reports
/// errors. In the sync mode dropping the handle closes it too, ignoring
/// errors; the async mode cannot await in `Drop`, so there a dropped file is
/// closed by the next call on the volume. It implements the `hadris-io`
/// traits, and in the sync mode the `std::io` traits.
#[must_use = "dropping a file closes it without reporting errors"]
pub struct File<F: FileSystem> {
    pin: Pinned<F, true>,
    pos: u64,
    options: OpenOptions,
}

impl<F: FileSystem> File<F> {
    pub(super) fn new(vol: Volume<F>, node: NodeId, options: OpenOptions) -> Self {
        Self { pin: Pinned::new(vol, node), pos: 0, options }
    }

    /// The file's node.
    pub fn node(&self) -> NodeId {
        self.pin.node()
    }

    /// Reads at the position and advances it.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidInput`] if reading was not enabled.
    /// Propagates filesystem and device errors; `buf` may be partly modified.
    pub async fn read(&mut self, buf: &mut [u8]) -> FsResult<usize, F::DeviceError> {
        let n = self.read_at(self.pos, buf).await?;
        self.pos += n as u64;
        Ok(n)
    }

    /// Writes at the position, or at the end in append mode, and advances
    /// it by the successful byte count. An error may leave partial changes
    /// without reporting progress; see [`FileSystem::write`].
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidInput`] if writing was not enabled.
    /// Propagates metadata, filesystem, and device errors.
    pub async fn write(&mut self, buf: &[u8]) -> FsResult<usize, F::DeviceError> {
        if !self.options.is_write() {
            return Err(ErrorKind::InvalidInput.into());
        }
        let (vol, node, append, pos) = (&self.pin.vol, self.pin.node(), self.options.is_append(), &mut self.pos);
        watched!(vol, {
            let mut fs = vol.enter().await?;
            if append {
                *pos = fs.stat(node).await?.len();
            }
            let n = fs.write(node, *pos, buf).await?;
            *pos += n as u64;
            Ok(n)
        })
    }

    /// Reads at `offset` without moving the position, as `pread`.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidInput`] if reading was not enabled.
    /// Propagates filesystem and device errors; `buf` may be partly modified.
    pub async fn read_at(&self, offset: u64, buf: &mut [u8]) -> FsResult<usize, F::DeviceError> {
        if !self.options.is_read() {
            return Err(ErrorKind::InvalidInput.into());
        }
        watched!(self.pin.vol, { self.pin.vol.enter().await?.read(self.node(), offset, buf).await })
    }

    /// Writes at `offset` without moving the position, as `pwrite`, also in
    /// append mode. Returns the successful byte count; see
    /// [`FileSystem::write`] for errors.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidInput`] if writing was not enabled.
    /// Propagates filesystem and device errors; progress on failure is unknown.
    pub async fn write_at(&self, offset: u64, buf: &[u8]) -> FsResult<usize, F::DeviceError> {
        if !self.options.is_write() {
            return Err(ErrorKind::InvalidInput.into());
        }
        watched!(self.pin.vol, { self.pin.vol.enter().await?.write(self.node(), offset, buf).await })
    }

    /// Changes the file's times, permissions, owner or attributes. It needs
    /// no write access, as `fchmod` does not, but a read-only mount refuses
    /// it.
    ///
    /// # Errors
    ///
    /// Returns an error if the mount is read-only, the requested attributes
    /// cannot be stored, or the filesystem or device fails.
    pub async fn set_attr(&self, changes: &SetAttr) -> FsResult<(), F::DeviceError> {
        watched!(self.pin.vol, { self.pin.vol.enter().await?.setattr(self.node(), changes).await })
    }

    /// Moves the position and returns it.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidInput`] if the position is negative or
    /// overflows `u64`. Seeking relative to the end also propagates metadata errors.
    pub async fn seek(&mut self, pos: SeekFrom) -> FsResult<u64, F::DeviceError> {
        let len = match pos {
            SeekFrom::End(_) => self.metadata().await?.len(),
            _ => 0,
        };
        self.pos = pos.resolve(self.pos, len).ok_or(ErrorKind::InvalidInput)?;
        Ok(self.pos)
    }

    /// Truncates or extends the file.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidInput`] if writing was not enabled.
    /// Propagates errors from [`FileSystem::truncate`].
    pub async fn set_len(&mut self, len: u64) -> FsResult<(), F::DeviceError> {
        if !self.options.is_write() {
            return Err(ErrorKind::InvalidInput.into());
        }
        let (vol, node) = (&self.pin.vol, self.pin.node());
        watched!(vol, { vol.enter().await?.truncate(node, len).await })
    }

    /// The file's metadata.
    ///
    /// # Errors
    ///
    /// Propagates errors from [`FileSystem::stat`].
    pub async fn metadata(&self) -> FsResult<Metadata, F::DeviceError> {
        watched!(self.pin.vol, { self.pin.vol.enter().await?.stat(self.node()).await })
    }

    /// Makes the file durable, as `fsync` does, if the device's `flush` is
    /// durable.
    ///
    /// # Errors
    ///
    /// Propagates errors from [`FileSystem::fsync`].
    pub async fn sync_all(&self) -> FsResult<(), F::DeviceError> {
        watched!(self.pin.vol, { self.pin.vol.enter().await?.fsync(self.node()).await })
    }

    /// Closes the file, publishing its size and times. It does not flush the
    /// device; call [`sync_all`](Self::sync_all) first for durability.
    ///
    /// # Errors
    ///
    /// Propagates errors from [`FileSystem::close`] or from entering a
    /// failed volume. The handle is consumed even when closing fails.
    pub async fn close(mut self) -> FsResult<(), F::DeviceError> {
        let (vol, node, pin) = (&self.pin.vol, self.pin.node(), &mut self.pin.node);
        watched!(vol, {
            let mut fs = vol.enter().await?;
            let held = vol.hold_file(node);
            *pin = None;
            held.close(&mut *fs).await
        })
    }
}

impl<F: FileSystem> core::fmt::Debug for File<F> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("File")
            .field("node", &self.node())
            .field("pos", &self.pos)
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl<F: FileSystem> hadris_io::ErrorType for File<F> {
    type Error = Error<F::DeviceError>;
}

impl<F: FileSystem> io::Read for File<F> {
    async fn read(&mut self, buf: &mut [u8]) -> FsResult<usize, F::DeviceError> {
        File::read(self, buf).await
    }
}

impl<F: FileSystem> io::Write for File<F> {
    async fn write(&mut self, buf: &[u8]) -> FsResult<usize, F::DeviceError> {
        File::write(self, buf).await
    }

    async fn flush(&mut self) -> FsResult<(), F::DeviceError> {
        Ok(())
    }
}

impl<F: FileSystem> io::Seek for File<F> {
    async fn seek(&mut self, pos: SeekFrom) -> FsResult<u64, F::DeviceError> {
        File::seek(self, pos).await
    }
}

/// A listing of a directory of a [`Volume`].
///
/// An `Iterator` in the sync mode; call [`next_entry`](Self::next_entry) in
/// the async mode. Fuses after an error.
pub struct ReadDir<F: FileSystem> {
    pin: Pinned<F>,
    cursor: DirCursor,
    done: bool,
}

impl<F: FileSystem> ReadDir<F> {
    pub(super) fn new(vol: Volume<F>, dir: NodeId) -> Self {
        Self { pin: Pinned::new(vol, dir), cursor: DirCursor::START, done: false }
    }

    /// Opens the file `entry`, listed by this `ReadDir`, as
    /// [`Volume::open_node`] does.
    ///
    /// # Errors
    ///
    /// Returns the validation, lookup, and open errors documented on
    /// [`Volume::open_node`].
    pub async fn open(&self, entry: &DirEntry, options: OpenOptions) -> FsResult<File<F>, F::DeviceError> {
        self.pin.vol.open_node(self.pin.node(), entry, options).await
    }

    /// The next entry, or `None` at the end or after an error.
    ///
    /// # Errors
    ///
    /// The returned entry is an error if reading the directory or entering
    /// the volume fails. After that error, subsequent calls return `None`.
    pub async fn next_entry(&mut self) -> Option<FsResult<DirEntry, F::DeviceError>> {
        if self.done {
            return None;
        }
        let (vol, dir, cursor) = (&self.pin.vol, self.pin.node(), self.cursor);
        let next = watched!(vol, {
            match vol.enter().await {
                Ok(mut fs) => fs.readdir(dir, cursor).await,
                Err(err) => Err(err),
            }
        });
        if let Ok(Some(entry)) = &next {
            self.cursor = entry.next_cursor();
        } else {
            self.done = true;
        }
        next.transpose()
    }
}

impl<F: FileSystem> core::fmt::Debug for ReadDir<F> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ReadDir")
            .field("dir", &self.pin.node())
            .field("cursor", &self.cursor)
            .finish_non_exhaustive()
    }
}

/// A depth-first walk below a directory of a [`Volume`], from
/// [`Volume::walk`]: each directory comes before its children, which come
/// in `readdir` order, and every entry carries its path.
///
/// An `Iterator` in the sync mode; call [`next_entry`](Self::next_entry) in
/// the async mode. The walk pins the directory it started from and nothing
/// below it, and locks the volume once per step. The ids it lists stay
/// valid while the tree does not change, so a change made between steps may
/// end the walk with [`ErrorKind::NotFound`]. A directory that is one of
/// its own ancestors ends it with [`ErrorKind::Corrupt`], and one more than
/// 1024 levels deep with [`ErrorKind::LimitExceeded`]. Fuses after an
/// error.
pub struct WalkDir<F: FileSystem> {
    pin: Pinned<F>,
    paths: PathWalk,
}

/// One entry of a [`WalkDir`].
#[derive(Clone)]
pub struct WalkDirEntry {
    path: Vec<u8>,
    dir: NodeId,
    entry: DirEntry,
    depth: u32,
}

impl WalkDirEntry {
    /// The path of the entry: the walked path, `/` and the names below it.
    pub fn path(&self) -> &[u8] {
        &self.path
    }

    /// The directory that lists the entry, for [`Volume::open_node`].
    pub fn dir(&self) -> NodeId {
        self.dir
    }

    /// The directory entry, with the name, node and metadata `readdir`
    /// gave.
    pub fn entry(&self) -> &DirEntry {
        &self.entry
    }

    /// The depth, 1 for the children of the walked directory.
    pub fn depth(&self) -> u32 {
        self.depth
    }

    /// Takes the path.
    pub fn into_path(self) -> Vec<u8> {
        self.path
    }
}

impl core::fmt::Debug for WalkDirEntry {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WalkDirEntry")
            .field("path", &crate::name::Name::from_bytes(&self.path))
            .field("dir", &self.dir)
            .field("entry", &self.entry)
            .field("depth", &self.depth)
            .finish()
    }
}

/// Paths of the current entry and its directory ancestors.
pub(super) struct PathWalk {
    pub(super) walk: Walk<'static>,
    pub(super) path: Vec<u8>,
    ancestors: Vec<usize>,
}

impl PathWalk {
    pub(super) fn new(top: NodeId, path: &[u8]) -> Self {
        let mut base = path.to_vec();
        while base.last() == Some(&b'/') {
            base.pop();
        }
        Self {
            walk: Walk::new(top),
            ancestors: alloc::vec![base.len()],
            path: base,
        }
    }

    pub(super) fn directory_path(&self) -> &[u8] {
        &self.path[..self.ancestors[self.walk.depth() - 1]]
    }

    pub(super) fn advance(&mut self, found: &WalkEntry) -> NodeId {
        let depth = found.depth() as usize;
        let entry = found.entry();
        self.ancestors.truncate(depth);
        self.path.truncate(self.ancestors[depth - 1]);
        self.path.push(b'/');
        self.path.extend_from_slice(entry.name().as_bytes());
        if entry.file_type().is_dir() {
            self.ancestors.push(self.path.len());
        }
        self.walk.current().expect("a yielded entry has a parent").0
    }
}

impl<F: FileSystem> WalkDir<F> {
    pub(super) fn new(vol: Volume<F>, top: NodeId, path: &[u8]) -> Self {
        Self { pin: Pinned::new(vol, top), paths: PathWalk::new(top, path) }
    }

    /// Stops the walk from descending into the directory just returned.
    pub fn skip_dir(&mut self) {
        self.paths.walk.skip_dir();
    }

    /// The next entry, or `None` at the end or after an error.
    pub async fn next_entry(&mut self) -> Option<FsResult<WalkDirEntry, F::DeviceError>> {
        let (vol, walk) = (&self.pin.vol, &mut self.paths.walk);
        if walk.done {
            return None;
        }
        let next = watched!(vol, {
            match vol.enter().await {
                Ok(mut fs) => walk.next(&mut *fs).await,
                Err(err) => {
                    walk.done = true;
                    Err(err)
                }
            }
        });
        Some(next.transpose()?.map(|found| {
            let dir = self.paths.advance(&found);
            WalkDirEntry { path: self.paths.path.clone(), dir, entry: *found.entry(), depth: found.depth() }
        }))
    }
}

impl<F: FileSystem> core::fmt::Debug for WalkDir<F> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WalkDir")
            .field("top", &self.pin.node())
            .field("walk", &self.paths.walk)
            .finish_non_exhaustive()
    }
}

}

sync_only! {
    impl<F: FileSystem> Iterator for ReadDir<F> {
        type Item = FsResult<DirEntry, F::DeviceError>;

        fn next(&mut self) -> Option<Self::Item> {
            self.next_entry()
        }
    }

    impl<F: FileSystem> Iterator for WalkDir<F> {
        type Item = FsResult<WalkDirEntry, F::DeviceError>;

        fn next(&mut self) -> Option<Self::Item> {
            self.next_entry()
        }
    }

    impl<F: FileSystem> std::io::Read for File<F> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            Ok(File::read(self, buf)?)
        }
    }

    impl<F: FileSystem> std::io::Write for File<F> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            Ok(File::write(self, buf)?)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<F: FileSystem> std::io::Seek for File<F> {
        fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
            Ok(File::seek(self, pos.into())?)
        }
    }
}
