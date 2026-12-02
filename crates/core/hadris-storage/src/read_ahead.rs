use crate::block_poll::{BlockDevice, cancel_pending, track_poll};
use crate::device::check_blocks;
use crate::{BlockIndex, BlockSize};
use alloc::vec::Vec;
use core::convert::Infallible;
use core::task::{Context, Poll};
use hadris_io::{Error, ErrorType};

/// Two-window bounded read-ahead for sequential access.
///
/// Writes invalidate the windows they overlap before reaching the device,
/// including failed or cancelled writes; a window elsewhere stays valid.
#[derive(Debug)]
pub struct ReadAhead<D> {
    inner: D,
    windows: Windows,
    immediate: bool,
}

/// Progress of a read-ahead request.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct ReadAheadOperation<S> {
    child: S,
    pending: bool,
    plan: Option<Plan>,
}
impl<D: BlockDevice> ReadAhead<D> {
    /// Retains up to `capacity` blocks. Zero disables read-ahead.
    #[cfg(feature = "async")]
    pub fn new(inner: D, capacity: usize) -> Self {
        Self::with_mode(inner, capacity, false)
    }

    pub(crate) fn with_mode(inner: D, capacity: usize, immediate: bool) -> Self {
        let size = inner.block_size().get() as usize;
        let windows = Windows::new(size, capacity, inner.block_count());
        Self {
            inner,
            windows,
            immediate,
        }
    }
    /// Maximum retained block count.
    pub fn capacity(&self) -> usize {
        self.windows.capacity()
    }
    /// Invalidates retained data.
    pub fn clear(&mut self) {
        self.windows.clear();
    }
    /// Borrows the device.
    pub fn get_ref(&self) -> &D {
        &self.inner
    }
    /// Mutably borrows the device and invalidates retained data.
    pub fn get_mut(&mut self) -> &mut D {
        self.clear();
        &mut self.inner
    }
    /// Recovers the device.
    pub fn into_inner(self) -> D {
        self.inner
    }
}
impl<D: ErrorType> ErrorType for ReadAhead<D> {
    type Error = D::Error;
}
impl<D: BlockDevice> BlockDevice for ReadAhead<D> {
    type State = ReadAheadOperation<D::State>;
    fn block_size(&self) -> BlockSize {
        self.inner.block_size()
    }
    #[cfg(feature = "async")]
    fn physical_block_size(&self) -> BlockSize {
        self.inner.physical_block_size()
    }
    fn block_count(&self) -> u64 {
        self.inner.block_count()
    }
    fn max_block_count(&self) -> u64 {
        self.inner.max_block_count()
    }
    #[cfg(feature = "async")]
    fn disk_offset(&self) -> u64 {
        self.inner.disk_offset()
    }
    #[cfg(feature = "async")]
    fn writable(&self) -> bool {
        self.inner.writable()
    }
    fn poll_read_blocks(
        &mut self,
        state: &mut Self::State,
        cx: &mut Context<'_>,
        first: BlockIndex,
        buf: &mut [u8],
    ) -> Poll<Result<(), Error<Self::Error>>> {
        let block_size = self.block_size();
        let block_count = self.block_count();
        if !self.immediate {
            check_blocks(block_size, block_count, first, buf.len())?;
        }
        let plan = *state
            .plan
            .get_or_insert_with(|| self.windows.plan(block_size, block_count, first, buf));
        let target = match plan {
            Plan::Hit => return Poll::Ready(Ok(())),
            Plan::Bypass => &mut *buf,
            Plan::Fetch { slot, fetched } => self.windows.target(slot, fetched),
        };
        let result = track_poll(&mut state.pending, || {
            self.inner
                .poll_read_blocks(&mut state.child, cx, first, target)
        });
        if let Plan::Fetch { slot, fetched } = plan {
            match &result {
                Poll::Ready(Ok(())) => self.windows.fill(slot, fetched, first.get(), buf),
                Poll::Ready(Err(_)) if fetched * block_size.get() as usize != buf.len() => {
                    state.child = Default::default();
                    state.plan = Some(Plan::Bypass);
                    return self.poll_read_blocks(state, cx, first, buf);
                }
                _ => {}
            }
        }
        result
    }
    fn poll_write_blocks(
        &mut self,
        state: &mut Self::State,
        cx: &mut Context<'_>,
        first: BlockIndex,
        buf: &[u8],
    ) -> Poll<Result<(), Error<Self::Error>>> {
        let block_size = self.block_size();
        if !self.immediate {
            check_blocks(block_size, self.max_block_count(), first, buf.len())?;
        }
        self.windows
            .invalidate(block_size.get() as usize, first.get(), buf.len());
        track_poll(&mut state.pending, || {
            self.inner
                .poll_write_blocks(&mut state.child, cx, first, buf)
        })
    }
    fn poll_flush(
        &mut self,
        state: &mut Self::State,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), Error<Self::Error>>> {
        track_poll(&mut state.pending, || {
            self.inner.poll_flush(&mut state.child, cx)
        })
    }
    fn cancel(&mut self, state: &mut Self::State) {
        cancel_pending(&mut state.pending, || self.inner.cancel(&mut state.child));
    }
}

