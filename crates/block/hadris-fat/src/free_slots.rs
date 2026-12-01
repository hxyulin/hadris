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
}

impl FreeSlots {
    const LIMIT: usize = 128;

    pub(crate) const fn new() -> Self {
        Self {
            runs: Vec::new(),
            tail: (0, ChainPos::NONE),
        }
    }

    pub(crate) fn begin_run(&mut self, slot: u32, hint: ChainPos) {
        self.tail = (slot, hint);
    }

    pub(crate) fn record_run(&mut self, len: u32) -> bool {
        if len == 0 {
            return true;
        }
        if self.runs.len() == Self::LIMIT {
            return false;
        }
        let (start, hint) = self.tail;
        self.runs.push(Run { start, len, hint });
        true
    }

    pub(crate) fn first_fit(&self, needed: u32) -> (u32, ChainPos) {
        self.runs
            .iter()
            .find(|run| run.len >= needed)
            .map_or(self.tail, |run| (run.start, run.hint))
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
}
