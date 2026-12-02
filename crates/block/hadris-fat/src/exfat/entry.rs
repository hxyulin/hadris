use hadris_fat_raw::bytes::{le16, le32};
use hadris_fat_raw::exfat::{self as raw, RawEntry};
use hadris_fs::{Attributes, FileType, Metadata};

/// Where a file's or directory's clusters are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Alloc {
    /// 0 when nothing is allocated.
    pub first: u32,
    pub contiguous: bool,
}

#[cfg(any(feature = "alloc", feature = "write"))]
pub(crate) fn label_entry(label: Option<&super::VolumeLabel>) -> RawEntry {
    let mut entry = [0; raw::ENTRY_SIZE];
    entry[0] = raw::ENTRY_LABEL;
    if let Some(label) = label {
        let units = label.as_utf16();
        entry[1] = units.len() as u8;
        for (slot, unit) in entry[2..].chunks_exact_mut(2).zip(units) {
            slot.copy_from_slice(&unit.to_le_bytes());
        }
    }
    entry
}

impl Alloc {
    pub(crate) fn from_entry(entry: &RawEntry) -> Self {
        Self {
            first: le32(entry, 20),
            contiguous: entry[1] & raw::NO_FAT_CHAIN != 0,
        }
    }
}

pub(crate) const ATTR_MAPPED: [(u16, Attributes); 4] = [
    (raw::ATTR_READ_ONLY, Attributes::READ_ONLY),
    (raw::ATTR_HIDDEN, Attributes::HIDDEN),
    (raw::ATTR_SYSTEM, Attributes::SYSTEM),
    (raw::ATTR_ARCHIVE, Attributes::ARCHIVE),
];

pub(crate) fn metadata(primary: &RawEntry, dir: bool, len: u64, zone: Option<i16>) -> Metadata {
    let stored = le16(primary, 4);
    let mut attributes = Attributes::NONE;
    for (bit, flag) in ATTR_MAPPED {
        if stored & bit != 0 {
            attributes |= flag;
        }
    }
    let (file_type, len) = if dir {
        (FileType::Dir, 0)
    } else {
        (FileType::File, len)
    };
    let read_only = attributes.contains(Attributes::READ_ONLY);
    let mut meta = Metadata::new(file_type, crate::names::permissions(dir, read_only))
        .with_len(len)
        .with_attributes(attributes);
    if let Some(time) = raw::decode_time(le32(primary, 8), primary[20], primary[22], zone) {
        meta = meta.with_created(time);
    }
    if let Some(time) = raw::decode_time(le32(primary, 12), primary[21], primary[23], zone) {
        meta = meta.with_modified(time);
    }
    if let Some(time) = raw::decode_time(le32(primary, 16), 0, primary[24], zone) {
        meta = meta.with_accessed(time);
    }
    meta
}

pub(crate) fn set_count(primary: &RawEntry) -> Option<usize> {
    let count = 1 + primary[1] as usize;
    (primary[0] == raw::ENTRY_FILE && (3..=raw::MAX_SET).contains(&count)).then_some(count)
}

pub(crate) fn name_end(stream: &RawEntry, count: usize) -> Option<usize> {
    let len = stream[3] as usize;
    let end = 2 + len.div_ceil(raw::NAME_UNITS_PER_ENTRY);
    (stream[0] == raw::ENTRY_STREAM && len != 0 && end <= count).then_some(end)
}

pub(crate) fn valid_secondary(entry: &RawEntry, index: usize, name_end: usize) -> bool {
    if index < name_end {
        entry[0] == raw::ENTRY_NAME
    } else {
        entry[0] & (raw::IN_USE | raw::CATEGORY_SECONDARY) == raw::IN_USE | raw::CATEGORY_SECONDARY
    }
}
