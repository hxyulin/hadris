use crate::async_::{BlockDevice, track_poll};
use crate::{BlockIndex, BlockSize, StreamDeviceError};
use core::task::{Context, Poll, ready};
use hadris_io::{Error, ErrorKind, ErrorType, SeekFrom};

/// Seekable byte stream with operation-owned state.
///
/// Hooks must release borrowed buffers before returning, including Pending.
/// State must not retain pointers to its own movable fields. Hardware that
/// continues accessing memory between polls needs owned stable buffers.
///
/// This trait only backs [`StreamDevice`]. The byte-stream contract of the
/// format crates, which cpio and lazy tree content read through, is
/// [`hadris_io::async_::Read`], [`Write`](hadris_io::async_::Write) and
/// [`Seek`](hadris_io::async_::Seek). Those
/// traits use `async fn` and return the bare `Self::Error`; this one has
/// poll hooks that return [`Error`], a per-operation
/// [`State`](Self::State) and [`cancel`](Self::cancel), the shape of
/// [`BlockDevice`], so a `StreamDevice` operation can be resumed and
/// cancelled. [`ByteView`](crate::async_::ByteView) turns a block device
/// into the `hadris_io` traits; nothing turns those traits into a
/// `Stream`, since an `async fn` future that borrows its buffer cannot be
/// kept between polls. A source that serves both a cpio reader and a
/// `StreamDevice` implements both contracts.
pub trait Stream: ErrorType {
    /// State created separately for each operation.
    type State: Default + Unpin;
    /// Whether writes are accepted. Writable streams must override this and
    /// [`poll_write`](Self::poll_write).
    fn writable(&self) -> bool {
        false
    }
    /// Whether writing past the current end can grow the stream.
    fn grows(&self) -> bool {
        false
    }
    /// Advances a read. A completed hook returns its byte count.
    fn poll_read(
        &mut self,
        state: &mut Self::State,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<Result<usize, Error<Self::Error>>>;
    /// Advances positioning to `pos`.
    fn poll_seek(
        &mut self,
        state: &mut Self::State,
        cx: &mut Context<'_>,
        pos: SeekFrom,
    ) -> Poll<Result<u64, Error<Self::Error>>>;
    /// Advances a write. A completed hook returns its byte count.
    fn poll_write(
        &mut self,
        _: &mut Self::State,
        _: &mut Context<'_>,
        _: &[u8],
    ) -> Poll<Result<usize, Error<Self::Error>>> {
        Poll::Ready(Err(Error::new(ErrorKind::ReadOnly, "stream is read-only")))
    }
    /// Makes earlier writes durable.
    ///
    /// The default succeeds for read-only streams and returns [`ErrorKind::Unsupported`]
    /// for writable streams. Override it to provide a durability barrier.
    fn poll_flush(
        &mut self,
        _: &mut Self::State,
        _: &mut Context<'_>,
    ) -> Poll<Result<(), Error<Self::Error>>> {
        if self.writable() {
            return Poll::Ready(Err(crate::device::unsupported_stream_flush()));
        }
        Poll::Ready(Ok(()))
    }
    /// Stops an interrupted operation, including a hook that panicked before
    /// starting I/O. This must be safe when idle and must not panic.
    fn cancel(&mut self, state: &mut Self::State);
}

/// Explicit bridge that runs synchronous stream operations during polling.
/// This adapter blocks its executor while the underlying call runs.
/// Wrap a writable stream in [`crate::sync::SyncOnFlush`] to supply a durability
/// barrier. Otherwise flushing a writable stream returns [`ErrorKind::Unsupported`].
#[cfg(feature = "sync")]
#[derive(Debug)]
pub struct BlockingStream<T>(T, bool);
#[cfg(feature = "sync")]
impl<T> BlockingStream<T> {
    /// Wraps a synchronous seekable stream.
    pub const fn new(inner: T) -> Self {
        Self(inner, false)
    }
    /// Wraps a stream known to support extension beyond its current end.
    pub const fn new_growable(inner: T) -> Self {
        Self(inner, true)
    }
    /// Returns the stream.
    pub fn into_inner(self) -> T {
        self.0
    }
    /// Borrows the stream.
    pub const fn get_ref(&self) -> &T {
        &self.0
    }
    /// Mutably borrows the stream.
    pub fn get_mut(&mut self) -> &mut T {
        &mut self.0
    }
}
#[cfg(feature = "sync")]
impl<T: ErrorType> ErrorType for BlockingStream<T> {
    type Error = T::Error;
}
#[cfg(feature = "sync")]
impl<T: hadris_io::sync::Read + hadris_io::sync::Seek + crate::sync::StreamWrite> Stream
    for BlockingStream<T>
{
    type State = ();
    fn writable(&self) -> bool {
        self.0.stream_writable()
    }
    fn grows(&self) -> bool {
        self.1 && self.writable()
    }
    fn poll_read(
        &mut self,
        _: &mut (),
        _: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<Result<usize, Error<T::Error>>> {
        Poll::Ready(
            self.0
                .read(buf)
                .map_err(|error| Error::device(error, "stream read failed")),
        )
    }
    fn poll_seek(
        &mut self,
        _: &mut (),
        _: &mut Context<'_>,
        pos: SeekFrom,
    ) -> Poll<Result<u64, Error<T::Error>>> {
        Poll::Ready(
            self.0
                .seek(pos)
                .map_err(|error| Error::device(error, "stream seek failed")),
        )
    }
    fn poll_write(
        &mut self,
        _: &mut (),
        _: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, Error<T::Error>>> {
        Poll::Ready(self.0.stream_write_all(buf).map(|()| buf.len()))
    }
    fn poll_flush(&mut self, _: &mut (), _: &mut Context<'_>) -> Poll<Result<(), Error<T::Error>>> {
        Poll::Ready(self.0.stream_flush())
    }
    fn cancel(&mut self, _: &mut ()) {}
}

/// Block device over a poll-native seekable byte stream.
#[derive(Debug)]
pub struct StreamDevice<T> {
    inner: T,
    size: BlockSize,
    blocks: u64,
}
impl<T> StreamDevice<T> {
    /// Uses an explicit readable block count without inspecting the stream.
    pub const fn with_block_count(inner: T, size: BlockSize, blocks: u64) -> Self {
        Self {
            inner,
            size,
            blocks,
        }
    }
    /// Returns the stream.
    pub fn into_inner(self) -> T {
        self.inner
    }
    /// Borrows the stream.
    pub const fn get_ref(&self) -> &T {
        &self.inner
    }
    /// Mutably borrows the stream. Reconstruct the device if its length changes.
    pub fn get_mut(&mut self) -> &mut T {
        &mut self.inner
    }
}
impl<T: Stream> StreamDevice<T> {
    /// Determines the readable size by seeking to the stream's end.
    ///
    /// Trailing bytes that do not fill a block are not addressable.
    /// Cancelling construction drops the stream after cancelling the seek.
    ///
    /// # Errors
    ///
    /// Returns the seek error and the stream if its length cannot be measured.
    /// The stream's position may have changed before failure.
    pub async fn new(
        mut inner: T,
        size: BlockSize,
    ) -> Result<Self, StreamDeviceError<T, T::Error>> {
        let result = SeekOperation {
            stream: &mut inner,
            state: T::State::default(),
            pending: false,
        }
        .await;
        let len = match result {
            Ok(len) => len,
            Err(error) => return Err(StreamDeviceError::new(error, inner)),
        };
        Ok(Self::with_block_count(
            inner,
            size,
            len / u64::from(size.get()),
        ))
    }
}
impl<T: ErrorType> ErrorType for StreamDevice<T> {
    type Error = T::Error;
}

struct SeekOperation<'a, T: Stream> {
    stream: &'a mut T,
    state: T::State,
    pending: bool,
}
impl<T: Stream> core::future::Future for SeekOperation<'_, T> {
    type Output = Result<u64, Error<T::Error>>;
    fn poll(self: core::pin::Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        track_poll(&mut this.pending, || {
            this.stream.poll_seek(&mut this.state, cx, SeekFrom::End(0))
        })
    }
}
impl<T: Stream> Drop for SeekOperation<'_, T> {
    fn drop(&mut self) {
        if self.pending {
            self.stream.cancel(&mut self.state);
        }
    }
}

