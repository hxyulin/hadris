use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions};

#[cfg(unix)]
use crate::DeviceNumber;
use crate::sync::ContentReader;
use crate::tree::{ChildPaths, child_path};
use crate::{
    Attributes, Content, DateTime, Error, ErrorKind, Field, FileType, Node, Owner, PathError,
    Report, SetAttr, Tree, TreeEntry, Warning, WarningKind,
};

/// What [`read_tree`] makes of a host symlink.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Symlinks {
    /// A symlink node with the target as stored.
    #[default]
    Keep,
    /// The node the link points at. A dangling link or a loop is an entry
    /// error.
    Follow,
    /// Left out, with no error.
    Skip,
    /// An entry error naming the link.
    Fail,
}

/// What [`read_tree`] does with an entry it cannot read: permission
/// denied, vanished, a name the host cannot give as bytes, a loop.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum OnError {
    /// Stop with the error.
    #[default]
    Fail,
    /// Leave the entry out and return its error with the tree.
    Skip,
}

type Exclude = Box<dyn Fn(&Path) -> bool + Send + Sync>;

/// Options for [`read_tree`].
#[derive(Default)]
pub struct TreeOptions {
    symlinks: Symlinks,
    on_error: OnError,
    exclude: Option<Exclude>,
    owner: Option<Owner>,
    clamp: Option<DateTime>,
}

impl TreeOptions {
    /// Keep symlinks, fail on the first unreadable entry, exclude nothing,
    /// keep owners and times.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets what a host symlink becomes.
    #[must_use]
    pub fn with_symlinks(self, symlinks: Symlinks) -> Self {
        Self { symlinks, ..self }
    }

    /// Sets what an unreadable entry does.
    #[must_use]
    pub fn with_on_error(self, on_error: OnError) -> Self {
        Self { on_error, ..self }
    }

    /// Leaves out every host path for which `filter` is true, with the whole
    /// subtree of a directory. The filter sees the path as walked: the root
    /// joined with the relative path.
    #[must_use]
    pub fn with_exclude(self, filter: impl Fn(&Path) -> bool + Send + Sync + 'static) -> Self {
        Self {
            exclude: Some(Box::new(filter)),
            ..self
        }
    }

    /// Gives every node `owner` instead of the host's, as `cpio -R` or
    /// `mkisofs -uid` do.
    #[must_use]
    pub fn with_owner(self, owner: Owner) -> Self {
        Self {
            owner: Some(owner),
            ..self
        }
    }

    /// Sets every time later than `limit` to `limit`, the clamping
    /// `SOURCE_DATE_EPOCH` asks for.
    #[must_use]
    pub fn with_clamp(self, limit: DateTime) -> Self {
        Self {
            clamp: Some(limit),
            ..self
        }
    }

    /// What a host symlink becomes.
    pub fn symlinks(&self) -> Symlinks {
        self.symlinks
    }

    /// What an unreadable entry does.
    pub fn on_error(&self) -> OnError {
        self.on_error
    }

    /// The owner every node gets, if set.
    pub fn owner(&self) -> Option<Owner> {
        self.owner
    }

    /// The latest time a node keeps, if set.
    pub fn clamp(&self) -> Option<DateTime> {
        self.clamp
    }
}

impl fmt::Debug for TreeOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TreeOptions")
            .field("symlinks", &self.symlinks)
            .field("on_error", &self.on_error)
            .field("exclude", &self.exclude.is_some())
            .field("owner", &self.owner)
            .field("clamp", &self.clamp)
            .finish()
    }
}

fn host_error(err: io::Error, message: &'static str, host: &Path) -> PathError {
    let kind = match err.kind() {
        io::ErrorKind::NotFound => Some(ErrorKind::NotFound),
        io::ErrorKind::AlreadyExists => Some(ErrorKind::AlreadyExists),
        io::ErrorKind::NotADirectory => Some(ErrorKind::NotADirectory),
        io::ErrorKind::IsADirectory => Some(ErrorKind::IsADirectory),
        io::ErrorKind::DirectoryNotEmpty => Some(ErrorKind::DirectoryNotEmpty),
        _ => None,
    };
    let err = PathError::from(Error::device(err, message)).with_host_path(host);
    match kind {
        Some(kind) => err.with_kind(kind),
        None => err,
    }
}

fn to_system_time(time: DateTime) -> Option<SystemTime> {
    let seconds = Duration::from_secs(time.unix_seconds().unsigned_abs());
    let base = if time.unix_seconds() >= 0 {
        UNIX_EPOCH.checked_add(seconds)
    } else {
        UNIX_EPOCH.checked_sub(seconds)
    };
    base?.checked_add(Duration::from_nanos(time.nanoseconds().into()))
}

fn from_system_time(time: SystemTime) -> Option<DateTime> {
    let (seconds, nanoseconds) = match time.duration_since(UNIX_EPOCH) {
        Ok(after) => (i64::try_from(after.as_secs()).ok()?, after.subsec_nanos()),
        Err(before) => {
            let before = before.duration();
            let seconds = -i64::try_from(before.as_secs()).ok()?;
            match before.subsec_nanos() {
                0 => (seconds, 0),
                nanos => (seconds - 1, 1_000_000_000 - nanos),
            }
        }
    };
    DateTime::new(seconds, nanoseconds).ok()
}

/// `name` as bytes for a tree path.
fn name_bytes(name: &OsStr) -> Option<&[u8]> {
    #[cfg(unix)]
    return Some(std::os::unix::ffi::OsStrExt::as_bytes(name));
    #[cfg(not(unix))]
    name.to_str().map(str::as_bytes)
}

