//! The input tree of every writer and of `copy_tree`.

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, btree_map};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;

use crate::{DeviceNumber, ErrorKind, Extent, FileType, Name, PathError, SetAttr};

/// Content read lazily in the sync mode: a node of a sync `Volume`.
#[cfg(feature = "sync")]
pub(crate) trait SyncSource: Send + Sync {
    #[cfg(feature = "std")]
    fn source_node(&self, origin: *const ()) -> Option<crate::NodeId>;
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, PathError>;
}

/// The future of an [`AsyncSource`] read.
#[cfg(feature = "async")]
pub(crate) type ReadFuture<'a> =
    core::pin::Pin<Box<dyn core::future::Future<Output = Result<usize, PathError>> + Send + 'a>>;

/// Content read lazily in the async mode: a node of an async `Volume`.
#[cfg(feature = "async")]
pub(crate) trait AsyncSource: Send + Sync {
    fn read_at<'a>(&'a self, offset: u64, buf: &'a mut [u8]) -> ReadFuture<'a>;

    fn source_node(&self, origin: *const ()) -> Option<crate::NodeId>;
}

#[derive(Clone)]
pub(crate) enum Repr {
    Bytes(Arc<[u8]>),
    Stored(Arc<[Extent]>),
    #[cfg(all(feature = "std", feature = "sync"))]
    Host(Arc<std::path::Path>),
    #[cfg(feature = "sync")]
    Sync(Arc<dyn SyncSource>),
    #[cfg(feature = "async")]
    Async(Arc<dyn AsyncSource>),
}

/// The data of a file node.
///
/// Opaque, so new kinds of content never break callers, and cheap to clone:
/// clones share the data. Its length is fixed when it is made, so planning
/// an image does no I/O.
///
/// Content is bytes ([`Content::bytes`]), a host file (`host::file`, read
/// when the image is written), a node of a mounted volume (from
/// `read_tree`, read lazily through the volume), or extents already on the
/// device a session writer updates ([`Content::stored`]). Lazy content is
/// read only by writers of the mode that produced it: the other mode's
/// writers fail with [`ErrorKind::Unsupported`] naming the path, so async
/// code never blocks on a hidden sync read. Host files are sync content.
#[derive(Clone)]
pub struct Content {
    pub(crate) repr: Repr,
    len: u64,
}

impl Content {
    /// No bytes.
    pub fn empty() -> Self {
        Self::bytes(Vec::new())
    }

    /// Bytes held in memory.
    pub fn bytes(data: impl Into<Vec<u8>>) -> Self {
        let data: Arc<[u8]> = Arc::from(data.into());
        Self {
            len: data.len() as u64,
            repr: Repr::Bytes(data),
        }
    }

    /// Bytes already stored on the device a session writer updates, in the
    /// order of `extents`, ignoring their file offsets.
    ///
    /// A writer that updates an image in place (an ISO 9660 session or the
    /// UDF bridge) points at them without copying. General image writers
    /// fail with [`ErrorKind::Unsupported`] on such content; use the ISO
    /// session's `export` operation to copy its extents to another device.
    ///
    /// The caller must ensure the ranges contain the intended bytes on the
    /// source device; this constructor performs no I/O.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidInput`] if a device end or combined length
    /// overflows `u64`, or [`ErrorKind::Unsupported`] for an unwritten extent.
    pub fn stored(extents: impl Into<Vec<Extent>>) -> Result<Self, PathError> {
        let extents = extents.into();
        let mut len = 0u64;
        for extent in &extents {
            if extent.is_unwritten() {
                return Err(PathError::new(
                    ErrorKind::Unsupported,
                    "stored content requires written extents",
                ));
            }
            extent.offset().checked_add(extent.len()).ok_or_else(|| {
                PathError::new(ErrorKind::InvalidInput, "stored extent end overflows")
            })?;
            len = len.checked_add(extent.len()).ok_or_else(|| {
                PathError::new(ErrorKind::InvalidInput, "stored content length overflows")
            })?;
        }
        Ok(Self {
            len,
            repr: Repr::Stored(Arc::from(extents)),
        })
    }

    #[cfg(all(feature = "std", feature = "sync"))]
    pub(crate) fn host(path: std::path::PathBuf, len: u64) -> Self {
        Self {
            repr: Repr::Host(Arc::from(path.into_boxed_path())),
            len,
        }
    }

    #[cfg(feature = "sync")]
    #[allow(dead_code)]
    pub(crate) fn sync_source(source: Arc<dyn SyncSource>, len: u64) -> Self {
        Self {
            repr: Repr::Sync(source),
            len,
        }
    }

    #[cfg(feature = "async")]
    #[allow(dead_code)]
    pub(crate) fn async_source(source: Arc<dyn AsyncSource>, len: u64) -> Self {
        Self {
            repr: Repr::Async(source),
            len,
        }
    }

