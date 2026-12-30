use crate::device::check_blocks;
use crate::{BlockIndex, BlockSize};
use core::fmt;
use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll};
use hadris_io::{Error, ErrorKind, ErrorType};

/// Poll contract with operation-owned, movable state.
///
/// `&mut D` and, with `alloc`, `Box<D>` forward to the underlying device.
///
/// State must not retain pointers to its own fields across polls. Safe poll
/// hooks must stop accessing caller buffers before returning, including Pending.
/// Hardware backends need owned stable buffers for I/O that continues between
/// polls; cancellation alone cannot protect buffers if a future is forgotten.
pub trait BlockDevice: ErrorType {
    /// State created independently for each read, write or flush operation.
    type State: Default + Unpin;
    /// Logical block size.
    fn block_size(&self) -> BlockSize;
    /// Physical block size, a multiple of `block_size`, which it defaults
    /// to. Formatters align their layout to it.
    #[cfg(feature = "async")]
    fn physical_block_size(&self) -> BlockSize {
        self.block_size()
    }
    /// Addressable blocks.
    fn block_count(&self) -> u64;
    /// Maximum writable blocks.
    fn max_block_count(&self) -> u64 {
        self.block_count()
    }
    /// Partition byte offset.
    #[cfg(feature = "async")]
    fn disk_offset(&self) -> u64 {
        0
    }
    /// Whether writes are accepted.
    #[cfg(feature = "async")]
    fn writable(&self) -> bool {
        false
    }
    /// Advances a read using the same arguments and state on every poll.
    /// Rejects unaligned buffers and ranges beyond `block_count`.
    /// No access to `buf` may continue after this call returns.
    fn poll_read_blocks(
        &mut self,
        state: &mut Self::State,
        cx: &mut Context<'_>,
        first: BlockIndex,
        buf: &mut [u8],
    ) -> Poll<Result<(), Error<Self::Error>>>;
    /// Advances a write; no access to `buf` may continue after return.
    /// Rejects unaligned buffers and ranges beyond `max_block_count`.
    /// Empty writes still check access and range and never grow the device.
    fn poll_write_blocks(
        &mut self,
        _: &mut Self::State,
        _: &mut Context<'_>,
        _: BlockIndex,
        _: &[u8],
    ) -> Poll<Result<(), Error<Self::Error>>> {
        Poll::Ready(Err(Error::new(ErrorKind::ReadOnly, "device is read-only")))
    }
    /// Advances durability of earlier writes.
    /// Volatile memory devices have nothing to persist. Persistent devices
    /// should return [`ErrorKind::Unsupported`] if they cannot guarantee durability,
    /// or document it, as `StreamDevice` does.
    fn poll_flush(
        &mut self,
        _: &mut Self::State,
        _: &mut Context<'_>,
    ) -> Poll<Result<(), Error<Self::Error>>> {
        Poll::Ready(Ok(()))
    }
    /// Stops an operation when its future is dropped, including when a poll
    /// hook panics before returning Pending or starting I/O.
    /// This hook must be a safe no-op when no operation started and must not
    /// panic. Buffer safety must also hold when it is not called, such as when
    /// an operation future is forgotten.
    fn cancel(&mut self, state: &mut Self::State);
    /// Reads whole blocks without boxing the future.
    fn read_blocks<'a>(&'a mut self, first: BlockIndex, buf: &'a mut [u8]) -> Operation<'a, Self> {
        Operation::new(self, Request::Read(first, buf))
    }
    /// Writes whole blocks without boxing the future.
    fn write_blocks<'a>(&'a mut self, first: BlockIndex, buf: &'a [u8]) -> Operation<'a, Self> {
        Operation::new(self, Request::Write(first, buf))
    }
    /// Flushes without boxing the future.
    fn flush(&mut self) -> Operation<'_, Self> {
        Operation::new(self, Request::Flush)
    }
}