/// The host file `path` as tree content, read when a sync writer needs it.
/// Its length is taken now, so planning does no I/O; a file whose length
/// changed by then fails the write with both paths. A disk device such as
/// `/dev/sdb` or `\\.\PhysicalDrive1` gives its whole contents.
///
/// # Errors
///
/// Returns host opening or measurement errors with `path`, or
/// [`ErrorKind::IsADirectory`] when the path names a directory.
pub fn file(path: impl AsRef<Path>) -> Result<Content, PathError> {
    let path = path.as_ref();
    // Windows cannot open a directory as a file.
    if path.is_dir() {
        return Err(
            PathError::new(ErrorKind::IsADirectory, "tree content must be a file")
                .with_host_path(path),
        );
    }
    let file =
        fs::File::open(path).map_err(|err| host_error(err, "cannot open host file", path))?;
    let len = hadris_storage::host::file_len(&file)
        .map_err(|err| host_error(err, "cannot measure host file", path))?;
    Ok(Content::host(path.to_path_buf(), len))
}

// ---------------------------------------------------------------------------
// Host directory to tree.

/// Directories [`read_tree`] and [`write_tree`] descend before
/// [`ErrorKind::LimitExceeded`].
const MAX_DEPTH: usize = 1024;

struct Reader<'o> {
    tree: Tree,
    options: &'o TreeOptions,
    skipped: Vec<PathError>,
    #[cfg(unix)]
    inodes: BTreeMap<(u64, u64), Vec<u8>>,
    #[cfg(unix)]
    dirs: BTreeMap<(u64, u64), ()>,
}

enum Kind {
    Dir,
    File(u64),
    Symlink(Vec<u8>),
    #[cfg(unix)]
    Special(FileType, Option<DeviceNumber>),
}

#[cfg(unix)]
fn device_number(rdev: u64) -> DeviceNumber {
    #[cfg(not(any(
        target_os = "espidf",
        target_os = "haiku",
        target_os = "horizon",
        target_os = "vita",
        target_os = "wasi"
    )))]
    {
        use rustix::fs::{Dev, major, minor};

        #[allow(clippy::unnecessary_cast, reason = "dev_t varies by platform")]
        let device = rdev as Dev;
        DeviceNumber::new(major(device), minor(device))
    }
    #[cfg(any(
        target_os = "espidf",
        target_os = "haiku",
        target_os = "horizon",
        target_os = "vita",
        target_os = "wasi"
    ))]
    {
        DeviceNumber::new(((rdev >> 24) & 0xff) as u32, (rdev & 0xff_ffff) as u32)
    }
}

struct HostFileSource {
    root: Arc<Dir>,
    relative: PathBuf,
    host: PathBuf,
    len: u64,
    #[cfg(unix)]
    identity: (u64, u64),
    file: std::sync::Mutex<Option<fs::File>>,
}

impl HostFileSource {
    fn open(&self) -> Result<fs::File, PathError> {
        let name = self.relative.file_name().ok_or_else(|| {
            PathError::new(ErrorKind::InvalidInput, "host file has no name")
                .with_host_path(&self.host)
        })?;
        let parent = open_host_dir(&self.root, self.relative.parent().unwrap_or(Path::new("")))
            .map_err(|err| host_error(err, "cannot open host directory", &self.host))?;
        let link_meta = parent
            .symlink_metadata(name)
            .map_err(|err| host_error(err, "cannot read host metadata", &self.host))?;
        if !link_meta.file_type().is_file() {
            let kind = if link_meta.file_type().is_symlink() {
                ErrorKind::Symlink
            } else {
                ErrorKind::Corrupt
            };
            return Err(
                PathError::new(kind, "host file changed type after it was read")
                    .with_host_path(&self.host),
            );
        }
        let file = parent
            .open_with(
                name,
                OpenOptions::new().read(true).follow(FollowSymlinks::No),
            )
            .map_err(|err| host_error(err, "cannot open host file", &self.host))?
            .into_std();
        let meta = file
            .metadata()
            .map_err(|err| host_error(err, "cannot read host metadata", &self.host))?;
        if !meta.file_type().is_file() {
            return Err(PathError::new(
                ErrorKind::Corrupt,
                "host file changed type after it was read",
            )
            .with_host_path(&self.host));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if (meta.dev(), meta.ino()) != self.identity {
                return Err(PathError::new(
                    ErrorKind::Corrupt,
                    "host file changed after it was read",
                )
                .with_host_path(&self.host));
            }
        }
        let now = hadris_storage::host::file_len(&file)
            .map_err(|err| host_error(err, "cannot measure host file", &self.host))?;
        if now != self.len {
            return Err(PathError::new(
                ErrorKind::Corrupt,
                "host file changed length after it was added",
            )
            .with_host_path(&self.host));
        }
        Ok(file)
    }
}

impl crate::tree::SyncSource for HostFileSource {
    fn source_node(&self, _: *const ()) -> Option<crate::NodeId> {
        None
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, PathError> {
        use std::io::{Read as _, Seek as _};
        if offset >= self.len || buf.is_empty() {
            return Ok(0);
        }
        let mut guard = self.file.lock().unwrap_or_else(|err| err.into_inner());
        let file = match guard.as_mut() {
            Some(file) => file,
            None => guard.insert(self.open()?),
        };
        let n = file
            .seek(io::SeekFrom::Start(offset))
            .and_then(|_| {
                loop {
                    match file.read(buf) {
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                        read => break read,
                    }
                }
            })
            .map_err(|err| host_error(err, "reading a host file failed", &self.host))?;
        if n == 0 || offset.saturating_add(n as u64) >= self.len {
            *guard = None;
        }
        Ok(n)
    }
}

impl Reader<'_> {
    fn build_attrs(
        &self,
        modified: Option<DateTime>,
        accessed: Option<DateTime>,
        created: Option<DateTime>,
        #[cfg(unix)] unix: (u32, u32, u32),
        #[cfg(not(unix))] readonly: bool,
    ) -> SetAttr {
        let clamp = |time: Option<DateTime>| match (time, self.options.clamp) {
            (Some(time), Some(limit))
                if (time.unix_seconds(), time.nanoseconds())
                    > (limit.unix_seconds(), limit.nanoseconds()) =>
            {
                Some(limit)
            }
            (time, _) => time,
        };
        let mut attrs = SetAttr::new();
        if let Some(time) = clamp(modified) {
            attrs = attrs.with_modified(time);
        }
        if let Some(time) = clamp(accessed) {
            attrs = attrs.with_accessed(time);
        }
        if let Some(time) = clamp(created) {
            attrs = attrs.with_created(time);
        }
        #[cfg(unix)]
        {
            let (mode, uid, gid) = unix;
            attrs = attrs
                .with_permissions(crate::Permissions::new(mode))
                .with_owner(Owner::new(uid, gid));
        }
        #[cfg(not(unix))]
        if readonly {
            attrs = attrs.with_attributes(Attributes::READ_ONLY);
        }
        match self.options.owner {
            Some(owner) => attrs.with_owner(owner),
            None => attrs,
        }
    }

