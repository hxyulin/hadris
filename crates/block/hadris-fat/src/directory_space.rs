/// A snapshot of the free slots in an allocated FAT or exFAT directory.
///
/// Each slot is 32 bytes. A file or subdirectory may need several contiguous
/// slots, depending on its name and the filesystem format.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
#[must_use]
pub struct DirectorySpace {
    deleted_slots: u32,
    largest_deleted_run: u32,
    pub(crate) unused_tail_slots: u32,
}

impl DirectorySpace {
    /// Returns the number of deleted slots before the directory's end marker.
    /// Without an end marker, this counts the full allocated directory.
    pub const fn deleted_slots(&self) -> u32 {
        self.deleted_slots
    }

    /// Returns the longest contiguous run of deleted slots, excluding the unused tail.
    pub const fn largest_deleted_run(&self) -> u32 {
        self.largest_deleted_run
    }

    /// Returns the number of allocated slots at and after the end marker.
    /// This is zero if the directory has no end marker in its allocated slots.
    pub const fn unused_tail_slots(&self) -> u32 {
        self.unused_tail_slots
    }

    pub(crate) fn record_deleted(&mut self, run: u32) {
        self.deleted_slots += 1;
        self.largest_deleted_run = self.largest_deleted_run.max(run);
    }
}
