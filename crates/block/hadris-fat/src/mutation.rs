use hadris_fat_raw::io::{BlockBuf, ChainPos, Fat, Held};
use hadris_fat_raw::{FatKind, Geometry, layout::BACKUP_BOOT_SECTOR};
use hadris_fs::{ErrorKind, FsResult};

use super::{rawio, storage::BlockDevice};

sync_only! {
    #[cfg(feature = "alloc")]
    use hadris_fat_raw::exfat::io::sync as exio;
}
async_only! {
    #[cfg(feature = "alloc")]
    use hadris_fat_raw::exfat::io::async_ as exio;
}

pub(crate) enum Allocation<'a> {
    Fat(&'a mut Fat),
    #[cfg(feature = "alloc")]
    ExFat(&'a mut hadris_fat_raw::exfat::io::ExFat),
}

/// What can still own the clusters of an interrupted operation.
#[cfg(feature = "alloc")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Owner<S> {
    None,
    Cluster(u32),
    Tail(u32),
    Entry(u64),
    Removed(u64),
    Grow { entry: u64, size: S, tail: u32 },
    Cut { entry: u64, size: S, tail: u32 },
}

/// The zero-filled gap, when present, followed by the requested write.
pub(crate) fn write_regions(
    size: u64,
    offset: u64,
    len: u64,
    data: Option<&[u8]>,
) -> impl Iterator<Item = (u64, u64, Option<&[u8]>)> {
    let gap = (offset > size).then(|| (size, offset - size, None));
    gap.into_iter().chain([(offset, len, data)])
}

