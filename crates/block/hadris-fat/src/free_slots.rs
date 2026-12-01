use alloc::vec::Vec;

use hadris_fat_raw::io::ChainPos;

struct Run {
    start: u32,
    len: u32,
    hint: ChainPos,
}

pub(crate) struct FreeSlots {
    runs: Vec<Run>,
    tail: (u32, ChainPos),
    // Earliest slot the prefix cannot account for.
    omitted: Option<(u32, ChainPos)>,
}

impl FreeSlots {
    const LIMIT: usize = 128;

    pub(crate) const fn new() -> Self {
        Self {
            runs: Vec::new(),
            tail: (0, ChainPos::NONE),
            omitted: None,
        }
    }

    pub(crate) fn begin_run(&mut self, slot: u32, hint: ChainPos) {
        self.tail = (slot, hint);
    }

    pub(crate) fn record_run(&mut self, len: u32) {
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
