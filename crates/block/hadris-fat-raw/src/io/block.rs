use hadris_fs::{Durability, FsResult};
use hadris_storage::{BlockIndex, ByteCursor};

use super::storage::BlockDevice;
use crate::io::BlockBuf;

io_transform! {

/// Flushes pending writes before an operation that depends on them.
/// Buffered durability skips this barrier.
///
/// # Errors
/// Propagates a device flush error.
pub async fn barrier<D: BlockDevice>(dev: &mut D, durability: Durability) -> FsResult<(), D::Error> {
    if durability != Durability::Buffered {
        dev.flush().await?;
    }
    Ok(())
}

/// Reads device block `index` into `block`, unless it already holds it.
///
/// # Errors
///
/// Propagates device read errors, including an invalid block index or buffer size. On
/// failure the cached block is invalidated and its bytes may be partly changed.
pub async fn load<D: BlockDevice>(dev: &mut D, block: &mut BlockBuf, index: u64) -> FsResult<(), D::Error> {
    if block.cached() != Some(index) {
        dev.read_blocks(BlockIndex::new(index), block.contents_mut()).await?;
        block.cached = Some(index);
    }
    Ok(())
}

/// Writes the contents of `block` as device block `index`, after which the
/// buffer holds that block.
///
/// # Errors
///
/// Propagates device write errors, including an invalid block index or buffer size. A
/// failed write invalidates the cached block and may have changed the device.
pub async fn store<D: BlockDevice>(dev: &mut D, block: &mut BlockBuf, index: u64) -> FsResult<(), D::Error> {
    block.invalidate();
    dev.write_blocks(BlockIndex::new(index), block.contents()).await?;
    block.cached = Some(index);
    Ok(())
}

/// Reads `out.len()` bytes at byte `offset`. Whole blocks go straight into
/// `out`; partial blocks go through `block`.
///
/// # Errors
///
/// Propagates device read errors for any block the range touches. Earlier bytes of `out`
/// may already be filled when a later block fails.
pub async fn read_bytes<D: BlockDevice>(
    dev: &mut D,
    block: &mut BlockBuf,
    offset: u64,
    mut out: &mut [u8],
) -> FsResult<(), D::Error> {
    let size = block.size;
    let mut cursor = ByteCursor::new(offset, size);
    while !out.is_empty() {
        if let Some(index) = cursor.partial_block(out.len(), size) {
            load(dev, block, index).await?;
        }
        let (first, part) = cursor.take(out.len(), size, usize::MAX);
        let (bytes, tail) = out.split_at_mut(part.len());
        out = tail;
        if part.start != 0 || part.len() < size {
            bytes.copy_from_slice(&block.contents()[part]);
        } else {
            dev.read_blocks(first, bytes).await?;
        }
    }
    Ok(())
}

/// Writes `data` at byte `offset`. Whole blocks go straight to the device;
/// partial blocks are read, patched and written through `block`, which is
/// left holding the device's copy or nothing.
///
/// # Errors
///
/// Propagates device read errors for partial blocks and device write errors. Earlier parts
/// of `data` may already be written when a later block fails.
pub async fn write_bytes<D: BlockDevice>(
    dev: &mut D,
    block: &mut BlockBuf,
    offset: u64,
    data: &[u8],
) -> FsResult<(), D::Error> {
    put(dev, block, offset, Some(data), data.len()).await
}

/// Writes `len` zero bytes at byte `offset`. Whole blocks go from `block`
/// as many at once as it holds.
///
/// # Errors
///
/// Propagates device read errors for partial blocks and device write errors. A failure may
/// leave only part of the requested range zeroed.
pub async fn write_zeros<D: BlockDevice>(
    dev: &mut D,
    block: &mut BlockBuf,
    offset: u64,
    len: usize,
) -> FsResult<(), D::Error> {
    put(dev, block, offset, None, len).await
}

pub(super) async fn put<D: BlockDevice>(
    dev: &mut D,
    block: &mut BlockBuf,
    offset: u64,
    mut data: Option<&[u8]>,
    mut len: usize,
) -> FsResult<(), D::Error> {
    let size = block.size;
    let mut cursor = ByteCursor::new(offset, size);
    while len > 0 {
        let max_blocks = if data.is_none() { block.capacity() / size } else { usize::MAX };
        let (first, part) = cursor.take(len, size, max_blocks);
        let index = first.get();
        let n = part.len();
        if part.start != 0 || n < size {
            load(dev, block, index).await?;
            let out = &mut block.contents_mut()[part];
            match data {
                Some(data) => out.copy_from_slice(&data[..n]),
                None => out.fill(0),
            }
            dev.write_blocks(first, block.contents()).await?;
            block.cached = Some(index);
        } else {
            let source = match data {
                Some(data) => {
                    if block.cached.is_some_and(|cached| cached >= index && cached - index < (n / size) as u64) {
                        block.invalidate();
                    }
                    &data[..n]
                }
                None => {
                    let scratch = block.scratch(n);
                    scratch.fill(0);
                    scratch
                }
            };
            dev.write_blocks(first, source).await?;
        }
        data = data.map(|data| &data[n..]);
        len -= n;
    }
    Ok(())
}

}