/// State of a stream-backed block operation.
#[derive(Debug)]
#[non_exhaustive]
pub struct StreamState<S> {
    inner: S,
    positioned: bool,
    done: usize,
}
impl<S: Default> Default for StreamState<S> {
    fn default() -> Self {
        Self {
            inner: S::default(),
            positioned: false,
            done: 0,
        }
    }
}

enum Transfer<'a> {
    Read(&'a mut [u8]),
    Write(&'a [u8]),
}

impl<T: Stream> StreamDevice<T> {
    fn position(
        &mut self,
        state: &mut StreamState<T::State>,
        cx: &mut Context<'_>,
        first: BlockIndex,
    ) -> Poll<Result<(), Error<T::Error>>> {
        if !state.positioned {
            let offset = crate::device::byte_offset(self.size, first)?;
            let actual = ready!(self.inner.poll_seek(
                &mut state.inner,
                cx,
                SeekFrom::Start(offset)
            ))?;
            crate::device::check_stream_position(offset, actual)?;
            state.inner = T::State::default();
            state.positioned = true;
        }
        Poll::Ready(Ok(()))
    }

    fn transfer(
        &mut self,
        state: &mut StreamState<T::State>,
        cx: &mut Context<'_>,
        first: BlockIndex,
        mut transfer: Transfer<'_>,
    ) -> Poll<Result<(), Error<T::Error>>> {
        let (len, limit, invalid_progress) = match &transfer {
            Transfer::Read(buf) => (
                buf.len(),
                self.block_count(),
                "stream read made invalid progress",
            ),
            Transfer::Write(buf) => (
                buf.len(),
                self.max_block_count(),
                "stream write made invalid progress",
            ),
        };
        crate::device::check_blocks(self.block_size(), limit, first, len)?;
        if matches!(transfer, Transfer::Write(_)) {
            if !self.writable() {
                return Poll::Ready(Err(Error::new(ErrorKind::ReadOnly, "stream is read-only")));
            }
            if len == 0 {
                return Poll::Ready(Ok(()));
            }
        }
        ready!(self.position(state, cx, first))?;
        while state.done < len {
            let result = match &mut transfer {
                Transfer::Read(buf) => {
                    self.inner
                        .poll_read(&mut state.inner, cx, &mut buf[state.done..])
                }
                Transfer::Write(buf) => {
                    self.inner
                        .poll_write(&mut state.inner, cx, &buf[state.done..])
                }
            };
            let moved = ready!(result)?;
            if moved == 0 || moved > len - state.done {
                return Poll::Ready(Err(Error::new(ErrorKind::Io, invalid_progress)));
            }
            state.done += moved;
            state.inner = T::State::default();
            if matches!(transfer, Transfer::Write(_)) {
                let end = first.get() + state.done as u64 / u64::from(self.size.get());
                self.blocks = self.blocks.max(end);
            }
        }
        Poll::Ready(Ok(()))
    }
}
impl<T: Stream> BlockDevice for StreamDevice<T> {
    type State = StreamState<T::State>;
    fn block_size(&self) -> BlockSize {
        self.size
    }
    fn block_count(&self) -> u64 {
        self.blocks
    }
    fn max_block_count(&self) -> u64 {
        if self.inner.grows() {
            u64::MAX / u64::from(self.size.get())
        } else {
            self.blocks
        }
    }
    fn writable(&self) -> bool {
        self.inner.writable()
    }
    fn poll_read_blocks(
        &mut self,
        state: &mut Self::State,
        cx: &mut Context<'_>,
        first: BlockIndex,
        buf: &mut [u8],
    ) -> Poll<Result<(), Error<T::Error>>> {
        self.transfer(state, cx, first, Transfer::Read(buf))
    }
    fn poll_write_blocks(
        &mut self,
        state: &mut Self::State,
        cx: &mut Context<'_>,
        first: BlockIndex,
        buf: &[u8],
    ) -> Poll<Result<(), Error<T::Error>>> {
        self.transfer(state, cx, first, Transfer::Write(buf))
    }
    fn poll_flush(
        &mut self,
        state: &mut Self::State,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), Error<T::Error>>> {
        self.inner.poll_flush(&mut state.inner, cx)
    }
    fn cancel(&mut self, state: &mut Self::State) {
        self.inner.cancel(&mut state.inner);
    }
}
