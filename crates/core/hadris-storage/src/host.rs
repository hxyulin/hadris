//! Host image files and disk devices.

use std::fs::{File, Metadata};
use std::io::{self, Seek, SeekFrom};
use std::path::Path;

#[cfg(unix)]
use rustix::fs::{OFlags, fcntl_getfl};

#[cfg(feature = "async")]
use core::task::{Context, Poll};

use hadris_io::{Error, ErrorKind, ErrorType, Location};

use crate::device::{byte_offset, check_blocks};
use crate::{BlockIndex, BlockSize};

const BLOCK: BlockSize = crate::device::BLOCK_512;

/// A host image file or disk device.
///
/// Regular image files default to 512-byte blocks. Disk devices use their
/// logical block size reported by the OS, and report the OS's physical block
/// size as [`physical_block_size`](crate::sync::BlockDevice::physical_block_size)
/// on Linux, macOS and FreeBSD; elsewhere, and for image files, it equals
/// the logical block size unless set with
/// [`with_physical_block_size`](Self::with_physical_block_size). Use [`open_with_block_size`](Self::open_with_block_size)
/// or [`with_block_size`](Self::with_block_size) for an image with different
/// geometry or a device whose geometry cannot be queried. Trailing bytes
/// that do not fill a block are not addressable.
///
/// [`open`](Self::open) opens a path read-only. [`new`](Self::new) takes a
/// [`File`] the caller opened, and the device is writable when the file
/// accepts writes. Both measure the size with [`file_len`], so a disk
/// device, whose metadata reports 0 bytes, is measured too; a device whose
/// size cannot be determined is refused, since `block_count` cannot fail.
///
/// On Linux and Android, the file must have append mode disabled. Keep it
/// disabled during device operations, including on cloned file handles.
///
/// A writable regular file grows when written past its end, so
/// `max_block_count` is unbounded for it; a disk device does not grow.
/// Device errors are the `std::io::Error` itself, so `raw_os_error()`
/// survives. A write or flush the OS refuses as read-only or not permitted
/// has kind [`ErrorKind::ReadOnly`], so a driver switches to read-only.
///
/// ```rust
/// use hadris_storage::BlockIndex;
/// use hadris_storage::host::FileDevice;
/// use hadris_storage::sync::BlockDevice;
///
/// # let path = std::env::temp_dir().join(format!("hadris-file-device-doc-{}", std::process::id()));
/// # std::fs::write(&path, [0u8; 1024]).unwrap();
/// let file = std::fs::File::options().read(true).write(true).open(&path)?;
/// let mut dev = FileDevice::new(file)?;
/// assert_eq!(dev.block_count(), 2);
/// dev.write_blocks(BlockIndex::new(2), &[7; 512])?;
/// assert_eq!(dev.block_count(), 3);
///
/// let dev = FileDevice::open(&path)?;
/// assert!(!dev.writable());
/// # std::fs::remove_file(&path).unwrap();
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug)]
pub struct FileDevice {
    file: File,
    len: u64,
    block_size: BlockSize,
    physical_block_size: BlockSize,
    writable: bool,
    grows: bool,
}

