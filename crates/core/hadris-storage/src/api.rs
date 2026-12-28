use super::{Read, Seek, Write};
use crate::device::{DevicePointer, byte_offset, check_blocks};
use crate::{BlockIndex, BlockSize, MemBuffer, MemDevice, Partition, ReadOnly, StreamDeviceError};
use core::convert::Infallible;
use hadris_io::{Error, ErrorKind, ErrorType, SeekFrom};

#[cfg(feature = "alloc")]
use {super::cache::Immediate, crate::block_poll::BlockDevice as PollDevice, crate::read_ahead};

mod sealed {
    pub trait Sealed {}
}

io_transform! {

/// A device addressed in whole logical blocks.
///
/// `&mut D` and, with `alloc`, `Box<D>` forward to the underlying device.
///
/// Buffers passed to [`read_blocks`](Self::read_blocks) and
/// [`write_blocks`](Self::write_blocks) must be a whole number of blocks.
/// Reads must lie within `block_count`, and writes within `max_block_count`.
/// Every method returns
/// [`Error<Self::Error>`](Error): a device failure is
/// [`Error::device`], and a request the device refuses itself, such as one
/// past its end, is an [`ErrorKind`] with a location. A read-only device
/// implements only `block_size`, `block_count` and `read_blocks`: it is
/// not [`writable`](Self::writable), and the default `write_blocks`
/// answers [`ErrorKind::ReadOnly`]. A device that accepts writes overrides
/// `writable`, `write_blocks` and, if writes need a durability barrier, `flush`.
///
/// Callers may pass buffers at any memory address and any whole-block length.
/// An implementation adapts hardware alignment, DMA-accessible memory and
/// transfer-size limits with suitable buffers and request splitting. Block
/// size describes logical addressing, not buffer-address alignment. A failed
/// write may have transferred some blocks; errors do not promise rollback.
/// Async implementations must finish or stop hardware access to borrowed
/// buffers before returning or when their future is dropped.
pub trait BlockDevice: ErrorType {
    /// Size of one block.
    fn block_size(&self) -> BlockSize;

    /// Size of one physical block: the unit the media writes without a
    /// read-modify-write, such as 4096 bytes on an Advanced Format disk with
    /// 512-byte logical blocks. A multiple of
    /// [`block_size`](Self::block_size), which it defaults to. Formatters
    /// align their layout to it.
    fn physical_block_size(&self) -> BlockSize {
        self.block_size()
    }

    /// Number of addressable blocks.
    fn block_count(&self) -> u64;

    /// Number of blocks the device can hold when written past its end.
    ///
    /// A device that grows on write, such as a `Vec<u8>` or a host image
    /// file, reports more than [`block_count`](Self::block_count), which it
    /// defaults to. A writer checks the size it plans against this before
    /// writing anything.
    fn max_block_count(&self) -> u64 {
        self.block_count()
    }

    /// Byte offset of block 0 within the disk this device is a window of.
    ///
    /// 0 unless the device is a window of another, such as a
    /// [`Partition`], which adds its offset.
    fn disk_offset(&self) -> u64 {
        0
    }

    /// Whether the device accepts writes at all.
    ///
    /// False unless overridden. A driver mounts a device that says false
    /// read-only. A device that says true may still refuse a later write
    /// with [`ErrorKind::ReadOnly`], for example when media are
    /// write-protected while mounted.
    fn writable(&self) -> bool {
        false
    }

    /// Reads whole blocks starting at `first`.
    ///
    /// # Errors
    ///
    /// Returns an error for a buffer that is not a whole number of blocks,
    /// a range past the readable end, or a device failure. The buffer may
    /// be partly modified on failure.
    async fn read_blocks(&mut self, first: BlockIndex, buf: &mut [u8]) -> Result<(), Error<Self::Error>>;

    /// Writes whole blocks starting at `first`.
    ///
    /// A device that refuses writes returns [`ErrorKind::ReadOnly`].
    /// An empty write still checks access and range and never grows the device.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::ReadOnly`] if writes are refused, or an error for
    /// an invalid buffer length, an out-of-range request, or a device failure.
    /// An error may follow a partial write.
    async fn write_blocks(
        &mut self,
        first: BlockIndex,
        buf: &[u8],
    ) -> Result<(), Error<Self::Error>> {
        let _ = (first, buf);
        Err(Error::new(ErrorKind::ReadOnly, "device is read-only"))
    }

    /// Makes earlier writes durable on the underlying storage.
    ///
    /// On volatile memory devices such as [`MemDevice`] and `Vec<u8>`, writes
    /// already reach the buffer. Flushing them does not persist data across power loss.
    /// A write-back device writes here, so it can report
    /// [`ErrorKind::ReadOnly`] too.
    ///
    /// # Errors
    ///
    /// Returns an error if pending writes or a durability barrier fail.
    /// A persistent device without a barrier should return [`ErrorKind::Unsupported`]
    /// unless its writes are already durable, or document that flushing is
    /// not durable, as [`StreamDevice`] does.
    /// The default implementation succeeds without accessing storage.
    async fn flush(&mut self) -> Result<(), Error<Self::Error>> {
        Ok(())
    }
}

impl<T> BlockDevice for T
where
    T: DevicePointer<Target: BlockDevice> + ErrorType<Error = <T::Target as ErrorType>::Error>,
{
    fn block_size(&self) -> BlockSize {
        T::Target::block_size(self)
    }

    fn physical_block_size(&self) -> BlockSize {
        T::Target::physical_block_size(self)
    }

    fn block_count(&self) -> u64 {
        T::Target::block_count(self)
    }

    fn max_block_count(&self) -> u64 {
        T::Target::max_block_count(self)
    }

    fn disk_offset(&self) -> u64 {
        T::Target::disk_offset(self)
    }

    fn writable(&self) -> bool {
        T::Target::writable(self)
    }

    async fn read_blocks(&mut self, first: BlockIndex, buf: &mut [u8]) -> Result<(), Error<Self::Error>> {
        T::Target::read_blocks(self, first, buf).await
    }

    async fn write_blocks(
        &mut self,
        first: BlockIndex,
        buf: &[u8],
    ) -> Result<(), Error<Self::Error>> {
        T::Target::write_blocks(self, first, buf).await
    }

    async fn flush(&mut self) -> Result<(), Error<Self::Error>> {
        T::Target::flush(self).await
    }
}

impl<B: MemBuffer> BlockDevice for MemDevice<B> {
    fn block_size(&self) -> BlockSize {
        self.block_size
    }

    fn block_count(&self) -> u64 {
        MemDevice::block_count(self)
    }

    fn writable(&self) -> bool {
        self.buffer.writable()
    }

    async fn read_blocks(&mut self, first: BlockIndex, buf: &mut [u8]) -> Result<(), Error<Infallible>> {
        self.read_into(first, buf)
    }

    async fn write_blocks(
        &mut self,
        first: BlockIndex,
        buf: &[u8],
    ) -> Result<(), Error<Infallible>> {
        self.write_from(first, buf)
    }
}

/// An in-memory image with 512-byte blocks that grows when written past
/// its end, filling any gap with zeros. Trailing bytes that do not fill a
/// block are not readable until a write covers them. A write fails with
/// [`ErrorKind::NoSpace`] when the vector cannot grow.
#[cfg(feature = "alloc")]
impl BlockDevice for alloc::vec::Vec<u8> {
    fn block_size(&self) -> BlockSize {
        crate::device::BLOCK_512
    }

    fn block_count(&self) -> u64 {
        self.len() as u64 / u64::from(crate::device::BLOCK_512.get())
    }

    fn max_block_count(&self) -> u64 {
        crate::device::VEC_MAX_BLOCKS
    }

    fn writable(&self) -> bool {
        true
    }

    async fn read_blocks(&mut self, first: BlockIndex, buf: &mut [u8]) -> Result<(), Error<Infallible>> {
        crate::device::vec_read(self, first, buf)
    }

    async fn write_blocks(
        &mut self,
        first: BlockIndex,
        buf: &[u8],
    ) -> Result<(), Error<Infallible>> {
        crate::device::vec_write(self, first, buf)
    }
}

impl<T: Read> Read for ReadOnly<T> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        self.0.read(buf).await
    }
}