    /// The length in bytes.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether the content has no bytes.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The bytes, when they are held in memory.
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match &self.repr {
            Repr::Bytes(bytes) => Some(bytes),
            _ => None,
        }
    }

    /// The extents, for content made with [`Content::stored`].
    pub fn stored_extents(&self) -> Option<&[Extent]> {
        match &self.repr {
            Repr::Stored(extents) => Some(extents),
            _ => None,
        }
    }
}

impl Default for Content {
    fn default() -> Self {
        Self::empty()
    }
}

impl fmt::Debug for Content {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match &self.repr {
            Repr::Bytes(_) => "bytes",
            Repr::Stored(_) => "stored",
            #[cfg(all(feature = "std", feature = "sync"))]
            Repr::Host(_) => "host file",
            #[cfg(feature = "sync")]
            Repr::Sync(_) => "sync volume",
            #[cfg(feature = "async")]
            Repr::Async(_) => "async volume",
        };
        f.debug_struct("Content")
            .field("kind", &kind)
            .field("len", &self.len)
            .finish()
    }
}

impl From<Vec<u8>> for Content {
    fn from(data: Vec<u8>) -> Self {
        Self::bytes(data)
    }
}

impl From<&[u8]> for Content {
    fn from(data: &[u8]) -> Self {
        Self::bytes(data)
    }
}

#[derive(Clone)]
enum Kind {
    File(Content),
    Dir,
    Symlink(Arc<[u8]>),
    Special(FileType, Option<DeviceNumber>),
}

/// One node of a [`Tree`]: a file with its content, a directory, a symlink
/// or a special file, with the attributes it should get.
///
/// Unset attributes take the writer's defaults: the build time, `0o644` or
/// `0o755`, and owner 0 where the format stores owners. A format that
/// cannot store an attribute drops it and says so in its
/// [`Report`](crate::Report).
#[derive(Clone)]
pub struct Node {
    kind: Kind,
    attrs: SetAttr,
}

impl Node {
    /// A regular file.
    pub fn file(content: Content) -> Self {
        Self::of(Kind::File(content))
    }

    /// A directory. Its children are inserted by path.
    pub fn dir() -> Self {
        Self::of(Kind::Dir)
    }

    /// A symbolic link. The target is stored as given, bytes and all.
    pub fn symlink(target: impl AsRef<[u8]>) -> Self {
        Self::of(Kind::Symlink(Arc::from(target.as_ref())))
    }

    /// A character or block device with its number, or a FIFO or socket
    /// without one. Other combinations fail with
    /// [`ErrorKind::InvalidInput`] when inserted.
    pub fn special(file_type: FileType, device: Option<DeviceNumber>) -> Self {
        Self::of(Kind::Special(file_type, device))
    }

    const fn of(kind: Kind) -> Self {
        Self {
            kind,
            attrs: SetAttr::new(),
        }
    }

    /// The node with `attrs` as its attributes.
    #[must_use]
    pub fn with_attrs(self, attrs: SetAttr) -> Self {
        Self { attrs, ..self }
    }

    /// What the node is.
    pub fn file_type(&self) -> FileType {
        match &self.kind {
            Kind::File(_) => FileType::File,
            Kind::Dir => FileType::Dir,
            Kind::Symlink(_) => FileType::Symlink,
            Kind::Special(file_type, _) => *file_type,
        }
    }

    /// The attributes set on the node.
    pub fn attrs(&self) -> &SetAttr {
        &self.attrs
    }

    /// The content of a file.
    pub fn content(&self) -> Option<&Content> {
        match &self.kind {
            Kind::File(content) => Some(content),
            _ => None,
        }
    }

    /// The target of a symlink.
    pub fn target(&self) -> Option<&[u8]> {
        match &self.kind {
            Kind::Symlink(target) => Some(target),
            _ => None,
        }
    }

    /// The device number of a character or block device.
    pub fn device(&self) -> Option<DeviceNumber> {
        match &self.kind {
            Kind::Special(_, device) => *device,
            _ => None,
        }
    }

    fn is_dir(&self) -> bool {
        matches!(self.kind, Kind::Dir)
    }

    fn check(&self, path: &[u8]) -> Result<(), PathError> {
        match self.kind {
            Kind::Special(FileType::CharDevice | FileType::BlockDevice, Some(_))
            | Kind::Special(FileType::Fifo | FileType::Socket, None) => Ok(()),
            Kind::Special(..) => Err(path_error(
                ErrorKind::InvalidInput,
                "a device needs a number and nothing else has one",
                path,
            )),
            _ => Ok(()),
        }
    }
}