    fn attrs(&self, meta: &fs::Metadata) -> SetAttr {
        #[cfg(unix)]
        let unix = {
            use std::os::unix::fs::MetadataExt;
            (meta.mode(), meta.uid(), meta.gid())
        };
        self.build_attrs(
            meta.modified().ok().and_then(from_system_time),
            meta.accessed().ok().and_then(from_system_time),
            meta.created().ok().and_then(from_system_time),
            #[cfg(unix)]
            unix,
            #[cfg(not(unix))]
            meta.permissions().readonly(),
        )
    }

    fn attrs_cap(&self, meta: &cap_std::fs::Metadata) -> SetAttr {
        #[cfg(unix)]
        let unix = {
            use cap_std::fs::MetadataExt;
            (meta.mode(), meta.uid(), meta.gid())
        };
        self.build_attrs(
            meta.modified()
                .ok()
                .map(cap_std::time::SystemTime::into_std)
                .and_then(from_system_time),
            meta.accessed()
                .ok()
                .map(cap_std::time::SystemTime::into_std)
                .and_then(from_system_time),
            meta.created()
                .ok()
                .map(cap_std::time::SystemTime::into_std)
                .and_then(from_system_time),
            #[cfg(unix)]
            unix,
            #[cfg(not(unix))]
            meta.permissions().readonly(),
        )
    }

    fn symlink_target_bytes(target: PathBuf, host: &Path) -> Result<Vec<u8>, PathError> {
        #[cfg(unix)]
        {
            let _ = host;
            Ok(std::os::unix::ffi::OsStrExt::as_bytes(target.as_os_str()).to_vec())
        }
        #[cfg(not(unix))]
        {
            Ok(target
                .to_str()
                .ok_or_else(|| {
                    PathError::new(ErrorKind::InvalidInput, "symlink target is not UTF-8")
                        .with_host_path(host)
                })?
                .replace('\\', "/")
                .into_bytes())
        }
    }

    fn kind(&self, host: &Path, meta: &fs::Metadata) -> Result<Kind, PathError> {
        let file_type = meta.file_type();
        if file_type.is_dir() {
            return Ok(Kind::Dir);
        }
        if file_type.is_file() {
            return Ok(Kind::File(meta.len()));
        }
        if file_type.is_symlink() {
            let target =
                fs::read_link(host).map_err(|err| host_error(err, "cannot read symlink", host))?;
            return Ok(Kind::Symlink(Self::symlink_target_bytes(target, host)?));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{FileTypeExt, MetadataExt};
            if file_type.is_char_device() {
                return Ok(Kind::Special(
                    FileType::CharDevice,
                    Some(device_number(meta.rdev())),
                ));
            }
            if file_type.is_block_device() {
                return Ok(Kind::Special(
                    FileType::BlockDevice,
                    Some(device_number(meta.rdev())),
                ));
            }
            if file_type.is_fifo() {
                return Ok(Kind::Special(FileType::Fifo, None));
            }
            if file_type.is_socket() {
                return Ok(Kind::Special(FileType::Socket, None));
            }
        }
        Err(PathError::new(ErrorKind::Unsupported, "unknown host file type").with_host_path(host))
    }

    fn kind_cap(
        &self,
        parent: &Dir,
        name: &OsStr,
        host: &Path,
        meta: &cap_std::fs::Metadata,
    ) -> Result<Kind, PathError> {
        let file_type = meta.file_type();
        if file_type.is_dir() {
            return Ok(Kind::Dir);
        }
        if file_type.is_file() {
            return Ok(Kind::File(meta.len()));
        }
        if file_type.is_symlink() {
            let target = parent
                .read_link_contents(name)
                .map_err(|err| host_error(err, "cannot read symlink", host))?;
            return Ok(Kind::Symlink(Self::symlink_target_bytes(target, host)?));
        }
        #[cfg(unix)]
        {
            use cap_std::fs::{FileTypeExt, MetadataExt};
            if file_type.is_char_device() {
                return Ok(Kind::Special(
                    FileType::CharDevice,
                    Some(device_number(meta.rdev())),
                ));
            }
            if file_type.is_block_device() {
                return Ok(Kind::Special(
                    FileType::BlockDevice,
                    Some(device_number(meta.rdev())),
                ));
            }
            if file_type.is_fifo() {
                return Ok(Kind::Special(FileType::Fifo, None));
            }
            if file_type.is_socket() {
                return Ok(Kind::Special(FileType::Socket, None));
            }
        }
        Err(PathError::new(ErrorKind::Unsupported, "unknown host file type").with_host_path(host))
    }

    /// Records an entry error: returns it under [`OnError::Fail`], keeps it
    /// otherwise.
    fn fail(&mut self, err: PathError) -> Result<(), PathError> {
        match self.options.on_error {
            OnError::Skip => {
                self.skipped.push(err);
                Ok(())
            }
            _ => Err(err),
        }
    }

