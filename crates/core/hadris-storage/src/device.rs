use hadris_io::{Error, ErrorKind, Location};

use crate::{BlockIndex, BlockSize};

#[cfg(any(feature = "sync", feature = "async"))]
pub(crate) trait DevicePointer: core::ops::DerefMut {}
#[cfg(any(feature = "sync", feature = "async"))]
impl<T: ?Sized> DevicePointer for &mut T {}
#[cfg(all(feature = "alloc", any(feature = "sync", feature = "async")))]
impl<T: ?Sized> DevicePointer for alloc::boxed::Box<T> {}

/// Byte storage backing a [`MemDevice`].
///
/// Implemented for `&[u8]` (read-only), `&mut [u8]`, `[u8; N]` and, with
/// `alloc`, `Vec<u8>` and `Box<[u8]>`.
pub trait MemBuffer {
    /// Borrow the bytes.
    fn bytes(&self) -> &[u8];

    /// Mutably borrow the bytes, or `None` when the buffer is read-only.
    fn bytes_mut(&mut self) -> Option<&mut [u8]>;

    /// Whether [`bytes_mut`](Self::bytes_mut) returns the bytes. True
    /// unless overridden.
    fn writable(&self) -> bool {
        true
    }
}

impl MemBuffer for &[u8] {
    fn bytes(&self) -> &[u8] {
        self
    }

    fn bytes_mut(&mut self) -> Option<&mut [u8]> {
        None
    }

    fn writable(&self) -> bool {
        false
    }
}

impl MemBuffer for &mut [u8] {
    fn bytes(&self) -> &[u8] {
        self
    }

    fn bytes_mut(&mut self) -> Option<&mut [u8]> {
        Some(self)
    }
}

impl<const N: usize> MemBuffer for [u8; N] {
    fn bytes(&self) -> &[u8] {
        self
    }

    fn bytes_mut(&mut self) -> Option<&mut [u8]> {
        Some(self)
    }
}

#[cfg(feature = "alloc")]
impl MemBuffer for alloc::vec::Vec<u8> {
    fn bytes(&self) -> &[u8] {
        self
    }

    fn bytes_mut(&mut self) -> Option<&mut [u8]> {
        Some(self)
    }
}

#[cfg(feature = "alloc")]
impl MemBuffer for alloc::boxed::Box<[u8]> {
    fn bytes(&self) -> &[u8] {
        self
    }

    fn bytes_mut(&mut self) -> Option<&mut [u8]> {
        Some(self)
    }
}

/// A block device over memory.
///
/// Writes go directly to volatile memory. Flushing is a no-op.
/// The block count is the buffer length divided by the block size. Trailing
/// bytes that do not fill a block are not addressable.
#[derive(Debug, Clone)]
pub struct MemDevice<B> {
    pub(crate) buffer: B,
    pub(crate) block_size: BlockSize,
}

impl<B: MemBuffer> MemDevice<B> {
    /// Wrap `buffer` as a device with `block_size` blocks.
    pub fn new(buffer: B, block_size: BlockSize) -> Self {
        Self { buffer, block_size }
    }

    /// Recover the buffer.
    pub fn into_inner(self) -> B {
        self.buffer
    }

    /// Borrow the buffer.
    pub fn get_ref(&self) -> &B {
        &self.buffer
    }

    /// Mutably borrow the buffer.
    pub fn get_mut(&mut self) -> &mut B {
        &mut self.buffer
    }

    #[cfg_attr(not(any(feature = "sync", feature = "async")), allow(dead_code))]
    pub(crate) fn block_count(&self) -> u64 {
        self.buffer.bytes().len() as u64 / u64::from(self.block_size.get())
    }

    #[cfg_attr(not(any(feature = "sync", feature = "async")), allow(dead_code))]
    pub(crate) fn range<E>(
        &self,
        first: BlockIndex,
        len: usize,
    ) -> Result<core::ops::Range<usize>, Error<E>> {
        check_blocks(self.block_size, self.block_count(), first, len)?;
        let start = (first.get() * u64::from(self.block_size.get())) as usize;
        Ok(start..start + len)
    }

    #[cfg_attr(not(any(feature = "sync", feature = "async")), allow(dead_code))]
    pub(crate) fn read_into<E>(&self, first: BlockIndex, buf: &mut [u8]) -> Result<(), Error<E>> {
        let range = self.range(first, buf.len())?;
        buf.copy_from_slice(&self.buffer.bytes()[range]);
        Ok(())
    }