impl FileDevice {
    /// Opens the image or device at `path` read-only.
    ///
    /// # Errors
    ///
    /// Returns host errors when opening or measuring the file fails, or
    /// [`io::ErrorKind::Unsupported`] when device geometry cannot be determined.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        Self::measure(File::open(path)?, false, None)
    }

    /// Wraps a file opened by the caller, measuring its size.
    ///
    /// The device is writable when the file was opened for writing.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::InvalidInput`] for append mode on Linux and
    /// Android, [`io::ErrorKind::Unsupported`] when the device geometry cannot
    /// be determined, or a host I/O error. The file is dropped on failure.
    pub fn new(file: File) -> io::Result<Self> {
        let writable = accepts_writes(&file)?;
        Self::measure(file, writable, None)
    }

    /// Opens a path read-only with the supplied logical block size.
    ///
    /// For disk images, pass the logical sector size of the original disk.
    /// For physical devices, the caller must supply the actual logical block size.
    ///
    /// # Errors
    ///
    /// Returns host errors when opening or measuring the file fails, or
    /// [`io::ErrorKind::Unsupported`] when its size cannot be determined.
    pub fn open_with_block_size(path: impl AsRef<Path>, block_size: BlockSize) -> io::Result<Self> {
        Self::measure(File::open(path)?, false, Some(block_size))
    }

    /// Wraps an opened file with the supplied logical block size.
    ///
    /// The device is writable when the file accepts writes. For physical
    /// devices, the caller must supply the actual logical block size.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::InvalidInput`] for append mode on Linux and
    /// Android, [`io::ErrorKind::Unsupported`] when the size cannot be
    /// determined, or a host I/O error. The file is dropped on failure.
    pub fn with_block_size(file: File, block_size: BlockSize) -> io::Result<Self> {
        let writable = accepts_writes(&file)?;
        Self::measure(file, writable, Some(block_size))
    }

    /// Reports `physical` as the physical block size, for an image of a disk
    /// whose physical blocks are larger than its logical ones.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::InvalidInput`] if `physical` is not a multiple
    /// of the logical block size. The device is dropped on failure.
    pub fn with_physical_block_size(mut self, physical: BlockSize) -> io::Result<Self> {
        if physical.get() % self.block_size.get() != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the physical block size is not a multiple of the logical block size",
            ));
        }
        self.physical_block_size = physical;
        Ok(self)
    }

    /// Recovers the file.
    pub fn into_inner(self) -> File {
        self.file
    }

    /// Borrows the file.
    pub fn get_ref(&self) -> &File {
        &self.file
    }

    /// Mutably borrows the file. The device keeps the length and block size
    /// it measured: a length changed through the file is not seen until the
    /// file is wrapped again.
    pub fn get_mut(&mut self) -> &mut File {
        &mut self.file
    }

    fn measure(file: File, writable: bool, explicit: Option<BlockSize>) -> io::Result<Self> {
        let len = file_len(&file)?;
        let meta = file.metadata().ok();
        let detected = disk_block_size(&file, meta.as_ref());
        let grows = detected.is_none() && meta.as_ref().is_some_and(|meta| meta.is_file());
        let block_size = explicit
            .or(detected)
            .or(grows.then_some(BLOCK))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    "cannot determine the device's logical block size",
                )
            })?;
        let physical_block_size = disk_physical_block_size(&file, meta.as_ref())
            .filter(|physical| physical.get() % block_size.get() == 0)
            .unwrap_or(block_size);
        Ok(Self {
            file,
            len,
            block_size,
            physical_block_size,
            writable,
            grows,
        })
    }
}

/// Fills `buf` from byte `offset` of `file` with positional reads where the
/// platform has them, so a read takes one system call.
fn read_exact_at(file: &mut File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
    }
    #[cfg(windows)]
    {
        let mut done = 0;
        while done < buf.len() {
            match std::os::windows::fs::FileExt::seek_read(
                file,
                &mut buf[done..],
                offset + done as u64,
            ) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => done += n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        file.seek(SeekFrom::Start(offset))?;
        io::Read::read_exact(file, buf)
    }
}

/// Writes all of `buf` at byte `offset` of `file`, as [`read_exact_at`]
/// reads.
fn write_all_at(file: &mut File, buf: &[u8], offset: u64) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::FileExt::write_all_at(file, buf, offset)
    }
    #[cfg(windows)]
    {
        let mut done = 0;
        while done < buf.len() {
            match std::os::windows::fs::FileExt::seek_write(
                file,
                &buf[done..],
                offset + done as u64,
            ) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => done += n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        file.seek(SeekFrom::Start(offset))?;
        io::Write::write_all(file, buf)
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
const APPEND_MODE_ERROR: &str = "file must be opened without append mode for positional writes";

/// Whether `file` was opened for writing. On Unix this is the access mode
/// of its descriptor: POSIX lets a write of no bytes succeed without
/// checking access, as Miri's does. Elsewhere a write of no bytes, which
/// Windows refuses on a handle without write access, is the probe.
fn accepts_writes(file: &File) -> io::Result<bool> {
    #[cfg(unix)]
    {
        let flags = fcntl_getfl(file)?;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if flags.contains(OFlags::APPEND) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                APPEND_MODE_ERROR,
            ));
        }
        Ok(flags & OFlags::ACCMODE != OFlags::RDONLY)
    }
    #[cfg(not(unix))]
    {
        Ok(io::Write::write(&mut &*file, &[]).is_ok())
    }
}