#[derive(Debug, Default)]
struct Window {
    first: u64,
    count: usize,
    data: Vec<u8>,
}

/// The two read-ahead windows and the planning both modes share.
#[derive(Debug)]
struct Windows {
    capacity: usize,
    block_size: usize,
    windows: [Window; 2],
    recent: usize,
}

/// What a read does after [`Windows::plan`].
#[derive(Clone, Copy, Debug)]
enum Plan {
    /// The windows held the blocks, and they are in the buffer.
    Hit,
    /// The read goes straight to the device.
    Bypass,
    /// The read fills `fetched` blocks of window `slot`, then
    /// [`Windows::fill`] copies the request out.
    Fetch { slot: usize, fetched: usize },
}

impl Windows {
    fn new(block_size: usize, capacity: usize, block_count: u64) -> Self {
        let blocks = usize::try_from(block_count).unwrap_or(usize::MAX);
        Self {
            capacity: capacity.min(isize::MAX as usize / block_size).min(blocks),
            block_size,
            windows: Default::default(),
            recent: 1,
        }
    }

    fn capacity(&self) -> usize {
        self.capacity
    }

    fn clear(&mut self) {
        for window in &mut self.windows {
            window.count = 0;
        }
    }

    /// Serves a read of `buf` at block `first` from the windows, or plans
    /// the device read that serves it. `size` and `block_count` are the
    /// device's now; a request outside the device bypasses the windows.
    fn plan(
        &mut self,
        block_size: BlockSize,
        block_count: u64,
        first: BlockIndex,
        buf: &mut [u8],
    ) -> Plan {
        let size = block_size.get() as usize;
        if size != self.block_size {
            self.windows = Default::default();
            self.block_size = size;
            self.capacity = self.capacity.min(isize::MAX as usize / size);
        }
        let in_range =
            check_blocks::<Infallible>(block_size, block_count, first, buf.len()).is_ok();
        if self.capacity == 0 || buf.is_empty() || !in_range {
            return Plan::Bypass;
        }
        let first = first.get();
        let count = buf.len() / size;
        for (slot, window) in self.windows.iter().enumerate() {
            if first >= window.first {
                let offset = first - window.first;
                if offset <= window.count as u64 && count as u64 <= window.count as u64 - offset {
                    let at = offset as usize * size;
                    buf.copy_from_slice(&window.data[at..at + buf.len()]);
                    self.recent = slot;
                    return Plan::Hit;
                }
            }
        }
        let adjacent = self
            .windows
            .iter()
            .position(|w| w.count != 0 && w.first + w.count as u64 == first);
        let slot = adjacent.unwrap_or(if self.capacity == 1 {
            0
        } else {
            1 - self.recent
        });
        let capacity = if slot == 0 {
            self.capacity - self.capacity / 2
        } else {
            self.capacity / 2
        };
        if count > capacity {
            return Plan::Bypass;
        }
        let available = usize::try_from(block_count - first).unwrap_or(usize::MAX);
        let fetched = if adjacent.is_some() {
            capacity.min(available)
        } else {
            count
        };
        let window = &mut self.windows[slot];
        window.count = 0;
        window.data.resize(capacity * size, 0);
        Plan::Fetch { slot, fetched }
    }

    /// The buffer a [`Plan::Fetch`] reads into.
    fn target(&mut self, slot: usize, fetched: usize) -> &mut [u8] {
        &mut self.windows[slot].data[..fetched * self.block_size]
    }

    /// Records a completed [`Plan::Fetch`] and copies the request into `buf`.
    fn fill(&mut self, slot: usize, fetched: usize, first: u64, buf: &mut [u8]) {
        let window = &mut self.windows[slot];
        window.first = first;
        window.count = fetched;
        buf.copy_from_slice(&window.data[..buf.len()]);
        self.recent = slot;
    }

    /// Drops the windows a write of `len` bytes at block `first` overlaps.
    fn invalidate(&mut self, size: usize, first: u64, len: usize) {
        let end = first.saturating_add(len.div_ceil(size) as u64);
        for window in &mut self.windows {
            if window.first < end && first < window.first + window.count as u64 {
                window.count = 0;
            }
        }
    }
}
