//! Directory operations `FatFs` and the embedded `Fat` share.

use hadris_fat_raw::io::{BlockBuf, ChainPos, DirStart, DirWalk, Fat};
use hadris_fat_raw::lfn::Assembler;
use hadris_fat_raw::{
    ENTRY_SIZE, FatKind, LFN_LAST_ENTRY, LongEntry, RootLocation, ShortEntry, Slot,
};
use hadris_fs::{CodePage, ErrorKind, FsResult};

use super::rawio;
use super::storage::BlockDevice;
use crate::RenamePhase;
use crate::free_slots::SlotRuns;
use crate::names::{NewName, hashed_short_names};

pub(crate) struct Plan {
    #[cfg(feature = "alloc")]
    pub hint: ChainPos,
    pub start: u32,
    pub slots: u32,
    pub grow: u32,
    pub tail: u32,
    pub short: [u8; 11],
    pub nt_case: u8,
}

impl Plan {
    pub(crate) fn short_slot(&self) -> u32 {
        self.start + self.slots - 1
    }
}

pub(crate) enum SlotUse {
    CheckName,
    IgnoreName,
    #[cfg(feature = "alloc")]
    Reuse,
}

pub(crate) struct Found {
    pub slot: u32,
    pub offset: u64,
    pub entry: ShortEntry,
    /// The slot where the long name started, meaningful if it assembled.
    pub long_start: u32,
}

/// Slots from `first` through the short entry, which publishes the name.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Run {
    pub(crate) dir: DirStart,
    pub(crate) first: u32,
    pub(crate) short: u32,
}

impl Run {
    #[cfg(feature = "alloc")]
    pub(crate) fn of(dir: DirStart, first: u32, short: u32) -> Option<Self> {
        (first < short).then_some(Self { dir, first, short })
    }
}

pub(crate) fn parent_cluster(fat: &Fat, dir: DirStart) -> u32 {
    match dir {
        DirStart::Chain(cluster) if fat.geometry().root() != RootLocation::Cluster(cluster) => {
            cluster
        }
        _ => 0,
    }
}

pub(crate) fn dot_entries(mut dot: ShortEntry, kind: FatKind, parent: u32) -> [u8; 2 * ENTRY_SIZE] {
    dot.set_name(*b".          ");
    dot.set_nt_case(0);
    let mut dot_dot = dot;
    dot_dot.set_name(*b"..         ");
    dot_dot.set_first_cluster(kind, parent);
    let mut raw = [0; 2 * ENTRY_SIZE];
    raw[..ENTRY_SIZE].copy_from_slice(&dot.encode());
    raw[ENTRY_SIZE..].copy_from_slice(&dot_dot.encode());
    raw
}

