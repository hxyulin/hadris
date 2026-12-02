use crate::block_poll::{BlockDevice, cancel_pending, track_poll};
use crate::device::check_blocks;
use crate::{BlockIndex, BlockSize};
use core::task::{Context, Poll, ready};
use hadris_io::{Error, ErrorKind, ErrorType};

#[derive(Debug, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Idle,
    Evicting,
    Reading,
    Installing,
    PassThrough,
    WritingBack,
    Flushing,
}

/// A write-back LRU cache. Dropping it discards unflushed writes. Before a
/// write goes straight to the device, the dirty blocks it covers are written
/// back and every cached copy of them is dropped.
#[derive(Debug)]
pub struct Cache<D> {
    inner: D,
    cache: crate::cache::CacheState,
    written: bool,
    immediate: bool,
}
/// Independent progress for a cached operation.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct CacheOperation<S> {
    child: S,
    pending: bool,
    done: usize,
    loaded_end: usize,
    phase: Phase,
    slot: usize,
    start: u64,
    len: usize,
}
impl<D: BlockDevice> Cache<D> {
    /// Caches at most `capacity` blocks; zero is treated as one.
    #[cfg(feature = "async")]
    pub fn new(inner: D, capacity: usize) -> Self {
        Self::with_mode(inner, capacity, false)
    }
    pub(crate) fn with_mode(inner: D, capacity: usize, immediate: bool) -> Self {
        Self {
            cache: crate::cache::CacheState::new(capacity, inner.block_size()),
            inner,
            written: false,
            immediate,
        }
    }
    /// Whether unflushed writes remain.
    pub fn is_dirty(&self) -> bool {
        self.cache.is_dirty()
    }
    /// Returns the underlying device, discarding unflushed writes.
    pub fn into_inner(self) -> D {
        self.inner
    }
    /// Borrows the underlying device.
    pub fn get_ref(&self) -> &D {
        &self.inner
    }
    /// Drops the cached blocks that have no unflushed writes before mutably
    /// borrowing the device, so later reads see changes made through it.
    /// Dirty blocks stay and overwrite the device at the next flush. The
    /// device must keep its block size.
    pub fn get_mut(&mut self) -> &mut D {
        self.cache.drop_clean();
        &mut self.inner
    }
    /// Most blocks the cache holds.
    pub fn capacity(&self) -> usize {
        self.cache.blocks.capacity()
    }
    /// Flushes the cache and returns its device. On failure the cache comes
    /// back with the error, still holding the blocks it could not write.
    ///
    /// # Errors
    ///
    /// Returns the cache and the flush error, preserving blocks that could
    /// not be written. Completed writes are not rolled back.
    #[cfg(feature = "async")]
    #[allow(clippy::result_large_err)]
    pub async fn finish(mut self) -> Result<D, (Self, Error<D::Error>)> {
        match self.flush().await {
            Ok(()) => Ok(self.inner),
            Err(error) => Err((self, error)),
        }
    }
    fn slot(
        &mut self,
        state: &mut CacheOperation<D::State>,
        cx: &mut Context<'_>,
        index: u64,
    ) -> Poll<Result<usize, Error<D::Error>>> {
        if state.phase != Phase::Evicting {
            if let Some(slot) = self.cache.blocks.lookup(index) {
                return Poll::Ready(Ok(slot));
            }
            state.slot = self.cache.blocks.replacement_slot();
            state.phase = Phase::Evicting;
        }
        if let Some(evicted) = self.cache.dirty_index(state.slot) {
            ready!(self.write_back(state, cx, evicted, state.slot))?;
        }
        self.cache.blocks.assign(state.slot, index);
        state.phase = Phase::Idle;
        Poll::Ready(Ok(state.slot))
    }