impl fmt::Debug for Node {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut out = f.debug_struct("Node");
        out.field("file_type", &self.file_type());
        match &self.kind {
            Kind::File(content) => out.field("content", content),
            Kind::Symlink(target) => out.field("target", &Name::new(&**target)),
            Kind::Special(_, Some(device)) => out.field("device", device),
            _ => &mut out,
        };
        out.field("attrs", &self.attrs).finish()
    }
}

struct Slot {
    node: Node,
    children: BTreeMap<Box<[u8]>, usize>,
    links: usize,
}

/// Files, directories, symlinks, special files and hard links for a writer
/// or for `copy_tree`.
///
/// Paths are `/`-separated bytes and need not be UTF-8. A leading `/` or
/// `./` and empty components are ignored; `.` and `..` components and NUL
/// bytes fail with [`ErrorKind::InvalidInput`], so a tree never names
/// anything outside its root. Children are kept sorted by their name bytes,
/// so a writer's output never depends on the order nodes were inserted in
/// or on a host's listing order. The tree holds no layout state.
///
/// ```rust
/// use hadris_fs::{Content, DeviceNumber, FileType, Node, Permissions, SetAttr, Tree};
///
/// let mut tree = Tree::new();
/// tree.insert("boot/grub/grub.cfg", Node::file(Content::bytes("set timeout=3")))?;
/// tree.insert("empty", Node::dir())?;
/// tree.insert("latest", Node::symlink("releases/3.0"))?;
/// tree.insert(
///     "dev/console",
///     Node::special(FileType::CharDevice, Some(DeviceNumber::new(5, 1))),
/// )?;
/// tree.insert("bin/busybox", Node::file(Content::bytes(*b"\x7fELF")))?;
/// tree.link("bin/busybox", "bin/sh")?;
/// tree.replace(
///     "latest",
///     Node::symlink("releases/3.1")
///         .with_attrs(SetAttr::new().with_permissions(Permissions::new(0o777))),
/// )?;
///
/// assert_eq!(tree.get("/bin/sh").unwrap().content().unwrap().len(), 4);
/// let names: Vec<_> = tree.root().children().map(|(name, _)| name.as_bytes()).collect();
/// assert_eq!(names, [&b"bin"[..], b"boot", b"dev", b"empty", b"latest"]);
/// # Ok::<(), hadris_fs::PathError>(())
/// ```
pub struct Tree {
    slots: Vec<Option<Slot>>,
    free: Vec<usize>,
}

const ROOT: usize = 0;

impl Default for Tree {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Tree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fn entries(entry: TreeEntry<'_>, map: &mut fmt::DebugMap<'_, '_>, prefix: &mut Vec<u8>) {
            for (name, child) in entry.children() {
                let len = prefix.len();
                prefix.push(b'/');
                prefix.extend_from_slice(name.as_bytes());
                map.entry(&Name::new(&prefix[..]), child.node());
                if child.node().is_dir() {
                    entries(child, map, prefix);
                }
                prefix.truncate(len);
            }
        }
        let mut map = f.debug_map();
        entries(self.root(), &mut map, &mut Vec::new());
        map.finish()
    }
}

fn path_error(kind: ErrorKind, message: &'static str, path: &[u8]) -> PathError {
    PathError::new(kind, message).with_path(path)
}

/// The components of a tree path.
fn components(path: &[u8]) -> Result<impl DoubleEndedIterator<Item = &[u8]>, PathError> {
    let suffix = if path == b"." {
        b""
    } else {
        path.strip_prefix(b"./").unwrap_or(path)
    };
    let parts = suffix
        .split(|&byte| byte == b'/')
        .filter(|part| !part.is_empty());
    for part in parts.clone() {
        match part {
            b"." | b".." => {
                return Err(path_error(
                    ErrorKind::InvalidInput,
                    "tree paths have no . or .. components",
                    path,
                ));
            }
            part if part.contains(&0) => {
                return Err(path_error(
                    ErrorKind::InvalidInput,
                    "tree paths hold no NUL bytes",
                    path,
                ));
            }
            _ => {}
        }
    }
    Ok(parts)
}

impl Tree {
    /// A tree holding only the root directory, with no attributes set.
    pub fn new() -> Self {
        Self {
            slots: alloc::vec![Some(Slot {
                node: Node::dir(),
                children: BTreeMap::new(),
                links: 1,
            })],
            free: Vec::new(),
        }
    }

    fn slot(&self, index: usize) -> &Slot {
        match self.slots.get(index) {
            Some(Some(slot)) => slot,
            _ => unreachable!("tree slots are freed only when their last name goes"),
        }
    }

    fn slot_mut(&mut self, index: usize) -> &mut Slot {
        match self.slots.get_mut(index) {
            Some(Some(slot)) => slot,
            _ => unreachable!("tree slots are freed only when their last name goes"),
        }
    }