    /// Adds the host entry `host` at `path`. Returns whether it is a
    /// directory to walk.
    fn add(&mut self, host: &Path, path: &[u8]) -> Result<bool, PathError> {
        let mut meta = fs::symlink_metadata(host)
            .map_err(|err| host_error(err, "cannot read host metadata", host))?;
        if meta.file_type().is_symlink() {
            match self.options.symlinks {
                Symlinks::Skip => return Ok(false),
                Symlinks::Fail => {
                    return Err(PathError::new(ErrorKind::Symlink, "symlinks are refused")
                        .with_host_path(host));
                }
                Symlinks::Follow => {
                    meta = fs::metadata(host)
                        .map_err(|err| host_error(err, "cannot follow symlink", host))?;
                }
                _ => {}
            }
        }
        let kind = self.kind(host, &meta)?;
        let attrs = self.attrs(&meta);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let key = (meta.dev(), meta.ino());
            match kind {
                Kind::Dir if self.dirs.insert(key, ()).is_some() => {
                    return Err(PathError::new(
                        ErrorKind::Symlink,
                        "symlinks lead back to a directory already read",
                    )
                    .with_host_path(host));
                }
                Kind::File(_) if meta.nlink() > 1 => {
                    if let Some(first) = self.inodes.get(&key) {
                        let first = first.clone();
                        self.tree.link(first, path)?;
                        return Ok(false);
                    }
                    self.inodes.insert(key, path.to_vec());
                }
                _ => {}
            }
        }
        let node = match kind {
            Kind::Dir => Node::dir(),
            Kind::File(len) => Node::file(Content::host(host.to_path_buf(), len)),
            Kind::Symlink(target) => Node::symlink(target),
            #[cfg(unix)]
            Kind::Special(file_type, device) => Node::special(file_type, device),
        };
        let dir = node.file_type() == FileType::Dir;
        self.tree.insert(path, node.with_attrs(attrs))?;
        Ok(dir)
    }

    fn add_anchored(
        &mut self,
        root_dir: &Arc<Dir>,
        parent: &Dir,
        name: &OsStr,
        relative: &Path,
        host: &Path,
        path: &[u8],
    ) -> Result<bool, PathError> {
        let meta = parent
            .symlink_metadata(name)
            .map_err(|err| host_error(err, "cannot read host metadata", host))?;
        if meta.file_type().is_symlink() {
            match self.options.symlinks {
                Symlinks::Skip => return Ok(false),
                Symlinks::Fail => {
                    return Err(PathError::new(ErrorKind::Symlink, "symlinks are refused")
                        .with_host_path(host));
                }
                _ => {}
            }
        }
        let kind = self.kind_cap(parent, name, host, &meta)?;
        let attrs = self.attrs_cap(&meta);
        #[cfg(unix)]
        let identity = {
            use cap_std::fs::MetadataExt;
            let key = (meta.dev(), meta.ino());
            match kind {
                Kind::Dir if self.dirs.insert(key, ()).is_some() => {
                    return Err(PathError::new(
                        ErrorKind::Symlink,
                        "symlinks lead back to a directory already read",
                    )
                    .with_host_path(host));
                }
                Kind::File(_) if meta.nlink() > 1 => {
                    if let Some(first) = self.inodes.get(&key) {
                        let first = first.clone();
                        self.tree.link(first, path)?;
                        return Ok(false);
                    }
                    self.inodes.insert(key, path.to_vec());
                }
                _ => {}
            }
            key
        };
        let node = match kind {
            Kind::Dir => Node::dir(),
            Kind::File(len) => Node::file(Content::sync_source(
                Arc::new(HostFileSource {
                    root: Arc::clone(root_dir),
                    relative: relative.to_path_buf(),
                    host: host.to_path_buf(),
                    len,
                    #[cfg(unix)]
                    identity,
                    file: std::sync::Mutex::new(None),
                }),
                len,
            )),
            Kind::Symlink(target) => Node::symlink(target),
            #[cfg(unix)]
            Kind::Special(file_type, device) => Node::special(file_type, device),
        };
        let dir = node.file_type() == FileType::Dir;
        self.tree.insert(path, node.with_attrs(attrs))?;
        Ok(dir)
    }

    fn walk(&mut self, root: &Path) -> Result<(), PathError> {
        let mut pending: Vec<(PathBuf, Vec<u8>, usize)> =
            alloc::vec![(root.to_path_buf(), Vec::new(), 0)];
        while let Some((dir, prefix, depth)) = pending.pop() {
            if depth >= MAX_DEPTH {
                let err = PathError::new(ErrorKind::LimitExceeded, "the tree is too deep")
                    .with_path(&prefix)
                    .with_host_path(&dir);
                self.fail(err)?;
                continue;
            }
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(err) => {
                    self.fail(
                        host_error(err, "cannot list host directory", &dir).with_path(&prefix),
                    )?;
                    continue;
                }
            };
            let mut names = Vec::new();
            for entry in entries {
                match entry {
                    Ok(entry) => names.push(entry.file_name()),
                    Err(err) => self.fail(
                        host_error(err, "cannot list host directory", &dir).with_path(&prefix),
                    )?,
                }
            }
            names.sort_by(|a, b| name_bytes(a).cmp(&name_bytes(b)));
            let mut dirs = Vec::new();
            for name in names {
                let host = dir.join(&name);
                if self
                    .options
                    .exclude
                    .as_ref()
                    .is_some_and(|exclude| exclude(&host))
                {
                    continue;
                }
                let Some(bytes) = name_bytes(&name) else {
                    let err = PathError::new(ErrorKind::InvalidInput, "host name is not UTF-8")
                        .with_host_path(&host);
                    self.fail(err.with_path(&prefix))?;
                    continue;
                };
                let path = child_path(&prefix, bytes);
                match self.add(&host, &path) {
                    Ok(true) => dirs.push((host, path, depth + 1)),
                    Ok(false) => {}
                    Err(err) => self.fail(err.with_path(&path))?,
                }
            }
            pending.extend(dirs.into_iter().rev());
        }
        Ok(())
    }

    fn walk_anchored(&mut self, root_dir: Arc<Dir>, root: &Path) -> Result<(), PathError> {
        let mut pending: Vec<(PathBuf, Vec<u8>, usize)> =
            alloc::vec![(PathBuf::new(), Vec::new(), 0)];
        while let Some((relative_dir, prefix, depth)) = pending.pop() {
            let host_dir = if relative_dir.as_os_str().is_empty() {
                root.to_path_buf()
            } else {
                root.join(&relative_dir)
            };
            if depth >= MAX_DEPTH {
                let err = PathError::new(ErrorKind::LimitExceeded, "the tree is too deep")
                    .with_path(&prefix)
                    .with_host_path(&host_dir);
                self.fail(err)?;
                continue;
            }
            let dir = match open_host_dir(&root_dir, &relative_dir) {
                Ok(dir) => dir,
                Err(err) => {
                    self.fail(
                        host_error(err, "cannot list host directory", &host_dir).with_path(&prefix),
                    )?;
                    continue;
                }
            };
            let entries = match dir.entries() {
                Ok(entries) => entries,
                Err(err) => {
                    self.fail(
                        host_error(err, "cannot list host directory", &host_dir).with_path(&prefix),
                    )?;
                    continue;
                }
            };
            let mut names = Vec::new();
            for entry in entries {
                match entry {
                    Ok(entry) => names.push(entry.file_name()),
                    Err(err) => self.fail(
                        host_error(err, "cannot list host directory", &host_dir).with_path(&prefix),
                    )?,
                }
            }
            names.sort_by(|a, b| name_bytes(a).cmp(&name_bytes(b)));
            let mut dirs = Vec::new();
            for name in names {
                let host = host_dir.join(&name);
                if self
                    .options
                    .exclude
                    .as_ref()
                    .is_some_and(|exclude| exclude(&host))
                {
                    continue;
                }
                let Some(bytes) = name_bytes(&name) else {
                    let err = PathError::new(ErrorKind::InvalidInput, "host name is not UTF-8")
                        .with_host_path(&host);
                    self.fail(err.with_path(&prefix))?;
                    continue;
                };
                let path = child_path(&prefix, bytes);
                let relative = relative_dir.join(&name);
                match self.add_anchored(&root_dir, &dir, &name, &relative, &host, &path) {
                    Ok(true) => dirs.push((relative, path, depth + 1)),
                    Ok(false) => {}
                    Err(err) => self.fail(err.with_path(&path))?,
                }
            }
            pending.extend(dirs.into_iter().rev());
        }
        Ok(())
    }
}

