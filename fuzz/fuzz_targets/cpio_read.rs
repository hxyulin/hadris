#![no_main]
//! Fuzz the CPIO reader and `read_tree`: arbitrary bytes must never
//! panic/abort/OOM.
//!
//! Drives both the streaming read path and `read_tree` over every format the
//! reader detects (newc, newc-crc, odc, old binary): header parse, name checks,
//! path normalization, hard-link groups, reading part of each entry's data and
//! skipping the rest, strict trailers, and concatenated archives after a
//! trailer.
//!
//! Self-consistency oracles (failures are tagged `ORACLE:`): the archive is
//! iterated twice from fresh cursors and the entry sequence must be
//! identical, and an entry whose data reads without error yields exactly
//! its declared length.

use hadris_io::sync::Read;
use hadris_io::Cursor;
use libfuzzer_sys::fuzz_target;

use hadris_cpio::sync::{read_tree, CpioReader};
use hadris_cpio::{normalize_path, ReaderOptions};

const MAX_SEGMENTS: usize = 16;

fn pass(data: &[u8], read_all: bool) -> Vec<(Vec<u8>, u64, u32)> {
    let mut reader = CpioReader::new(Cursor::new(data));
    let mut entries = Vec::new();
    let mut buf = [0u8; 97];
    for _ in 0..MAX_SEGMENTS {
        while let Ok(Some(mut entry)) = reader.next_entry() {
            let path = entry.path().to_vec();
            let _ = normalize_path(&path);
            entries.push((path, entry.len(), entry.mode()));
            if !read_all {
                let _ = entry.read(&mut buf);
                continue;
            }
            let mut total = 0u64;
            let complete = loop {
                match entry.read(&mut buf) {
                    Ok(0) => break true,
                    Ok(read) => total += read as u64,
                    Err(_) => break false,
                }
            };
            if complete {
                assert_eq!(
                    total,
                    entry.len(),
                    "ORACLE: a fully read entry yielded a different length"
                );
            }
        }
        if !reader.next_segment().unwrap_or(false) {
            break;
        }
    }
    entries
}

fn exercise_read_tree(data: &[u8], options: ReaderOptions) {
    let mut reader = CpioReader::with_options(Cursor::new(data), options);
    for _ in 0..MAX_SEGMENTS {
        if let Ok(tree) = read_tree(&mut reader) {
            let _ = tree.leaf_paths().count();
        }
        if !reader.next_segment().unwrap_or(false) {
            break;
        }
    }
}

fuzz_target!(|data: &[u8]| {
    let first = pass(data, true);
    let second = pass(data, false);
    assert_eq!(
        first, second,
        "ORACLE: reading or skipping the data produced a different entry sequence"
    );
    exercise_read_tree(data, ReaderOptions::new());
    exercise_read_tree(data, ReaderOptions::new().with_strict_trailer());
});