    fn directory(&self, index: usize) -> Result<&Slot, ErrorKind> {
        let slot = self.slot(index);
        slot.node
            .is_dir()
            .then_some(slot)
            .ok_or(ErrorKind::NotADirectory)
    }

    fn find<'a>(&self, parts: impl IntoIterator<Item = &'a [u8]>) -> Result<usize, ErrorKind> {
        let mut index = ROOT;
        for part in parts {
            index = *self
                .directory(index)?
                .children
                .get(part)
                .ok_or(ErrorKind::NotFound)?;
        }
        Ok(index)
    }

    fn alloc(&mut self, node: Node) -> usize {
        let slot = Some(Slot {
            node,
            children: BTreeMap::new(),
            links: 1,
        });
        match self.free.pop() {
            Some(index) => {
                self.slots[index] = slot;
                index
            }
            None => {
                self.slots.push(slot);
                self.slots.len() - 1
            }
        }
    }

    /// Finds the vacant name, creating its missing parent directories.
    fn vacant(&mut self, path: &[u8]) -> Result<(usize, Box<[u8]>), PathError> {
        let cannot_insert = |kind| path_error(kind, "cannot insert into the tree", path);
        let mut parts = components(path)?;
        let name = parts
            .next_back()
            .ok_or_else(|| cannot_insert(ErrorKind::InvalidInput))?;
        let mut index = ROOT;
        for part in parts {
            index = match self
                .directory(index)
                .map_err(cannot_insert)?
                .children
                .get(part)
            {
                Some(&child) => child,
                None => {
                    // The rest of the validated path is new once a parent is missing.
                    let child = self.alloc(Node::dir());
                    self.slot_mut(index).children.insert(Box::from(part), child);
                    child
                }
            };
        }
        if self
            .directory(index)
            .map_err(cannot_insert)?
            .children
            .contains_key(name)
        {
            return Err(cannot_insert(ErrorKind::AlreadyExists));
        }
        Ok((index, Box::from(name)))
    }

    /// Adds `node` at `path`, creating missing parent directories with no
    /// attributes set.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::AlreadyExists`] for an existing path,
    /// [`ErrorKind::NotADirectory`] for a non-directory parent, or
    /// [`ErrorKind::InvalidInput`] for the root, an invalid path or an invalid
    /// special node. The tree remains unchanged on failure.
    pub fn insert(&mut self, path: impl AsRef<[u8]>, node: Node) -> Result<(), PathError> {
        let path = path.as_ref();
        node.check(path)?;
        let (parent, name) = self.vacant(path)?;
        let child = self.alloc(node);
        self.slot_mut(parent).children.insert(name, child);
        Ok(())
    }

    /// Gives the existing node at `existing` the second name `new`, as
    /// `link(2)` does. Every name shares the node, its content and its
    /// attributes. Missing parents of `new` are created.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::NotFound`] for a missing target,
    /// [`ErrorKind::IsADirectory`] for a directory target,
    /// [`ErrorKind::AlreadyExists`] for an existing new name, or
    /// [`ErrorKind::NotADirectory`] for a non-directory parent. Invalid paths
    /// return [`ErrorKind::InvalidInput`].
    pub fn link(
        &mut self,
        existing: impl AsRef<[u8]>,
        new: impl AsRef<[u8]>,
    ) -> Result<(), PathError> {
        let (existing, new) = (existing.as_ref(), new.as_ref());
        let target = self
            .find(components(existing)?)
            .map_err(|kind| path_error(kind, "the link target does not exist", existing))?;
        if self.slot(target).node.is_dir() {
            return Err(path_error(
                ErrorKind::IsADirectory,
                "directories cannot be hard linked",
                existing,
            ));
        }
        let (parent, name) = self.vacant(new)?;
        self.slot_mut(parent).children.insert(name, target);
        self.slot_mut(target).links += 1;
        Ok(())
    }

    /// Removes the name `path`, with everything below it for a directory.
    /// The node goes with its last name.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::NotFound`] for a missing name,
    /// [`ErrorKind::NotADirectory`] for a non-directory parent, or
    /// [`ErrorKind::InvalidInput`] for the root or an invalid path.
    pub fn remove(&mut self, path: impl AsRef<[u8]>) -> Result<(), PathError> {
        let path = path.as_ref();
        let mut parts = components(path)?;
        let name = parts.next_back().ok_or_else(|| {
            path_error(ErrorKind::InvalidInput, "the root cannot be removed", path)
        })?;
        let missing = |kind| path_error(kind, "no such path in the tree", path);
        let parent = self.find(parts).map_err(missing)?;
        self.directory(parent).map_err(missing)?;
        let child = self
            .slot_mut(parent)
            .children
            .remove(name)
            .ok_or_else(|| missing(ErrorKind::NotFound))?;
        self.unlink(child);
        Ok(())
    }

    fn unlink(&mut self, index: usize) {
        let mut pending = alloc::vec![index];
        while let Some(index) = pending.pop() {
            let slot = self.slot_mut(index);
            slot.links -= 1;
            if slot.links > 0 {
                continue;
            }
            if let Some(slot) = self.slots[index].take() {
                pending.extend(slot.children.into_values());
            }
            self.free.push(index);
        }
    }

    /// Replaces the node at `path` with `node`, as `rename(2)` replaces its
    /// target.
    ///
    /// A directory replaced by a directory keeps its children and takes the
    /// new attributes; this is how the root gets attributes. Other names of
    /// a hard link keep the old node.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::NotFound`] for a missing path,
    /// [`ErrorKind::NotADirectory`] for a non-directory parent, or
    /// [`ErrorKind::DirectoryNotEmpty`] when replacing a nonempty directory
    /// with a non-directory. Invalid paths, special nodes or a non-directory
    /// replacement for the root return [`ErrorKind::InvalidInput`].
    pub fn replace(&mut self, path: impl AsRef<[u8]>, node: Node) -> Result<(), PathError> {
        let path = path.as_ref();
        node.check(path)?;
        let mut parts = components(path)?;
        let missing = |kind| path_error(kind, "no such path in the tree", path);
        let (index, target) = match parts.next_back() {
            Some(name) => {
                let parent = self.find(parts).map_err(missing)?;
                let index = *self
                    .directory(parent)
                    .map_err(missing)?
                    .children
                    .get(name)
                    .ok_or_else(|| missing(ErrorKind::NotFound))?;
                (index, Some((parent, name)))
            }
            None => (ROOT, None),
        };
        let slot = self.slot(index);
        if slot.node.is_dir() && node.is_dir() {
            self.slot_mut(index).node = node;
            return Ok(());
        }
        if !slot.children.is_empty() {
            return Err(path_error(
                ErrorKind::DirectoryNotEmpty,
                "a directory with children can only become a directory",
                path,
            ));
        }
        let Some((parent, name)) = target else {
            return Err(path_error(
                ErrorKind::InvalidInput,
                "the root is always a directory",
                path,
            ));
        };
        let child = self.alloc(node);
        let Some(target) = self.slot_mut(parent).children.get_mut(name) else {
            self.unlink(child);
            return Err(missing(ErrorKind::NotFound));
        };
        *target = child;
        self.unlink(index);
        Ok(())
    }

    /// The node at `path`; `""` or `"/"` is the root.
    pub fn get(&self, path: impl AsRef<[u8]>) -> Option<&Node> {
        self.entry(path).map(|entry| entry.node())
    }

    /// The node at `path` with its place in the tree, for walking it.
    pub fn entry(&self, path: impl AsRef<[u8]>) -> Option<TreeEntry<'_>> {
        let index = self.find(components(path.as_ref()).ok()?).ok()?;
        Some(TreeEntry { tree: self, index })
    }

    /// The root directory, for walking the tree.
    pub fn root(&self) -> TreeEntry<'_> {
        TreeEntry {
            tree: self,
            index: ROOT,
        }
    }

    /// Visits non-directory entries with their absolute tree paths.
    /// Within each directory, entries come in name order before its
    /// subdirectories, which are visited in reverse name order.
    #[doc(hidden)]
    pub fn leaf_paths(&self) -> impl Iterator<Item = (Vec<u8>, TreeEntry<'_>)> {
        let mut pending = Vec::new();
        let mut children = ChildPaths::new(self.root(), Vec::new());
        core::iter::from_fn(move || {
            loop {
                while let Some((_, child, path)) = children.next_child() {
                    if child.node().is_dir() {
                        pending.push((child, path));
                    } else {
                        return Some((path, child));
                    }
                }
                let (dir, path) = pending.pop()?;
                children = ChildPaths::new(dir, path);
            }
        })
    }

    /// Collects information about file content, keyed by tree entry ID.
    /// A successful entry covers all its hard links. Returning `None`
    /// skips the current path and allows later links to be considered.
    ///
    /// # Errors
    ///
    /// Returns the first error from `measure`.
    #[doc(hidden)]
    pub fn collect_file_contents<T>(
        &self,
        mut measure: impl FnMut(&Content, &[u8]) -> Result<Option<T>, PathError>,
    ) -> Result<BTreeMap<usize, T>, PathError> {
        let mut out = BTreeMap::new();
        for (path, child) in self.leaf_paths() {
            if let Some(content) = child.node().content()
                && let alloc::collections::btree_map::Entry::Vacant(slot) = out.entry(child.id())
                && let Some(info) = measure(content, &path)?
            {
                slot.insert(info);
            }
        }
        Ok(out)
    }

    /// A 64-bit hash of every path, file type, size, symlink target, device
    /// number and time in the tree, without reading file data.
    ///
    /// Writers mix it with their time or seed to derive volume serials and
    /// GUIDs, so the same tree and options give the same ids and different
    /// trees give different ones. Equal trees hash equal; the value may
    /// change between releases.
    pub fn fingerprint(&self) -> u64 {
        let mut hash = Fnv::new();
        let mut pending = alloc::vec![(self.root(), Vec::new())];
        while let Some((entry, path)) = pending.pop() {
            hash.bytes(&path);
            hash.u64(path.len() as u64);
            let node = entry.node();
            hash.u64(node.file_type() as u64);
            hash.u64(node.content().map_or(0, Content::len));
            if let Some(target) = node.target() {
                hash.bytes(target);
                hash.u64(target.len() as u64);
            }
            if let Some(device) = node.device() {
                hash.u64(u64::from(device.major()) << 32 | u64::from(device.minor()));
            }
            let attrs = node.attrs();
            for time in [attrs.created(), attrs.modified(), attrs.accessed()] {
                match time {
                    Some(time) => {
                        hash.u64(1);
                        hash.u64(time.unix_seconds() as u64);
                        hash.u64(u64::from(time.nanoseconds()));
                    }
                    None => hash.u64(0),
                }
            }
            for (name, child) in entry.children() {
                pending.push((child, child_path(&path, name.as_bytes())));
            }
        }
        hash.0
    }
}

