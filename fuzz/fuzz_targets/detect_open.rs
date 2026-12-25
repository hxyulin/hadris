#![no_main]
//! Fuzz the `hadris` umbrella detection and opening entry points:
//! `detect`, `detect_partitions`, `open`, `open_partition` and `open_apfs`
//! across arbitrary images and block sizes. Arbitrary bytes must never panic,
//! abort or OOM.
//!
//! Self-consistency oracle (failures are tagged `ORACLE:`): if `open` mounts
//! a device, `detect` on the same device must have recognized at least one
//! format.

use hadris::apfs::VolumeSelector;
use hadris::fs::sync::FileSystem;
use hadris::fs::{DirCursor, Extent, FileType, MountOptions};
use hadris::storage::sync::BlockDevice;
use hadris::storage::{BlockSize, MemDevice};
use hadris::sync::{detect, detect_partitions, open, open_apfs, open_partition, AnyFs};
use hadris::{ImageFormat, Select};
use libfuzzer_sys::fuzz_target;

const WALK_BUDGET: u32 = 64;
const MAX_DEPTH: u32 = 8;
const MAX_READ_BYTES: usize = 4096;

fn inspect_fs<D: BlockDevice>(mut fs: AnyFs<D>) {
    let _ = fs.image_format();
    let _ = fs.capabilities();
    let _ = fs.statfs();
    let mut label = [0u8; 128];
    let _ = fs.label(&mut label);
    let _ = fs.volume_serial();

    let mut budget = WALK_BUDGET;
    let mut stack = vec![(fs.root(), 0u32)];
    let mut read_buf = [0u8; MAX_READ_BYTES];
    let mut link_buf = [0u8; 512];
    let mut extents = [Extent::new(0, 0); 4];

    'walk: while let Some((dir, depth)) = stack.pop() {
        if depth > MAX_DEPTH {
            continue;
        }
        let mut cursor = DirCursor::START;
        while let Ok(Some(entry)) = fs.readdir(dir, cursor) {
            if budget == 0 {
                break 'walk;
            }
            budget -= 1;
            cursor = entry.next_cursor();
            let node = entry.node();
            let _ = fs.stat(node);
            let _ = fs.extents(node, 0, &mut extents);
            match entry.file_type() {
                FileType::Dir => stack.push((node, depth + 1)),
                FileType::Symlink => {
                    let _ = fs.readlink(node, &mut link_buf);
                }
                _ => {
                    let _ = fs.read(node, 0, &mut read_buf);
                }
            }
        }
    }
    let _ = fs.unmount();
}

fn drive_block_size(data: &[u8], block_size: u32) {
    let mut bytes = data.to_vec();
    bytes.resize(bytes.len().next_multiple_of(block_size as usize), 0);
    let bs = BlockSize::new(block_size).unwrap();

    let mut dev = MemDevice::new(bytes.as_slice(), bs);
    let Ok(detection) = detect(&mut dev) else {
        return;
    };
    let mut has_apfs = false;
    for candidate in detection.iter() {
        let format = candidate.format();
        let _ = candidate.damage();
        if format == ImageFormat::Apfs {
            has_apfs = true;
        }
    }

    let opts = MountOptions::new().read_only().with_node_limit(128);
    if let Ok(fs) = open(MemDevice::new(bytes.as_slice(), bs), opts.clone()) {
        assert!(
            detection.first().is_some(),
            "ORACLE: open succeeded where detect found nothing"
        );
        inspect_fs(fs);
    }

    if has_apfs {
        if let Ok(fs) = open_apfs(
            MemDevice::new(bytes.as_slice(), bs),
            opts.clone(),
            VolumeSelector::Index(0),
        ) {
            inspect_fs(fs);
        }
    }

    let mut part_dev = MemDevice::new(bytes.as_slice(), bs);
    if let Ok(partitions) = detect_partitions(&mut part_dev) {
        for (part, part_det) in partitions.iter().take(16) {
            let _ = (part.slot(), part.start(), part.len());
            for candidate in part_det.iter() {
                let _ = (candidate.format(), candidate.damage());
            }
        }

        if let Ok(fs) = open_partition(
            MemDevice::new(bytes.as_slice(), bs),
            Select::First,
            opts.clone(),
        ) {
            inspect_fs(fs);
        }

        for (part, _) in partitions.iter().take(2) {
            if let Ok(fs) = open_partition(
                MemDevice::new(bytes.as_slice(), bs),
                Select::Slot(part.slot()),
                opts.clone(),
            ) {
                inspect_fs(fs);
            }
            if let Some(guid) = part.unique_guid() {
                if let Ok(fs) = open_partition(
                    MemDevice::new(bytes.as_slice(), bs),
                    Select::Guid(guid),
                    opts.clone(),
                ) {
                    inspect_fs(fs);
                }
            }
        }
    }
}

fuzz_target!(|data: &[u8]| {
    drive_block_size(data, 512);
    drive_block_size(data, 2048);
});
