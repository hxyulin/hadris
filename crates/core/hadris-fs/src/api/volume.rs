use super::super::lock::{Guard, Lock};
use super::filesystem::FileSystem;
use super::handle::{File, ReadDir, WalkDir};
use super::paths::{check_directory, components, skip_lexical, split_parent, write_all_at};
use crate::{
    DirCursor, DirEntry, ErrorKind, FsResult, Metadata, Name, NodeId, OpenMode, OpenOptions,
    PathError, RenameMode, Resolve, SetAttr,
};
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

/// A call a dropped handle could not make, waiting for the next lock.
#[derive(Debug, Clone, Copy)]
pub(super) enum Pending {
    Close(NodeId),
    Forget(NodeId),
}

/// Resolution policy for `symlink_metadata` and `read_link`.
const fn no_follow(how: Resolve) -> Resolve {
    match how {
        Resolve::Follow => Resolve::NoFollow,
        other => other,
    }
}

pub(super) struct Shared<F> {
    fs: Lock<F>,
    pending: spin::Mutex<VecDeque<Pending>>,
    resolve: Resolve,
    failed: AtomicBool,
}

/// Marks a volume failed when dropped, as by an unwind out of a poll.
#[allow(dead_code)]
struct Unwinding<'a>(&'a AtomicBool);

impl Drop for Unwinding<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// A pin held across an `.await`. Dropped before [`forget`](Self::forget)
/// or [`keep`](Self::keep), as when its future is dropped, it queues the
/// release for the next lock, with a close when `open` is set. Without
/// `pinned` it guards an open only.
pub(super) struct Held<'a> {
    pending: &'a spin::Mutex<VecDeque<Pending>>,
    node: Option<NodeId>,
    open: bool,
    pinned: bool,
}

impl<'a> Held<'a> {
    fn new(pending: &'a spin::Mutex<VecDeque<Pending>>, node: NodeId) -> Self {
        Self {
            pending,
            node: Some(node),
            open: false,
            pinned: true,
        }
    }

    pub(super) fn node(&self) -> NodeId {
        self.node.expect("released pin")
    }

    /// Hands the pin to the caller.
    pub(super) fn keep(mut self) -> NodeId {
        self.node.take().expect("released pin")
    }

    pub(super) fn mark_open(&mut self) {
        self.open = true;
    }

    /// Records that the guarded open was closed, so a drop queues no close.
    pub(super) fn closed(&mut self) {
        self.open = false;
    }

    pub(super) fn forget<F: FileSystem + ?Sized>(mut self, fs: &mut F) {
        if let Some(node) = self.node.take()
            && self.pinned
        {
            fs.forget(node, 1);
        }
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        if let Some(node) = self.node.take() {
            let mut pending = self.pending.lock();
            if self.open {
                pending.push_back(Pending::Close(node));
            }
            if self.pinned {
                pending.push_back(Pending::Forget(node));
            }
        }
    }
}

io_transform! {

/// A filesystem shared between handles and tasks, with paths and handles
/// named after `std::fs`.
///
/// Clones are cheap and share the volume. Each call locks the filesystem
/// once, and a path resolves under that one lock hold, so calls on one
/// volume serialize. The sync `Volume` locks a `std::sync::Mutex` and needs
/// `std`; the async one locks an async mutex and needs only `alloc`.
///
/// Paths are `/`-separated bytes from the root and resolve with the
/// [`Resolve`] policy given to [`with_resolve`](Self::with_resolve),
/// [`Resolve::Lexical`] for [`new`](Self::new).
///
/// # Panics during a call
///
/// A panic while the filesystem is locked, in a driver, a device or the
/// caller's own code holding a [`VolumeGuard`], may leave the driver
/// mid-change, so the volume fails for good. Every later path or handle
/// call returns [`Detail::VolumeFailed`](crate::Detail::VolumeFailed) with
/// kind [`ErrorKind::Io`], without reaching the driver, and calls that
/// dropped handles queued are discarded. [`is_failed`](Self::is_failed)
/// tells, and [`into_inner`](Self::into_inner) still gives the filesystem
/// back, whose state may then be inconsistent.
///
/// The sync volume detects every such panic by the poisoning of its
/// `std::sync::Mutex`. The async volume detects a panic out of a poll of its
/// own calls and handle calls, also without `std`, and with `std` any panic
/// that drops a [`VolumeGuard`] while unwinding.
///
/// ```rust,no_run
/// use hadris_fs::sync::{FileSystem, Volume};
/// use hadris_fs::{FsResult, OpenOptions};
/// # fn example<F: FileSystem>(fs: F) -> FsResult<(), F::DeviceError> {
/// let vol = Volume::new(fs);
/// let mut log = vol.open("/log.txt", OpenOptions::new().write().create().append())?;
/// log.write(b"hello\n")?;
/// log.close()?;
/// # Ok(())
/// # }
/// ```
pub struct Volume<F> {
    shared: Arc<Shared<F>>,
}

/// The filesystem of a [`Volume`], locked by [`Volume::lock`].
///
/// Dereferences to the filesystem, for node calls and format-specific
/// methods.
pub struct VolumeGuard<'a, F: FileSystem> {
    fs: Guard<'a, F>,
    #[allow(dead_code)]
    pending: &'a spin::Mutex<VecDeque<Pending>>,
    #[allow(dead_code)]
    failed: &'a AtomicBool,
}