/// A tree of the host directory `root`, as `mkisofs`, `mkfs.fat -d` or
/// `cpio -o` read one.
///
/// Names are the host's bytes (UTF-8 required outside Unix), host hard
/// links become tree hard links, and device nodes, FIFOs and sockets
/// become special nodes. Each node gets the host's modification, access
/// and creation times and, on Unix, its mode and owner, adjusted by
/// `options`. Directories are read in order of their name bytes, so the
/// same directory always gives the same tree. File content is only
/// measured here and read when a writer needs it; a file whose length
/// changed by then fails the write with both paths. `root`'s own
/// attributes go to the tree root.
///
/// With [`OnError::Skip`] the errors of the entries left out come back
/// with the tree; otherwise the first one fails the call. A directory more
/// than 1024 levels deep fails with [`ErrorKind::LimitExceeded`], and with
/// [`Symlinks::Follow`] a link back to a directory already read fails with
/// [`ErrorKind::Symlink`].
///
/// # Errors
///
/// Returns root metadata errors or [`ErrorKind::NotADirectory`] for a
/// non-directory root. With [`OnError::Fail`], unreadable entries, invalid
/// names, excessive depth and followed directory cycles stop traversal.
/// With [`OnError::Skip`], entry failures are returned alongside the tree.
pub fn read_tree(
    root: impl AsRef<Path>,
    options: &TreeOptions,
) -> Result<(Tree, Vec<PathError>), PathError> {
    let root = root.as_ref();
    let mut reader = Reader {
        tree: Tree::new(),
        options,
        skipped: Vec::new(),
        #[cfg(unix)]
        inodes: BTreeMap::new(),
        #[cfg(unix)]
        dirs: BTreeMap::new(),
    };
    if options.symlinks == Symlinks::Follow {
        let meta =
            fs::metadata(root).map_err(|err| host_error(err, "cannot read host metadata", root))?;
        if !meta.is_dir() {
            return Err(PathError::new(
                ErrorKind::NotADirectory,
                "the root of a tree must be a directory",
            )
            .with_host_path(root));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            reader.dirs.insert((meta.dev(), meta.ino()), ());
        }
        let attrs = reader.attrs(&meta);
        reader.tree.replace("/", Node::dir().with_attrs(attrs))?;
        reader.walk(root)?;
        return Ok((reader.tree, reader.skipped));
    }
    let root_dir = match Dir::open_ambient_dir(root, ambient_authority()) {
        Ok(dir) => dir,
        Err(err) => {
            if fs::metadata(root).is_ok_and(|meta| !meta.is_dir()) {
                return Err(PathError::new(
                    ErrorKind::NotADirectory,
                    "the root of a tree must be a directory",
                )
                .with_host_path(root));
            }
            return Err(host_error(err, "cannot open host directory", root));
        }
    };
    let meta = root_dir
        .dir_metadata()
        .map_err(|err| host_error(err, "cannot read host metadata", root))?;
    #[cfg(unix)]
    {
        use cap_std::fs::MetadataExt;
        reader.dirs.insert((meta.dev(), meta.ino()), ());
    }
    let attrs = reader.attrs_cap(&meta);
    reader.tree.replace("/", Node::dir().with_attrs(attrs))?;
    reader.walk_anchored(Arc::new(root_dir), root)?;
    Ok((reader.tree, reader.skipped))
}

// ---------------------------------------------------------------------------
// Tree to host directory.

