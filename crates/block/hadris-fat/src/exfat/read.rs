use hadris_fat_raw::exfat::io::{DirWalk, Extent};
use hadris_fat_raw::exfat::{self as raw, Geometry, RawEntry};
use hadris_fat_raw::io::{BlockBuf, ChainPos};
use hadris_fs::{ErrorKind, FsResult};

use super::storage::BlockDevice;
use super::{exio, rawio};
use crate::exfat::entry::Alloc;

pub(crate) struct FileRead {
    pub(crate) alloc: Alloc,
    pub(crate) len: u64,
    pub(crate) valid: u64,
    pub(crate) hint: ChainPos,
}

pub(crate) enum ReadOffset {
    Checked(u64),
    #[cfg(feature = "alloc")]
    Wrapping(u64),
}

fn check_cluster(geo: &Geometry, cluster: u32) -> Result<u32, ErrorKind> {
    geo.is_cluster(cluster)
        .then_some(cluster)
        .ok_or(ErrorKind::Corrupt)
}

io_transform! {

impl FileRead {
    /// Returns the bytes read and the last chain position reached by device I/O.
    pub(crate) async fn read<D: BlockDevice>(
        self, dev: &mut D, block: &mut BlockBuf, geo: &Geometry, offset: ReadOffset, buf: &mut [u8],
    ) -> FsResult<(usize, Option<ChainPos>), D::Error> {
        let (start, checked) = match offset {
            ReadOffset::Checked(start) => (start, true),
            #[cfg(feature = "alloc")]
            ReadOffset::Wrapping(start) => (start, false),
        };
        let count = self.len.saturating_sub(start).min(buf.len() as u64) as usize;
        let data = self.valid.saturating_sub(start).min(count as u64) as usize;
        let mut hint = self.hint;
        let mut done = 0;
        while done < data {
            let offset = start + done as u64;
            let index = offset >> geo.cluster_shift();
            let want = if checked {
                let want = u32::try_from(index).map_err(|_| ErrorKind::Corrupt)?;
                check_cluster(geo, self.alloc.first)?;
                want
            } else {
                index as u32
            };
            let within = offset & (geo.cluster_size() - 1);
            let (at, n) = span(dev, block, geo, self.alloc, &mut hint, (want, within), data - done).await?;
            rawio::read_bytes(dev, block, at, &mut buf[done..done + n]).await?;
            done += n;
        }
        buf[data..count].fill(0);
        Ok((count, (data != 0).then_some(hint)))
    }
}

pub(crate) async fn locate<D: BlockDevice>(
    dev: &mut D, block: &mut BlockBuf, geo: &Geometry, alloc: Alloc, hint: ChainPos, want: u32,
) -> FsResult<ChainPos, D::Error> {
    exio::locate(dev, block, geo, (alloc.first, alloc.contiguous), hint, want, || ErrorKind::Corrupt.into()).await
}

/// Maps up to `max` bytes and leaves the hint at the end of the mapped run.
pub(crate) async fn span<D: BlockDevice>(
    dev: &mut D, block: &mut BlockBuf, geo: &Geometry,
    alloc: Alloc, hint: &mut ChainPos, (want, within): (u32, u64), max: usize,
) -> FsResult<(u64, usize), D::Error> {
    *hint = locate(dev, block, geo, alloc, *hint, want).await?;
    let at = geo.cluster_offset(hint.cluster()).ok_or(ErrorKind::Corrupt)? + within;
    let cluster_size = geo.cluster_size() as usize;
    let mut len = (geo.cluster_size() - within).min(max as u64) as usize;
    if alloc.contiguous {
        let extra = u32::try_from(((max - len) as u64).div_ceil(geo.cluster_size())).map_err(|_| ErrorKind::Corrupt)?;
        let cluster = hint.cluster().checked_add(extra).ok_or(ErrorKind::Corrupt)?;
        let index = hint.index().checked_add(extra).ok_or(ErrorKind::Corrupt)?;
        *hint = ChainPos::new(index, check_cluster(geo, cluster)?);
        return Ok((at, max));
    }
    while len < max {
        let next = exio::next(dev, block, geo, hint.cluster()).await?;
        let Some(next) = next.filter(|&next| next == hint.cluster() + 1) else { break };
        if !hint.advance(next) {
            return Err(ErrorKind::Corrupt.into());
        }
        len = len.saturating_add(cluster_size).min(max);
    }
    Ok((at, len))
}

pub(crate) async fn root_entry<D: BlockDevice>(
    dev: &mut D, block: &mut BlockBuf, geo: &Geometry, kind: u8,
) -> FsResult<Option<(u64, RawEntry)>, D::Error> {
    let mut walk = DirWalk::new(Extent::chain(geo.root(), u64::MAX));
    let mut slot = 0;
    next_entry(dev, block, geo, &mut walk, &mut slot, kind).await
}

/// Finds the next entry of `kind` and leaves `slot` at its position.
pub(crate) async fn next_entry<D: BlockDevice>(
    dev: &mut D, block: &mut BlockBuf, geo: &Geometry, walk: &mut DirWalk, slot: &mut u32, kind: u8,
) -> FsResult<Option<(u64, RawEntry)>, D::Error> {
    while let Some(offset) = exio::slot_offset(dev, block, geo, walk, *slot).await? {
        let mut entry = [0; raw::ENTRY_SIZE];
        rawio::read_bytes(dev, block, offset, &mut entry).await?;
        match entry[0] {
            raw::ENTRY_END => break,
            found if found == kind && (kind != raw::ENTRY_BITMAP || entry[1] & 1 == geo.active()) => {
                return Ok(Some((offset, entry)));
            }
            _ => *slot += 1,
        }
    }
    Ok(None)
}

}
