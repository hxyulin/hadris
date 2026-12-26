#![no_main]
//! Fuzz the exFAT reader, embedded exFAT reader and `hadris-fat-raw` exFAT
//! checkers: run `check` and `check_allocations`, mount with `ExFatFs` and
//! `exfat::embedded::sync::ExFat`, walk directories and read files. Arbitrary
//! bytes must never panic, abort or OOM. The main boot checksum is recomputed
//! before mounting, so mutations reach past the boot region.
//!
//! Self-consistency oracles (failures are tagged `ORACLE:`): every file is
//! read twice and the bytes must match, and listed entries must re-resolve
//! by name through `lookup`. A lookup passes over an entry set whose stored
//! `NameHash` is wrong, and a volume whose up-case table is invalid compares
//! names through a fallback, so the re-resolution oracle excuses a `NotFound`,
//! or the `Corrupt` of a broken chain later in the directory, exactly where
//! `check` reports those findings.

use core::ops::ControlFlow;
use std::collections::HashSet;

use hadris_fat::exfat::embedded::sync::ExFat as EmbeddedExFat;
use hadris_fat::exfat::embedded::{MountToken, Options as EmbeddedOptions};
use hadris_fat::exfat::sync::{check, ExFatFs};
use hadris_fat::exfat::Detail;
use hadris_fat_raw::exfat::io::sync::{
    check as raw_check, check_allocations, read_backup_boot, read_boot, read_volume,
};
use hadris_fat_raw::exfat::io::Upcase;
use hadris_fat_raw::fold_unicode;
use hadris_fat_raw::io::BlockBuf;
use hadris_fs::{
    DirCursor, ErrorKind, Extent, FileType, Location, MountOptions, NodeId, OpenOptions, SeekFrom,
};
use hadris_storage::{BlockSize, MemDevice};
use libfuzzer_sys::fuzz_target;

type Fs<'a> = ExFatFs<MemDevice<&'a [u8]>>;

const MAX_LOOKUPS_PER_DIR: usize = 32;
const READ_CAP: usize = 4 * 1024 * 1024;
const MAX_BITMAP: u64 = 1 << 20;
const MAX_IMAGE: usize = 8 * 1024 * 1024;
const EMBEDDED_BUDGET: u32 = 512;
const EMBEDDED_READ_CAP: usize = 64 * 1024;

fn declared_len(data: &[u8]) -> usize {
    let Some(boot) = data.get(..112) else {
        return 0;
    };
    let sectors = u64::from_le_bytes(boot[72..80].try_into().unwrap());
    let shift = u32::from(boot[108]).min(12);
    usize::try_from(sectors.saturating_mul(1 << shift)).unwrap_or(usize::MAX)
}

fn seal_boot(image: &mut [u8]) {
    let Some(&shift) = image.get(108) else {
        return;
    };
    let sector = 1usize << shift.clamp(9, 12);
    let Some(region) = image.get_mut(..12 * sector) else {
        return;
    };
    let mut sum = 0u32;
    for (at, &byte) in region[..11 * sector].iter().enumerate() {
        if !matches!(at, 106 | 107 | 112) {
            sum = sum.rotate_right(1).wrapping_add(byte as u32);
        }
    }
    for word in region[11 * sector..].chunks_exact_mut(4) {
        word.copy_from_slice(&sum.to_le_bytes());
    }
}

fn read_pass(fs: &mut Fs<'_>, node: NodeId) -> (Vec<u8>, bool) {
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

fn drive_raw(image: &[u8], scratch: &mut [u8], clusters: u64) {
    let mut dev = MemDevice::new(image, BlockSize::new(512).unwrap());
    let mut block = BlockBuf::<[u8; 512]>::new(512).unwrap();
    let _ = read_backup_boot(&mut dev, &mut block);
    if let Ok((geo, _)) = read_boot(&mut dev, &mut block) {
        let mut upcase = Upcase::new();
        if let Ok(vol) = read_volume(&mut dev, &mut block, geo, &mut upcase) {
            let _ = check_allocations(&mut dev, vol, &upcase, scratch);
        }
    }
    if clusters <= 16_384 {
        let mut small_scratch = [0u8; 1536];
        let mut count = 0u64;
        if let Ok(report) = raw_check(&mut dev, &mut small_scratch, |_| count += 1) {
            assert_eq!(
                report.findings(),
                count,
                "ORACLE: minimal-scratch exFAT raw check report counts every finding"
            );
        }
    }
}

fn drive_embedded(image: &[u8]) {
    let dev = MemDevice::new(image, BlockSize::new(512).unwrap());
    let mut token = MountToken::new();
    let opts = EmbeddedOptions::new().with_fold(fold_unicode);
    let Ok(mut exfat) = EmbeddedExFat::<_, 4>::mount_with(dev, &mut token, opts) else {
        return;
    };
    let _ = exfat.was_dirty();
    let _ = exfat.stats();
    let mut label = [0u8; 64];
    let _ = exfat.label(&mut label);

    let mut budget = EMBEDDED_BUDGET;
    let mut read_budget = EMBEDDED_READ_CAP;
    let mut stack = vec![(exfat.root(), 0u32)];
    while let Some((dir, depth)) = stack.pop() {
        if depth > 16 || budget == 0 {
            continue;
        }
        let mut listed = Vec::new();
        let _ = exfat.list(dir, DirCursor::START, |entry| {
            if budget == 0 {
                return ControlFlow::Break(());
            }
            budget -= 1;
            let name: String = entry.chars().collect();
            listed.push((name, entry.file_type(), entry.node()));
            ControlFlow::Continue(())
        });
        for (name, kind, node) in listed {
            let _ = exfat.metadata(dir, &name);
            if kind == FileType::Dir {
                if let Ok(sub) = exfat.open_dir(dir, &name) {
                    stack.push((sub, depth + 1));
                }
                continue;
            }
            if read_budget == 0 {
                continue;
            }
            let opened = exfat
                .open_node(node, OpenOptions::new().read())
                .or_else(|_| exfat.open(dir, &name, OpenOptions::new().read()));
            if let Ok(file) = opened {
                let mut buf = [0u8; 2048];
                while read_budget > 0 {
                    let want = buf.len().min(read_budget);
                    match exfat.read(&file, &mut buf[..want]) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => read_budget -= n,
                    }
                }
                let _ = exfat.seek(&file, SeekFrom::Start(0));
                let _ = exfat.close(file);
            }
        }
    }
}

