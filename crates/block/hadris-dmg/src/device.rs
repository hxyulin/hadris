use alloc::vec::Vec;
use core::task::{Poll, ready};
use hadris_io::{Error, ErrorKind, ErrorType, Location};
use hadris_storage::{BlockIndex, BlockSize};
use miniz_oxide::inflate::{
    TINFLStatus,
    core::{DecompressorOxide, decompress, inflate_flags},
};

use crate::{
    SECTOR, Trailer,
    map::{Chunk, Source},
};

const SIZE: BlockSize = BlockSize::new(512).expect("512 is a power of two");

/// A read-only disk backed by a UDIF image. Caches one decoded zlib chunk.
#[derive(Debug)]
pub struct Dmg<D> {
    source: D,
    trailer: Trailer,
    chunks: Vec<Chunk>,
    compressed: Vec<u8>,
    decoded: Vec<u8>,
    cached: Option<usize>,
}

impl<D: ErrorType> ErrorType for Dmg<D> {
    type Error = D::Error;
}

impl<D> Dmg<D> {
    pub(crate) fn new(source: D, trailer: Trailer, chunks: Vec<Chunk>) -> Self {
        Self {
            source,
            trailer,
            chunks,
            compressed: Vec::new(),
            decoded: Vec::new(),
            cached: None,
        }
    }

    /// Number of 512-byte sectors in the image.
    pub fn sector_count(&self) -> u64 {
        self.trailer.sectors
    }

    /// Releases the cache and returns the original device.
    pub fn into_inner(self) -> D {
        self.source
    }

    fn inflate(&mut self, index: usize, size: usize) -> Result<(), ErrorKind> {
        self.cached = None;
        self.decoded.resize(size, 0);
        let flags = inflate_flags::TINFL_FLAG_PARSE_ZLIB_HEADER
            | inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF;
        let result = decompress(
            &mut DecompressorOxide::new(),
            &self.compressed,
            &mut self.decoded,
            0,
            flags,
        );
        if result != (TINFLStatus::Done, self.compressed.len(), size) {
            return Err(ErrorKind::Corrupt);
        }
        self.cached = Some(index);
        Ok(())
    }
}

impl<D: ErrorType> Dmg<D> {
    fn read_with(
        &mut self,
        first: BlockIndex,
        buf: &mut [u8],
        done: &mut usize,
        mut read: impl FnMut(&mut D, BlockIndex, &mut [u8]) -> Poll<Result<(), Error<D::Error>>>,
    ) -> Poll<Result<(), Error<D::Error>>> {
        if *done > buf.len()
            || buf.len() % 512 != 0
            || first
                .get()
                .checked_add(buf.len() as u64 / SECTOR)
                .is_none_or(|end| end > self.sector_count())
        {
            return Poll::Ready(Err(Error::new(
                ErrorKind::InvalidInput,
                "invalid DMG sector range",
            )
            .with_location(Location::Block(first.get()))));
        }
        let mut sector = first.get() + *done as u64 / SECTOR;
        let start = self.chunks.partition_point(|c| c.end <= sector);
        for index in start..self.chunks.len() {
            if *done == buf.len() {
                break;
            }
            let chunk = self.chunks[index];
            let offset = (sector - chunk.first) * SECTOR;
            let available = (chunk.end - sector) * SECTOR;
            let len = available.min((buf.len() - *done) as u64) as usize;
            let target = &mut buf[*done..*done + len];
            match chunk.source {
                Source::Zero => target.fill(0),
                Source::Raw(pos) => ready!(read(
                    &mut self.source,
                    BlockIndex::new(pos + offset),
                    target
                ))?,
                Source::Zlib { offset: pos, len } => {
                    if self.cached != Some(index) {
                        self.compressed.resize(len, 0);
                        ready!(read(
                            &mut self.source,
                            BlockIndex::new(pos),
                            &mut self.compressed
                        ))?;
                        self.inflate(index, ((chunk.end - chunk.first) * SECTOR) as usize)?;
                    }
                    target.copy_from_slice(
                        &self.decoded[offset as usize..offset as usize + target.len()],
                    );
                }
            }
            *done += len;
            sector = chunk.end;
        }
        Poll::Ready(Ok(()))
    }
}

#[cfg(feature = "sync")]
impl<D: hadris_storage::sync::BlockDevice> hadris_storage::sync::BlockDevice for Dmg<D> {
    fn block_size(&self) -> BlockSize {
        SIZE
    }
    fn block_count(&self) -> u64 {
        self.sector_count()
    }

    fn read_blocks(&mut self, first: BlockIndex, buf: &mut [u8]) -> Result<(), Error<D::Error>> {
        match self.read_with(first, buf, &mut 0, |source, index, bytes| {
            Poll::Ready(source.read_blocks(index, bytes))
        }) {
            Poll::Ready(result) => result,
            Poll::Pending => unreachable!("blocking read always completes"),
        }
    }
}

/// Progress of one asynchronous read, including the pending source operation.
#[cfg(feature = "async")]
#[derive(Debug, Default)]
pub struct ReadState<S> {
    done: usize,
    inner: S,
    pending: bool,
}

#[cfg(feature = "async")]
impl<D: hadris_storage::async_::BlockDevice> hadris_storage::async_::BlockDevice for Dmg<D> {
    type State = ReadState<D::State>;

    fn block_size(&self) -> BlockSize {
        SIZE
    }
    fn block_count(&self) -> u64 {
        self.sector_count()
    }

    fn poll_read_blocks(
        &mut self,
        state: &mut Self::State,
        cx: &mut core::task::Context<'_>,
        first: BlockIndex,
        buf: &mut [u8],
    ) -> Poll<Result<(), Error<D::Error>>> {
        let result = self.read_with(first, buf, &mut state.done, |source, index, bytes| {
            state.pending = true;
            let result = source.poll_read_blocks(&mut state.inner, cx, index, bytes);
            if result.is_ready() {
                state.pending = false;
                state.inner = D::State::default();
            }
            result
        });
        if result.is_ready() {
            state.done = 0;
        }
        result
    }

    fn cancel(&mut self, state: &mut Self::State) {
        state.done = 0;
        if state.pending {
            self.source.cancel(&mut state.inner);
            state.pending = false;
        }
    }
}
