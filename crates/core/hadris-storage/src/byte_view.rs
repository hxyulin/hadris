use crate::BlockIndex;
use core::ops::Range;

/// Position of the next transfer in a byte request.
pub struct ByteCursor {
    index: u64,
    within: usize,
}

impl ByteCursor {
    /// Starts at `offset` using a nonzero block size.
    pub fn new(offset: u64, size: usize) -> Self {
        if size.is_power_of_two() {
            return Self {
                index: offset >> size.trailing_zeros(),
                within: offset as usize & (size - 1),
            };
        }
        // `/` would link a 64-bit division routine into 32-bit firmware, for
        // sizes that no `BlockSize` has.
        let (mut index, mut within) = (0, 0);
        for bit in (0..u64::BITS).rev() {
            within = within << 1 | (offset >> bit) & 1;
            if within >= size as u64 {
                within -= size as u64;
                index |= 1 << bit;
            }
        }
        Self {
            index,
            within: within as usize,
        }
    }

    /// Which block must be read when the next transfer is partial.
    pub fn partial_block(&self, left: usize, size: usize) -> Option<u64> {
        (self.within != 0 || left < size).then_some(self.index)
    }

    /// Returns the first block and the byte range relative to its start,
    /// advancing through one partial block or up to `max_blocks` whole blocks.
    /// `left`, `size` and `max_blocks` must be nonzero. Callers validate device bounds.
    pub fn take(
        &mut self,
        left: usize,
        size: usize,
        max_blocks: usize,
    ) -> (BlockIndex, Range<usize>) {
        let within = self.within;
        let blocks = if within == 0 {
            (left / size).min(max_blocks)
        } else {
            0
        };
        let len = if blocks == 0 {
            (size - within).min(left)
        } else {
            blocks * size
        };
        let block = BlockIndex::new(self.index);
        self.index = self.index.wrapping_add(blocks.max(1) as u64);
        self.within = 0;
        (block, within..within + len)
    }
}

