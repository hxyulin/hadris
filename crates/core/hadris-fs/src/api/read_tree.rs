use super::filesystem::FileSystem;
use super::handle::{PathWalk, Pinned};
use super::volume::{Held, Volume};
use crate::tree::Content;
use crate::{
    DeviceNumber, DirCursor, ErrorKind, FileType, FsResult, Metadata, Node, NodeId, PathError,
    ReadTreeOptions, Resolve, SetAttr, Tree,
};
use alloc::sync::Arc;
use alloc::vec::Vec;

/// The longest symlink target read, as Linux `PATH_MAX`.
const MAX_LINK_TARGET: usize = 4096;

/// A buffer for the target of a symlink whose metadata reports `len` bytes.
/// [`ErrorKind::LimitExceeded`] above [`MAX_LINK_TARGET`].
pub(super) fn link_buffer(len: u64) -> Result<Vec<u8>, ErrorKind> {
    let size = match usize::try_from(len) {
        Ok(0) => MAX_LINK_TARGET,
        Ok(len) if len <= MAX_LINK_TARGET => len,
        _ => return Err(ErrorKind::LimitExceeded),
    };
    let mut buf = Vec::new();
    buf.try_reserve_exact(size)
        .map_err(|_| ErrorKind::LimitExceeded)?;
    buf.resize(size, 0);
    Ok(buf)
}

/// The tree node of a device node, FIFO or socket.
fn special(meta: &Metadata) -> Node {
    let device = match meta.file_type() {
        FileType::CharDevice | FileType::BlockDevice => {
            Some(meta.device().unwrap_or(DeviceNumber::new(0, 0)))
        }
        _ => None,
    };
    Node::special(meta.file_type(), device)
}

io_transform! {

impl<F: FileSystem> Pinned<F> {
    async fn read(&self, offset: u64, buf: &mut [u8]) -> Result<usize, PathError> {
        watched!(self.vol, {
            let mut fs = self.vol.enter().await?;
            let scope = fs.read_scope();
            super::volume::read_opened(&mut *fs, scope, self.node(), offset, buf).await
        })
    }
}

/// A filesystem whose files `read_tree` turns into content read lazily.
trait Lazy: FileSystem + Sized + 'static {
    fn lazy(content: Pinned<Self>, len: u64) -> Content;
}

}

sync_only! {
io_transform! {
/// Turns the file or directory at `path` on `vol` into a [`Tree`] whose file
/// content is read lazily through a clone of the volume, so converting a
/// large volume needs no memory for file data.
///
/// For a directory the tree's root takes the directory's attributes and
/// holds its contents; a file becomes the only node of the tree, under the
/// name its directory lists it by, which on a case-insensitive volume may
/// differ from the spelling in `path` (one scan of the directory). Symlinks, device nodes, FIFOs and sockets are kept, and a file
/// listed again under the same node id becomes a hard link. Attributes are
/// what the volume reports. `path` resolves lexically.
/// Use [`read_tree_with_options`] to omit unsupported symlinks from a directory walk.
///
/// Each file keeps its node pinned until the last clone of its content is
/// dropped, and the tree holds a clone of the volume, so
/// [`Volume::into_inner`] fails while the tree lives. The content is read
/// only by writers of this mode. Errors carry the path on the volume; a
/// directory that leads back to one on its own path fails with
/// [`ErrorKind::Corrupt`], and a tree more than 1024 directories deep with
/// [`ErrorKind::LimitExceeded`].
///
/// # Errors
///
/// Returns path resolution, metadata, directory-reading and node-opening
/// errors with the volume path. Directory cycles return [`ErrorKind::Corrupt`],
/// and depth above 1024 returns [`ErrorKind::LimitExceeded`]. Lazy file
/// content failures occur later when the returned content is read.
pub async fn read_tree<F: FileSystem + Send + 'static>(vol: &Volume<F>, path: impl AsRef<[u8]>) -> Result<Tree, PathError> {
    read_tree_with_options(vol, path, ReadTreeOptions::new()).await
}

/// Reads a volume tree with the supplied policy for unsupported symlinks.
///
/// # Errors
///
/// Returns the errors documented by [`read_tree`], except for entries the policy omits.
pub async fn read_tree_with_options<F: FileSystem + Send + 'static>(
    vol: &Volume<F>, path: impl AsRef<[u8]>, options: ReadTreeOptions,
) -> Result<Tree, PathError> {
    read_tree_of(vol, path.as_ref(), options).await
}
}
}

