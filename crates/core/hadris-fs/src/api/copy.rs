use super::filesystem::FileSystem;
use super::paths::write_all_at;
use super::tree::{ContentReader, ReadScope};
use crate::tree::ChildPaths;
use crate::{
    Capabilities, DateTime, ErrorKind, Field, FileType, FsResult, Name, Node, NodeId, OpenMode, PathError,
    Report, SetAttr, Stored, Tree, TreeEntry, Warning, WarningKind,
};
use alloc::vec::Vec;

/// Bytes moved per read.
const CHUNK: usize = 64 * 1024;

/// How many nodes lost each field.
#[derive(Default)]
struct Dropped([u64; 5]);

const DROPPABLE: [Field; 5] = [
    Field::Created,
    Field::Modified,
    Field::Accessed,
    Field::Permissions,
    Field::Owner,
];

impl Dropped {
    fn add(&mut self, field: Field) {
        if let Some(index) = DROPPABLE.iter().position(|&f| f == field) {
            self.0[index] += 1;
        }
    }

    fn report(&self, report: &mut Report) {
        for (field, &count) in DROPPABLE.iter().zip(&self.0) {
            if count > 0 {
                report.push_warning(
                    Warning::new(WarningKind::Dropped(*field), "not stored by the target")
                        .with_count(count),
                );
            }
        }
    }
}

/// The attributes a filesystem with `caps` keeps from `attrs`, split into
/// what creation takes and the times and attribute bits, which are set once
/// the data is written, since writing sets bits such as FAT's archive bit. Permissions the format stores only in part come back separately,
/// to be tried on their own. Fields the target drops are counted.
fn split_attrs(
    attrs: &SetAttr,
    caps: &Capabilities,
    default_time: Option<DateTime>,
    dropped: &mut Dropped,
) -> (SetAttr, SetAttr, Option<SetAttr>) {
    let mut create = SetAttr::new();
    let mut times = SetAttr::new();
    let mut partial = None;
    let stored = |field| caps.stores(field) != Stored::No;
    for (field, time) in [
        (Field::Created, attrs.created()),
        (Field::Modified, attrs.modified()),
        (Field::Accessed, attrs.accessed()),
    ] {
        let Some(time) = time.or(default_time) else { continue };
        if !stored(field) {
            dropped.add(field);
            continue;
        }
        times = match field {
            Field::Created => times.with_created(time),
            Field::Modified => times.with_modified(time),
            _ => times.with_accessed(time),
        };
    }
    if let Some(permissions) = attrs.permissions() {
        match caps.stores(Field::Permissions) {
            Stored::Yes => create = create.with_permissions(permissions),
            Stored::No => dropped.add(Field::Permissions),
            _ => partial = Some(SetAttr::new().with_permissions(permissions)),
        }
    }
    if let Some(owner) = attrs.owner() {
        match caps.stores(Field::Owner) {
            Stored::Yes => create = create.with_owner(owner),
            _ => dropped.add(Field::Owner),
        }
    }
    if let Some(attributes) = attrs.attributes()
        && stored(Field::Attributes)
    {
        times = times.with_attributes(attributes);
    }
    (create, times, partial)
}

async_only! {
    use super::volume::{Held, Volume};
}

trait CopyPin {
    fn opened(&mut self) {}
    fn closed(&mut self) {}
    fn forget<F: FileSystem + ?Sized>(self, fs: &mut F);
}

sync_only! {
    impl CopyPin for NodeId {
        fn forget<F: FileSystem + ?Sized>(self, fs: &mut F) {
            fs.forget(self, 1);
        }
    }
}

async_only! {
    impl CopyPin for Held<'_> {
        fn opened(&mut self) {
            self.mark_open();
        }

        fn closed(&mut self) {
            Held::closed(self);
        }

        fn forget<F: FileSystem + ?Sized>(self, fs: &mut F) {
            Held::forget(self, fs);
        }
    }
}

struct Frame<'t, P> {
    children: ChildPaths<'t>,
    dst: NodeId,
    pin: Option<P>,
    times: SetAttr,
}

impl<'t, P> Frame<'t, P> {
    fn new(entry: TreeEntry<'t>, dst: NodeId, pin: Option<P>, path: Vec<u8>, times: SetAttr) -> Self {
        Self {
            children: ChildPaths::new(entry, path),
            dst,
            pin,
            times,
        }
    }
}

struct CopyState<'t, P> {
    stack: Vec<Frame<'t, P>>,
    report: Report,
    dropped: Dropped,
    copied: Vec<usize>,
    buf: Vec<u8>,
    default_time: Option<DateTime>,
}

