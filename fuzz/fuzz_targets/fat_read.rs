#![no_main]
//! Fuzz the FAT reader, embedded FAT reader and `hadris-fat-raw` checkers:
//! run `check`, parse raw boot/FSInfo structures, mount with `FatFs` and
//! `embedded::sync::Fat`, walk directories and read files. Arbitrary bytes
//! must never panic, abort or OOM.
//!
//! Self-consistency oracles (failures are tagged `ORACLE:`): every file is
//! read twice and the bytes must match, listed entries must re-resolve by
//! name through `lookup` (guarded against lossy code-page decoding on
//! corrupt images), and the checker report counts every finding.

use core::ops::ControlFlow;
use std::collections::HashSet;

use hadris_fat::embedded::sync::Fat as EmbeddedFat;
use hadris_fat::embedded::{MountToken, Options as EmbeddedOptions};
use hadris_fat::sync::{check, FatFs};
use hadris_fat_raw::io::sync::{check as raw_check, read_backup_geometry, read_fat, read_geometry};
use hadris_fat_raw::io::BlockBuf;
use hadris_fat_raw::{check_fs_info, fold_unicode, parse_boot, RawFsInfo};
use hadris_fs::{DirCursor, FileType, MountOptions, NodeId, OpenOptions, SeekFrom};
use hadris_storage::{BlockSize, MemDevice};
use libfuzzer_sys::fuzz_target;

type Fs<'a> = FatFs<MemDevice<&'a [u8]>>;

const MAX_LOOKUPS_PER_DIR: usize = 32;
const READ_CAP: usize = 4 * 1024 * 1024;
const MAX_BITMAP: u64 = 1 << 20;
const MAX_IMAGE: usize = 8 * 1024 * 1024;
const EMBEDDED_BUDGET: u32 = 512;
const EMBEDDED_READ_CAP: usize = 64 * 1024;

fn declared_len(data: &[u8]) -> usize {
    let Some(bpb) = data.get(..36) else {
        return 0;
    };
    let sector = u16::from_le_bytes([bpb[11], bpb[12]]) as usize;
    let total16 = u16::from_le_bytes([bpb[19], bpb[20]]) as usize;
    let total32 = u32::from_le_bytes([bpb[32], bpb[33], bpb[34], bpb[35]]) as usize;
    let total = if total16 != 0 { total16 } else { total32 };
    sector.saturating_mul(total)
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

fn drive_raw(image: &[u8], clusters: u64) {
    if let Some(sector) = image.get(..512) {
        let sector: &[u8; 512] = sector.try_into().unwrap();
        if let Ok(geo) = parse_boot(sector) {
            if let Some(fs_info_sector) = geo.fs_info_sector() {
                let offset = u64::from(fs_info_sector).saturating_mul(u64::from(geo.sector_size()));
                if let Ok(at) = usize::try_from(offset) {
                    if let Some(raw) = image.get(at..at + 512) {
                        let info: RawFsInfo = bytemuck::pod_read_unaligned(raw);
                        let _ = check_fs_info(&info);
                    }
                }
            }
        }
    }
    let mut dev = MemDevice::new(image, BlockSize::new(512).unwrap());
    let mut block = BlockBuf::<[u8; 512]>::new(512).unwrap();
    let _ = read_backup_geometry(&mut dev, &mut block);
    if let Ok(geo) = read_geometry(&mut dev, &mut block) {
        let _ = read_fat(&mut dev, &mut block, geo);
    }
    if clusters <= 16_384 {
        let mut small_scratch = [0u8; 1536];
        let mut count = 0u64;
        if let Ok(report) = raw_check(&mut dev, &mut small_scratch, |_| count += 1) {
            assert_eq!(
                report.findings(),
                count,
                "ORACLE: minimal-scratch raw check report counts every finding"
            );
        }
    }
}

fn drive_embedded(image: &[u8]) {
    let dev = MemDevice::new(image, BlockSize::new(512).unwrap());
    let mut token = MountToken::new();
    let opts = EmbeddedOptions::new().read_only().with_fold(fold_unicode);
    let Ok(mut fat) = EmbeddedFat::<_, 4>::mount_with(dev, &mut token, opts) else {
        return;
    };
    let _ = fat.was_dirty();
    let _ = fat.stats();
    let mut label = [0u8; 64];
    let _ = fat.label(&mut label);

    let mut budget = EMBEDDED_BUDGET;
    let mut read_budget = EMBEDDED_READ_CAP;
    let mut stack = vec![(fat.root(), 0u32)];
    while let Some((dir, depth)) = stack.pop() {
        if depth > 16 || budget == 0 {
            continue;
        }
        let mut listed = Vec::new();
        let _ = fat.list(dir, DirCursor::START, |entry| {
            if budget == 0 {
                return ControlFlow::Break(());
            }
            budget -= 1;
            let name: String = entry.chars().collect();
            listed.push((name, entry.file_type(), entry.node()));
            ControlFlow::Continue(())
        });
        for (name, kind, node) in listed {
            let _ = fat.metadata(dir, &name);
            if kind == FileType::Dir {
                if let Ok(sub) = fat.open_dir(dir, &name) {
                    stack.push((sub, depth + 1));
                }
                continue;
            }
            if read_budget == 0 {
                continue;
            }
            let opened = fat
                .open_node(node, OpenOptions::new().read())
                .or_else(|_| fat.open(dir, &name, OpenOptions::new().read()));
            if let Ok(file) = opened {
                let mut buf = [0u8; 2048];
                while read_budget > 0 {
                    let want = buf.len().min(read_budget);
                    match fat.read(&file, &mut buf[..want]) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => read_budget -= n,
                    }
                }
                let _ = fat.seek(&file, SeekFrom::Start(0));
                let _ = fat.close(file);
            }
        }
    }
    let _ = fat.unmount();
}