    #[cfg_attr(not(any(feature = "sync", feature = "async")), allow(dead_code))]
    pub(crate) fn write_from<E>(&mut self, first: BlockIndex, buf: &[u8]) -> Result<(), Error<E>> {
        let range = self.range(first, buf.len())?;
        let bytes = self.buffer.bytes_mut().ok_or(Error::new(
            ErrorKind::ReadOnly,
            "memory buffer is read-only",
        ))?;
        bytes[range].copy_from_slice(buf);
        Ok(())
    }
}

/// A byte window of another device, such as an MBR or GPT partition or the
/// partition of a hybrid ISO.
///
/// Block 0 of the partition is the device block at byte `offset`. `D` can
/// be owned or `&mut`. The offset and length must be multiples of the
/// device block size; a request to a partition that is not, or one past
/// the partition's end or the device's (its `block_count` for reads and
/// `max_block_count` for writes), fails with [`ErrorKind::InvalidInput`]
/// and never reaches the device. `disk_offset` adds `offset` to the device's own, and
/// the partition is writable when the device is.
#[derive(Debug, Clone)]
pub struct Partition<D> {
    pub(crate) inner: D,
    offset: u64,
    len: u64,
}

impl<D> Partition<D> {
    /// The `len` bytes of `inner` from byte `offset`.
    pub const fn new(inner: D, offset: u64, len: u64) -> Self {
        Self { inner, offset, len }
    }

    /// Byte offset of the partition on the device.
    pub const fn offset(&self) -> u64 {
        self.offset
    }

    /// Length of the partition in bytes.
    pub const fn len(&self) -> u64 {
        self.len
    }

    /// Whether the partition is empty.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Recovers the device.
    pub fn into_inner(self) -> D {
        self.inner
    }

    /// Borrows the device.
    pub const fn get_ref(&self) -> &D {
        &self.inner
    }

    /// Mutably borrows the device.
    pub fn get_mut(&mut self) -> &mut D {
        &mut self.inner
    }

    /// The device block that holds block `first` of the partition, once the
    /// `len` bytes from there are known to lie within both the partition and
    /// the first `limit` blocks of the device.
    #[cfg_attr(not(any(feature = "sync", feature = "async")), allow(dead_code))]
    pub(crate) fn locate<E>(
        &self,
        block_size: BlockSize,
        limit: u64,
        first: BlockIndex,
        len: usize,
    ) -> Result<BlockIndex, Error<E>> {
        let size = u64::from(block_size.get());
        if self.offset % size != 0 || self.len % size != 0 {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "partition is not aligned to the device blocks",
            ));
        }
        check_blocks(block_size, self.len / size, first, len)?;
        let at = (self.offset / size)
            .checked_add(first.get())
            .map(BlockIndex::new)
            .ok_or_else(|| out_of_range(first))?;
        check_blocks(block_size, limit, at, len)?;
        Ok(at)
    }
}

impl<D: hadris_io::ErrorType> hadris_io::ErrorType for Partition<D> {
    type Error = D::Error;
}

/// A read-only view of a stream or block device.
///
/// A `StreamDevice` over `ReadOnly<T>` needs only `T: Read + Seek` and answers
/// writes with [`ErrorKind::ReadOnly`]. Over a block device, in every mode,
/// `ReadOnly<D>` is a block device that is not writable: reads go to `D`, and
/// writes fail with [`ErrorKind::ReadOnly`] without reaching it, so a driver
/// mounts it read-only.
#[derive(Debug, Clone, Default)]
pub struct ReadOnly<T>(pub(crate) T);

impl<T> ReadOnly<T> {
    /// Wrap a stream or device.
    pub const fn new(inner: T) -> Self {
        Self(inner)
    }

    /// Recover the stream or device.
    pub fn into_inner(self) -> T {
        self.0
    }

    /// Borrow the stream or device.
    pub const fn get_ref(&self) -> &T {
        &self.0
    }