async_only! {
/// Turns the file or directory at `path` on `vol` into a [`Tree`] whose file
/// content is read lazily through a clone of the volume, so converting a
/// large volume needs no memory for file data.
///
/// For a directory the tree's root takes the directory's attributes and
/// holds its contents; a file becomes the only node of the tree, under the
/// name its directory lists it by, which on a case-insensitive volume may
/// differ from the spelling in `path` (one scan of the directory). Symlinks, device nodes, FIFOs and sockets are kept, and a file
/// listed again under the same node id becomes a hard link. Attributes are
/// what the volume reports. `path` resolves lexically.
/// Use [`read_tree_with_options`] to omit unsupported symlinks from a directory walk.
///
/// Each file keeps its node pinned until the last clone of its content is
/// dropped, and the tree holds a clone of the volume, so
/// [`Volume::into_inner`] fails while the tree lives. The content is read
/// only by writers of this mode. Errors carry the path on the volume; a
/// directory that leads back to one on its own path fails with
/// [`ErrorKind::Corrupt`], and a tree more than 1024 directories deep with
/// [`ErrorKind::LimitExceeded`].
///
/// The volume is a [`SendVolume`](crate::async_::SendVolume), so the
/// content futures writers await are `Send`.
///
/// # Errors
///
/// Returns path resolution, metadata, directory-reading and node-opening
/// errors with the volume path. Directory cycles return [`ErrorKind::Corrupt`],
/// and depth above 1024 returns [`ErrorKind::LimitExceeded`]. Lazy file
/// content failures occur later when the returned content is read.
pub async fn read_tree<F: crate::async_::SendFileSystem + 'static>(vol: &crate::async_::SendVolume<F>, path: impl AsRef<[u8]>) -> Result<Tree, PathError> {
    read_tree_with_options(vol, path, ReadTreeOptions::new()).await
}

/// Reads a volume tree with the supplied policy for unsupported symlinks.
///
/// # Errors
///
/// Returns the errors documented by [`read_tree`], except for entries the policy omits.
pub async fn read_tree_with_options<F: crate::async_::SendFileSystem + 'static>(
    vol: &crate::async_::SendVolume<F>, path: impl AsRef<[u8]>, options: ReadTreeOptions,
) -> Result<Tree, PathError> {
    read_tree_of(vol, path.as_ref(), options).await
}
}