/// A failed write or flush of `err`, kept as the device error. An OS
/// refusal to write, as on a read-only filesystem or write-protected media,
/// has kind [`ErrorKind::ReadOnly`].
pub(crate) fn write_error(err: io::Error, message: &'static str) -> Error<io::Error> {
    let refused = matches!(
        err.kind(),
        io::ErrorKind::ReadOnlyFilesystem | io::ErrorKind::PermissionDenied
    );
    let err = Error::device(err, message);
    if refused {
        err.with_kind(ErrorKind::ReadOnly)
    } else {
        err
    }
}

impl ErrorType for FileDevice {
    type Error = io::Error;
}

#[cfg_attr(not(any(feature = "sync", feature = "async")), allow(dead_code))]
impl FileDevice {
    fn blocks(&self) -> u64 {
        self.len / u64::from(self.block_size.get())
    }

    fn max_blocks(&self) -> u64 {
        if self.writable && self.grows {
            u64::MAX / u64::from(self.block_size.get())
        } else {
            self.blocks()
        }
    }

    fn read_file_blocks(
        &mut self,
        first: BlockIndex,
        buf: &mut [u8],
    ) -> Result<(), Error<io::Error>> {
        check_blocks(self.block_size, self.blocks(), first, buf.len())?;
        let offset = byte_offset(self.block_size, first)?;
        read_exact_at(&mut self.file, buf, offset).map_err(|err| {
            Error::device(err, "reading the file failed")
                .with_location(Location::Block(first.get()))
        })
    }

    fn write_file_blocks(&mut self, first: BlockIndex, buf: &[u8]) -> Result<(), Error<io::Error>> {
        if !self.writable {
            return Err(Error::new(
                ErrorKind::ReadOnly,
                "file is not open for writing",
            ));
        }
        check_blocks(self.block_size, self.max_blocks(), first, buf.len())?;
        if buf.is_empty() {
            return Ok(());
        }
        let offset = byte_offset(self.block_size, first)?;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            let location = Location::Block(first.get());
            let flags = fcntl_getfl(&self.file).map_err(|err| {
                Error::device(err.into(), "checking the file status flags failed")
                    .with_location(location)
            })?;
            if flags.contains(OFlags::APPEND) {
                return Err(
                    Error::new(ErrorKind::InvalidInput, APPEND_MODE_ERROR).with_location(location)
                );
            }
        }
        write_all_at(&mut self.file, buf, offset).map_err(|err| {
            write_error(err, "writing the file failed").with_location(Location::Block(first.get()))
        })?;
        self.len = self.len.max(offset + buf.len() as u64);
        Ok(())
    }

    fn flush_file(&mut self) -> Result<(), Error<io::Error>> {
        if !self.writable {
            return Ok(());
        }
        sync_file(&self.file).map_err(|err| write_error(err, "syncing the file failed"))
    }
}

#[cfg(feature = "sync")]
impl crate::sync::BlockDevice for FileDevice {
    fn block_size(&self) -> BlockSize {
        self.block_size
    }

    fn physical_block_size(&self) -> BlockSize {
        self.physical_block_size
    }

    fn block_count(&self) -> u64 {
        self.blocks()
    }

    fn max_block_count(&self) -> u64 {
        self.max_blocks()
    }

    fn writable(&self) -> bool {
        self.writable
    }

    fn read_blocks(&mut self, first: BlockIndex, buf: &mut [u8]) -> Result<(), Error<io::Error>> {
        self.read_file_blocks(first, buf)
    }

    fn write_blocks(&mut self, first: BlockIndex, buf: &[u8]) -> Result<(), Error<io::Error>> {
        self.write_file_blocks(first, buf)
    }

    /// Flushes to stable storage with `sync_data`, or on an Apple disk device
    /// with `fsync` and a cache flush request. A read-only device has nothing
    /// to write and succeeds without syncing.
    fn flush(&mut self) -> Result<(), Error<io::Error>> {
        self.flush_file()
    }
}

#[cfg(feature = "async")]
impl crate::async_::BlockDevice for FileDevice {
    type State = ();

    fn block_size(&self) -> BlockSize {
        self.block_size
    }

    fn physical_block_size(&self) -> BlockSize {
        self.physical_block_size
    }

    fn block_count(&self) -> u64 {
        self.blocks()
    }

    fn max_block_count(&self) -> u64 {
        self.max_blocks()
    }