pub(crate) fn child_path(parent: &[u8], name: &[u8]) -> Vec<u8> {
    let mut path = Vec::with_capacity(parent.len() + name.len() + 1);
    path.extend_from_slice(parent);
    path.push(b'/');
    path.extend_from_slice(name);
    path
}

struct Children<'a> {
    tree: &'a Tree,
    names: btree_map::Iter<'a, Box<[u8]>, usize>,
}

impl<'a> Iterator for Children<'a> {
    type Item = (&'a Name, TreeEntry<'a>);

    fn next(&mut self) -> Option<Self::Item> {
        let (name, &index) = self.names.next()?;
        let entry = TreeEntry {
            tree: self.tree,
            index,
        };
        Some((Name::new(name), entry))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.names.size_hint()
    }

    fn count(self) -> usize {
        self.names.len()
    }
}

pub(crate) struct ChildPaths<'a> {
    pub(crate) path: Vec<u8>,
    children: Children<'a>,
}

impl<'a> ChildPaths<'a> {
    pub(crate) fn new(dir: TreeEntry<'a>, path: Vec<u8>) -> Self {
        Self {
            path,
            children: dir.child_entries(),
        }
    }

    pub(crate) fn next_child(&mut self) -> Option<(&'a Name, TreeEntry<'a>, Vec<u8>)> {
        let (name, entry) = self.children.next()?;
        Some((name, entry, child_path(&self.path, name.as_bytes())))
    }
}