io_transform! {

/// Allocates and zeros each cluster before linking it to the pending chain.
pub(crate) async fn allocate_zeroed<D: BlockDevice>(
    dev: &mut D, block: &mut BlockBuf, fat: &mut Fat, held: &mut Held,
    count: u32, mut invalidate: Option<impl FnMut() + Send>,
) -> FsResult<u32, D::Error> {
    let size = fat.geometry().cluster_size() as usize;
    let mut last = 0;
    for _ in 0..count {
        let cluster = rawio::allocate(dev, block, fat, Some(held)).await?;
        let at = fat.cluster_at(cluster)?;
        match &mut invalidate {
            #[cfg(feature = "alloc")]
            Some(invalidate) => {
                invalidate();
                super::block_io::write_bytes(dev, block, at, None, size).await?;
            }
            _ => rawio::write_zeros(dev, block, at, size).await?,
        }
        if last != 0 {
            rawio::set(dev, block, fat, last, cluster).await?;
            held.set_extra(0);
        }
        last = cluster;
    }
    Ok(held.head())
}

pub(crate) async fn flush_device<D: BlockDevice>(dev: &mut D, read_only: &mut bool) -> FsResult<(), D::Error> {
    if *read_only {
        return Ok(());
    }
    let result = dev.flush().await;
    crate::note_refusal(read_only, result)
}

pub(crate) async fn fat_barrier<D: BlockDevice>(dev: &mut D, fat: &Fat, read_only: &mut bool) -> FsResult<(), D::Error> {
    if *read_only {
        return Ok(());
    }
    let result = rawio::barrier(dev, fat.durability()).await;
    crate::note_refusal(read_only, result)
}

pub(crate) async fn sync_fat<D: BlockDevice>(
    dev: &mut D, block: &mut BlockBuf, fat: &mut Fat, read_only: &mut bool, preserve_dirty: bool,
) -> FsResult<(), D::Error> {
    crate::note_refusal(read_only, rawio::write_fs_info(dev, block, fat).await)?;
    if preserve_dirty {
        fat.preserve_dirty();
    }
    crate::note_refusal(read_only, rawio::clear_dirty(dev, block, fat).await)
}

/// The last retained cluster and first detached cluster when keeping `keep` clusters.
pub(crate) async fn fat_chain_cut<D: BlockDevice>(
    dev: &mut D, block: &mut BlockBuf, fat: &Fat, first: u32, keep: u32,
) -> FsResult<Option<(u32, u32)>, D::Error> {
    if keep == 0 || first == 0 {
        return Ok(None);
    }
    let reached = rawio::walk(dev, block, fat, first, ChainPos::NONE, keep - 1).await?;
    if reached.index() != keep - 1 {
        return Ok(None);
    }
    let last = reached.cluster();
    Ok(rawio::next(dev, block, fat, last).await?.map(|next| (last, next)))
}

/// A physical run covering up to `len` bytes from file offset `pos`.
pub(crate) async fn fat_span<D: BlockDevice>(
    dev: &mut D, block: &mut BlockBuf, fat: &Fat, first: u32,
    hint: &mut ChainPos, pos: u32, len: usize,
) -> FsResult<(u64, usize), D::Error> {
    let want = pos >> fat.geometry().cluster_shift();
    *hint = rawio::walk(dev, block, fat, first, *hint, want).await?;
    fat_run(dev, block, fat, hint, pos, len).await
}

/// Coalesces consecutive clusters from a position reached by a chain walk.
pub(crate) async fn fat_run<D: BlockDevice>(
    dev: &mut D, block: &mut BlockBuf, fat: &Fat, hint: &mut ChainPos, pos: u32, len: usize,
) -> FsResult<(u64, usize), D::Error> {
    if hint.index() < pos >> fat.geometry().cluster_shift() {
        return Err(ErrorKind::Corrupt.into());
    }
    let size = fat.geometry().cluster_size();
    let within = pos & (size - 1);
    let at = fat.cluster_at(hint.cluster())? + u64::from(within);
    let n = rawio::run(dev, block, fat, hint, ((size - within) as usize).min(len), len).await?;
    Ok((at, n))
}

pub(crate) async fn backup_boot<D: BlockDevice>(
    dev: &mut D, block: &mut BlockBuf, geo: &Geometry,
) -> Option<u64> {
    if geo.kind() == FatKind::Fat32
        && geo.reserved_sectors() > BACKUP_BOOT_SECTOR
        && rawio::read_backup_geometry(dev, block).await.is_ok()
    {
        Some(u64::from(BACKUP_BOOT_SECTOR) * u64::from(geo.sector_size()))
    } else {
        None
    }
}

/// Releases a pending allocation, extra cluster first. Records the
/// remaining work before each device write.
pub(crate) async fn reclaim<D: BlockDevice>(
    dev: &mut D, block: &mut BlockBuf, mut allocation: Allocation<'_>,
    read_only: &mut bool, held: Held, mut record: impl FnMut(Held),
) -> FsResult<(), D::Error> {
    let limit = match &allocation {
        Allocation::Fat(fat) => fat.geometry().max_cluster(),
        #[cfg(feature = "alloc")]
        Allocation::ExFat(vol) => vol.geometry().cluster_count(),
    };
    for (mut cluster, keep) in [(held.extra(), held.head()), (held.head(), 0)] {
        for _ in 0..limit {
            let next = match &mut allocation {
                Allocation::Fat(fat) => {
                    if !fat.is_cluster(cluster) {
                        break;
                    }
                    let kind = fat.geometry().kind();
                    let stored = rawio::get(dev, block, fat, cluster).await? & kind.mask();
                    if stored == 0 || kind.is_bad(stored) {
                        break;
                    }
                    kind.next(stored, limit).ok().flatten()
                }
                #[cfg(feature = "alloc")]
                Allocation::ExFat(vol) => {
                    if !vol.geometry().is_cluster(cluster) || !exio::bit(dev, block, vol, cluster).await? {
                        break;
                    }
                    let next = exio::get(dev, block, vol.geometry(), cluster).await?;
                    vol.geometry().is_cluster(next).then_some(next)
                }
            };
            record(Held::new(next.unwrap_or(keep), cluster));
            let result = match &mut allocation {
                Allocation::Fat(fat) => rawio::set(dev, block, fat, cluster, 0).await,
                #[cfg(feature = "alloc")]
                Allocation::ExFat(vol) => {
                    if *read_only {
                        return Err(ErrorKind::ReadOnly.into());
                    }
                    exio::set_bit(dev, block, vol, cluster, hadris_fat_raw::exfat::io::ClusterState::Free).await
                }
            };
            crate::note_refusal(read_only, result)?;
            let Some(next) = next else { break };
            cluster = next;
        }
    }
    Ok(())
}

}