    fn writable(&self) -> bool {
        self.writable
    }

    fn poll_read_blocks(
        &mut self,
        _: &mut (),
        _: &mut Context<'_>,
        first: BlockIndex,
        buf: &mut [u8],
    ) -> Poll<Result<(), Error<io::Error>>> {
        Poll::Ready(self.read_file_blocks(first, buf))
    }

    fn poll_write_blocks(
        &mut self,
        _: &mut (),
        _: &mut Context<'_>,
        first: BlockIndex,
        buf: &[u8],
    ) -> Poll<Result<(), Error<io::Error>>> {
        Poll::Ready(self.write_file_blocks(first, buf))
    }

    /// Flushes to stable storage with `sync_data`, or on an Apple disk device
    /// with `fsync` and a cache flush request. A read-only device has nothing
    /// to write and succeeds without syncing.
    fn poll_flush(
        &mut self,
        _: &mut (),
        _: &mut Context<'_>,
    ) -> Poll<Result<(), Error<io::Error>>> {
        Poll::Ready(self.flush_file())
    }

    fn cancel(&mut self, _: &mut ()) {}
}

/// The length in bytes of a host file or disk device.
///
/// A regular file reports its metadata length. A disk device is asked for
/// its size: `DKIOCGETBLOCKCOUNT` and `DKIOCGETBLOCKSIZE` on macOS,
/// `DIOCGMEDIASIZE` on FreeBSD, and `IOCTL_DISK_GET_LENGTH_INFO` on Windows
/// for `\\.\PhysicalDriveN` and volume paths. Anything else, including a
/// Linux block device, is measured by seeking to the end; the position is
/// restored afterwards.
///
/// # Errors
///
/// Returns seek errors or [`io::ErrorKind::Unsupported`] when a non-regular
/// file measures zero bytes. A failed seek may leave the position changed.
pub fn file_len(file: &File) -> io::Result<u64> {
    let meta = file.metadata().ok();
    let regular = meta
        .as_ref()
        .filter(|meta| meta.is_file())
        .map(Metadata::len);
    if let Some(len) = regular.filter(|&len| len > 0) {
        return Ok(len);
    }
    if let Some(len) = disk_len(file, meta.as_ref()) {
        return Ok(len);
    }
    if let Some(len) = regular {
        return Ok(len);
    }
    let mut file = file;
    let here = file.stream_position()?;
    let end = file.seek(SeekFrom::End(0))?;
    file.seek(SeekFrom::Start(here))?;
    if end == 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "cannot determine the size of a device that seeks to 0",
        ));
    }
    Ok(end)
}

#[cfg(unix)]
fn is_device(meta: Option<&Metadata>) -> bool {
    use std::os::unix::fs::FileTypeExt;
    meta.is_some_and(|meta| {
        let kind = meta.file_type();
        kind.is_block_device() || kind.is_char_device()
    })
}

#[cfg(not(target_vendor = "apple"))]
fn sync_file(file: &File) -> io::Result<()> {
    file.sync_data()
}

/// `sync_data` uses `F_FULLFSYNC`, which disk devices refuse with `ENOTTY`.
#[cfg(target_vendor = "apple")]
fn sync_file(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    const DKIOCSYNCHRONIZECACHE: libc::c_ulong = libc::_IO(b'd' as libc::c_ulong, 22);

    if !is_device(Some(&file.metadata()?)) {
        return file.sync_data();
    }
    rustix::fs::fsync(file)?;
    // SAFETY: The descriptor remains open, and the request takes no argument.
    if unsafe { libc::ioctl(file.as_raw_fd(), DKIOCSYNCHRONIZECACHE) } == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        // The disk has no write cache to flush.
        Some(libc::ENOTSUP | libc::EOPNOTSUPP) => Ok(()),
        _ => Err(err),
    }
}

#[cfg(target_vendor = "apple")]
fn disk_len(file: &File, meta: Option<&Metadata>) -> Option<u64> {
    use std::os::fd::AsRawFd;

    const DKIOCGETBLOCKCOUNT: libc::c_ulong = libc::_IOR::<u64>(b'd' as libc::c_ulong, 25);

    if !is_device(meta) {
        return None;
    }
    let size = query_block_size(file)?;
    let mut count: u64 = 0;
    // SAFETY: The descriptor remains open, and the request writes one u64.
    let ok = unsafe { libc::ioctl(file.as_raw_fd(), DKIOCGETBLOCKCOUNT, &raw mut count) == 0 };
    if ok {
        count.checked_mul(u64::from(size))
    } else {
        None
    }
}