impl<T: Seek> Seek for ReadOnly<T> {
    async fn seek(&mut self, pos: SeekFrom) -> Result<u64, Self::Error> {
        self.0.seek(pos).await
    }
}

/// The write half of a [`StreamDevice`] stream.
///
/// This sealed trait accepts plain [`Write`] streams, [`SyncOnFlush`] for
/// durable writes and [`ReadOnly`] for streams that refuse writes.
pub trait StreamWrite: ErrorType + sealed::Sealed {
    /// Whether the stream accepts writes: false for [`ReadOnly`].
    fn stream_writable(&self) -> bool;

    /// Writes all of `buf`.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::ReadOnly`] for a read-only stream. Other streams
    /// propagate write failures, including a zero write before completion.
    async fn stream_write_all(&mut self, buf: &[u8]) -> Result<(), Error<Self::Error>>;

    /// Flushes earlier writes to the stream. Only [`SyncOnFlush`] also makes
    /// them durable. Read-only streams have nothing to flush.
    ///
    /// # Errors
    ///
    /// Returns an error if the stream fails to flush, or if the callback of a
    /// [`SyncOnFlush`] fails.
    async fn stream_flush(&mut self) -> Result<(), Error<Self::Error>>;
}

impl<T: Write + ?Sized> sealed::Sealed for T {}
impl<T: ErrorType> sealed::Sealed for ReadOnly<T> {}