    fn write_back(
        &mut self,
        state: &mut CacheOperation<D::State>,
        cx: &mut Context<'_>,
        index: u64,
        slot: usize,
    ) -> Poll<Result<(), Error<D::Error>>> {
        ready!(track_poll(&mut state.pending, || {
            self.inner.poll_write_blocks(
                &mut state.child,
                cx,
                BlockIndex::new(index),
                self.cache.blocks.data(slot),
            )
        }))?;
        self.cache.clean_range(index, 1);
        state.child = Default::default();
        Poll::Ready(Ok(()))
    }
}
impl<D: ErrorType> ErrorType for Cache<D> {
    type Error = D::Error;
}
impl<D: BlockDevice> BlockDevice for Cache<D> {
    type State = CacheOperation<D::State>;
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
        if let Err(error) = check_blocks(self.block_size(), self.block_count(), first, buf.len()) {
            return if self.immediate {
                self.inner
                    .poll_read_blocks(&mut state.child, cx, first, buf)
            } else {
                Poll::Ready(Err(error))
            };
        }
        let size = self.block_size().get() as usize;
        let count = buf.len() / size;
        if count >= self.capacity() {
            ready!(track_poll(&mut state.pending, || {
                self.inner
                    .poll_read_blocks(&mut state.child, cx, first, buf)
            }))?;
            self.cache.overlay_dirty(first.get(), buf);
            return Poll::Ready(Ok(()));
        }
        while state.done < count {
            let index = first.get() + state.done as u64;
            if state.phase == Phase::Idle {
                if let Some(slot) = self.cache.blocks.lookup(index) {
                    buf[state.done * size..(state.done + 1) * size]
                        .copy_from_slice(self.cache.blocks.data(slot));
                    state.done += 1;
                    continue;
                }
                state.loaded_end = self.cache.uncached_end(first.get(), state.done, count);
                state.phase = Phase::Reading;
            }
            if state.phase == Phase::Reading {
                ready!(track_poll(&mut state.pending, || {
                    self.inner.poll_read_blocks(
                        &mut state.child,
                        cx,
                        BlockIndex::new(index),
                        &mut buf[state.done * size..state.loaded_end * size],
                    )
                }))?;
                state.child = Default::default();
                state.phase = Phase::Installing;
            }
            let slot = match ready!(self.slot(state, cx, index)) {
                Err(e) if e.kind() == ErrorKind::ReadOnly => {
                    state.child = Default::default();
                    state.done += 1;
                    state.phase = if self.immediate && state.done < state.loaded_end {
                        Phase::Installing
                    } else {
                        Phase::Idle
                    };
                    continue;
                }
                result => result?,
            };
            self.cache
                .blocks
                .data_mut(slot)
                .copy_from_slice(&buf[state.done * size..(state.done + 1) * size]);
            state.done += 1;
            if state.done < state.loaded_end {
                state.phase = Phase::Installing;
            }
        }
        Poll::Ready(Ok(()))
    }
    fn poll_write_blocks(
        &mut self,
        state: &mut Self::State,
        cx: &mut Context<'_>,
        first: BlockIndex,
        buf: &[u8],
    ) -> Poll<Result<(), Error<Self::Error>>> {
        if !self.immediate {
            check_blocks(self.block_size(), self.max_block_count(), first, buf.len())?;
        }
        let size = self.block_size().get() as usize;
        let count = buf.len() / size;
        let in_range = check_blocks::<core::convert::Infallible>(
            self.block_size(),
            self.block_count(),
            first,
            buf.len(),
        )
        .is_ok();
        if !self.written || !in_range || count >= self.capacity() {
            if state.phase != Phase::PassThrough {
                while let Some((index, slot)) = self.cache.first_dirty_in(first.get(), count) {
                    ready!(self.write_back(state, cx, index, slot))?;
                }
                self.cache.blocks.invalidate(first.get(), count as u64);
                state.phase = Phase::PassThrough;
            }
            ready!(track_poll(&mut state.pending, || {
                self.inner
                    .poll_write_blocks(&mut state.child, cx, first, buf)
            }))?;
            self.written = true;
            return Poll::Ready(Ok(()));
        }
        while state.done < count {
            let index = first.get() + state.done as u64;
            let slot = ready!(self.slot(state, cx, index))?;
            self.cache
                .blocks
                .data_mut(slot)
                .copy_from_slice(&buf[state.done * size..(state.done + 1) * size]);
            self.cache.mark_dirty(slot);
            state.done += 1;
        }
        Poll::Ready(Ok(()))
    }
    fn poll_flush(
        &mut self,
        state: &mut Self::State,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), Error<Self::Error>>> {
        loop {
            if state.phase == Phase::Idle {
                if let Some(start) = self.cache.first_dirty() {
                    state.start = start;
                    state.len = self.cache.dirty_run(start);
                    self.cache.gather(start, state.len);
                    state.phase = Phase::WritingBack;
                } else {
                    state.phase = Phase::Flushing;
                }
            }
            if state.phase == Phase::Flushing {
                return track_poll(&mut state.pending, || {
                    self.inner.poll_flush(&mut state.child, cx)
                });
            }
            ready!(track_poll(&mut state.pending, || {
                self.inner.poll_write_blocks(
                    &mut state.child,
                    cx,
                    BlockIndex::new(state.start),
                    self.cache.run(),
                )
            }))?;
            self.cache.clean_range(state.start, state.len);
            state.child = Default::default();
            state.phase = Phase::Idle;
        }
    }
    fn cancel(&mut self, state: &mut Self::State) {
        cancel_pending(&mut state.pending, || self.inner.cancel(&mut state.child));
    }
}