pub(super) type ReadScope<'a> = &'a spin::Mutex<VecDeque<Pending>>;

impl<F> Volume<F> {
    pub(super) fn origin(&self) -> *const () {
        core::ptr::from_ref(self.read_scope()).cast()
    }

    pub(super) fn read_scope(&self) -> ReadScope<'_> {
        &self.shared.pending
    }
}

impl<'a, F: FileSystem> VolumeGuard<'a, F> {
    pub(super) fn read_scope(&self) -> ReadScope<'a> {
        self.pending
    }
}

async_only! {
    impl<'a, F: FileSystem> VolumeGuard<'a, F> {
        pub(super) fn failure_flag(&self) -> &'a AtomicBool {
            self.failed
        }
    }

    /// Polls `call`, setting `failed` if the poll unwinds. It takes a pinned
    /// reference because an async function taking the future by value would
    /// store it twice.
    pub(super) fn poll_watched<T>(
        failed: &AtomicBool,
        call: core::pin::Pin<&mut impl core::future::Future<Output = T>>,
        cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<T> {
        let armed = Unwinding(failed);
        let polled = call.poll(cx);
        core::mem::forget(armed);
        polled
    }
}

io_transform! {

impl Held<'_> {
    pub(super) async fn close<F: FileSystem + ?Sized>(mut self, fs: &mut F) -> FsResult<(), F::DeviceError> {
        let closed = fs.close(self.node()).await;
        self.closed();
        self.forget(fs);
        closed
    }
}

pub(super) async fn read_opened<F: FileSystem + ?Sized>(
    fs: &mut F, scope: ReadScope<'_>, node: NodeId, offset: u64, buf: &mut [u8],
) -> Result<usize, PathError> {
    fs.open(node, OpenMode::Read).await?;
    let open = Held { pending: scope, node: Some(node), open: true, pinned: false };
    let read = fs.read(node, offset, buf).await;
    let closed = open.close(fs).await;
    let n = read?;
    closed?;
    Ok(n)
}

}

impl<F> Clone for Volume<F> {
    fn clone(&self) -> Self {
        Self { shared: Arc::clone(&self.shared) }
    }
}

impl<F> core::fmt::Debug for Volume<F> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Volume").field("resolve", &self.shared.resolve).finish_non_exhaustive()
    }
}

impl<F: FileSystem> core::ops::Deref for VolumeGuard<'_, F> {
    type Target = F;

    fn deref(&self) -> &F {
        &self.fs
    }
}

sync_only! {
    impl<F: FileSystem> VolumeGuard<'_, F> {
        /// Copies a tree, including lazy content from this locked volume.
        ///
        /// # Errors
        ///
        /// Returns the same errors as [`copy_tree`](super::copy_tree).
        pub fn copy_tree(&mut self, tree: &crate::Tree, dir: NodeId) -> Result<crate::Report, PathError> {
            let scope = self.read_scope();
            super::copy::copy_tree_scoped(tree, &mut **self, Some(scope), dir)
        }
    }
}

impl<F: FileSystem> core::fmt::Debug for VolumeGuard<'_, F> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("VolumeGuard").finish_non_exhaustive()
    }
}

impl<F: FileSystem> core::ops::DerefMut for VolumeGuard<'_, F> {
    fn deref_mut(&mut self) -> &mut F {
        &mut self.fs
    }
}

impl<F: FileSystem> Drop for VolumeGuard<'_, F> {
    fn drop(&mut self) {
        #[cfg(feature = "std")]
        if std::thread::panicking() {
            self.failed.store(true, Ordering::Release);
        }
        sync_only! {
            if !self.failed.load(Ordering::Acquire) {
                run_pending(self.pending, &mut *self.fs);
            }
        }
    }
}

/// Runs the calls dropped handles queued, in order. Close errors are
/// ignored, as in the `Drop` that queued them. A cancelled close stays queued
/// ahead of the matching forget.
async fn run_pending<F: FileSystem + ?Sized>(pending: &spin::Mutex<VecDeque<Pending>>, fs: &mut F) {
    loop {
        let Some(call) = pending.lock().front().copied() else {
            break;
        };
        match call {
            Pending::Close(node) => {
                let _ = fs.close(node).await;
            }
            Pending::Forget(node) => fs.forget(node, 1),
        }
        pending.lock().pop_front();
    }
}

impl<F: FileSystem> Volume<F> {
    /// Shares `fs`. Paths resolve lexically.
    pub fn new(fs: F) -> Self {
        Self::with_resolve(fs, Resolve::Lexical)
    }