impl<T: Write + ?Sized> StreamWrite for T {
    fn stream_writable(&self) -> bool {
        true
    }

    async fn stream_write_all(&mut self, buf: &[u8]) -> Result<(), Error<Self::Error>> {
        Ok(self.write_all(buf).await?)
    }

    async fn stream_flush(&mut self) -> Result<(), Error<Self::Error>> {
        flush_output(self).await
    }
}

async fn flush_output<T: Write + ?Sized>(stream: &mut T) -> Result<(), Error<T::Error>> {
    stream.flush().await.map_err(|err| Error::device(err, "flushing the stream failed"))
}

/// A writable stream with an explicit durability barrier for [`StreamDevice`].
///
/// Also works inside `async_::BlockingStream`.
#[derive(Debug)]
pub struct SyncOnFlush<T, F> {
    inner: T,
    sync: F,
}

impl<T: Write, F: FnMut(&mut T) -> Result<(), T::Error>> SyncOnFlush<T, F> {
    /// After [`Write::flush`] succeeds, call `sync` to make all prior writes durable.
    /// The callback must return an error if it cannot guarantee durability.
    pub fn new(inner: T, sync: F) -> Self {
        Self { inner, sync }
    }

    /// Recovers the stream without flushing it.
    pub fn into_inner(self) -> T {
        self.inner
    }
}

impl<T: ErrorType, F> ErrorType for SyncOnFlush<T, F> {
    type Error = T::Error;
}

impl<T: Read, F> Read for SyncOnFlush<T, F> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        self.inner.read(buf).await
    }
}

impl<T: Seek, F> Seek for SyncOnFlush<T, F> {
    async fn seek(&mut self, pos: SeekFrom) -> Result<u64, Self::Error> {
        self.inner.seek(pos).await
    }
}

impl<T, F> sealed::Sealed for SyncOnFlush<T, F> {}

impl<T: Write, F: FnMut(&mut T) -> Result<(), T::Error>> StreamWrite for SyncOnFlush<T, F> {
    fn stream_writable(&self) -> bool {
        true
    }