/// Whether Windows gives `name` a meaning other than a plain file in the
/// directory: a device name such as `CON` or `com1.txt`, a character that
/// names a stream or a wildcard, or a trailing dot or space it strips.
#[cfg(any(windows, test))]
fn windows_special(name: &str) -> bool {
    const DEVICES: [&str; 6] = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"];
    if name.ends_with(['.', ' '])
        || name
            .chars()
            .any(|c| c < ' ' || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
    {
        return true;
    }
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    if DEVICES
        .iter()
        .any(|device| stem.eq_ignore_ascii_case(device))
    {
        return true;
    }
    let mut chars = stem.chars();
    let prefix: alloc::string::String = chars.by_ref().take(3).collect();
    let digit = chars.next();
    (prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT"))
        && matches!(digit, Some('1'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}'))
        && chars.next().is_none()
}

/// `bytes` as a host file name, if it is exactly one plain component with
/// no `\` or NUL. On Windows, drive prefixes, device names and names
/// Windows would alter are refused too.
fn host_name(bytes: &[u8]) -> Option<&OsStr> {
    if bytes.contains(&b'\\') || bytes.contains(&0) {
        return None;
    }
    #[cfg(unix)]
    let name = <OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(bytes);
    #[cfg(not(unix))]
    let name = OsStr::new(core::str::from_utf8(bytes).ok()?);
    #[cfg(windows)]
    if name.to_str().is_some_and(windows_special) {
        return None;
    }
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(part)), None) if part == name => Some(name),
        _ => None,
    }
}

fn open_host_dir(root: &Dir, path: &Path) -> io::Result<Dir> {
    path.components().try_fold(root.try_clone()?, |dir, part| {
        dir.open_dir_nofollow(part.as_os_str())
    })
}

fn create_dir_entry(parent: &Dir, name: &OsStr, private: bool) -> io::Result<()> {
    #[cfg(unix)]
    if private {
        use cap_std::fs::{DirBuilder, DirBuilderExt};
        let mut builder = DirBuilder::new();
        builder.mode(0o700);
        return parent.create_dir_with(name, &builder);
    }
    let _ = private;
    parent.create_dir(name)
}

fn create_host_dir(parent: &Dir, name: &OsStr, private: bool) -> io::Result<(Dir, bool)> {
    let created = match create_dir_entry(parent, name, private) {
        Ok(()) => true,
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            if !parent.symlink_metadata(name)?.is_dir() {
                return Err(err);
            }
            false
        }
        Err(err) => return Err(err),
    };
    Ok((parent.open_dir_nofollow(name)?, created))
}

/// The times and permissions to give a written node, and what the host
/// cannot keep.
struct Finish {
    modified: Option<SystemTime>,
    accessed: Option<SystemTime>,
    #[cfg(unix)]
    mode: Option<u32>,
}

impl Finish {
    fn of(attrs: &SetAttr, dropped: &mut [u64; 3]) -> Self {
        if attrs.created().is_some() {
            dropped[0] += 1;
        }
        if attrs.owner().is_some() {
            dropped[1] += 1;
        }
        if attrs
            .attributes()
            .is_some_and(|attributes| attributes != Attributes::NONE)
        {
            dropped[2] += 1;
        }
        Self {
            modified: attrs.modified().and_then(to_system_time),
            accessed: attrs.accessed().and_then(to_system_time),
            #[cfg(unix)]
            mode: attrs
                .permissions()
                .map(|permissions| permissions.bits() & 0o777),
        }
    }

    fn apply(&self, file: &fs::File) -> io::Result<()> {
        let mut times = fs::FileTimes::new();
        if let Some(time) = self.modified {
            times = times.set_modified(time);
        }
        if let Some(time) = self.accessed {
            times = times.set_accessed(time);
        }
        if self.modified.is_some() || self.accessed.is_some() {
            file.set_times(times)?;
        }
        #[cfg(unix)]
        if let Some(mode) = self.mode {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        Ok(())
    }
}

struct Writer<'a> {
    root: Dir,
    output: &'a Path,
    report: Report,
    dropped: [u64; 3],
    links: BTreeMap<usize, PathBuf>,
    symlinks: Vec<(PathBuf, Vec<u8>, Vec<u8>)>,
    buf: Vec<u8>,
}

impl Writer<'_> {
    fn location<'a>(&self, relative: &'a Path) -> io::Result<(Dir, &'a OsStr)> {
        let name = relative.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        let parent = open_host_dir(&self.root, relative.parent().unwrap_or(Path::new("")))?;
        Ok((parent, name))
    }

    fn file(
        &mut self,
        entry: TreeEntry<'_>,
        parent: &Dir,
        name: &OsStr,
        relative: &Path,
    ) -> Result<(), PathError> {
        let host = self.output.join(relative);
        let node = entry.node();
        if let Some(first) = self.links.get(&entry.id()) {
            let link = || {
                let (source, first_name) = self.location(first)?;
                source.hard_link(first_name, parent, name)
            };
            return link().map_err(|err| host_error(err, "cannot create hard link", &host));
        }
        let finish = Finish::of(node.attrs(), &mut self.dropped);
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if finish.mode.is_some() {
            use cap_std::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = parent
            .open_with(name, &opts)
            .map_err(|err| host_error(err, "cannot create host file", &host))?
            .into_std();
        if let Some(content) = node.content() {
            let mut reader = ContentReader::open(content)?;
            let mut offset = 0;
            while offset < reader.len() {
                let n = reader.read_at(offset, &mut self.buf)?;
                if n == 0 {
                    return Err(PathError::new(
                        ErrorKind::Corrupt,
                        "file content ended early",
                    ));
                }
                file.write_all(&self.buf[..n])
                    .map_err(|err| host_error(err, "cannot write host file", &host))?;
                offset += n as u64;
            }
        }
        finish
            .apply(&file)
            .map_err(|err| host_error(err, "cannot set host file times", &host))?;
        if entry.links() > 1 {
            self.links.insert(entry.id(), relative.to_path_buf());
        }
        Ok(())
    }

    /// Sets a directory's times and permissions once its children are in.
    fn finish_dir(&mut self, attrs: &SetAttr, relative: &Path) -> Result<(), PathError> {
        let finish = Finish::of(attrs, &mut self.dropped);
        #[cfg(unix)]
        {
            let host = self.output.join(relative);
            let dir = open_host_dir(&self.root, relative)
                .and_then(|dir| dir.open("."))
                .map_err(|err| host_error(err, "cannot open host directory", &host))?;
            finish
                .apply(&dir.into_std())
                .map_err(|err| host_error(err, "cannot set host directory times", &host))?;
        }
        #[cfg(not(unix))]
        if finish.modified.is_some() || finish.accessed.is_some() {
            use cap_fs_ext::SystemTimeSpec;
            let spec = |time| SystemTimeSpec::Absolute(cap_std::time::SystemTime::from_std(time));
            self.location(relative)
                .and_then(|(parent, name)| {
                    parent.set_symlink_times(
                        name,
                        finish.accessed.map(spec),
                        finish.modified.map(spec),
                    )
                })
                .map_err(|err| {
                    let host = self.output.join(relative);
                    host_error(err, "cannot set host directory times", &host)
                })?;
        }
        Ok(())
    }

    fn symlinks(&mut self) -> Result<(), PathError> {
        for (relative, target, path) in core::mem::take(&mut self.symlinks) {
            #[cfg(unix)]
            {
                let link = || {
                    let (dir, name) = self.location(&relative)?;
                    dir.symlink_contents(
                        <OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(&target),
                        name,
                    )
                };
                link().map_err(|err| {
                    host_error(err, "cannot create symlink", &self.output.join(relative))
                        .with_path(&path)
                })?;
            }
            #[cfg(not(unix))]
            {
                let _ = (relative, target);
                self.report.push_warning(
                    Warning::new(WarningKind::Skipped, "symlinks are created on Unix only")
                        .with_path(&path),
                );
            }
        }
        Ok(())
    }
}