io_transform! {

pub(crate) async fn write_name<D: BlockDevice>(
    dev: &mut D, block: &mut BlockBuf, fat: &Fat, walk: &mut DirWalk, plan: &Plan,
    (new, entry): (&NewName<'_>, &ShortEntry), (written, mut phase): (&mut u32, Option<&mut RenamePhase>),
) -> FsResult<(), D::Error> {
    let slots = plan.slots;
    let checksum = entry.lfn_checksum();
    rawio::write_slots(dev, block, fat, walk, plan.start, slots, move |index| {
        if index + 1 == slots {
            if let Some(phase) = phase.as_deref_mut() {
                *phase = RenamePhase::Publishing;
            }
            entry.encode()
        } else {
            let (sequence, units) = new.encoded.entry(index as usize);
            LongEntry::new(sequence, checksum, &units).encode()
        }
    }, written).await
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn plan<D: BlockDevice, S>(
    dev: &mut D, block: &mut BlockBuf, fat: &Fat, dir: DirStart,
    text: &str, new: &NewName<'_>, code_page: &dyn CodePage, fold: fn(u16) -> u16,
    use_slot: impl Fn(u32, u64) -> SlotUse,
    state: &mut S,
    mut name: impl FnMut(&mut S, u32, &ShortEntry, Option<&[u16]>) -> Result<(), ErrorKind>,
    mut slot_seen: impl FnMut(&mut S, u32, ChainPos, bool, u32),
) -> FsResult<(Plan, u32, u32), D::Error> {
    let needed = new.slots();
    let mut walk = DirWalk::new(dir);
    let mut long = Assembler::new();
    let mut slot = 0;
    let mut end = false;
    let mut taken = new.unavailable();
    let mut runs = SlotRuns::default();
    while let Some(offset) = rawio::slot_offset(dev, block, fat, &mut walk, slot).await? {
        let free = match (use_slot(slot, offset), end) {
            #[cfg(feature = "alloc")]
            (SlotUse::Reuse, _) => {
                long.reset();
                true
            }
            (_, true) => true,
            (usage, false) => match rawio::read_slot(dev, block, offset).await? {
                Slot::End => {
                    end = true;
                    true
                }
                Slot::Free => {
                    long.reset();
                    true
                }
                Slot::Long(part) => {
                    long.push(&part);
                    false
                }
                Slot::Short(entry) => {
                    let units = long.finish(entry.lfn_checksum()).filter(|units| !units.is_empty());
                    if matches!(usage, SlotUse::CheckName) && !entry.is_label() {
                        name(state, slot, &entry, units)?;
                        taken |= new.occupied(entry.name());
                    }
                    false
                }
            },
        };
        slot_seen(state, slot, walk.pos(), free, runs.len);
        runs.visit(slot, needed, free);
        slot += 1;
        if end && runs.fit.is_some() {
            break;
        }
    }
    let hint = walk.pos();
    let (start, grow, tail) = runs.fat_space(dir, fat.geometry(), slot, needed, hint)?;
    let short = match new.short_candidate(taken)? {
        Some(candidate) => candidate,
        None => {
            let skip = |slot, offset| !matches!(use_slot(slot, offset), SlotUse::CheckName);
            hashed_short(dev, block, fat, dir, text, code_page, fold, &skip).await?
        }
    };
    Ok((Plan {
        #[cfg(feature = "alloc")]
        hint,
        start, slots: needed, grow, tail, short, nt_case: new.case_bits.unwrap_or_default(),
    }, slot, runs.len))
}

/// Decides whether a pending rename published its expected short entry.
pub(crate) async fn recover_rename<D: BlockDevice>(
    dev: &mut D,
    block: &mut BlockBuf,
    phase: RenamePhase,
    offset: u64,
    expected: &[u8; 32],
) -> FsResult<RenamePhase, D::Error> {
    Ok(match phase {
        RenamePhase::Inserting => RenamePhase::RollingBack,
        RenamePhase::Publishing => {
            if visible_short(dev, block, offset).await?.is_some_and(|entry| entry.encode() == *expected) {
                RenamePhase::Committed
            } else {
                RenamePhase::RollingBack
            }
        }
        decided => decided,
    })
}


/// Whether a short entry of `dir` other than the label and the slots
/// `skip(slot, offset)` covers has the on-disk name `name`.
pub(crate) async fn short_taken<D: BlockDevice>(
    dev: &mut D,
    block: &mut BlockBuf,
    fat: &Fat,
    dir: DirStart,
    name: &[u8; 11],
    skip: &impl Fn(u32, u64) -> bool,
) -> FsResult<bool, D::Error> {
    Ok(find_short(dev, block, fat, dir, |slot, offset, entry| {
        entry.name() == *name && !entry.is_label() && !skip(slot, offset)
    }).await?.is_some())
}

async fn find_short<D: BlockDevice>(
    dev: &mut D,
    block: &mut BlockBuf,
    fat: &Fat,
    dir: DirStart,
    matches: impl Fn(u32, u64, &ShortEntry) -> bool,
) -> FsResult<Option<(u64, ShortEntry)>, D::Error> {
    let mut walk = DirWalk::new(dir);
    let mut slot = 0;
    while let Some(offset) = rawio::slot_offset(dev, block, fat, &mut walk, slot).await? {
        match rawio::read_slot(dev, block, offset).await? {
            Slot::End => break,
            Slot::Short(entry) if matches(slot, offset, &entry) => return Ok(Some((offset, entry))),
            _ => {}
        }
        slot += 1;
    }
    Ok(None)
}

pub(crate) async fn find_label<D: BlockDevice>(
    dev: &mut D, block: &mut BlockBuf, fat: &Fat,
) -> FsResult<Option<(u64, ShortEntry)>, D::Error> {
    find_short(dev, block, fat, fat.root(), |_, _, entry| entry.is_label()).await
}

pub(crate) async fn is_empty<D: BlockDevice>(
    dev: &mut D, block: &mut BlockBuf, fat: &Fat, dir: DirStart,
) -> FsResult<bool, D::Error> {
    Ok(find_short(dev, block, fat, dir, |_, _, entry| entry.is_visible()).await?.is_none())
}

/// Advances the scan past the next visible short entry and assembles its long name.
pub(crate) async fn next_visible<D: BlockDevice>(
    dev: &mut D, block: &mut BlockBuf, fat: &Fat,
    walk: &mut DirWalk, slot: &mut u32, long: &mut Assembler,
) -> FsResult<Option<Found>, D::Error> {
    let mut long_start = *slot;
    while let Some(offset) = rawio::slot_offset(dev, block, fat, walk, *slot).await? {
        let at = *slot;
        match rawio::read_slot(dev, block, offset).await? {
            Slot::End => break,
            Slot::Long(part) => {
                if part.sequence() & LFN_LAST_ENTRY != 0 {
                    long_start = at;
                }
                long.push(&part);
            }
            Slot::Short(entry) if entry.is_visible() => {
                *slot = at + 1;
                return Ok(Some(Found { slot: at, offset, entry, long_start }));
            }
            Slot::Free | Slot::Short(_) => long.reset(),
        }
        *slot = at + 1;
    }
    Ok(None)
}

pub(crate) async fn read_short<D: BlockDevice>(
    dev: &mut D, block: &mut BlockBuf, offset: u64,
) -> FsResult<ShortEntry, D::Error> {
    match rawio::read_slot(dev, block, offset).await? {
        Slot::Short(entry) => Ok(entry),
        _ => Err(ErrorKind::Corrupt.into()),
    }
}

pub(crate) async fn visible_short<D: BlockDevice>(
    dev: &mut D, block: &mut BlockBuf, offset: u64,
) -> FsResult<Option<ShortEntry>, D::Error> {
    Ok(match rawio::read_slot(dev, block, offset).await? {
        Slot::Short(entry) if entry.is_visible() => Some(entry),
        _ => None,
    })
}

pub(crate) async fn unpublished_short<D: BlockDevice>(
    dev: &mut D, block: &mut BlockBuf, fat: &Fat, run: Run,
) -> FsResult<Option<u64>, D::Error> {
    let mut walk = DirWalk::new(run.dir);
    let Some(offset) = rawio::slot_offset(dev, block, fat, &mut walk, run.short).await? else {
        return Ok(None);
    };
    Ok(visible_short(dev, block, offset).await?.is_none().then_some(offset))
}

/// A short name for `text` with a hashed `HHHH~N` tail that no entry of
/// `dir` has, as [`short_taken`] counts them.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn hashed_short<D: BlockDevice>(
    dev: &mut D,
    block: &mut BlockBuf,
    fat: &Fat,
    dir: DirStart,
    text: &str,
    code_page: &dyn CodePage,
    fold: fn(u16) -> u16,
    skip: &impl Fn(u32, u64) -> bool,
) -> FsResult<[u8; 11], D::Error> {
    for candidate in hashed_short_names(text, code_page, fold) {
        if !short_taken(dev, block, fat, dir, &candidate, skip).await? {
            return Ok(candidate);
        }
    }
    Err(ErrorKind::AlreadyExists.into())
}

/// The parent cluster recorded in the `..` entry of the directory at
/// `first`, or `None` for the root.
pub(crate) async fn dot_dot<D: BlockDevice>(
    dev: &mut D,
    block: &mut BlockBuf,
    fat: &Fat,
    first: u32,
) -> FsResult<Option<u32>, D::Error> {
    let (_, entry) = dot_dot_entry(dev, block, fat, first).await?;
    let cluster = entry.first_cluster(fat.geometry().kind());
    if cluster == 0 || fat.geometry().root() == RootLocation::Cluster(cluster) {
        return Ok(None);
    }
    Ok(Some(fat.check_cluster(cluster)?))
}

pub(crate) async fn dot_dot_entry<D: BlockDevice>(
    dev: &mut D, block: &mut BlockBuf, fat: &Fat, first: u32,
) -> FsResult<(u64, ShortEntry), D::Error> {
    let offset = fat.cluster_at(first)? + ENTRY_SIZE as u64;
    let entry = read_short(dev, block, offset).await?;
    if !entry.is_dot_dot() {
        return Err(ErrorKind::Corrupt.into());
    }
    Ok((offset, entry))
}

pub(crate) async fn is_within<D: BlockDevice>(
    dev: &mut D, block: &mut BlockBuf, fat: &Fat,
    dir: DirStart, ancestor: u32, limit: u32, exhausted: ErrorKind,
) -> FsResult<bool, D::Error> {
    let DirStart::Chain(mut cluster) = dir else {
        return Ok(false);
    };
    for _ in 0..=limit {
        if cluster == ancestor {
            return Ok(true);
        }
        if fat.geometry().root() == RootLocation::Cluster(cluster) {
            return Ok(false);
        }
        match dot_dot(dev, block, fat, cluster).await? {
            Some(up) => cluster = up,
            None => return Ok(false),
        }
    }
    Err(exhausted.into())
}

}