    async fn stream_write_all(&mut self, buf: &[u8]) -> Result<(), Error<Self::Error>> {
        self.inner.stream_write_all(buf).await
    }

    async fn stream_flush(&mut self) -> Result<(), Error<Self::Error>> {
        flush_output(&mut self.inner).await?;
        (self.sync)(&mut self.inner).map_err(|err| Error::device(err, "syncing the stream failed"))
    }
}

impl<T: ErrorType> StreamWrite for ReadOnly<T> {
    fn stream_writable(&self) -> bool {
        false
    }

    async fn stream_write_all(&mut self, _buf: &[u8]) -> Result<(), Error<Self::Error>> {
        Err(Error::new(ErrorKind::ReadOnly, "stream is read-only"))
    }

    async fn stream_flush(&mut self) -> Result<(), Error<Self::Error>> {
        Ok(())
    }
}

/// A block device over a seekable byte stream.
///
/// Any block size works, so a FAT image with 512-byte sectors and an ISO with
/// 2048-byte sectors can both open over the same file. Wrap the stream in
/// [`ReadOnly`] when it does not implement [`Write`]. A device made with
/// [`new_growable`](Self::new_growable) grows when written past its end.
///
/// For plain writable streams, [`BlockDevice::flush`] only calls
/// [`Write::flush`], which does not make data durable: it does not sync a
/// file. Wrap the stream in [`SyncOnFlush`] to supply a durability barrier.
#[derive(Debug)]
pub struct StreamDevice<T> {
    inner: T,
    block_size: BlockSize,
    block_count: u64,
    grows: bool,
}

impl<T: Seek> StreamDevice<T> {
    /// Wraps `inner`, measuring its length by seeking to the end.
    ///
    /// Trailing bytes that do not fill a block are not addressable.
    ///
    /// # Errors
    ///
    /// Returns the seek error and the stream if its length cannot be measured.
    /// The stream's position may have changed before failure.
    pub async fn new(mut inner: T, block_size: BlockSize) -> Result<Self, StreamDeviceError<T, T::Error>> {
        let len = match inner.seek(SeekFrom::End(0)).await {
            Ok(len) => len,
            Err(error) => return Err(StreamDeviceError::new(
                Error::device(error, "measuring the stream failed"), inner,
            )),
        };
        let block_count = len / u64::from(block_size.get());
        Ok(Self::with_block_count(inner, block_size, block_count))
    }

    /// Wraps a stream that can be extended past its end, measuring it as
    /// [`new`](Self::new) does. When the stream accepts writes,
    /// `max_block_count` is unbounded and a write past the end grows the
    /// device.
    ///
    /// # Errors
    ///
    /// Returns the seek error and the stream as [`new`](Self::new) does.
    pub async fn new_growable(inner: T, block_size: BlockSize) -> Result<Self, StreamDeviceError<T, T::Error>> {
        let mut device = Self::new(inner, block_size).await?;
        device.grows = true;
        Ok(device)
    }

    async fn seek_block(&mut self, first: BlockIndex) -> Result<(), Error<T::Error>> {
        let offset = byte_offset(self.block_size, first)?;
        let actual = self.inner.seek(SeekFrom::Start(offset)).await
            .map_err(|err| Error::device(err, "seeking the stream failed"))?;
        crate::device::check_stream_position(offset, actual)
    }
}

impl<T> StreamDevice<T> {
    /// Wraps `inner` with a known block count.
    pub fn with_block_count(inner: T, block_size: BlockSize, block_count: u64) -> Self {
        Self { inner, block_size, block_count, grows: false }
    }

    /// Recovers the stream.
    pub fn into_inner(self) -> T {
        self.inner
    }

    /// Borrows the stream.
    pub fn get_ref(&self) -> &T {
        &self.inner
    }

    /// Mutably borrows the stream.
    /// Reconstruct the device if the stream's length changes.
    pub fn get_mut(&mut self) -> &mut T {
        &mut self.inner
    }
}