/// 64-bit FNV-1a.
struct Fnv(u64);

impl Fnv {
    fn new() -> Self {
        Self(0xCBF2_9CE4_8422_2325)
    }

    fn bytes(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01B3);
        }
    }

    fn u64(&mut self, value: u64) {
        self.bytes(&value.to_le_bytes());
    }
}

/// A node of a [`Tree`] with its place in it: its children and the names
/// it shares with other paths.
#[derive(Clone, Copy)]
pub struct TreeEntry<'a> {
    tree: &'a Tree,
    index: usize,
}

impl<'a> TreeEntry<'a> {
    /// The node.
    pub fn node(&self) -> &'a Node {
        &self.tree.slot(self.index).node
    }

    /// The same for every name of a hard-linked node, and unique within the
    /// tree while the node exists, so writers can tell hard links apart.
    pub fn id(&self) -> usize {
        self.index
    }

    /// The number of names the node has.
    pub fn links(&self) -> usize {
        self.tree.slot(self.index).links
    }

    /// The children of a directory, sorted by their name bytes. Empty for
    /// anything else.
    pub fn children(&self) -> impl Iterator<Item = (&'a Name, TreeEntry<'a>)> + 'a + use<'a> {
        self.child_entries()
    }

    fn child_entries(&self) -> Children<'a> {
        Children {
            tree: self.tree,
            names: self.tree.slot(self.index).children.iter(),
        }
    }

    /// The child called `name`.
    pub fn child(&self, name: impl AsRef<[u8]>) -> Option<TreeEntry<'a>> {
        let index = *self.tree.slot(self.index).children.get(name.as_ref())?;
        Some(TreeEntry {
            tree: self.tree,
            index,
        })
    }
}

