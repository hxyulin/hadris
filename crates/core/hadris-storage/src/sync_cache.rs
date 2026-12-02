use super::BlockDevice;
use crate::block_poll::BlockDevice as PollDevice;
use crate::poll_cache;
use crate::{BlockIndex, BlockSize};
use core::task::{Context, Poll};
use hadris_io::{Error, ErrorType};

#[derive(Debug)]
pub(super) struct Immediate<D>(pub(super) D);

impl<D: ErrorType> ErrorType for Immediate<D> {
    type Error = D::Error;
}

impl<D: BlockDevice> PollDevice for Immediate<D> {
    type State = ();

    fn block_size(&self) -> BlockSize {
        self.0.block_size()
    }
    fn block_count(&self) -> u64 {
        self.0.block_count()
    }
    fn poll_read_blocks(
        &mut self,
        _: &mut (),
        _: &mut Context<'_>,
        first: BlockIndex,
        buf: &mut [u8],
    ) -> Poll<Result<(), Error<D::Error>>> {
        Poll::Ready(self.0.read_blocks(first, buf))
    }
    fn poll_write_blocks(
        &mut self,
        _: &mut (),
        _: &mut Context<'_>,
        first: BlockIndex,
        buf: &[u8],
    ) -> Poll<Result<(), Error<D::Error>>> {
        Poll::Ready(self.0.write_blocks(first, buf))
    }
    fn poll_flush(&mut self, _: &mut (), _: &mut Context<'_>) -> Poll<Result<(), Error<D::Error>>> {
        Poll::Ready(self.0.flush())
    }
    fn cancel(&mut self, _: &mut ()) {}
}

/// A write-back LRU cache of whole blocks.
///
/// Writes stay in memory until [`flush`](BlockDevice::flush), eviction or
/// [`finish`](Self::finish). Dropping the cache discards unflushed writes.
/// Flush writes each run of consecutive dirty blocks in one device call.
///
/// The first write goes straight to the device, so a device that refuses
/// writes says so on that call rather than at a later flush. Requests outside
/// the device bypass the cache and fail with the device's own error. Requests
/// of at least `capacity` blocks also go straight to the device, since caching
/// them would evict everything else; reads still see cached dirty blocks.
/// Before a write goes straight to the device, the dirty blocks it covers are
/// written back and every cached copy of them is dropped, so a failed write
/// leaves no stale block for a later flush. A failed write may already have
/// replaced some of the blocks it covers; earlier writes to the others survive.
#[derive(Debug)]
pub struct Cache<D>(poll_cache::Cache<Immediate<D>>);

impl<D: BlockDevice> Cache<D> {
    /// Caches up to `capacity` blocks of `inner`. A capacity of zero is treated as one.
    pub fn new(inner: D, capacity: usize) -> Self {
        let inner = Immediate(inner);
        Self(poll_cache::Cache::with_mode(inner, capacity, true))
    }
    /// Whether any cached block has unflushed writes.
    pub fn is_dirty(&self) -> bool {
        self.0.is_dirty()
    }
    /// Flushes every dirty block and returns the underlying device.
    ///
    /// # Errors
    ///
    /// Returns the cache and the flush error, preserving blocks that could
    /// not be written. Completed writes are not rolled back.
    #[allow(clippy::result_large_err)]
    pub fn finish(mut self) -> Result<D, (Self, Error<D::Error>)> {
        match self.flush() {
            Ok(()) => Ok(self.into_inner()),
            Err(error) => Err((self, error)),
        }
    }
    /// Returns the underlying device, discarding unflushed writes.
    pub fn into_inner(self) -> D {
        self.0.into_inner().0
    }
    /// Borrows the underlying device.
    pub fn get_ref(&self) -> &D {
        &self.0.get_ref().0
    }
    /// Drops clean cached blocks before mutably borrowing the device.
    /// Dirty blocks stay and overwrite the device at the next flush. The
    /// device must keep its block size.
    pub fn get_mut(&mut self) -> &mut D {
        &mut self.0.get_mut().0
    }
    /// Most blocks the cache holds.
    pub fn capacity(&self) -> usize {
        self.0.capacity()
    }
}

impl<D: ErrorType> ErrorType for Cache<D> {
    type Error = D::Error;
}

impl<D: BlockDevice> BlockDevice for Cache<D> {
    fn block_size(&self) -> BlockSize {
        self.0.block_size()
    }
    fn physical_block_size(&self) -> BlockSize {
        self.get_ref().physical_block_size()
    }
    fn block_count(&self) -> u64 {
        self.0.block_count()
    }
    fn max_block_count(&self) -> u64 {
        self.get_ref().max_block_count()
    }
    fn disk_offset(&self) -> u64 {
        self.get_ref().disk_offset()
    }
    fn writable(&self) -> bool {
        self.get_ref().writable()
    }
    fn read_blocks(&mut self, first: BlockIndex, buf: &mut [u8]) -> Result<(), Error<D::Error>> {
        self.0.read_blocks(first, buf).run_immediate()
    }
    fn write_blocks(&mut self, first: BlockIndex, buf: &[u8]) -> Result<(), Error<D::Error>> {
        self.0.write_blocks(first, buf).run_immediate()
    }
    fn flush(&mut self) -> Result<(), Error<D::Error>> {
        self.0.flush().run_immediate()
    }
}