    /// Shares `fs`, resolving every path with `resolve`.
    pub fn with_resolve(fs: F, resolve: Resolve) -> Self {
        Self {
            shared: Arc::new(Shared {
                fs: Lock::new(fs),
                pending: spin::Mutex::new(VecDeque::new()),
                resolve,
                failed: AtomicBool::new(false),
            }),
        }
    }

    /// Locks the filesystem for node calls and format-specific methods.
    ///
    /// Dropping a [`File`] or [`ReadDir`] of this volume while holding the
    /// guard queues its close and does not deadlock. Calling a path method
    /// on this volume while holding the guard deadlocks, as with any mutex.
    ///
    /// # Errors
    ///
    /// [`Detail::VolumeFailed`](crate::Detail::VolumeFailed) when the volume
    /// [failed](Self::is_failed). Take the filesystem back with
    /// [`into_inner`](Self::into_inner) to inspect or discard it.
    ///
    /// # Errors
    ///
    /// Returns an I/O error with [`Detail::VolumeFailed`](crate::Detail::VolumeFailed)
    /// if a previous panic left the volume failed. In sync mode, attempting to
    /// lock a volume again on the same thread returns [`ErrorKind::Busy`].
    pub async fn lock(&self) -> FsResult<VolumeGuard<'_, F>, F::DeviceError> {
        watched!(self, { self.enter().await })
    }

    /// Whether a panic during a call failed the volume, so every later
    /// call returns [`Detail::VolumeFailed`](crate::Detail::VolumeFailed).
    pub fn is_failed(&self) -> bool {
        self.shared.failed.load(Ordering::Acquire) || self.shared.fs.poisoned()
    }

    /// Locks the filesystem for a call, or fails when the volume failed.
    pub(super) async fn enter(&self) -> FsResult<VolumeGuard<'_, F>, F::DeviceError> {
        if self.is_failed() {
            return Err(crate::Detail::VolumeFailed.error());
        }
        sync_only! {
            if self.shared.fs.held_by_current_thread() {
                return Err(ErrorKind::Busy.into());
            }
        }
        let Some(mut fs) = self.shared.fs.lock().await else {
            return Err(crate::Detail::VolumeFailed.error());
        };
        if self.shared.failed.load(Ordering::Acquire) {
            return Err(crate::Detail::VolumeFailed.error());
        }
        let driver = &mut *fs;
        watched!(self, { run_pending(&self.shared.pending, driver).await });
        Ok(VolumeGuard { fs, pending: &self.shared.pending, failed: &self.shared.failed })
    }

    /// Returns the filesystem, after the calls dropped handles queued, or
    /// the volume while clones or handles of it exist.
    ///
    /// A [failed](Self::is_failed) volume gives its filesystem back without
    /// making the queued calls. Its state may be inconsistent, so check it
    /// or discard it rather than writing through it.
    ///
    /// # Errors
    ///
    /// Returns the volume itself while other clones or handles still exist.
    pub async fn into_inner(self) -> Result<F, Self> {
        match Arc::try_unwrap(self.shared) {
            Ok(shared) => {
                let failed = shared.failed.load(Ordering::Acquire) || shared.fs.poisoned();
                let mut fs = shared.fs.into_inner();
                if !failed {
                    run_pending(&shared.pending, &mut fs).await;
                }
                Ok(fs)
            }
            Err(shared) => Err(Self { shared }),
        }
    }

    async_only! {
    /// Polls `call`, marking the volume failed if a poll of it unwinds. A
    /// call dropped between polls, as by a cancelled future, is not a
    /// failure.
    pub(super) fn poll_watched<T>(
        &self,
        call: core::pin::Pin<&mut impl core::future::Future<Output = T>>,
        cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<T> {
        poll_watched(&self.shared.failed, call, cx)
    }
    }

    /// Makes the call a dropped handle owes on `node`: forgets it, after
    /// closing it when `close` is set. Runs now when the lock is free and
    /// the call needs no `.await`, and queues it for the next lock
    /// otherwise. A failed volume drops the call.
    pub(super) fn release(&self, node: NodeId, close: bool) {
        if self.is_failed() {
            return;
        }
        sync_only! {
            if let Some(mut fs) = self.shared.fs.try_lock() {
                run_pending(&self.shared.pending, &mut *fs);
                if close {
                    let _ = fs.close(node);
                }
                fs.forget(node, 1);
                return;
            }
        }
        async_only! {
            if !close
                && let Some(mut fs) = self.shared.fs.try_lock()
                && self.shared.pending.lock().is_empty()
            {
                if self.shared.failed.load(Ordering::Acquire) {
                    return;
                }
                let armed = Unwinding(&self.shared.failed);
                fs.forget(node, 1);
                core::mem::forget(armed);
                return;
            }
        }
        let mut held = self.hold(node);
        held.open = close;
    }

    /// Guards the pin of `node` while a call on this volume awaits.
    pub(super) fn hold(&self, node: NodeId) -> Held<'_> {
        Held::new(&self.shared.pending, node)
    }

    /// Guards both the open and the pin of `node` while a call on this
    /// volume awaits.
    pub(super) fn hold_file(&self, node: NodeId) -> Held<'_> {
        Held { pending: &self.shared.pending, node: Some(node), open: true, pinned: true }
    }

    /// Opens the file at `path` with `options`.
    ///
    /// A write open fails with [`ErrorKind::ReadOnly`] before anything is
    /// created or truncated, a directory with [`ErrorKind::IsADirectory`],
    /// and a symlink the volume's policy does not follow with
    /// [`ErrorKind::Symlink`].
    ///
    /// # Errors
    ///
    /// Returns an error for invalid options, path resolution failures, or
    /// refused access. Creating an existing file with `create_new` returns
    /// [`ErrorKind::AlreadyExists`]. Filesystem and device errors propagate;
    /// creation or truncation may have happened before a later failure.
    pub async fn open(&self, path: impl AsRef<[u8]>, options: OpenOptions) -> FsResult<File<F>, F::DeviceError> {
        watched!(self, {
            options.validate()?;
            let path = path.as_ref();
            let mut fs = self.enter().await?;
            let node = self.open_path(&mut *fs, path, options).await?;
            Ok(File::new(self.clone(), node.keep(), options))
        })
    }

    async fn open_path(&self, fs: &mut F, path: &[u8], options: OpenOptions) -> FsResult<Held<'_>, F::DeviceError> {
        let how = self.shared.resolve;
        if options.is_write() && !fs.capabilities().writable() {
            return Err(ErrorKind::ReadOnly.into());
        }
        let creating = options.is_create() || options.is_create_new();
        if creating && self.requires_directory(path) {
            split_parent(path)?;
            let dir = self.resolve_directory(fs, path).await?;
            fs.forget(dir, 1);
            let kind = if options.is_create_new() { ErrorKind::AlreadyExists } else { ErrorKind::IsADirectory };
            return Err(kind.into());
        }
        let node = if creating {
            let (dir, name) = self.hold_parent(fs, path).await?;
            let found = match fs.lookup(dir.node(), name).await {
                Ok(node) if options.is_create_new() => {
                    fs.forget(node, 1);
                    Err(ErrorKind::AlreadyExists.into())
                }
                Err(err) if err.kind() == ErrorKind::NotFound => fs.create(dir.node(), name, options.attr()).await,
                other => other,
            };
            dir.forget(fs);
            let node = self.hold(found?);
            if how == Resolve::Follow && is_symlink(fs, node.node()).await {
                node.forget(fs);
                self.hold(fs.resolve(path, how).await?)
            } else {
                node
            }
        } else {
            self.hold(fs.resolve(path, how).await?)
        };
        open_held(fs, node, options).await
    }

    /// Opens the file `entry` names in the directory `dir`, as `readdir`
    /// listed it, without resolving a path. `dir` is pinned, as the
    /// directory of a [`ReadDir`] or the root is, or was listed by this
    /// volume and has not changed since, as the
    /// [`dir`](super::WalkDirEntry::dir) of a [`WalkDir`] entry.
    ///
    /// The file is pinned by looking `entry`'s name up in `dir`, so the
    /// lookup rules of the format apply; a name that no longer leads to
    /// `entry`'s node, as after the directory changed, fails with
    /// [`ErrorKind::NotFound`]. A symlink is not followed and fails with
    /// [`ErrorKind::Symlink`]. `create` changes nothing, `create_new` fails
    /// with [`ErrorKind::AlreadyExists`], and the other options apply as for
    /// [`open`](Self::open).
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::NotFound`] if the entry no longer names the same
    /// node, or [`ErrorKind::AlreadyExists`] when `create_new` is set.
    /// Invalid options, refused access, and filesystem or device failures
    /// also return errors.
    pub async fn open_node(
        &self,
        dir: NodeId,
        entry: &DirEntry,
        options: OpenOptions,
    ) -> FsResult<File<F>, F::DeviceError> {
        watched!(self, {
            options.validate()?;
            if options.is_create_new() {
                return Err(ErrorKind::AlreadyExists.into());
            }
            let mut fs = self.enter().await?;
            if options.is_write() && !fs.capabilities().writable() {
                return Err(ErrorKind::ReadOnly.into());
            }
            let node = self.hold(fs.lookup(dir, entry.name()).await?);
            if node.node() != entry.node() {
                node.forget(&mut *fs);
                return Err(ErrorKind::NotFound.into());
            }
            let node = open_held(&mut *fs, node, options).await?;
            Ok(File::new(self.clone(), node.keep(), options))
        })
    }

    /// Reads the whole file at `path`, as `std::fs::read`.
    ///
    /// The buffer grows until a read returns 0, so a crafted image whose
    /// file declares a huge sparse length can use that much memory. On
    /// untrusted images, open the file and read it in bounded chunks instead.
    ///
    /// # Errors
    ///
    /// Propagates errors from opening, reading, or closing the file.
    /// Bytes already read are discarded if a later operation fails.
    pub async fn read(&self, path: impl AsRef<[u8]>) -> FsResult<Vec<u8>, F::DeviceError> {
        watched!(self, {
            let mut fs = self.enter().await?;
            let file = self.open_path(&mut *fs, path.as_ref(), OpenOptions::new().read()).await?;
            let read = read_all(&mut *fs, file.node()).await;
            let closed = file.close(&mut *fs).await;
            let data = read?;
            closed?;
            Ok(data)
        })
    }

    /// Writes `contents` as the whole file at `path`, creating it or
    /// truncating it first, as `std::fs::write`.
    ///
    /// # Errors
    ///
    /// Propagates errors from opening, writing, or closing the file.
    /// Failure may leave the file created, truncated, or partly written.
    pub async fn write(&self, path: impl AsRef<[u8]>, contents: impl AsRef<[u8]>) -> FsResult<(), F::DeviceError> {
        watched!(self, {
            let mut fs = self.enter().await?;
            let options = OpenOptions::new().write().create().truncate();
            let file = self.open_path(&mut *fs, path.as_ref(), options).await?;
            let written = write_all_at(&mut *fs, file.node(), 0, contents.as_ref()).await;
            let closed = file.close(&mut *fs).await;
            written?;
            closed
        })
    }

    /// Whether `path` names a node, following a final symlink when the
    /// volume's policy does, as `std::fs::exists`: `Ok(false)` when it is
    /// not found, and other errors as they are.
    ///
    /// # Errors
    ///
    /// Returns `false` for [`ErrorKind::NotFound`]. Other errors from path
    /// resolution or metadata access are propagated.
    pub async fn exists(&self, path: impl AsRef<[u8]>) -> FsResult<bool, F::DeviceError> {
        match self.metadata(path).await {
            Ok(_) => Ok(true),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Walks everything below the directory at `path`, depth first, each
    /// directory before its children, yielding every entry with its path.
    ///
    /// A directory that leads back to one of its ancestors, which only a
    /// corrupt volume holds, ends the walk with [`ErrorKind::Corrupt`].
    /// Each step locks the volume once; see [`WalkDir`] for changes made
    /// during the walk.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::NotADirectory`] if the path is not a directory.
    /// Propagates path resolution and metadata errors. Later traversal
    /// errors are returned by [`WalkDir::next_entry`].
    pub async fn walk(&self, path: impl AsRef<[u8]>) -> FsResult<WalkDir<F>, F::DeviceError> {
        watched!(self, {
            let path = path.as_ref();
            let mut fs = self.enter().await?;
            let node = self.resolve_directory(&mut *fs, path).await?;
            drop(fs);
            Ok(WalkDir::new(self.clone(), node, path))
        })
    }

    /// Metadata of the node at `path`, following a final symlink when the
    /// volume's policy does.
    ///
    /// # Errors
    ///
    /// Propagates errors from path resolution and [`FileSystem::stat`].
    pub async fn metadata(&self, path: impl AsRef<[u8]>) -> FsResult<Metadata, F::DeviceError> {
        self.stat_path(path.as_ref(), self.shared.resolve).await
    }

    /// Metadata of the node at `path`, never following a final symlink.
    ///
    /// # Errors
    ///
    /// Propagates errors from path resolution and [`FileSystem::stat`].
    pub async fn symlink_metadata(&self, path: impl AsRef<[u8]>) -> FsResult<Metadata, F::DeviceError> {
        self.stat_path(path.as_ref(), no_follow(self.shared.resolve)).await
    }

    async fn stat_path(&self, path: &[u8], how: Resolve) -> FsResult<Metadata, F::DeviceError> {
        watched!(self, {
            let mut fs = self.enter().await?;
            let node = self.hold(fs.resolve(path, how).await?);
            let meta = fs.stat(node.node()).await;
            node.forget(&mut *fs);
            meta
        })
    }

    /// Lists the directory at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::NotADirectory`] if the path is not a directory.
    /// Propagates path resolution and metadata errors. Entry-reading errors
    /// are returned by [`ReadDir::next_entry`].
    pub async fn read_dir(&self, path: impl AsRef<[u8]>) -> FsResult<ReadDir<F>, F::DeviceError> {
        watched!(self, {
            let mut fs = self.enter().await?;
            let node = self.resolve_directory(&mut *fs, path.as_ref()).await?;
            drop(fs);
            Ok(ReadDir::new(self.clone(), node))
        })
    }

    async fn resolve_directory(&self, fs: &mut F, path: &[u8]) -> FsResult<NodeId, F::DeviceError> {
        let node = fs.resolve(path, self.shared.resolve).await?;
        Ok(self.hold_directory(fs, node).await?.keep())
    }

    fn requires_directory(&self, path: &[u8]) -> bool {
        self.shared.resolve != Resolve::Lexical && path.ends_with(b"/")
    }

    async fn lookup_directory(&self, fs: &mut F, dir: NodeId, name: &Name) -> FsResult<Held<'_>, F::DeviceError> {
        let node = fs.lookup(dir, name).await?;
        self.hold_directory(fs, node).await
    }

    async fn hold_directory(&self, fs: &mut F, node: NodeId) -> FsResult<Held<'_>, F::DeviceError> {
        let node = self.hold(node);
        if let Err(err) = check_directory(fs, node.node()).await {
            node.forget(fs);
            return Err(err);
        }
        Ok(node)
    }

    async fn hold_parent<'p>(&self, fs: &mut F, path: &'p [u8]) -> FsResult<(Held<'_>, &'p Name), F::DeviceError> {
        let (parent, name) = split_parent(path)?;
        Ok((self.hold(fs.resolve(parent, self.shared.resolve).await?), name))
    }

    /// The target of the symlink at `path`.
    ///
    /// # Errors
    ///
    /// Returns an error if the path cannot be resolved, is not a symlink,
    /// or its target cannot be read. A reported or actual target longer
    /// than 4096 bytes returns [`ErrorKind::LimitExceeded`].
    pub async fn read_link(&self, path: impl AsRef<[u8]>) -> FsResult<Vec<u8>, F::DeviceError> {
        watched!(self, {
            let mut fs = self.enter().await?;
            let node = self.hold(fs.resolve(path.as_ref(), no_follow(self.shared.resolve)).await?);
            let target = read_link_of(&mut *fs, node.node()).await;
            node.forget(&mut *fs);
            target
        })
    }

    /// Creates the directory at `path`.
    ///
    /// # Errors
    ///
    /// Propagates path resolution and [`FileSystem::mkdir`] errors, including
    /// [`ErrorKind::AlreadyExists`] when the final name already exists.
    pub async fn create_dir(&self, path: impl AsRef<[u8]>) -> FsResult<(), F::DeviceError> {
        watched!(self, {
            let mut fs = self.enter().await?;
            let (dir, name) = self.hold_parent(&mut *fs, path.as_ref()).await?;
            let made = fs.mkdir(dir.node(), name, &SetAttr::new()).await;
            dir.forget(&mut *fs);
            fs.forget(made?, 1);
            Ok(())
        })
    }

    /// Creates the directory at `path` and every missing parent.
    ///
    /// # Errors
    ///
    /// Returns an error if a component is not a directory or a missing
    /// directory cannot be created. Earlier directories remain on failure.
    pub async fn create_dir_all(&self, path: impl AsRef<[u8]>) -> FsResult<(), F::DeviceError> {
        watched!(self, {
            let mut fs = self.enter().await?;
            create_dir_all(&mut *fs, &self.shared.pending, path.as_ref(), self.shared.resolve).await
        })
    }

    /// Removes the file or symlink at `path`.
    ///
    /// # Errors
    ///
    /// Propagates path resolution and [`FileSystem::unlink`] errors, including
    /// [`ErrorKind::IsADirectory`] and [`ErrorKind::Busy`]. With [`Resolve::Follow`]
    /// or [`Resolve::NoFollow`], a trailing slash on a file returns
    /// [`ErrorKind::NotADirectory`].
    pub async fn remove_file(&self, path: impl AsRef<[u8]>) -> FsResult<(), F::DeviceError> {
        watched!(self, {
            let mut fs = self.enter().await?;
            self.remove_entry(&mut *fs, path.as_ref(), false).await
        })
    }

    /// Removes the empty directory at `path`.
    ///
    /// # Errors
    ///
    /// Propagates path resolution and [`FileSystem::rmdir`] errors, including
    /// [`ErrorKind::NotADirectory`] and [`ErrorKind::DirectoryNotEmpty`].
    pub async fn remove_dir(&self, path: impl AsRef<[u8]>) -> FsResult<(), F::DeviceError> {
        watched!(self, {
            let mut fs = self.enter().await?;
            self.remove_entry(&mut *fs, path.as_ref(), true).await
        })
    }

    async fn remove_entry(&self, fs: &mut F, path: &[u8], directory: bool) -> FsResult<(), F::DeviceError> {
        let (dir, name) = self.hold_parent(fs, path).await?;
        let removed = if directory {
            fs.rmdir(dir.node(), name).await
        } else if self.requires_directory(path) {
            self.lookup_directory(fs, dir.node(), name).await.and_then(|node| {
                node.forget(fs);
                Err(ErrorKind::IsADirectory.into())
            })
        } else {
            fs.unlink(dir.node(), name).await
        };
        dir.forget(fs);
        removed
    }

    /// Removes the directory at `path` and everything in it. A symlink at
    /// `path` fails with [`ErrorKind::NotADirectory`] and is not followed,
    /// and a path ending in `.` or `..` fails with
    /// [`ErrorKind::InvalidInput`] before anything is removed.
    ///
    /// # Errors
    ///
    /// Returns an error for a non-directory, the root directory, an invalid
    /// final component, or a failed traversal or removal. Earlier removals
    /// are not rolled back.
    pub async fn remove_dir_all(&self, path: impl AsRef<[u8]>) -> FsResult<(), F::DeviceError> {
        watched!(self, {
            let mut fs = self.enter().await?;
            let (dir, name) = self.hold_parent(&mut *fs, path.as_ref()).await?;
            let removed = self.remove_tree(&mut *fs, dir.node(), name).await;
            dir.forget(&mut *fs);
            removed
        })
    }

    async fn remove_tree(&self, fs: &mut F, dir: NodeId, name: &Name) -> FsResult<(), F::DeviceError> {
        let node = self.lookup_directory(fs, dir, name).await?;
        let emptied = if node.node() == fs.root() {
            Err(ErrorKind::InvalidInput.into())
        } else {
            empty_dir(fs, &self.shared.pending, node.node()).await
        };
        node.forget(fs);
        emptied?;
        fs.rmdir(dir, name).await
    }

    /// Moves `from` to `to`, replacing an existing `to` as
    /// `std::fs::rename` does. The node keeps its id. With [`Resolve::Follow`]
    /// or [`Resolve::NoFollow`], a trailing slash on either path requires
    /// the moved entry to be a directory.
    ///
    /// # Errors
    ///
    /// Propagates path resolution and [`FileSystem::rename`] errors.
    /// An I/O failure may leave partial changes.
    pub async fn rename(&self, from: impl AsRef<[u8]>, to: impl AsRef<[u8]>) -> FsResult<(), F::DeviceError> {
        watched!(self, {
            let mut fs = self.enter().await?;
            let (from, to) = (from.as_ref(), to.as_ref());
            let (from_dir, from_name) = self.hold_parent(&mut *fs, from).await?;
            if self.requires_directory(from) || self.requires_directory(to) {
                match self.lookup_directory(&mut *fs, from_dir.node(), from_name).await {
                    Ok(node) => node.forget(&mut *fs),
                    Err(err) => {
                        from_dir.forget(&mut *fs);
                        return Err(err);
                    }
                }
            }
            let moved = match self.hold_parent(&mut *fs, to).await {
                Ok((to_dir, to_name)) => {
                    let moved = fs
                        .rename(from_dir.node(), from_name, to_dir.node(), to_name, RenameMode::Replace)
                        .await;
                    to_dir.forget(&mut *fs);
                    moved
                }
                Err(err) => Err(err),
            };
            from_dir.forget(&mut *fs);
            moved
        })
    }

    /// Changes the times, permissions, owner or attributes of the node at
    /// `path`.
    ///
    /// # Errors
    ///
    /// Propagates path resolution and [`FileSystem::setattr`] errors,
    /// including read-only mounts and attributes the format cannot store.
    pub async fn set_attr(&self, path: impl AsRef<[u8]>, changes: &SetAttr) -> FsResult<(), F::DeviceError> {
        watched!(self, {
            let mut fs = self.enter().await?;
            let node = self.hold(fs.resolve(path.as_ref(), self.shared.resolve).await?);
            let set = fs.setattr(node.node(), changes).await;
            node.forget(&mut *fs);
            set
        })
    }
}