#[cfg(target_os = "freebsd")]
fn disk_len(file: &File, meta: Option<&Metadata>) -> Option<u64> {
    use std::os::fd::AsRawFd;

    const DIOCGMEDIASIZE: libc::c_ulong = libc::_IOR::<libc::off_t>(b'd' as libc::c_ulong, 129);

    if !is_device(meta) {
        return None;
    }
    let mut len: libc::off_t = 0;
    // SAFETY: The descriptor remains open, and the request writes one off_t.
    let ok = unsafe { libc::ioctl(file.as_raw_fd(), DIOCGMEDIASIZE, &raw mut len) == 0 };
    if ok { u64::try_from(len).ok() } else { None }
}

#[cfg(windows)]
fn disk_len(file: &File, _meta: Option<&Metadata>) -> Option<u64> {
    use windows_sys::Win32::System::Ioctl::{GET_LENGTH_INFORMATION, IOCTL_DISK_GET_LENGTH_INFO};

    // SAFETY: This request takes no input and writes a GET_LENGTH_INFORMATION.
    let info: GET_LENGTH_INFORMATION = unsafe { disk_ioctl(file, IOCTL_DISK_GET_LENGTH_INFO) }?;
    u64::try_from(info.Length).ok()
}

#[cfg(not(any(target_vendor = "apple", target_os = "freebsd", windows)))]
fn disk_len(_file: &File, _meta: Option<&Metadata>) -> Option<u64> {
    None
}

#[cfg(windows)]
/// # Safety
///
/// The request must take no input and return one valid, initialized `T` on
/// success with a full-sized output buffer.
unsafe fn disk_ioctl<T>(file: &File, code: u32) -> Option<T> {
    use core::mem::MaybeUninit;
    use core::ptr::null;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{ERROR_IO_PENDING, FALSE, TRUE, WAIT_OBJECT_0};
    use windows_sys::Win32::System::IO::{DeviceIoControl, GetOverlappedResult, OVERLAPPED};
    use windows_sys::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};

    // SAFETY: Null attributes and name request a private, unnamed event.
    let event = unsafe { CreateEventW(null(), TRUE, FALSE, null()) };
    if event.is_null() {
        return None;
    }
    // SAFETY: CreateEventW returned a new handle that we own.
    let event = unsafe { OwnedHandle::from_raw_handle(event) };
    let mut overlapped = OVERLAPPED {
        // Suppress packets carrying this stack pointer to any completion port.
        hEvent: event.as_raw_handle().map_addr(|addr| addr | 1),
        ..OVERLAPPED::default()
    };
    let request = &raw mut overlapped;
    let mut output = MaybeUninit::<T>::uninit();
    let size = u32::try_from(core::mem::size_of::<T>()).ok()?;
    let mut returned = 0;
    let handle = file.as_raw_handle();
    // SAFETY: The file and buffers stay live through completion. The caller
    // guarantees that the request uses this output layout and takes no input.
    let ok = unsafe {
        DeviceIoControl(
            handle,
            code,
            null(),
            0,
            output.as_mut_ptr().cast(),
            size,
            &raw mut returned,
            request,
        )
    };
    if ok == 0 {
        if io::Error::last_os_error().raw_os_error() != Some(ERROR_IO_PENDING as i32) {
            return None;
        }
        // SAFETY: The event remains open and is signaled only when this I/O completes.
        if unsafe { WaitForSingleObject(event.as_raw_handle(), INFINITE) } != WAIT_OBJECT_0 {
            // Releasing the buffers without confirmed completion would be unsound.
            std::process::abort();
        }
        // SAFETY: The event confirmed completion of this request and its buffers are live.
        if unsafe { GetOverlappedResult(handle, request, &raw mut returned, FALSE) } == 0 {
            return None;
        }
    }
    if returned != size {
        return None;
    }
    // SAFETY: The request completed successfully and wrote the full output.
    Some(unsafe { output.assume_init() })
}

#[cfg(unix)]
fn disk_block_size(file: &File, meta: Option<&Metadata>) -> Option<BlockSize> {
    if !is_device(meta) {
        return None;
    }
    query_block_size(file).and_then(BlockSize::new)
}