fn drive(data: &[u8]) {
    let mut image = data.to_vec();
    let len = declared_len(data).min(MAX_IMAGE);
    if image.len() < len {
        image.resize(len, 0);
    }
    image.resize(image.len().next_multiple_of(512), 0);
    let clusters = (image.len() / 512) as u64;
    let mut scratch = vec![0u8; 1024 + clusters.div_ceil(8).clamp(512, MAX_BITMAP) as usize];
    let mut findings = 0u64;
    let report = check(
        &mut MemDevice::new(&image[..], BlockSize::new(512).unwrap()),
        &mut scratch,
        |f| {
            findings += 1;
            let _ = f.to_string();
        },
    );
    if let Ok(report) = report {
        assert_eq!(
            report.findings(),
            findings,
            "ORACLE: the report counts every finding"
        );
    }

    drive_raw(&image, clusters);
    drive_embedded(&image);

    let dev = MemDevice::new(&image[..], BlockSize::new(512).unwrap());
    let options = MountOptions::new().read_only();
    let Ok(mut fs) = FatFs::mount(dev, options) else {
        return;
    };
    let _ = fs.label(&mut [0u8; 64]);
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
            let is_new_name = seen_names.insert(text.to_lowercase());

            if lookups < MAX_LOOKUPS_PER_DIR && !text.contains('\u{FFFD}') {
                lookups += 1;
                let Ok(found) = fs.lookup(dir, child_name) else {
                    panic!("ORACLE: lookup({text:?}) failed to re-resolve a listed entry");
                };
                if is_new_name && found == node {
                    assert!(
                        fs.stat(found).is_ok(),
                        "ORACLE: lookup({text:?}) returned a node without metadata"
                    );
                }
                fs.forget(found, 1);
            }

            if entry.file_type() == FileType::Dir {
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
            let _ = fs.extents(node, 0, &mut [hadris_fs::Extent::new(0, 0); 4]);
            let _ = fs.records(node, &mut [hadris_fs::Extent::new(0, 0); 4]);
        }
    }
}

fuzz_target!(|data: &[u8]| {
    drive(data);
});