/// Opens the pinned `node` for `options`, emptying it for `truncate`, and
/// hands its pin to the caller. On an error the pin is forgotten.
async fn open_held<'a, F: FileSystem + ?Sized>(
    fs: &mut F,
    mut node: Held<'a>,
    options: OpenOptions,
) -> FsResult<Held<'a>, F::DeviceError> {
    let mode = if options.is_write() { OpenMode::Write } else { OpenMode::Read };
    if let Err(err) = fs.open(node.node(), mode).await {
        node.forget(fs);
        return Err(err);
    }
    node.mark_open();
    if options.is_truncate() && !options.is_create_new() {
        let emptied = match fs.stat(node.node()).await {
            Ok(meta) if meta.len() > 0 => fs.truncate(node.node(), 0).await,
            Ok(_) => Ok(()),
            Err(err) => Err(err),
        };
        if let Err(err) = emptied {
            let _ = node.close(fs).await;
            return Err(err);
        }
    }
    Ok(node)
}

/// The most `read_all` reserves up front from a file's reported length.
const READ_HINT: usize = 1 << 20;

/// Reads all of the open file `node` until a read returns 0. The reported
/// length is only a hint, so a damaged image that claims a huge file grows
/// the buffer as data arrives; a failed allocation is
/// [`ErrorKind::LimitExceeded`].
async fn read_all<F: FileSystem + ?Sized>(fs: &mut F, node: NodeId) -> FsResult<Vec<u8>, F::DeviceError> {
    let hint = usize::try_from(fs.stat(node).await?.len()).unwrap_or(usize::MAX);
    let mut data = Vec::new();
    data.try_reserve(hint.clamp(1, READ_HINT)).map_err(|_| ErrorKind::LimitExceeded)?;
    loop {
        if data.len() == data.capacity() {
            data.try_reserve(data.len().max(4096)).map_err(|_| ErrorKind::LimitExceeded)?;
        }
        let filled = data.len();
        data.resize(data.capacity(), 0);
        let n = fs.read(node, filled as u64, &mut data[filled..]).await?;
        data.truncate(filled + n);
        if n == 0 {
            return Ok(data);
        }
    }
}

