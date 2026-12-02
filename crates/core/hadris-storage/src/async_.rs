//! Unified asynchronous block storage.
//! Operation futures derive Send from their device and operation state.
use crate::device::DevicePointer;
use crate::{BlockIndex, BlockSize, MemBuffer, MemDevice, Partition};
use core::task::{Context, Poll};
use hadris_io::{Error, ErrorType};

pub use crate::block_poll::{BlockDevice, Operation, SendBlockDevice};
pub(crate) use crate::block_poll::{cancel_pending, track_poll};

impl<T> BlockDevice for T
where
    T: DevicePointer<Target: BlockDevice> + ErrorType<Error = <T::Target as ErrorType>::Error>,
{
    type State = <T::Target as BlockDevice>::State;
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
    fn poll_read_blocks(
        &mut self,
        state: &mut Self::State,
        cx: &mut Context<'_>,
        first: BlockIndex,
        buf: &mut [u8],
    ) -> Poll<Result<(), Error<Self::Error>>> {
        T::Target::poll_read_blocks(self, state, cx, first, buf)
    }
    fn poll_write_blocks(
        &mut self,
        state: &mut Self::State,
        cx: &mut Context<'_>,
        first: BlockIndex,
        buf: &[u8],
    ) -> Poll<Result<(), Error<Self::Error>>> {
        T::Target::poll_write_blocks(self, state, cx, first, buf)
    }
    fn poll_flush(
        &mut self,
        state: &mut Self::State,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), Error<Self::Error>>> {
        T::Target::poll_flush(self, state, cx)
    }
    fn cancel(&mut self, state: &mut Self::State) {
        T::Target::cancel(self, state);
    }
}

impl<B: MemBuffer> BlockDevice for MemDevice<B> {
    type State = ();
    fn block_size(&self) -> BlockSize {
        self.block_size
    }
    fn block_count(&self) -> u64 {
        self.block_count()
    }
    fn writable(&self) -> bool {
        self.buffer.writable()
    }
    fn poll_read_blocks(
        &mut self,
        _: &mut (),
        _: &mut Context<'_>,
        first: BlockIndex,
        buf: &mut [u8],
    ) -> Poll<Result<(), Error<Self::Error>>> {
        Poll::Ready(self.read_into(first, buf))
    }
    fn poll_write_blocks(
        &mut self,
        _: &mut (),
        _: &mut Context<'_>,
        first: BlockIndex,
        buf: &[u8],
    ) -> Poll<Result<(), Error<Self::Error>>> {
        Poll::Ready(self.write_from(first, buf))
    }
    fn cancel(&mut self, _: &mut ()) {}
}
#[cfg(feature = "alloc")]
impl BlockDevice for alloc::vec::Vec<u8> {
    type State = ();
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
    fn poll_read_blocks(
        &mut self,
        _: &mut (),
        _: &mut Context<'_>,
        first: BlockIndex,
        buf: &mut [u8],
    ) -> Poll<Result<(), Error<Self::Error>>> {
        Poll::Ready(crate::device::vec_read(self, first, buf))
    }
    fn poll_write_blocks(
        &mut self,
        _: &mut (),
        _: &mut Context<'_>,
        first: BlockIndex,
        buf: &[u8],
    ) -> Poll<Result<(), Error<Self::Error>>> {
        Poll::Ready(crate::device::vec_write(self, first, buf))
    }
    fn cancel(&mut self, _: &mut ()) {}
}
impl<D: BlockDevice> BlockDevice for Partition<D> {
    type State = D::State;
    fn block_size(&self) -> BlockSize {
        self.get_ref().block_size()
    }
    fn physical_block_size(&self) -> BlockSize {
        self.get_ref().physical_block_size()
    }
    fn block_count(&self) -> u64 {
        self.len() / u64::from(self.block_size().get())
    }
    fn disk_offset(&self) -> u64 {
        self.get_ref().disk_offset().saturating_add(self.offset())
    }
    fn writable(&self) -> bool {
        self.get_ref().writable()
    }
    fn poll_read_blocks(
        &mut self,
        state: &mut Self::State,
        cx: &mut Context<'_>,
        first: BlockIndex,
        buf: &mut [u8],
    ) -> Poll<Result<(), Error<Self::Error>>> {
        let limit = self.get_ref().block_count();
        let at = match self.locate(self.block_size(), limit, first, buf.len()) {
            Ok(at) => at,
            Err(e) => return Poll::Ready(Err(e)),
        };
        self.get_mut().poll_read_blocks(state, cx, at, buf)
    }
    fn poll_write_blocks(
        &mut self,
        state: &mut Self::State,
        cx: &mut Context<'_>,
        first: BlockIndex,
        buf: &[u8],
    ) -> Poll<Result<(), Error<Self::Error>>> {
        let limit = self.get_ref().max_block_count();
        let at = match self.locate(self.block_size(), limit, first, buf.len()) {
            Ok(at) => at,
            Err(e) => return Poll::Ready(Err(e)),
        };
        self.get_mut().poll_write_blocks(state, cx, at, buf)
    }
    fn poll_flush(
        &mut self,
        state: &mut Self::State,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), Error<Self::Error>>> {
        self.get_mut().poll_flush(state, cx)
    }
    fn cancel(&mut self, state: &mut Self::State) {
        self.get_mut().cancel(state);
    }
}
/// A read-only view of a device: it is not writable, reads go to the device,
/// and writes fail with [`hadris_io::ErrorKind::ReadOnly`] without reaching it. Flush
/// writes nothing.
impl<D: BlockDevice> BlockDevice for crate::ReadOnly<D> {
    type State = D::State;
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
    fn poll_read_blocks(
        &mut self,
        state: &mut Self::State,
        cx: &mut Context<'_>,
        first: BlockIndex,
        buf: &mut [u8],
    ) -> Poll<Result<(), Error<Self::Error>>> {
        self.0.poll_read_blocks(state, cx, first, buf)
    }
    fn cancel(&mut self, state: &mut Self::State) {
        self.0.cancel(state);
    }
}
use hadris_io::SeekFrom;

byte_view!(keep_async);

#[cfg(feature = "alloc")]
pub use crate::poll_cache::{Cache, CacheOperation};
#[cfg(feature = "alloc")]
pub use crate::read_ahead::{ReadAhead, ReadAheadOperation};

impl<D: BlockDevice> hadris_io::async_::Read for ByteView<D> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        let n = buf.len().min(self.remaining());
        self.read_at(self.position, &mut buf[..n]).await?;
        self.position += n as u64;
        Ok(n)
    }
}

impl<D: BlockDevice> hadris_io::async_::Write for ByteView<D> {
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

impl<D: BlockDevice> hadris_io::async_::Seek for ByteView<D> {
    async fn seek(&mut self, pos: SeekFrom) -> Result<u64, Self::Error> {
        self.seek_to(pos)
    }
}

#[path = "poll_stream.rs"]
mod stream;
#[cfg(feature = "sync")]
pub use stream::BlockingStream;
pub use stream::{Stream, StreamDevice, StreamState};