io_transform! {

async fn read_tree_of<F: Lazy>(vol: &Volume<F>, path: &[u8], options: ReadTreeOptions) -> Result<Tree, PathError> {
    watched!(vol, {
        let mut fs = vol.enter().await?;
        let top = vol.hold(fs.resolve(path, Resolve::Lexical).await.map_err(|err| PathError::from(err).with_path(path))?);
        let mut tree = Tree::new();
        let meta = match fs.stat(top.node()).await {
            Ok(meta) => meta,
            Err(err) => {
                top.forget(&mut *fs);
                return Err(PathError::from(err).with_path(path));
            }
        };
        if !meta.file_type().is_dir() {
            let name = match stored_name(&mut *fs, vol, path, top.node()).await {
                Ok(name) => name,
                Err(err) => {
                    top.forget(&mut *fs);
                    return Err(PathError::from(err).with_path(path));
                }
            };
            let node = node_of(&mut *fs, vol, top, &meta, false).await.map_err(|err| err.with_path(path))?;
            tree.insert(&name, node)?;
            return Ok(tree);
        }
        if let Err(err) = tree.replace("/", Node::dir().with_attrs(SetAttr::from_metadata(&meta))) {
            top.forget(&mut *fs);
            return Err(err);
        }
        let result = walk(&mut *fs, vol, &mut tree, top.node(), options).await;
        top.forget(&mut *fs);
        result.map(|()| tree)
    })
}

/// The name `node`, found at `path`, is listed under in its directory: the
/// stored spelling, which on a case-insensitive volume may differ from the
/// one in `path`. Prefer an exact match among hard links, then the first
/// name for the node, then the last component of `path`.
async fn stored_name<F: FileSystem>(
    fs: &mut F,
    vol: &Volume<F>,
    path: &[u8],
    node: NodeId,
) -> FsResult<Vec<u8>, F::DeviceError> {
    let given = path.rsplit(|&byte| byte == b'/').find(|part| !part.is_empty()).unwrap_or(path);
    let mut parent_path = path.to_vec();
    parent_path.extend_from_slice(b"/..");
    let parent = vol.hold(fs.resolve(&parent_path, Resolve::Lexical).await?);
    let mut cursor = DirCursor::START;
    let mut first = None;
    let found = loop {
        match fs.readdir(parent.node(), cursor).await {
            Ok(Some(entry)) => {
                cursor = entry.next_cursor();
                if entry.node() == node {
                    let name = entry.name().as_bytes();
                    if name == given {
                        break Ok(name.to_vec());
                    }
                    first.get_or_insert_with(|| name.to_vec());
                }
            }
            Ok(None) => break Ok(first.unwrap_or_else(|| given.to_vec())),
            Err(err) => break Err(err),
        }
    };
    parent.forget(fs);
    found
}

/// Adds everything below `top` to `tree`. The walk
/// holds the lock throughout, so it lists directories by the ids `readdir`
/// returned without pinning them and takes their metadata, and that of
/// special files, from the listing. Files and symlinks are looked up to
/// acquire a pin. If the listing cannot provide complete metadata for the
/// pinned node, the walk asks the driver to validate it with `stat`.
async fn walk<F: Lazy>(
    fs: &mut F,
    vol: &Volume<F>,
    tree: &mut Tree,
    top: NodeId,
    options: ReadTreeOptions,
) -> Result<(), PathError> {
    let mut paths = PathWalk::new(top, b"");
    let mut seen: Vec<(NodeId, Vec<u8>)> = Vec::new();
    while let Some(found) = paths.walk.next(fs).await
        .map_err(|err| PathError::from(err).with_path(paths.directory_path()))?
    {
        let dir = paths.advance(&found);
        let entry = found.entry();
        let path = paths.path.as_slice();
        let meta = entry.metadata();
        if meta.file_type().is_dir() {
            paths.walk.descend(true)
                .map_err(PathError::from)
                .and_then(|()| tree.insert(path, Node::dir().with_attrs(SetAttr::from_metadata(meta))))
                .map_err(|err| err.with_path(path))?;
            continue;
        }
        if !matches!(meta.file_type(), FileType::File | FileType::Symlink) {
            tree.insert(path, special(meta).with_attrs(SetAttr::from_metadata(meta)))?;
            continue;
        }
        let child = vol.hold(fs.lookup(dir, entry.name()).await.map_err(|err| PathError::from(err).with_path(path))?);
        let meta = if child.node() == entry.node() && entry.has_complete_metadata() {
            Ok(*meta)
        } else {
            match fs.stat(child.node()).await {
                Ok(meta) if meta.file_type().is_dir() => Err(ErrorKind::Corrupt.into()),
                other => other,
            }
        };
        let meta = match meta {
            Ok(meta) => meta,
            Err(err) => {
                child.forget(fs);
                return Err(PathError::from(err).with_path(path));
            }
        };
        if meta.file_type().is_file() && meta.nlink() > 1 {
            if let Some((_, first)) = seen.iter().find(|(node, _)| *node == child.node()) {
                child.forget(fs);
                tree.link(first, path)?;
                continue;
            }
            seen.push((child.node(), path.to_vec()));
        }
        let node = match node_of(fs, vol, child, &meta, options.skip_unsupported_symlinks).await {
            Ok(node) => node,
            Err(err) if options.skip_unsupported_symlinks
                && meta.file_type() == FileType::Symlink && err.kind() == ErrorKind::Unsupported => continue,
            Err(err) => return Err(err.with_path(path)),
        };
        tree.insert(path, node)?;
    }
    Ok(())
}

/// The tree node for the pinned non-directory `node`. A file's content
/// keeps the pin and releases it when dropped; for anything else the pin is
/// forgotten here.
async fn node_of<F: Lazy>(
    fs: &mut F,
    vol: &Volume<F>,
    node: Held<'_>,
    meta: &Metadata,
    skip_unsupported_symlinks: bool,
) -> Result<Node, PathError> {
    let attrs = SetAttr::from_metadata(meta);
    let made = match meta.file_type() {
        FileType::File => {
            let content = Pinned::new(vol.clone(), node.keep());
            return Ok(Node::file(F::lazy(content, meta.len())).with_attrs(attrs));
        }
        FileType::Symlink => match link_buffer(meta.len()) {
            Ok(mut target) => match fs.readlink(node.node(), &mut target).await {
                Ok(target) => Ok(Node::symlink(target)),
                Err(err) => Err(PathError::from(err)),
            },
            Err(kind) if skip_unsupported_symlinks => {
                match fs.readlink(node.node(), &mut []).await {
                    Err(err) if err.kind() != ErrorKind::LimitExceeded => Err(PathError::from(err)),
                    _ => Err(PathError::from(kind)),
                }
            }
            Err(kind) => Err(PathError::from(kind)),
        },
        _ => Ok(special(meta)),
    };
    node.forget(fs);
    Ok(made?.with_attrs(attrs))
}

}

sync_only! {
    impl<F: FileSystem + Send + 'static> crate::tree::SyncSource for Pinned<F> {
        fn source_node(&self, origin: *const ()) -> Option<NodeId> {
            (origin == self.vol.origin()).then_some(self.node())
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, PathError> {
            self.read(offset, buf)
        }
    }

    impl<F: FileSystem + Send + 'static> Lazy for F {
        fn lazy(content: Pinned<F>, len: u64) -> Content {
            Content::sync_source(Arc::new(content), len)
        }
    }
}

async_only! {
    impl<F: crate::async_::SendFileSystem + 'static> crate::tree::AsyncSource
        for Pinned<crate::async_::Sendable<F>>
    {
        fn read_at<'a>(&'a self, offset: u64, buf: &'a mut [u8]) -> crate::tree::ReadFuture<'a> {
            alloc::boxed::Box::pin(self.read(offset, buf))
        }

        fn source_node(&self, origin: *const ()) -> Option<NodeId> {
            (origin == self.vol.origin()).then_some(self.node())
        }
    }

    impl<F: crate::async_::SendFileSystem + 'static> Lazy for crate::async_::Sendable<F> {
        fn lazy(content: Pinned<Self>, len: u64) -> Content {
            Content::async_source(Arc::new(content), len)
        }
    }
}
