#![no_main]
//! Fuzz the UDF reader: open an arbitrary image (covering physical, virtual
//! VAT, sparable and metadata partitions) and walk every directory, reading
//! every file and link and the metadata, parent, extents and raw bytes of
//! every node. Arbitrary bytes must never panic, abort or OOM.
//!
//! Self-consistency oracles (failures are tagged `ORACLE:`): every file is
//! read twice and the bytes must match, and listed entries must re-resolve
//! by name through `lookup` to the id the listing gave.

use std::collections::HashSet;

use hadris_fs::sync::{read_tree, read_tree_with_options, FileSystem, Volume};
use hadris_fs::{DirCursor, Extent, FileType, MountOptions, NodeId, ReadTreeOptions};
use hadris_storage::{BlockSize, MemDevice};
use hadris_udf::sync::UdfFs;
use libfuzzer_sys::fuzz_target;

type Fs = UdfFs<MemDevice<Vec<u8>>>;

const MAX_LOOKUPS_PER_DIR: usize = 32;
const READ_CAP: usize = 4 * 1024 * 1024;
const MAX_TREE_ENTRIES: u32 = 256;

fn read_pass(fs: &mut Fs, node: NodeId) -> (Vec<u8>, bool) {
    let mut buf = [0u8; 64 * 1024];
    let mut out = Vec::new();
    loop {
        match fs.read(node, out.len() as u64, &mut buf) {
            Ok(0) => return (out, false),
            Err(_) => return (out, true),
            Ok(n) => {
                out.extend_from_slice(&buf[..n]);
                if out.len() >= READ_CAP {
                    return (out, false);
                }
            }
        }
    }
}

fn walk(fs: &mut Fs) -> u32 {
    let _ = fs.statfs();
    let _ = fs.label(&mut [0u8; 384]);
    let mut budget: u32 = 200_000;
    let mut visited = 0u32;
    let mut raw_reads = 16u32;
    let mut stack = vec![(fs.root(), 0u32)];
    'walk: while let Some((dir, depth)) = stack.pop() {
        if depth > 64 {
            continue;
        }
        let _ = fs.parent(dir);
        let mut lookups = 0usize;
        let mut seen: HashSet<Vec<u8>> = HashSet::new();
        let mut cursor = DirCursor::START;
        loop {
            if budget == 0 {
                break 'walk;
            }
            budget -= 1;
            let entry = match fs.readdir(dir, cursor) {
                Ok(Some(entry)) => entry,
                Ok(None) | Err(_) => break,
            };
            visited = visited.saturating_add(1);
            cursor = entry.next_cursor();
            let node = entry.node();
            let child = entry.name();
            let bytes = child.as_bytes().to_vec();
            if seen.insert(bytes.clone()) && lookups < MAX_LOOKUPS_PER_DIR {
                lookups += 1;
                let Ok(found) = fs.lookup(dir, child) else {
                    panic!("ORACLE: lookup({bytes:?}) failed to re-resolve a listed entry");
                };
                assert_eq!(found, node, "ORACLE: lookup({bytes:?}) found another node");
                fs.forget(found, 1);
            }
            let _ = fs.stat(node);
            let mut extents = [Extent::new(0, 0); 4];
            if let Ok(count) = fs.extents(node, 0, &mut extents) {
                if raw_reads > 0 && count > 0 {
                    raw_reads -= 1;
                    let len = (extents[0].len() as usize).min(4096);
                    let mut raw_buf = vec![0u8; len];
                    let _ = fs.read_raw(extents[0].offset(), &mut raw_buf);
                }
            }
            let _ = fs.records(node, &mut [Extent::new(0, 0); 1]);
            match entry.file_type() {
                FileType::Dir => stack.push((node, depth + 1)),
                FileType::Symlink => {
                    let mut target = [0u8; 4096];
                    let _ = fs.readlink(node, &mut target);
                }
                _ => {
                    let first = read_pass(fs, node);
                    let second = read_pass(fs, node);
                    assert_eq!(
                        first.1, second.1,
                        "ORACLE: repeated reads of {bytes:?} disagree on success"
                    );
                    assert!(
                        first.0 == second.0,
                        "ORACLE: repeated reads of {bytes:?} returned different bytes"
                    );
                }
            }
        }
    }
    visited
}

fn drive_with_block_size(data: &[u8], block_size: u32) -> bool {
    let mut bytes = data.to_vec();
    bytes.resize(bytes.len().next_multiple_of(block_size as usize), 0);
    let Ok(mut fs) = UdfFs::mount(
        MemDevice::new(bytes.clone(), BlockSize::new(block_size).unwrap()),
        MountOptions::new(),
    ) else {
        return false;
    };
    let _ = (
        fs.info().id(hadris_udf::UdfId::Volume),
        fs.info().id(hadris_udf::UdfId::VolumeSet),
        fs.info().volume_serial(),
        fs.was_dirty(),
    );
    for part in fs.info().partitions() {
        let _ = (part.kind(), part.number(), part.start(), part.len());
    }
    fs = fs.with_recording_free_blocks(Some(16));
    let visited = walk(&mut fs);
    if visited <= MAX_TREE_ENTRIES {
        let vol = Volume::new(fs);
        let _ = read_tree(&vol, "/");
        let _ = read_tree_with_options(
            &vol,
            "/",
            ReadTreeOptions::new().without_unsupported_symlinks(),
        );
    }
    true
}

fn drive(data: &[u8]) {
    let (first, second) = if data.len() % 2048 == 0 {
        (2048, 512)
    } else {
        (512, 2048)
    };
    if !drive_with_block_size(data, first) {
        let _ = drive_with_block_size(data, second);
    }
}

fuzz_target!(|data: &[u8]| {
    drive(data);
});