io_transform! {

/// Sets `partial`, permissions the target stores only in part; a value it
/// cannot hold is counted as dropped.
async fn try_partial<F: FileSystem + ?Sized>(
    fs: &mut F,
    node: NodeId,
    partial: Option<SetAttr>,
    dropped: &mut Dropped,
) -> FsResult<(), F::DeviceError> {
    let Some(partial) = partial else { return Ok(()) };
    match fs.setattr(node, &partial).await {
        Err(err) if err.kind() == ErrorKind::Unsupported => {
            dropped.add(Field::Permissions);
            Ok(())
        }
        other => other,
    }
}

/// Writes the content of `node` into the open file `to`.
async fn copy_data<F: FileSystem + ?Sized>(fs: &mut F, scope: Option<ReadScope<'_>>, node: &Node, to: NodeId, buf: &mut [u8]) -> Result<(), PathError> {
    let Some(content) = node.content() else { return Ok(()) };
    let mut reader = ContentReader::open(content).await?;
    let mut offset = 0;
    while offset < reader.len() {
        let n = reader.read_scoped(fs, scope, offset, buf).await?;
        if n == 0 {
            return Err(PathError::new(ErrorKind::Corrupt, "file content ended early"));
        }
        write_all_at(fs, to, offset, &buf[..n]).await?;
        offset += n as u64;
    }
    Ok(())
}

async fn copy_file_contents<F: FileSystem + ?Sized>(
    fs: &mut F,
    scope: Option<ReadScope<'_>>,
    node: &Node,
    to: NodeId,
    attrs: (&SetAttr, Option<SetAttr>),
    dropped: &mut Dropped,
    buf: &mut [u8],
) -> Result<(), PathError> {
    let (times, partial) = attrs;
    copy_data(fs, scope, node, to, buf).await?;
    if !times.is_empty() {
        fs.setattr(to, times).await?;
    }
    try_partial(fs, to, partial, dropped).await?;
    Ok(())
}

async fn copy_file<F: FileSystem + ?Sized, P: CopyPin>(
    fs: &mut F,
    scope: Option<ReadScope<'_>>,
    hold: &impl Fn(NodeId) -> P,
    dir: NodeId,
    name: &Name,
    node: &Node,
    state: &mut CopyState<'_, P>,
) -> Result<(), PathError> {
    let (create, times, partial) = split_attrs(node.attrs(), &fs.capabilities(), state.default_time, &mut state.dropped);
    let to = fs.create(dir, name, &create).await?;
    let mut pin = hold(to);
    let result = match fs.open(to, OpenMode::Write).await {
        Ok(()) => {
            pin.opened();
            let done = copy_file_contents(
                fs, scope, node, to, (&times, partial), &mut state.dropped, &mut state.buf,
            ).await;
            let closed = fs.close(to).await;
            pin.closed();
            done.and(closed.map_err(PathError::from))
        }
        Err(err) => Err(err.into()),
    };
    pin.forget(fs);
    result
}

async fn walk<F: FileSystem + ?Sized, P: CopyPin>(
    fs: &mut F,
    scope: Option<ReadScope<'_>>,
    hold: &impl Fn(NodeId) -> P,
    state: &mut CopyState<'_, P>,
) -> Result<(), PathError> {
    while let Some(top) = state.stack.last_mut() {
        let Some((name, entry, path)) = top.children.next_child() else {
            let Some(frame) = state.stack.pop() else { break };
            let applied = if frame.times.is_empty() {
                Ok(())
            } else {
                fs.setattr(frame.dst, &frame.times).await
            };
            if let Some(pin) = frame.pin {
                pin.forget(fs);
            }
            applied.map_err(|err| PathError::from(err).with_path(&frame.children.path))?;
            continue;
        };
        let dir = top.dst;
        let node = entry.node();
        match node.file_type() {
            FileType::Dir => {
                let (create, times, partial) = split_attrs(node.attrs(), &fs.capabilities(), state.default_time, &mut state.dropped);
                let to = fs.mkdir(dir, name, &create).await.map_err(|err| PathError::from(err).with_path(&path))?;
                let pin = hold(to);
                if let Err(err) = try_partial(fs, to, partial, &mut state.dropped).await {
                    pin.forget(fs);
                    return Err(PathError::from(err).with_path(&path));
                }
                state.stack.push(Frame::new(entry, to, Some(pin), path, times));
            }
            FileType::File if entry.links() > 1 && state.copied.contains(&entry.id()) => {
                state.report.push_warning(Warning::new(WarningKind::Skipped, "hard links cannot be created through the filesystem trait").with_path(&path));
            }
            FileType::File => {
                copy_file(fs, scope, hold, dir, name, node, state).await.map_err(|err| err.with_path(&path))?;
                if entry.links() > 1 {
                    state.copied.push(entry.id());
                }
            }
            _ => {
                state.report.push_warning(Warning::new(WarningKind::Skipped, "symlinks and special files cannot be created through the filesystem trait").with_path(&path));
            }
        }
    }
    Ok(())
}

async fn copy<F: FileSystem + ?Sized, P: CopyPin>(
    tree: &Tree, fs: &mut F, dir: NodeId, scope: Option<ReadScope<'_>>, default_time: Option<DateTime>, hold: impl Fn(NodeId) -> P,
) -> Result<Report, PathError> {
    let mut state = CopyState {
        stack: alloc::vec![Frame::new(tree.root(), dir, None, Vec::new(), SetAttr::new())],
        report: Report::new(),
        dropped: Dropped::default(),
        copied: Vec::new(),
        buf: alloc::vec![0; CHUNK],
        default_time,
    };
    let result = walk(fs, scope, &hold, &mut state).await;
    for frame in state.stack {
        if let Some(pin) = frame.pin {
            pin.forget(fs);
        }
    }
    result?;
    state.dropped.report(&mut state.report);
    Ok(state.report)
}

}