impl fmt::Debug for TreeEntry<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TreeEntry")
            .field("node", self.node())
            .field("links", &self.links())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DateTime, Permissions};

    fn file(bytes: &[u8]) -> Node {
        Node::file(Content::bytes(bytes))
    }

    #[test]
    fn fingerprints_follow_paths_sizes_and_times() {
        let build = |name: &str, data: &[u8], time: i64| {
            let mut tree = Tree::new();
            tree.insert(
                name,
                file(data).with_attrs(
                    SetAttr::new().with_modified(DateTime::from_unix_seconds(time).unwrap()),
                ),
            )
            .unwrap();
            tree.insert("dir/link", Node::symlink("../a")).unwrap();
            tree
        };
        let base = build("a", b"x", 10).fingerprint();
        assert_eq!(base, build("/a", b"y", 10).fingerprint());
        assert_ne!(base, build("b", b"x", 10).fingerprint());
        assert_ne!(base, build("a", b"xy", 10).fingerprint());
        assert_ne!(base, build("a", b"x", 11).fingerprint());
        assert_ne!(Tree::new().fingerprint(), base);
    }

    #[test]
    fn parents_are_created_and_names_sorted() {
        let mut tree = Tree::new();
        tree.insert("b/c.txt", file(b"c")).unwrap();
        tree.insert("/a.txt", Node::file(Content::empty())).unwrap();
        tree.insert("./z", Node::dir()).unwrap();
        tree.insert(b"\xff", Node::dir()).unwrap();
        let children = tree.root().children();
        assert_eq!(children.size_hint(), (4, Some(4)));
        let names: Vec<_> = children.map(|(name, _)| name.as_bytes()).collect();
        assert_eq!(names, [&b"a.txt"[..], b"b", b"z", b"\xff"]);
        assert_eq!(tree.get("b").unwrap().file_type(), FileType::Dir);
        assert_eq!(
            tree.get("b//c.txt").unwrap().content().unwrap().as_bytes(),
            Some(&b"c"[..])
        );
        assert_eq!(tree.get("").unwrap().file_type(), FileType::Dir);
        assert_eq!(tree.get(".").unwrap().file_type(), FileType::Dir);
        assert!(tree.get("/.").is_none());
    }

    #[test]
    fn leaf_paths_keep_hard_link_names_and_measurement_order() {
        let mut tree = Tree::new();
        tree.insert("first", file(b"0")).unwrap();
        tree.insert("middle", Node::symlink("first")).unwrap();
        tree.insert("a/source", file(b"1")).unwrap();
        tree.link("a/source", "z/link").unwrap();
        tree.insert(b"a/\xff", file(b"2")).unwrap();
        let paths: Vec<_> = tree.leaf_paths().map(|(path, _)| path).collect();
        assert_eq!(
            paths,
            [
                &b"/first"[..],
                b"/middle",
                b"/z/link",
                b"/a/source",
                b"/a/\xff"
            ]
        );

        let id = tree.entry("a/source").unwrap().id();
        let first = tree
            .collect_file_contents(|_, path| Ok(Some(path.to_vec())))
            .unwrap();
        assert_eq!(first[&id], b"/z/link");
        let skipped = tree
            .collect_file_contents(|_, path| Ok((path != b"/z/link").then(|| path.to_vec())))
            .unwrap();
        assert_eq!(skipped[&id], b"/a/source");
    }

    #[test]
    fn bad_paths_and_clashes_change_nothing() {
        let mut tree = Tree::new();
        tree.insert("f", Node::file(Content::empty())).unwrap();
        let kind = |result: Result<(), PathError>| result.unwrap_err().kind();
        assert_eq!(
            kind(tree.insert("f", Node::dir())),
            ErrorKind::AlreadyExists
        );
        assert_eq!(
            kind(tree.insert("f/g", Node::dir())),
            ErrorKind::NotADirectory
        );
        assert_eq!(
            kind(tree.insert("a/../b", Node::dir())),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            kind(tree.insert("a/./b", Node::dir())),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            kind(tree.insert("a\0", Node::dir())),
            ErrorKind::InvalidInput
        );
        assert_eq!(kind(tree.insert("/", Node::dir())), ErrorKind::InvalidInput);
        assert_eq!(
            kind(tree.insert("new/dir/x", Node::special(FileType::CharDevice, None))),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            kind(tree.insert(
                "p",
                Node::special(FileType::Fifo, Some(DeviceNumber::new(1, 2)))
            )),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            kind(tree.insert("r", Node::special(FileType::File, None))),
            ErrorKind::InvalidInput
        );
        assert!(tree.get("new").is_none());
        let err = tree.insert("f", Node::dir()).unwrap_err();
        assert_eq!(err.path(), Some(&b"f"[..]));
        assert_eq!(tree.root().children().count(), 1);
    }

    #[test]
    fn hard_links_share_the_node_until_the_last_name_goes() {
        let mut tree = Tree::new();
        tree.insert("a", file(b"x")).unwrap();
        tree.link("a", "dir/b").unwrap();
        let (a, b) = (tree.entry("a").unwrap(), tree.entry("dir/b").unwrap());
        assert_eq!((a.id(), a.links()), (b.id(), 2));
        tree.remove("a").unwrap();
        assert_eq!(tree.entry("dir/b").unwrap().links(), 1);
        assert_eq!(
            tree.link("dir", "x").unwrap_err().kind(),
            ErrorKind::IsADirectory
        );
        assert_eq!(
            tree.link("missing", "x").unwrap_err().kind(),
            ErrorKind::NotFound
        );
        assert_eq!(
            tree.link("dir/b", "dir/b").unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
        tree.remove("dir").unwrap();
        assert!(tree.get("dir/b").is_none());
        tree.insert("again", Node::file(Content::empty())).unwrap();
        assert_eq!(tree.slots.iter().filter(|slot| slot.is_some()).count(), 2);
        assert_eq!(
            tree.remove("/").unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
        assert_eq!(tree.remove("gone").unwrap_err().kind(), ErrorKind::NotFound);
    }

    #[test]
    fn replace_follows_rename() {
        let mut tree = Tree::new();
        let time = DateTime::from_unix_seconds(5).unwrap();
        tree.insert("d/f", file(b"old")).unwrap();
        tree.link("d/f", "g").unwrap();
        tree.replace(
            "d",
            Node::dir().with_attrs(SetAttr::new().with_modified(time)),
        )
        .unwrap();
        assert_eq!(tree.get("d").unwrap().attrs().modified(), Some(time));
        assert!(tree.get("d/f").is_some());
        assert_eq!(
            tree.replace("d", file(b"")).unwrap_err().kind(),
            ErrorKind::DirectoryNotEmpty
        );
        tree.replace("d/f", file(b"new")).unwrap();
        assert_eq!(
            tree.get("g").unwrap().content().unwrap().as_bytes(),
            Some(&b"old"[..])
        );
        assert_eq!(
            tree.get("d/f").unwrap().content().unwrap().as_bytes(),
            Some(&b"new"[..])
        );
        assert_eq!(tree.entry("g").unwrap().links(), 1);
        tree.replace(
            "/",
            Node::dir().with_attrs(SetAttr::new().with_permissions(Permissions::new(0o700))),
        )
        .unwrap();
        assert_eq!(
            tree.get("/").unwrap().attrs().permissions(),
            Some(Permissions::new(0o700))
        );
        assert_eq!(
            tree.replace("/", file(b"")).unwrap_err().kind(),
            ErrorKind::DirectoryNotEmpty
        );
        assert_eq!(
            tree.replace("none", file(b"")).unwrap_err().kind(),
            ErrorKind::NotFound
        );
    }

    #[test]
    fn contents_report_their_length() {
        let stored = Content::stored([Extent::new(2048, 10), Extent::new(8192, 5)]).unwrap();
        assert_eq!(stored.len(), 15);
        assert_eq!(stored.stored_extents().unwrap().len(), 2);
        assert_eq!(Content::bytes("hi").len(), 2);
        assert!(Content::empty().is_empty());
        let shared = Content::bytes(*b"abc");
        assert_eq!(shared.clone().as_bytes(), Some(&b"abc"[..]));
    }

    #[test]
    fn stored_content_rejects_overflowing_lengths_and_ranges() {
        for extents in [
            alloc::vec![Extent::new(0, u64::MAX), Extent::new(0, 1)],
            alloc::vec![Extent::new(u64::MAX, 1)],
        ] {
            assert_eq!(
                Content::stored(extents).unwrap_err().kind(),
                ErrorKind::InvalidInput
            );
        }
        assert_eq!(
            Content::stored([Extent::new(0, u64::MAX)]).unwrap().len(),
            u64::MAX
        );
        assert!(
            Content::stored([Extent::new(u64::MAX, 0)])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn stored_content_rejects_unwritten_extents() {
        assert_eq!(
            Content::stored([Extent::new(0, 4).with_unwritten()])
                .unwrap_err()
                .kind(),
            ErrorKind::Unsupported
        );
    }

    #[test]
    fn stored_content_concatenates_extents_in_given_order() {
        let extents = [
            Extent::new(8192, 5).with_file_offset(100),
            Extent::new(2048, 10).with_file_offset(0),
        ];
        let stored = Content::stored(extents).unwrap();
        assert_eq!(stored.len(), 15);
        assert_eq!(stored.stored_extents(), Some(extents.as_slice()));
        assert!(Content::stored([]).unwrap().is_empty());
    }
}