async fn is_symlink<F: FileSystem + ?Sized>(fs: &mut F, node: NodeId) -> bool {
    matches!(fs.stat(node).await, Ok(meta) if meta.file_type().is_symlink())
}

/// Reads the target of the symlink `node` into a buffer of its length.
async fn read_link_of<F: FileSystem + ?Sized>(fs: &mut F, node: NodeId) -> FsResult<Vec<u8>, F::DeviceError> {
    let meta = fs.stat(node).await?;
    if !meta.file_type().is_symlink() {
        return Err(ErrorKind::InvalidInput.into());
    }
    let mut buf = super::read_tree::link_buffer(meta.len())?;
    let n = fs.readlink(node, &mut buf).await?.len();
    buf.truncate(n);
    Ok(buf)
}

/// Empties the directory `top`, depth first. Each directory's listing
/// continues from the cursor after the entry last removed, which stays
/// valid across removes, and is read once more from the start when it ends
/// in case the driver moved an entry before the cursor.
async fn empty_dir<F: FileSystem + ?Sized>(
    fs: &mut F,
    pending: &spin::Mutex<VecDeque<Pending>>,
    top: NodeId,
) -> FsResult<(), F::DeviceError> {
    let mut stack: Vec<(Held<'_>, DirCursor, Vec<u8>)> = Vec::new();
    let mut top_cursor = DirCursor::START;
    let result = loop {
        let (dir, at) = stack.last_mut().map_or((top, &mut top_cursor), |(node, at, _)| (node.node(), at));
        let entry = match fs.readdir(dir, *at).await {
            Ok(entry) => entry,
            Err(err) => break Err(err),
        };
        if let Some(entry) = &entry {
            *at = entry.next_cursor();
        } else if !at.is_start() {
            *at = DirCursor::START;
            continue;
        }
        let removed = match entry {
            Some(entry) if entry.file_type().is_dir() => match fs.lookup(dir, entry.name()).await {
                Ok(child) if child == top || stack.iter().any(|(node, ..)| node.node() == child) => {
                    fs.forget(child, 1);
                    break Err(ErrorKind::Corrupt.into());
                }
                Ok(child) => {
                    stack.push((Held::new(pending, child), DirCursor::START, entry.name().as_bytes().to_vec()));
                    continue;
                }
                Err(err) => break Err(err),
            },
            Some(entry) => fs.unlink(dir, entry.name()).await,
            None => {
                let Some((node, _, name)) = stack.pop() else {
                    break Ok(());
                };
                let parent = stack.last().map_or(top, |(node, ..)| node.node());
                let removed = fs.rmdir(parent, Name::new(&name)).await;
                node.forget(fs);
                removed
            }
        };
        if let Err(err) = removed {
            break Err(err);
        }
    };
    for (node, ..) in stack {
        node.forget(fs);
    }
    result
}

/// Creates the directory `path` and every missing parent, resolving `..`
/// as `how` does.
async fn create_dir_all<F: FileSystem + ?Sized>(
    fs: &mut F,
    pending: &spin::Mutex<VecDeque<Pending>>,
    path: &[u8],
    how: Resolve,
) -> FsResult<(), F::DeviceError> {
    let mut current = Held::new(pending, fs.root());
    let mut rest = components(path);
    let mut prefix = Vec::new();
    while let Some(component) = rest.next() {
        prefix.push(b'/');
        prefix.extend_from_slice(component);
        if component == b"." || (how == Resolve::Lexical && skip_lexical(component, rest.clone())) {
            continue;
        }
        let next = if component == b".." {
            fs.parent(current.node()).await
        } else {
            let name = Name::new(component);
            match fs.lookup(current.node(), name).await {
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    fs.mkdir(current.node(), name, &SetAttr::new()).await
                }
                Ok(node) if how != Resolve::Lexical => {
                    fs.forget(node, 1);
                    let policy = if rest.clone().next().is_some() || path.ends_with(b"/") { Resolve::Follow } else { how };
                    fs.resolve(&prefix, policy).await
                }
                other => other,
            }
        };
        current.forget(fs);
        current = Held::new(pending, next?);
        if let Err(err) = check_directory(fs, current.node()).await {
            current.forget(fs);
            return Err(err);
        }
    }
    current.forget(fs);
    Ok(())
}

}