impl<T: ErrorType> ErrorType for StreamDevice<T> {
    type Error = T::Error;
}

impl<T: Read + Seek + StreamWrite> BlockDevice for StreamDevice<T> {
    fn block_size(&self) -> BlockSize {
        self.block_size
    }

    fn block_count(&self) -> u64 {
        self.block_count
    }

    fn max_block_count(&self) -> u64 {
        if self.grows && self.inner.stream_writable() {
            u64::MAX / u64::from(self.block_size.get())
        } else {
            self.block_count
        }
    }

    fn writable(&self) -> bool {
        self.inner.stream_writable()
    }

    async fn read_blocks(&mut self, first: BlockIndex, buf: &mut [u8]) -> Result<(), Error<Self::Error>> {
        check_blocks(self.block_size, self.block_count, first, buf.len())?;
        self.seek_block(first).await?;
        self.inner
            .read_exact(buf)
            .await
            .map_err(|err| Error::from(err).with_location(hadris_io::Location::Block(first.get())))
    }

    async fn write_blocks(
        &mut self,
        first: BlockIndex,
        buf: &[u8],
    ) -> Result<(), Error<Self::Error>> {
        let count = check_blocks(self.block_size, self.max_block_count(), first, buf.len())?;
        if !self.writable() {
            return Err(Error::new(ErrorKind::ReadOnly, "stream is read-only"));
        }
        if count == 0 {
            return Ok(());
        }
        self.seek_block(first).await?;
        self.inner.stream_write_all(buf).await?;
        self.block_count = self.block_count.max(first.get() + count);
        Ok(())
    }

    async fn flush(&mut self) -> Result<(), Error<Self::Error>> {
        self.inner.stream_flush().await
    }
}

impl<D: BlockDevice> BlockDevice for Partition<D> {
    fn block_size(&self) -> BlockSize {
        self.inner.block_size()
    }

    fn physical_block_size(&self) -> BlockSize {
        self.inner.physical_block_size()
    }

    fn block_count(&self) -> u64 {
        self.len() / u64::from(self.inner.block_size().get())
    }

    fn disk_offset(&self) -> u64 {
        self.inner.disk_offset().saturating_add(self.offset())
    }

    fn writable(&self) -> bool {
        self.inner.writable()
    }

    async fn read_blocks(&mut self, first: BlockIndex, buf: &mut [u8]) -> Result<(), Error<Self::Error>> {
        let at = self.locate(self.inner.block_size(), self.inner.block_count(), first, buf.len())?;
        self.inner.read_blocks(at, buf).await
    }

    async fn write_blocks(
        &mut self,
        first: BlockIndex,
        buf: &[u8],
    ) -> Result<(), Error<Self::Error>> {
        let at = self.locate(self.inner.block_size(), self.inner.max_block_count(), first, buf.len())?;
        self.inner.write_blocks(at, buf).await
    }

    async fn flush(&mut self) -> Result<(), Error<Self::Error>> {
        self.inner.flush().await
    }
}

/// A read-only view of a device: it is not writable, reads go to the device,
/// and writes fail with [`ErrorKind::ReadOnly`] without reaching it. Flush
/// writes nothing.
impl<D: BlockDevice> BlockDevice for ReadOnly<D> {
    fn block_size(&self) -> BlockSize {
        self.0.block_size()
    }

    fn physical_block_size(&self) -> BlockSize {
        self.0.physical_block_size()
    }

    fn block_count(&self) -> u64 {
        self.0.block_count()
    }

    fn disk_offset(&self) -> u64 {
        self.0.disk_offset()
    }

    async fn read_blocks(&mut self, first: BlockIndex, buf: &mut [u8]) -> Result<(), Error<Self::Error>> {
        self.0.read_blocks(first, buf).await
    }
}

