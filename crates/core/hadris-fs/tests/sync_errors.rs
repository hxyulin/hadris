//! Device errors survive without allocation, std users get `io::Error`,
//! and read-only mounts refuse writes up front.

#![cfg(all(feature = "sync", feature = "std"))]

mod common;

use common::MemError;
use common::files::{read, write};
use common::sync::{MemFs, fixture};
use hadris_fs::sync::{FileSystem, Volume};
use hadris_fs::{
    Capabilities, DirCursor, DirEntry, ErrorKind, FsResult, FsStats, Metadata, Name, NodeId,
    OpenMode, OpenOptions, PathError, Resolve,
};

#[test]
fn kernels_get_their_device_error_back() {
    let mut fs = fixture();
    fs.fail_next(MemError::Timeout { lba: 7 });
    let err = fs.lookup(fs.root(), Name::new("a.txt")).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Io);
    assert_eq!(err.device_error(), Some(&MemError::Timeout { lba: 7 }));
    let missing = fs.resolve(b"/nope", Resolve::Lexical).unwrap_err();
    assert_eq!(
        (missing.kind(), missing.device_error()),
        (ErrorKind::NotFound, None)
    );
    assert_eq!(fs.open_nodes(), 1);
}

#[test]
fn std_users_get_io_errors() {
    fn read_io(vol: &Volume<MemFs>, path: &str) -> std::io::Result<Vec<u8>> {
        Ok(read(vol, path)?)
    }
    let vol = Volume::new(fixture());
    assert_eq!(
        read_io(&vol, "/nope").unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    vol.lock().unwrap().fail_next(MemError::Timeout { lba: 1 });
    let err = read_io(&vol, "/a.txt").unwrap_err();
    let source = std::error::Error::source(&err).unwrap();
    assert_eq!(
        source.downcast_ref::<MemError>(),
        Some(&MemError::Timeout { lba: 1 })
    );
    let inner = err.into_inner().unwrap();
    let inner = inner.downcast::<hadris_fs::Error<MemError>>().unwrap();
    assert_eq!(inner.device_error(), Some(&MemError::Timeout { lba: 1 }));
}

#[test]
fn read_only_mounts_refuse_writes_before_touching_anything() {
    let vol = Volume::new(fixture().read_only());
    let err = vol
        .open("/a.txt", OpenOptions::new().write().truncate())
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::ReadOnly);
    assert_eq!(read(&vol, "/a.txt").unwrap(), b"root a");
    assert_eq!(
        write(&vol, "/new", b"x").unwrap_err().kind(),
        ErrorKind::ReadOnly
    );
    assert_eq!(
        vol.create_dir_all("/d").unwrap_err().kind(),
        ErrorKind::ReadOnly
    );
    let io: std::io::Error = write(&vol, "/a.txt", b"x").unwrap_err().into();
    assert_eq!(io.kind(), std::io::ErrorKind::ReadOnlyFilesystem);
    assert_eq!(vol.into_inner().unwrap().open_nodes(), 1);
}

#[test]
fn code_mixing_devices_uses_path_error() {
    fn copy<S: FileSystem, T: FileSystem>(
        src: &Volume<S>,
        dst: &Volume<T>,
        path: &str,
    ) -> Result<(), PathError> {
        let data = read(src, path)?;
        write(dst, path, &data)?;
        Ok(())
    }
    let src = Volume::new(fixture());
    let dst = Volume::new(MemFs::new());
    copy(&src, &dst, "/a.txt").unwrap();
    assert_eq!(read(&dst, "/a.txt").unwrap(), b"root a");
    src.lock().unwrap().fail_next(MemError::Timeout { lba: 3 });
    let err = copy(&src, &dst, "/a.txt").unwrap_err();
    assert_eq!(
        err.downcast_device::<MemError>(),
        Some(&MemError::Timeout { lba: 3 })
    );
}

/// A wrapper that forwards the required methods only.
struct ReadHalf(MemFs);

impl FileSystem for ReadHalf {
    type DeviceError = MemError;

    fn capabilities(&self) -> Capabilities {
        self.0.capabilities()
    }
    fn root(&self) -> NodeId {
        self.0.root()
    }
    fn statfs(&mut self) -> FsResult<FsStats, MemError> {
        self.0.statfs()
    }
    fn label<'b>(&mut self, buf: &'b mut [u8]) -> FsResult<Option<&'b str>, MemError> {
        self.0.label(buf)
    }
    fn lookup(&mut self, dir: NodeId, name: &Name) -> FsResult<NodeId, MemError> {
        self.0.lookup(dir, name)
    }
    fn forget(&mut self, node: NodeId, count: u64) {
        self.0.forget(node, count);
    }
    fn parent(&mut self, dir: NodeId) -> FsResult<NodeId, MemError> {
        self.0.parent(dir)
    }
    fn stat(&mut self, node: NodeId) -> FsResult<Metadata, MemError> {
        self.0.stat(node)
    }
    fn readdir(&mut self, dir: NodeId, from: DirCursor) -> FsResult<Option<DirEntry>, MemError> {
        self.0.readdir(dir, from)
    }
    fn readlink<'b>(&mut self, node: NodeId, buf: &'b mut [u8]) -> FsResult<&'b [u8], MemError> {
        self.0.readlink(node, buf)
    }
    fn open(&mut self, node: NodeId, mode: OpenMode) -> FsResult<(), MemError> {
        self.0.open(node, mode)
    }
    fn close(&mut self, node: NodeId) -> FsResult<(), MemError> {
        self.0.close(node)
    }
    fn read(&mut self, node: NodeId, offset: u64, buf: &mut [u8]) -> FsResult<usize, MemError> {
        self.0.read(node, offset, buf)
    }
}

#[test]
fn the_default_sync_never_claims_durability_it_cannot_give() {
    let mut fs = ReadHalf(fixture());
    let root = fs.root();
    assert_eq!(fs.sync().unwrap_err().kind(), ErrorKind::Unsupported);
    assert_eq!(fs.fsync(root).unwrap_err().kind(), ErrorKind::Unsupported);
    let mut fs = ReadHalf(fixture().read_only());
    fs.sync().unwrap();
    fs.fsync(root).unwrap();
}