    /// Mutably borrow the stream or device.
    pub fn get_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

#[cfg(feature = "alloc")]
#[cfg_attr(not(any(feature = "sync", feature = "async")), allow(dead_code))]
pub(crate) const BLOCK_512: BlockSize = match BlockSize::new(512) {
    Some(size) => size,
    None => panic!(),
};

#[cfg_attr(not(any(feature = "sync", feature = "async")), allow(dead_code))]
pub(crate) fn check_blocks<E>(
    block_size: BlockSize,
    block_count: u64,
    first: BlockIndex,
    len: usize,
) -> Result<u64, Error<E>> {
    let size = u64::from(block_size.get());
    if len as u64 % size != 0 {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "buffer is not a whole number of blocks",
        ));
    }
    let count = len as u64 / size;
    match first.get().checked_add(count) {
        Some(end) if end <= block_count => Ok(count),
        _ => Err(out_of_range(first)),
    }
}

pub(crate) fn out_of_range<E>(first: BlockIndex) -> Error<E> {
    Error::new(
        ErrorKind::InvalidInput,
        "block request past the end of the device",
    )
    .with_location(Location::Block(first.get()))
}

#[cfg_attr(not(any(feature = "sync", feature = "async")), allow(dead_code))]
pub(crate) fn byte_offset<E>(block_size: BlockSize, first: BlockIndex) -> Result<u64, Error<E>> {
    first
        .get()
        .checked_mul(u64::from(block_size.get()))
        .ok_or_else(|| out_of_range(first))
}

#[cfg(any(feature = "sync", feature = "async"))]
pub(crate) fn check_stream_position<E>(offset: u64, actual: u64) -> Result<(), Error<E>> {
    if actual != offset {
        return Err(Error::new(
            ErrorKind::Io,
            "stream seek returned a different position",
        ));
    }
    Ok(())
}

#[cfg(any(feature = "sync", feature = "async"))]
pub(crate) fn unsupported_stream_flush<E>() -> Error<E> {
    Error::new(ErrorKind::Unsupported, "stream has no durability barrier")
}

#[cfg_attr(not(any(feature = "sync", feature = "async")), allow(dead_code))]
pub(crate) fn past_end<E>(offset: u64) -> Error<E> {
    Error::new(
        ErrorKind::InvalidInput,
        "byte range past the end of the device",
    )
    .with_location(Location::Byte(offset))
}

#[cfg_attr(not(any(feature = "sync", feature = "async")), allow(dead_code))]
pub(crate) fn block_too_large<E>() -> Error<E> {
    Error::new(
        ErrorKind::Unsupported,
        "block size exceeds the adapter buffer",
    )
}

#[cfg(feature = "alloc")]
#[cfg_attr(not(any(feature = "sync", feature = "async")), allow(dead_code))]
pub(crate) fn vec_read<E>(image: &[u8], first: BlockIndex, buf: &mut [u8]) -> Result<(), Error<E>> {
    check_blocks(BLOCK_512, image.len() as u64 / 512, first, buf.len())?;
    let start = byte_offset(BLOCK_512, first)? as usize;
    buf.copy_from_slice(&image[start..start + buf.len()]);
    Ok(())
}

#[cfg(feature = "alloc")]
#[cfg_attr(not(any(feature = "sync", feature = "async")), allow(dead_code))]
pub(crate) fn vec_write<E>(
    image: &mut alloc::vec::Vec<u8>,
    first: BlockIndex,
    buf: &[u8],
) -> Result<(), Error<E>> {
    check_blocks(BLOCK_512, VEC_MAX_BLOCKS, first, buf.len())?;
    if buf.is_empty() {
        return Ok(());
    }
    let start = byte_offset(BLOCK_512, first)? as usize;
    let end = start + buf.len();
    if end > image.len() {
        image
            .try_reserve(end - image.len())
            .map_err(|_| Error::new(ErrorKind::NoSpace, "cannot grow the image"))?;
        image.resize(end, 0);
    }
    image[start..end].copy_from_slice(buf);
    Ok(())
}

#[cfg(feature = "alloc")]
#[cfg_attr(not(any(feature = "sync", feature = "async")), allow(dead_code))]
pub(crate) const VEC_MAX_BLOCKS: u64 = isize::MAX as u64 / 512;

impl<B> hadris_io::ErrorType for MemDevice<B> {
    type Error = core::convert::Infallible;
}

impl<T: hadris_io::ErrorType> hadris_io::ErrorType for ReadOnly<T> {
    type Error = T::Error;
}