/// Stronger guarantee derived from the device and its operation state.
#[cfg(feature = "async")]
pub trait SendBlockDevice: BlockDevice<State: Send> + Send {}
#[cfg(feature = "async")]
impl<D: BlockDevice + Send + ?Sized> SendBlockDevice for D where D::State: Send {}

enum Request<'a> {
    Read(BlockIndex, &'a mut [u8]),
    Write(BlockIndex, &'a [u8]),
    Flush,
}

/// Concrete future whose auto traits follow the device and operation state.
///
/// # Panics
///
/// Polling this future after it completes panics.
#[non_exhaustive]
pub struct Operation<'a, D: BlockDevice + ?Sized> {
    device: &'a mut D,
    state: D::State,
    request: Request<'a>,
    checked: bool,
    pending: bool,
    done: bool,
}

impl<D: BlockDevice + ?Sized> fmt::Debug for Operation<'_, D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let request = match &self.request {
            Request::Read(..) => "read",
            Request::Write(..) => "write",
            Request::Flush => "flush",
        };
        f.debug_struct("Operation")
            .field("request", &request)
            .field("checked", &self.checked)
            .field("pending", &self.pending)
            .field("done", &self.done)
            .finish_non_exhaustive()
    }
}
impl<'a, D: BlockDevice + ?Sized> Operation<'a, D> {
    fn new(device: &'a mut D, request: Request<'a>) -> Self {
        Self {
            device,
            state: D::State::default(),
            request,
            checked: false,
            pending: false,
            done: false,
        }
    }

    #[cfg(all(feature = "sync", feature = "alloc"))]
    pub(crate) fn run_immediate(mut self) -> Result<(), Error<D::Error>> {
        // The synchronous adapters let their device handle invalid requests.
        self.checked = true;
        let mut cx = Context::from_waker(core::task::Waker::noop());
        match Pin::new(&mut self).poll(&mut cx) {
            Poll::Ready(result) => result,
            Poll::Pending => unreachable!("synchronous device returned Pending"),
        }
    }
}
pub(crate) fn track_poll<T>(
    pending: &mut bool,
    poll: impl FnOnce() -> core::task::Poll<T>,
) -> core::task::Poll<T> {
    // Arm cancellation before calling the hook, since it can panic after starting I/O.
    *pending = true;
    let result = poll();
    *pending = result.is_pending();
    result
}

#[cfg(feature = "alloc")]
pub(crate) fn cancel_pending(pending: &mut bool, cancel: impl FnOnce()) {
    if *pending {
        cancel();
        *pending = false;
    }
}

impl<D: BlockDevice + ?Sized> Future for Operation<'_, D> {
    type Output = Result<(), Error<D::Error>>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        assert!(!this.done, "operation polled after completion");
        if !this.checked {
            let result = match &this.request {
                Request::Read(first, buf) => check_blocks(
                    this.device.block_size(),
                    this.device.block_count(),
                    *first,
                    buf.len(),
                )
                .map(drop),
                Request::Write(first, buf) => check_blocks(
                    this.device.block_size(),
                    this.device.max_block_count(),
                    *first,
                    buf.len(),
                )
                .map(drop),
                Request::Flush => Ok(()),
            };
            this.checked = true;
            if let Err(error) = result {
                this.done = true;
                return Poll::Ready(Err(error));
            }
        }
        let result = track_poll(&mut this.pending, || match &mut this.request {
            Request::Read(first, buf) => {
                this.device
                    .poll_read_blocks(&mut this.state, cx, *first, buf)
            }
            Request::Write(first, buf) => {
                this.device
                    .poll_write_blocks(&mut this.state, cx, *first, buf)
            }
            Request::Flush => this.device.poll_flush(&mut this.state, cx),
        });
        this.done = result.is_ready();
        result
    }
}
impl<D: BlockDevice + ?Sized> Drop for Operation<'_, D> {
    fn drop(&mut self) {
        // Resetting `pending` here would be a store the optimizer keeps, so every
        // future holding an operation would need drop glue even when `cancel` is empty.
        if self.pending {
            self.device.cancel(&mut self.state);
        }
    }
}
