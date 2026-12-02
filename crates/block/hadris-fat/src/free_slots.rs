#[cfg(feature = "alloc")]
use alloc::vec::Vec;

use hadris_fat_raw::io::ChainPos;
use hadris_fat_raw::{ENTRY_SIZE, Geometry, MAX_DIR_ENTRIES, io::DirStart};
use hadris_fs::ErrorKind;

/// The first run that fits, and the length of the current free suffix.
#[derive(Default)]
pub(crate) struct SlotRuns {
    pub(crate) fit: Option<u32>,
    pub(crate) len: u32,
}

impl SlotRuns {
    pub(crate) fn visit(&mut self, slot: u32, needed: u32, free: bool) {
        if free {
            self.len += 1;
            if self.len == needed && self.fit.is_none() {
                self.fit = Some(slot + 1 - self.len);
            }
        } else {
            self.len = 0;
        }
    }

    pub(crate) fn fat_space(
        &self,
        dir: DirStart,
        geo: &Geometry,
        slot: u32,
        needed: u32,
        hint: ChainPos,
    ) -> Result<(u32, u32, u32), ErrorKind> {
        if let Some(start) = self.fit {
            return Ok((start, 0, 0));
        }
        let start = slot - self.len;
        if matches!(dir, DirStart::Fixed { .. })
            || u64::from(start) + u64::from(needed) > u64::from(MAX_DIR_ENTRIES)
        {
            return Err(ErrorKind::NoSpace);
        }
        let slots_per_cluster = geo.cluster_size() / ENTRY_SIZE as u32;
        let shift = geo.cluster_shift() - ENTRY_SIZE.trailing_zeros();
        let grow = (needed - self.len + slots_per_cluster - 1) >> shift;
        Ok((start, grow, hint.cluster()))
    }
}

#[cfg(feature = "alloc")]
struct Run {
    start: u32,
    len: u32,
    hint: ChainPos,
}

#[cfg(feature = "alloc")]
pub(crate) struct FreeSlots {
    runs: Vec<Run>,
    tail: (u32, ChainPos),
    // Earliest slot the prefix cannot account for.
    omitted: Option<(u32, ChainPos)>,
}

#[cfg(feature = "alloc")]
impl FreeSlots {
    const LIMIT: usize = 128;

    pub(crate) const fn new() -> Self {
        Self {
            runs: Vec::new(),
            tail: (0, ChainPos::NONE),
            omitted: None,
        }
    }

    pub(crate) fn visit(&mut self, slot: u32, hint: ChainPos, free: bool, previous_len: u32) {
        if free {
            if previous_len == 0 {
                self.tail = (slot, hint);
            }
        } else {
            self.record_run(previous_len);
        }
    }

    pub(crate) fn end_scan(
        &mut self,
        slot: u32,
        hint: ChainPos,
        len: u32,
        needed: u32,
    ) -> ChainPos {
        if len == 0 {
            self.tail = (slot, hint);
        }
        self.first_fit(needed)
            .map_or(hint, |(_, position)| position)
    }

    fn record_run(&mut self, len: u32) {
        if len == 0 {
            return;
        }
        let (start, hint) = self.tail;
        if self.runs.len() == Self::LIMIT {
            self.omitted.get_or_insert((start, hint));
        } else {
            self.runs.push(Run { start, len, hint });
        }
    }

    /// A confirmed fit, or the position where a scan must resume.
    pub(crate) fn first_fit(&self, needed: u32) -> Result<(u32, ChainPos), (u32, ChainPos)> {
        if let Some(run) = self.runs.iter().find(|run| run.len >= needed) {
            Ok((run.start, run.hint))
        } else {
            self.omitted.map_or(Ok(self.tail), Err)
        }
    }

    pub(crate) fn consume(&mut self, start: u32, len: u32, hint: ChainPos) {
        if start == self.tail.0 {
            self.tail = (start + len, hint);
        } else if let Some(index) = self.runs.iter().position(|run| run.start == start) {
            let run = &mut self.runs[index];
            if run.len == len {
                self.runs.remove(index);
            } else {
                run.start += len;
                run.len -= len;
                run.hint = hint;
            }
        }
    }

    pub(crate) fn release(&mut self, start: u32, len: u32, hint: ChainPos) {
        if self.omitted.is_some_and(|(omitted, _)| start >= omitted) {
            return;
        }
        let mut run = Run { start, len, hint };
        let mut at = self.runs.partition_point(|prev| prev.start < start);
        if at > 0 && self.runs[at - 1].start + self.runs[at - 1].len == start {
            at -= 1;
            let prev = self.runs.remove(at);
            run = Run {
                len: prev.len + len,
                ..prev
            };
        }
        if self
            .runs
            .get(at)
            .is_some_and(|next| next.start == run.start + run.len)
        {
            run.len += self.runs.remove(at).len;
        }

        let end = run.start + run.len;
        if self.omitted.is_some_and(|(omitted, _)| end >= omitted) {
            self.omitted = Some((run.start, run.hint));
        } else if self.omitted.is_none() && end == self.tail.0 {
            self.tail = (run.start, run.hint);
        } else if at == Self::LIMIT {
            self.omitted = Some((run.start, run.hint));
        } else {
            if self.runs.len() == Self::LIMIT {
                self.omitted = self.runs.pop().map(|last| (last.start, last.hint));
            }
            self.runs.insert(at, run);
        }
    }
}