/// A bounded, write-through read-ahead adapter with two reusable windows.
///
/// Adjacent read misses fetch nearby blocks in one device call. Other misses
/// fetch only the requested blocks. Two windows let metadata and data reads
/// alternate without immediately evicting each other.
/// Requests larger than a window bypass it. Speculative reads stop at the device
/// boundary; if they fail, the original request is retried without read-ahead.
/// Writes invalidate the windows they overlap before reaching the device,
/// including failed or cancelled writes; a window elsewhere stays valid.
/// This adapter never buffers writes.
///
/// Memory is allocated lazily, up to `capacity` blocks in total. Zero disables
/// buffering. External changes to the device require [`clear`](Self::clear).
#[cfg(feature = "alloc")]
#[derive(Debug)]
pub struct ReadAhead<D>(read_ahead::ReadAhead<Immediate<D>>);

#[cfg(feature = "alloc")]
impl<D: BlockDevice> ReadAhead<D> {
    /// Wraps `inner`, limiting the two windows together to `capacity` blocks.
    ///
    /// Capacity is clamped to the device size and addressable allocation size.
    pub fn new(inner: D, capacity: usize) -> Self {
        Self(read_ahead::ReadAhead::with_mode(Immediate(inner), capacity, true))
    }

    /// Maximum number of blocks held across both windows.
    pub fn capacity(&self) -> usize {
        self.0.capacity()
    }

    /// Discards cached contents, retaining allocated buffers for reuse.
    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// Borrows the underlying device.
    pub fn get_ref(&self) -> &D {
        &self.0.get_ref().0
    }

    /// Discards cached contents before mutably borrowing the device.
    pub fn get_mut(&mut self) -> &mut D {
        &mut self.0.get_mut().0
    }

    /// Returns the underlying device. No flush is needed for this adapter.
    pub fn into_inner(self) -> D {
        self.0.into_inner().0
    }
}

#[cfg(feature = "alloc")]
impl<D: ErrorType> ErrorType for ReadAhead<D> {
    type Error = D::Error;
}

#[cfg(feature = "alloc")]
impl<D: BlockDevice> BlockDevice for ReadAhead<D> {
    fn block_size(&self) -> BlockSize { self.get_ref().block_size() }
    fn physical_block_size(&self) -> BlockSize { self.get_ref().physical_block_size() }
    fn block_count(&self) -> u64 { self.get_ref().block_count() }
    fn max_block_count(&self) -> u64 { self.get_ref().max_block_count() }
    fn disk_offset(&self) -> u64 { self.get_ref().disk_offset() }
    fn writable(&self) -> bool { self.get_ref().writable() }

    async fn read_blocks(&mut self, first: BlockIndex, buf: &mut [u8]) -> Result<(), Error<Self::Error>> {
        self.0.read_blocks(first, buf).run_immediate()
    }

    async fn write_blocks(&mut self, first: BlockIndex, buf: &[u8]) -> Result<(), Error<Self::Error>> {
        self.0.write_blocks(first, buf).run_immediate()
    }

    async fn flush(&mut self) -> Result<(), Error<Self::Error>> {
        self.0.flush().run_immediate()
    }
}

byte_view!(io_transform, #[doc = "Also usable as a [`Read`] + [`Write`] + [`Seek`] stream."]);

impl<D: BlockDevice> Read for ByteView<D> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        let n = buf.len().min(self.remaining());
        self.read_at(self.position, &mut buf[..n]).await?;
        self.position += n as u64;
        Ok(n)
    }
}

impl<D: BlockDevice> Write for ByteView<D> {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        let n = buf.len().min(self.remaining());
        self.write_at(self.position, &buf[..n]).await?;
        self.position += n as u64;
        Ok(n)
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        self.inner.flush().await
    }
}

impl<D: BlockDevice> Seek for ByteView<D> {
    async fn seek(&mut self, pos: SeekFrom) -> Result<u64, Self::Error> {
        self.seek_to(pos)
    }
}

}