sync_only! {
/// Copies the contents of `tree` into the directory `dir` of `fs`, a
/// mounted filesystem of any format.
///
/// Directories and files are created with the attributes their nodes set
/// where `fs` stores them; each directory's times are set after its
/// children are written, so they survive. Fields `fs` does not store are
/// dropped and reported once per field with the number of nodes. Nodes
/// the filesystem trait cannot create (symlinks, special files and the
/// extra names of a hard-linked file) are skipped, each reported with its
/// path. The attributes of the tree's root are not applied to `dir`.
///
/// An existing name fails with [`ErrorKind::AlreadyExists`]; errors carry
/// the tree path of the node that failed. File content is read in this
/// mode, so the other mode's lazy content fails with
/// [`ErrorKind::Unsupported`]. Files are closed, not flushed; call `sync`
/// to make the copy durable. The report's size is 0 and it lists no
/// extents.
///
/// # Errors
///
/// Returns [`ErrorKind::AlreadyExists`] for a conflicting name,
/// [`ErrorKind::Unsupported`] for unreadable content in this mode, or
/// filesystem and content-source errors with the tree path. Earlier
/// creations and writes remain on failure and are not flushed.
/// To copy lazy content within a sync volume, use `VolumeGuard::copy_tree`.
pub fn copy_tree<F: FileSystem + ?Sized>(tree: &Tree, fs: &mut F, dir: NodeId) -> Result<Report, PathError> {
    copy_tree_scoped(tree, fs, None, dir)
}

/// Copies a tree, supplying a default for missing file and directory times.
///
/// # Errors
///
/// Returns the same errors as [`copy_tree`].
#[doc(hidden)]
pub fn copy_tree_with_default_time<F: FileSystem + ?Sized>(
    tree: &Tree, fs: &mut F, dir: NodeId, default_time: Option<DateTime>,
) -> Result<Report, PathError> {
    copy(tree, fs, dir, None, default_time, |node| node)
}

pub(super) fn copy_tree_scoped<F: FileSystem + ?Sized>(
    tree: &Tree, fs: &mut F, scope: Option<ReadScope<'_>>, dir: NodeId,
) -> Result<Report, PathError> {
    copy(tree, fs, dir, scope, None, |node| node)
}
}

async_only! {
/// Copies the contents of `tree` into the directory `dir` of `volume`,
/// a mounted filesystem of any format.
///
/// Cancellation queues acquired pins and opens for cleanup on the next
/// volume operation. Partial copied contents may remain. Requires pointer atomics.
///
/// Directories and files are created with the attributes their nodes set
/// where `fs` stores them; each directory's times are set after its
/// children are written, so they survive. Fields `fs` does not store are
/// dropped and reported once per field with the number of nodes. Nodes
/// the filesystem trait cannot create (symlinks, special files and the
/// extra names of a hard-linked file) are skipped, each reported with its
/// path. The attributes of the tree's root are not applied to `dir`.
///
/// An existing name fails with [`ErrorKind::AlreadyExists`]; errors carry
/// the tree path of the node that failed. File content is read in this
/// mode, so the other mode's lazy content fails with
/// [`ErrorKind::Unsupported`]. Files are closed, not flushed; call `sync`
/// to make the copy durable. The report's size is 0 and it lists no
/// extents.
///
/// # Errors
///
/// Returns [`ErrorKind::AlreadyExists`] for a conflicting name,
/// [`ErrorKind::Unsupported`] for unreadable content in this mode, or
/// filesystem and content-source errors with the tree path. Earlier
/// creations and writes remain on failure and are not flushed.
pub async fn copy_tree<F: FileSystem>(tree: &Tree, volume: &Volume<F>, dir: NodeId) -> Result<Report, PathError> {
    copy_tree_with_default_time(tree, volume, dir, None).await
}

/// Copies a tree, supplying a default for missing file and directory times.
///
/// # Errors
///
/// Returns the same errors as [`copy_tree`].
#[doc(hidden)]
pub async fn copy_tree_with_default_time<F: FileSystem>(
    tree: &Tree, volume: &Volume<F>, dir: NodeId, default_time: Option<DateTime>,
) -> Result<Report, PathError> {
    watched!(volume, {
        let mut fs = volume.enter().await?;
        copy(tree, &mut *fs, dir, Some(volume.read_scope()), default_time, |node| volume.hold(node)).await
    })
}
}