/// Writes `tree` into the host directory `dir`, which is created if
/// missing: the extraction half of [`read_tree`].
///
/// Take the tree from a mounted volume with `read_tree` in
/// [`crate::sync`] (content read lazily) or from a cpio stream; extracting
/// one file is a `read_tree` of that path.
///
/// Writes are relative to the opened output directory. Tree paths hold no
/// `..`. Names with a `\` or a NUL fail with [`ErrorKind::InvalidInput`], as
/// do, on Windows, names with a `:`, device names such as `CON` and names
/// Windows would alter.
/// No existing symlink under `dir` is followed: an existing symlink or file
/// in the way fails with [`ErrorKind::AlreadyExists`], files are created
/// with `create_new`, and existing directories are merged. Symlinks from
/// the tree are created last, on Unix only, with their targets unchanged: a
/// link from an untrusted tree can point outside `dir`.
///
/// Permissions (Unix, with setuid, setgid and sticky bits stripped) and
/// modification and access times are kept for newly created entries,
/// directories' after their children; pre-existing merged directories keep
/// their existing permissions and times, and hard links become host hard
/// links. Owners, creation times and DOS attributes are not restored, and
/// device nodes, FIFOs and sockets are skipped; the report lists both.
/// Errors carry the tree path and the host path.
///
/// # Errors
///
/// Returns invalid-path, existing-entry, content-read and host filesystem
/// errors with both paths. Previously created entries and written bytes
/// remain on failure; extraction does not roll back.
pub fn write_tree(dir: impl AsRef<Path>, tree: &Tree) -> Result<Report, PathError> {
    let dir = dir.as_ref();
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    fs::create_dir_all(dir).map_err(|err| host_error(err, "cannot create host directory", dir))?;
    let root = Dir::open_ambient_dir(dir, ambient_authority())
        .map_err(|err| host_error(err, "cannot open host directory", dir))?;
    let mut writer = Writer {
        root,
        output: dir,
        report: Report::new(),
        dropped: [0; 3],
        links: BTreeMap::new(),
        symlinks: Vec::new(),
        buf: alloc::vec![0u8; 64 * 1024],
    };
    let mut directories = Vec::new();
    let root = ChildPaths::new(tree.root(), Vec::new());
    let mut stack = alloc::vec![(root, PathBuf::new(), None)];
    let mut opened_dir = None;
    while let Some((children, relative_dir, _)) = stack.last_mut() {
        let Some((name, entry, path)) = children.next_child() else {
            if let Some((children, relative, Some(attrs))) = stack.pop() {
                directories.push((attrs, relative, children.path));
            }
            opened_dir = None;
            continue;
        };
        let Some(host_part) = host_name(name.as_bytes()) else {
            return Err(
                PathError::new(ErrorKind::InvalidInput, "name cannot be a host file name")
                    .with_path(&path),
            );
        };
        let relative = relative_dir.join(host_part);
        let host = dir.join(&relative);
        let node = entry.node();
        let parent = match &opened_dir {
            Some(parent) => parent,
            None => {
                opened_dir.insert(open_host_dir(&writer.root, relative_dir).map_err(|err| {
                    host_error(err, "cannot open host directory", &dir.join(relative_dir))
                        .with_path(&path)
                })?)
            }
        };
        match node.file_type() {
            FileType::Dir => {
                if stack.len() > MAX_DEPTH {
                    return Err(
                        PathError::new(ErrorKind::LimitExceeded, "the tree is too deep")
                            .with_path(&path),
                    );
                }
                let private = node.attrs().permissions().is_some();
                let (child, created) =
                    create_host_dir(parent, host_part, private).map_err(|err| {
                        host_error(err, "cannot create host directory", &host).with_path(&path)
                    })?;
                stack.push((
                    ChildPaths::new(entry, path),
                    relative,
                    created.then_some(*node.attrs()),
                ));
                opened_dir = Some(child);
            }
            FileType::File => writer
                .file(entry, parent, host_part, &relative)
                .map_err(|err| err.with_path(&path))?,
            FileType::Symlink => {
                if parent.symlink_metadata(host_part).is_ok() {
                    return Err(PathError::new(
                        ErrorKind::AlreadyExists,
                        "a host file is in the way",
                    )
                    .with_path(&path)
                    .with_host_path(&host));
                }
                let target = node.target().unwrap_or_default().to_vec();
                writer.symlinks.push((relative, target, path));
            }
            _ => writer.report.push_warning(
                Warning::new(
                    WarningKind::Skipped,
                    "device nodes, FIFOs and sockets are not created on the host",
                )
                .with_path(&path),
            ),
        }
    }
    writer.symlinks()?;
    for (attrs, relative, path) in directories {
        writer
            .finish_dir(&attrs, &relative)
            .map_err(|err| err.with_path(&path))?;
    }
    for (field, count) in [Field::Created, Field::Owner, Field::Attributes]
        .into_iter()
        .zip(writer.dropped)
    {
        if count > 0 {
            writer.report.push_warning(
                Warning::new(WarningKind::Dropped(field), "not restored on the host")
                    .with_count(count),
            );
        }
    }
    Ok(writer.report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "freebsd")]
    #[test]
    fn device_number_uses_the_freebsd_layout() {
        assert_eq!(device_number(0x0102), DeviceNumber::new(1, 2));
    }

    #[cfg(unix)]
    #[test]
    fn tree_writes_keep_using_the_open_output_directory() {
        use crate::tree::SyncSource;
        use alloc::sync::Arc;

        struct MoveOutput {
            original: PathBuf,
            renamed: PathBuf,
        }

        impl SyncSource for MoveOutput {
            fn source_node(&self, _: *const ()) -> Option<crate::NodeId> {
                None
            }

            fn read_at(&self, _: u64, buf: &mut [u8]) -> Result<usize, PathError> {
                fs::rename(&self.original, &self.renamed).unwrap();
                fs::create_dir(&self.original).unwrap();
                buf[0] = b'a';
                Ok(1)
            }
        }

        let scratch = tempfile::tempdir().unwrap();
        let original = scratch.path().join("out");
        let renamed = scratch.path().join("moved");
        let mut tree = Tree::new();
        let source = MoveOutput {
            original: original.clone(),
            renamed: renamed.clone(),
        };
        tree.insert("a", Node::file(Content::sync_source(Arc::new(source), 1)))
            .unwrap();
        tree.link("a", "dir/copy").unwrap();
        tree.insert("dir/link", Node::symlink("/stored-target"))
            .unwrap();

        write_tree(&original, &tree).unwrap();

        assert_eq!(fs::read(renamed.join("dir/copy")).unwrap(), b"a");
        assert_eq!(
            fs::read_link(renamed.join("dir/link")).unwrap(),
            Path::new("/stored-target")
        );
        assert_eq!(fs::read_dir(&original).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn sensitive_files_and_dirs_are_created_private_before_finalization() {
        use crate::tree::SyncSource;
        use std::os::unix::fs::PermissionsExt;

        struct InspectModes {
            dir_path: PathBuf,
            file_path: PathBuf,
        }

        impl SyncSource for InspectModes {
            fn source_node(&self, _: *const ()) -> Option<crate::NodeId> {
                None
            }

            fn read_at(&self, _: u64, buf: &mut [u8]) -> Result<usize, PathError> {
                let dir_mode = fs::metadata(&self.dir_path).unwrap().permissions().mode() & 0o777;
                let file_mode = fs::metadata(&self.file_path).unwrap().permissions().mode() & 0o777;
                assert_eq!(dir_mode, 0o700);
                assert_eq!(file_mode, 0o600);
                buf[0] = b's';
                Ok(1)
            }
        }

        let scratch = tempfile::tempdir().unwrap();
        let out = scratch.path().join("out");
        let dir_path = out.join("private");
        let file_path = dir_path.join("key");
        let mut tree = Tree::new();
        tree.insert(
            "private",
            Node::dir().with_attrs(SetAttr::new().with_permissions(crate::Permissions::new(0o750))),
        )
        .unwrap();
        tree.insert(
            "private/key",
            Node::file(Content::sync_source(
                Arc::new(InspectModes {
                    dir_path: dir_path.clone(),
                    file_path: file_path.clone(),
                }),
                1,
            ))
            .with_attrs(SetAttr::new().with_permissions(crate::Permissions::new(0o400))),
        )
        .unwrap();

        write_tree(&out, &tree).unwrap();

        assert_eq!(
            fs::metadata(&dir_path).unwrap().permissions().mode() & 0o7777,
            0o750
        );
        assert_eq!(
            fs::metadata(&file_path).unwrap().permissions().mode() & 0o7777,
            0o400
        );
    }

    #[test]
    fn host_names_are_single_components() {
        assert!(host_name(b"boot.cfg").is_some());
        for bad in [
            &b""[..],
            b".",
            b"..",
            b"a/b",
            b"/etc",
            b"a/",
            b"a\\b",
            b"a\0",
        ] {
            assert!(host_name(bad).is_none(), "{bad:?}");
        }
        for drive in [&b"C:"[..], b"c:foo"] {
            assert_eq!(host_name(drive).is_none(), cfg!(windows), "{drive:?}");
        }
    }

    #[test]
    fn windows_special_names() {
        for name in [
            "boot.cfg",
            "CONFIG",
            "console.log",
            "COM10",
            "LPT0",
            "comx",
            "a.b.c",
            "NULL.txt",
        ] {
            assert!(!windows_special(name), "{name}");
        }
        for name in [
            "CON",
            "con",
            "Con.txt",
            "nul.tar.gz",
            "AUX ",
            "aux .c",
            "PRN",
            "COM1",
            "com9.log",
            "LPT3",
            "lpt\u{b9}",
            "CONIN$",
            "conout$.x",
            "a:b",
            "stream::$DATA",
            "a?",
            "a*",
            "a<b",
            "a|b",
            "a\"b",
            "tab\t",
            "dot.",
            "space ",
        ] {
            assert!(windows_special(name), "{name}");
        }
    }

    #[test]
    fn times_round_trip() {
        // Windows keeps times in steps of 100 ns.
        for (seconds, nanos) in [
            (0, 0),
            (1_709_164_800, 500),
            (-1, 999_999_900),
            (-86_400, 0),
        ] {
            let time = DateTime::new(seconds, nanos).unwrap();
            assert_eq!(from_system_time(to_system_time(time).unwrap()), Some(time));
        }
    }
}