/// Defines byte access in the calling module, over
/// that module's `BlockDevice`, passing the source through `$mode` (the
/// mode's `io_transform`, or `keep_async` for the poll-based mode). The
/// stream trait impls stay with each mode.
macro_rules! byte_view {
    ($mode:ident $(, #[$doc:meta])*) => {
        $mode! {

/// Fills `out` from byte `offset`, reading aligned whole blocks directly into it.
/// Partial blocks use an inline buffer and support block sizes up to 4096 bytes.
///
/// # Errors
///
/// Propagates device read errors. A byte range that overflows returns
/// `InvalidInput`. A partial read of a larger block returns `Unsupported`.
/// Failure may leave `out` partly modified.
#[doc(hidden)]
pub async fn read_bytes<D: BlockDevice + ?Sized>(
    dev: &mut D,
    offset: u64,
    mut out: &mut [u8],
) -> Result<(), hadris_io::Error<D::Error>> {
    offset
        .checked_add(out.len() as u64)
        .ok_or_else(|| crate::device::past_end(offset))?;
    let size = dev.block_size().get() as usize;
    let mut cursor = crate::ByteCursor::new(offset, size);
    while !out.is_empty() {
        let (block, part) = cursor.take(out.len(), size, usize::MAX);
        let (bytes, tail) = out.split_at_mut(part.len());
        out = tail;
        if part.start != 0 || part.len() < size {
            let mut scratch = [0u8; 4096];
            let scratch = scratch
                .get_mut(..size)
                .ok_or_else(crate::device::block_too_large)?;
            dev.read_blocks(block, scratch).await?;
            bytes.copy_from_slice(&scratch[part]);
        } else {
            dev.read_blocks(block, bytes).await?;
        }
    }
    Ok(())
}

/// Writes whole device blocks starting at `sector` in units of `SECTOR` bytes.
/// The caller has checked that the device block size divides `SECTOR` and
/// that the sector is within the planned image.
#[doc(hidden)]
pub async fn write_sectors<const SECTOR: usize, D: BlockDevice + ?Sized>(
    dev: &mut D,
    sector: u64,
    data: &[u8],
) -> Result<(), hadris_io::Error<D::Error>> {
    let per_sector = (SECTOR / dev.block_size().get() as usize) as u64;
    dev.write_blocks(crate::BlockIndex::new(sector * per_sector), data).await
}

/// Writes zeros to a range of sectors. `buf` must hold at least one sector.
#[doc(hidden)]
pub async fn zero_sectors<const SECTOR: usize, D: BlockDevice + ?Sized>(
    dev: &mut D,
    mut from: u64,
    to: u64,
    buf: &mut [u8],
) -> Result<(), hadris_io::Error<D::Error>> {
    buf.fill(0);
    let capacity = (buf.len() / SECTOR) as u64;
    assert!(capacity > 0 || from >= to, "the buffer must hold a sector");
    while from < to {
        let count = (to - from).min(capacity);
        write_sectors::<SECTOR, _>(dev, from, &buf[..count as usize * SECTOR]).await?;
        from += count;
    }
    Ok(())
}

/// Byte-granular access to a block device.
///
/// Reads and writes may start and end anywhere. Partial blocks are handled by
/// read-modify-write through a one-block scratch buffer, which keeps the last
/// partial block it read or wrote, so small accesses within one block cost
/// one device read. A write that covers that block replaces it, and a failed
/// or cancelled access forgets it. Changes made to the device other than
/// through the view need [`get_mut`](Self::get_mut), which forgets it too.
$(#[$doc])*
#[derive(Debug)]
pub struct ByteView<D> {
    inner: D,
    position: u64,
    scratch: crate::scratch::Scratch,
    cached: Option<crate::BlockIndex>,
}

impl<D: BlockDevice> ByteView<D> {
    /// Wraps a device.
    ///
    /// Without `alloc`, block sizes above 4096 bytes fail with
    /// [`ErrorKind::Unsupported`](hadris_io::ErrorKind::Unsupported) on the
    /// first partial-block access.
    pub fn new(inner: D) -> Self {
        Self {
            inner,
            position: 0,
            scratch: crate::scratch::Scratch::new(),
            cached: None,
        }
    }

    /// Device length in bytes.
    pub fn len(&self) -> u64 {
        self.inner
            .block_count()
            .saturating_mul(u64::from(self.inner.block_size().get()))
    }

    /// Whether the device has no blocks.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Recovers the device.
    pub fn into_inner(self) -> D {
        self.inner
    }

    /// Borrows the device.
    pub fn get_ref(&self) -> &D {
        &self.inner
    }

    /// Mutably borrows the device, forgetting the block the view keeps.
    pub fn get_mut(&mut self) -> &mut D {
        self.cached = None;
        &mut self.inner
    }

    /// Fills `buf` from byte `offset`.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidInput`](hadris_io::ErrorKind::InvalidInput)
    /// for a range past the device's end, or propagates device read errors.
    /// Without `alloc`, a partial access to a block larger than 4096 bytes
    /// returns [`ErrorKind::Unsupported`](hadris_io::ErrorKind::Unsupported).
    /// Failure may leave `buf` partly modified.
    pub async fn read_at(
        &mut self,
        offset: u64,
        mut buf: &mut [u8],
    ) -> Result<(), hadris_io::Error<D::Error>> {
        if !self.fits(offset, buf.len()) {
            return Err(crate::device::past_end(offset));
        }
        let size = self.inner.block_size().get() as usize;
        let mut cursor = crate::ByteCursor::new(offset, size);
        while !buf.is_empty() {
            let (block, part) = cursor.take(buf.len(), size, usize::MAX);
            let (bytes, tail) = buf.split_at_mut(part.len());
            buf = tail;
            if part.start != 0 || part.len() < size {
                let scratch = Self::load(&mut self.inner, &mut self.scratch, &mut self.cached, block, size).await?;
                bytes.copy_from_slice(&scratch[part]);
            } else {
                self.inner.read_blocks(block, bytes).await?;
            }
        }
        Ok(())
    }

    /// Writes all of `buf` at byte `offset`.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidInput`](hadris_io::ErrorKind::InvalidInput)
    /// for a range past the device's end, or propagates device read and write
    /// errors. Partial-block writes need read access to preserve other bytes.
    /// Without `alloc`, a partial access to a block larger than 4096 bytes
    /// returns [`ErrorKind::Unsupported`](hadris_io::ErrorKind::Unsupported).
    /// Failure may leave part of the request written; rollback is not guaranteed.
    pub async fn write_at(
        &mut self,
        offset: u64,
        mut buf: &[u8],
    ) -> Result<(), hadris_io::Error<D::Error>> {
        if !self.fits(offset, buf.len()) {
            return Err(crate::device::past_end(offset));
        }
        let size = self.inner.block_size().get() as usize;
        let mut cursor = crate::ByteCursor::new(offset, size);
        while !buf.is_empty() {
            let (block, part) = cursor.take(buf.len(), size, usize::MAX);
            let (bytes, tail) = buf.split_at(part.len());
            buf = tail;
            if part.start != 0 || part.len() < size {
                let scratch = Self::load(&mut self.inner, &mut self.scratch, &mut self.cached, block, size).await?;
                self.cached = None;
                scratch[part].copy_from_slice(bytes);
                self.inner.write_blocks(block, scratch).await?;
                self.cached = Some(block);
            } else {
                if self.cached.is_some_and(|cached| cached.get().wrapping_sub(block.get()) < (bytes.len() / size) as u64) {
                    self.cached = None;
                }
                self.inner.write_blocks(block, bytes).await?;
            }
        }
        Ok(())
    }

    async fn load<'scratch>(
        dev: &mut D, scratch: &'scratch mut crate::scratch::Scratch, cached: &mut Option<crate::BlockIndex>,
        block: crate::BlockIndex, size: usize,
    ) -> Result<&'scratch mut [u8], hadris_io::Error<D::Error>> {
        if *cached != Some(block) {
            *cached = None;
        }
        let scratch = scratch.get(size).ok_or_else(crate::device::block_too_large)?;
        if cached.is_none() {
            dev.read_blocks(block, scratch).await?;
            *cached = Some(block);
        }
        Ok(scratch)
    }

    fn fits(&self, offset: u64, len: usize) -> bool {
        offset
            .checked_add(len as u64)
            .is_some_and(|end| end <= self.len())
    }

    fn remaining(&self) -> usize {
        usize::try_from(self.len().saturating_sub(self.position)).unwrap_or(usize::MAX)
    }

    fn seek_to(&mut self, pos: hadris_io::SeekFrom) -> Result<u64, hadris_io::Error<D::Error>> {
        let position = pos.resolve(self.position, self.len()).ok_or(hadris_io::Error::new(
            hadris_io::ErrorKind::InvalidInput,
            "seek to a negative or overflowing position",
        ))?;
        self.position = position;
        Ok(position)
    }
}

impl<D: hadris_io::ErrorType> hadris_io::ErrorType for ByteView<D> {
    type Error = hadris_io::Error<D::Error>;
}

        }
    };
}

/// Passes poll-mode source through unchanged.
#[cfg(feature = "async")]
macro_rules! keep_async {
    ($($item:tt)*) => { $($item)* };
}