fn drive(data: &[u8]) {
    let mut image = data.to_vec();
    let len = declared_len(data).min(MAX_IMAGE);
    if image.len() < len {
        image.resize(len, 0);
    }
    image.resize(image.len().next_multiple_of(512), 0);
    seal_boot(&mut image);
    let clusters = (image.len() / 512) as u64;
    let mut scratch = vec![0u8; 1024 + clusters.div_ceil(8).clamp(512, MAX_BITMAP) as usize];
    let mut findings = 0u64;
    let mut upcase_suspect = false;
    let mut bad_hash: HashSet<u64> = HashSet::new();
    let report = check(
        &mut MemDevice::new(&image[..], BlockSize::new(512).unwrap()),
        &mut scratch,
        |f| {
            findings += 1;
            match Detail::from_code(f.detail()) {
                Some(Detail::UpcaseTable) => upcase_suspect = true,
                Some(Detail::NameHash) => {
                    if let Some(Location::Byte(at)) = f.location() {
                        bad_hash.insert(at);
                    }
                }
                _ => {}
            }
        },
    );
    if let Ok(report) = report {
        assert_eq!(
            report.findings(),
            findings,
            "ORACLE: the report counts every finding"
        );
    }

    drive_raw(&image, &mut scratch, clusters);
    drive_embedded(&image);

    let dev = MemDevice::new(&image[..], BlockSize::new(512).unwrap());
    let options = MountOptions::new().read_only();
    let Ok(mut fs) = ExFatFs::mount(dev, options) else {
        return;
    };
    let _ = fs.label(&mut [0u8; 64]);
    let _ = fs.volume_guid();
    let _ = fs.statfs();

    let mut budget: u32 = 200_000;
    let mut stack = vec![(fs.root(), 0u32)];
    'walk: while let Some((dir, depth)) = stack.pop() {
        if depth > 64 {
            continue;
        }
        let mut lookups = 0usize;
        let mut seen_names: HashSet<String> = HashSet::new();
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
            cursor = entry.next_cursor();
            let node = entry.node();
            let child_name = entry.name();
            let Ok(text) = child_name.to_str().map(str::to_owned) else {
                continue;
            };
            let is_new_name = seen_names.insert(text.clone());

            if lookups < MAX_LOOKUPS_PER_DIR && !text.contains('\u{FFFD}') {
                lookups += 1;
                let found = match fs.lookup(dir, child_name) {
                    Ok(found) => Some(found),
                    Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::Corrupt) => {
                        let mut records = [Extent::new(0, 0); 19];
                        let hash_suspect = fs
                            .records(node, &mut records)
                            .is_ok_and(|n| n > 0 && bad_hash.contains(&records[0].offset()));
                        assert!(
                            upcase_suspect || hash_suspect,
                            "ORACLE: lookup({text:?}) failed to re-resolve a listed entry"
                        );
                        None
                    }
                    Err(_) => {
                        panic!("ORACLE: lookup({text:?}) failed to re-resolve a listed entry");
                    }
                };
                if let Some(found) = found {
                    if is_new_name && found == node {
                        assert!(
                            fs.stat(found).is_ok(),
                            "ORACLE: lookup({text:?}) returned a node without metadata"
                        );
                    }
                    fs.forget(found, 1);
                }
            }

            if entry.file_type() == FileType::Dir {
                let _ = fs.parent(node).map(|parent| fs.forget(parent, 1));
                stack.push((node, depth + 1));
                continue;
            }
            let first = read_pass(&mut fs, node);
            let second = read_pass(&mut fs, node);
            assert_eq!(
                first.1, second.1,
                "ORACLE: repeated reads of {text:?} disagree on success"
            );
            assert!(
                first.0 == second.0,
                "ORACLE: repeated reads of {text:?} returned different bytes"
            );
            let _ = fs.extents(node, 0, &mut [Extent::new(0, 0); 4]);
            let _ = fs.records(node, &mut [Extent::new(0, 0); 4]);
        }
    }
}

fuzz_target!(|data: &[u8]| {
    drive(data);
});