#[cfg(target_os = "linux")]
fn query_block_size(file: &File) -> Option<u32> {
    rustix::fs::ioctl_blksszget(file).ok()
}

#[cfg(any(target_vendor = "apple", target_os = "freebsd"))]
fn query_block_size(file: &File) -> Option<u32> {
    use std::os::fd::AsRawFd;

    #[cfg(target_vendor = "apple")]
    const DKIOCGETBLOCKSIZE: libc::c_ulong = libc::_IOR::<u32>(b'd' as libc::c_ulong, 24);
    #[cfg(target_os = "freebsd")]
    const DIOCGSECTORSIZE: libc::c_ulong = libc::_IOR::<u32>(b'd' as libc::c_ulong, 128);
    #[cfg(target_vendor = "apple")]
    let request = DKIOCGETBLOCKSIZE;
    #[cfg(target_os = "freebsd")]
    let request = DIOCGSECTORSIZE;

    let mut size: u32 = 0;
    // SAFETY: The descriptor remains open, and the request writes one u32.
    let ok = unsafe { libc::ioctl(file.as_raw_fd(), request, &raw mut size) == 0 };
    ok.then_some(size)
}

#[cfg(all(
    unix,
    not(any(target_vendor = "apple", target_os = "freebsd", target_os = "linux"))
))]
fn query_block_size(_file: &File) -> Option<u32> {
    None
}

#[cfg(unix)]
fn disk_physical_block_size(file: &File, meta: Option<&Metadata>) -> Option<BlockSize> {
    if !is_device(meta) {
        return None;
    }
    query_physical_block_size(file).and_then(BlockSize::new)
}

#[cfg(target_os = "linux")]
fn query_physical_block_size(file: &File) -> Option<u32> {
    rustix::fs::ioctl_blkpbszget(file).ok()
}

#[cfg(target_vendor = "apple")]
fn query_physical_block_size(file: &File) -> Option<u32> {
    use std::os::fd::AsRawFd;

    const DKIOCGETPHYSICALBLOCKSIZE: libc::c_ulong = libc::_IOR::<u32>(b'd' as libc::c_ulong, 77);
    let mut size: u32 = 0;
    // SAFETY: The descriptor remains open, and the request writes one u32.
    let ok =
        unsafe { libc::ioctl(file.as_raw_fd(), DKIOCGETPHYSICALBLOCKSIZE, &raw mut size) == 0 };
    ok.then_some(size)
}

/// FreeBSD reports the physical block size as the stripe size, 0 when the
/// provider has none.
#[cfg(target_os = "freebsd")]
fn query_physical_block_size(file: &File) -> Option<u32> {
    use std::os::fd::AsRawFd;

    const DIOCGSTRIPESIZE: libc::c_ulong = libc::_IOR::<libc::off_t>(b'd' as libc::c_ulong, 139);
    let mut size: libc::off_t = 0;
    // SAFETY: The descriptor remains open, and the request writes one off_t.
    let ok = unsafe { libc::ioctl(file.as_raw_fd(), DIOCGSTRIPESIZE, &raw mut size) == 0 };
    if ok { u32::try_from(size).ok() } else { None }
}

#[cfg(all(
    unix,
    not(any(target_vendor = "apple", target_os = "freebsd", target_os = "linux"))
))]
fn query_physical_block_size(_file: &File) -> Option<u32> {
    None
}

#[cfg(not(unix))]
fn disk_physical_block_size(_file: &File, _meta: Option<&Metadata>) -> Option<BlockSize> {
    None
}

#[cfg(windows)]
fn disk_block_size(file: &File, _meta: Option<&Metadata>) -> Option<BlockSize> {
    use windows_sys::Win32::System::Ioctl::{DISK_GEOMETRY, IOCTL_DISK_GET_DRIVE_GEOMETRY};

    // SAFETY: This request takes no input and writes a DISK_GEOMETRY.
    let geometry: DISK_GEOMETRY = unsafe { disk_ioctl(file, IOCTL_DISK_GET_DRIVE_GEOMETRY) }?;
    BlockSize::new(geometry.BytesPerSector)
}

#[cfg(not(any(unix, windows)))]
fn disk_block_size(_file: &File, _meta: Option<&Metadata>) -> Option<BlockSize> {
    None
}
