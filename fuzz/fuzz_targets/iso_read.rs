#![no_main]
//! Fuzz the ISO 9660 reader, El Torito/hybrid boot parsing, `Session::open`,
//! `Volume::read_link`, and `read_tree`: open an arbitrary image, read its
//! descriptors, boot catalog and hybrid partition tables, then walk every tree
//! it carries, reading every file, link (including Rock Ridge file-backed
//! symlinks), Rock Ridge entry set and directory record. Arbitrary bytes must
//! never panic, abort or OOM.
//!
//! Self-consistency oracles (failures are tagged `ORACLE:`): every file is
//! read twice and the bytes must match, listed entries must re-resolve by
//! name through `lookup`, and a listed file must be a valid handle.

use std::collections::HashSet;

use hadris_fs::sync::{read_tree, read_tree_with_options, FileSystem, Volume};
use hadris_fs::{DirCursor, ErrorKind, FileType, MountOptions, NodeId, ReadTreeOptions};
use hadris_iso::sync::{IsoFs, Session};
use hadris_part::sync::read as read_part_table;
use hadris_storage::{BlockSize, MemDevice};
use libfuzzer_sys::fuzz_target;

type View<'a> = IsoFs<&'a mut MemDevice<Vec<u8>>>;

const MAX_LOOKUPS_PER_DIR: usize = 32;
const READ_CAP: usize = 4 * 1024 * 1024;
const MAX_SYMLINK_PATHS: usize = 16;
const MAX_TREE_ENTRIES: u32 = 256;

fn read_pass(view: &mut View<'_>, node: NodeId) -> (Vec<u8>, bool) {
    let mut buf = [0u8; 64 * 1024];
    let mut out = Vec::new();
    loop {
        match view.read(node, out.len() as u64, &mut buf) {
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

fn walk(
    view: &mut View<'_>,
    budget: &mut u32,
    symlinks: &mut Vec<Vec<u8>>,
    visited: &mut u32,
    complete: &mut bool,
) {
    let _ = view.statfs();
    let _ = view.label(&mut [0u8; 384]);
    let mut stack: Vec<(NodeId, Vec<u8>, u32)> = vec![(view.root(), Vec::new(), 0u32)];
    'walk: while let Some((dir, prefix, depth)) = stack.pop() {
        if depth > 64 {
            *complete = false;
            continue;
        }
        let _ = view.parent(dir);
        let _ = view.rock_ridge(dir);
        let _ = view.records(dir, &mut [hadris_fs::Extent::new(0, 0); 4]);
        let mut lookups = 0usize;
        let mut seen_names: HashSet<Vec<u8>> = HashSet::new();
        let mut cursor = DirCursor::START;
        loop {
            if *budget == 0 {
                *complete = false;
                break 'walk;
            }
            *budget -= 1;
            let entry = match view.readdir(dir, cursor) {
                Ok(Some(entry)) => entry,
                Ok(None) | Err(_) => break,
            };
            *visited = visited.saturating_add(1);
            cursor = entry.next_cursor();
            let node = entry.node();
            let child_name = entry.name();
            let bytes = child_name.as_bytes().to_vec();
            let is_new_name = seen_names.insert(bytes.clone());

            if lookups < MAX_LOOKUPS_PER_DIR {
                lookups += 1;
                let Ok(found) = view.lookup(dir, child_name) else {
                    panic!("ORACLE: lookup({bytes:?}) failed to re-resolve a listed entry");
                };
                if is_new_name && found == node && entry.file_type() != FileType::Dir {
                    if let Err(err) = view.stat(found) {
                        assert_ne!(
                            err.kind(),
                            ErrorKind::InvalidHandle,
                            "ORACLE: lookup({bytes:?}) returned a node that is not a record"
                        );
                    }
                }
                view.forget(found, 1);
            }

            let _ = view.rock_ridge(node);
            let _ = view.records(node, &mut [hadris_fs::Extent::new(0, 0); 4]);
            let _ = view.extents(node, 0, &mut [hadris_fs::Extent::new(0, 0); 4]);
            let mut path = prefix.clone();
            path.push(b'/');
            path.extend_from_slice(&bytes);
            match entry.file_type() {
                FileType::Dir => stack.push((node, path, depth + 1)),
                FileType::Symlink => {
                    let mut target = [0u8; 4096];
                    let _ = view.readlink(node, &mut target);
                    if symlinks.len() < MAX_SYMLINK_PATHS {
                        symlinks.push(path);
                    }
                }
                _ => {
                    let first = read_pass(view, node);
                    let second = read_pass(view, node);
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
}

fn drive(data: &[u8]) {
    let mut bytes = data.to_vec();
    bytes.resize(bytes.len().next_multiple_of(512), 0);
    let mut dev = MemDevice::new(bytes.clone(), BlockSize::new(512).unwrap());

    if let Ok(disk) = read_part_table(&mut dev) {
        for part in disk.partitions().take(16) {
            let _ = (part.slot(), part.start(), part.len(), part.kind());
        }
    }

    let Ok(mut image) = IsoFs::mount(&mut dev, MountOptions::new()) else {
        return;
    };
    for index in 0..70 {
        if !matches!(image.descriptor(index), Ok(Some(_))) {
            break;
        }
    }
    let _ = image.info().id(hadris_iso::IsoId::Volume);
    let _ = image.info().date(hadris_iso::IsoDate::Created);
    let mut catalog = [0u8; 2048];
    if let Ok(Some(catalog)) = image.boot_catalog(&mut catalog) {
        let _ = (catalog.block(), catalog.platform());
        let entries: Vec<_> = catalog.entries().collect();
        for entry in entries {
            let _ = (
                entry.platform(),
                entry.emulation(),
                entry.is_bootable(),
                entry.load_block(),
                entry.sector_count(),
                entry.load_segment(),
                entry.section(),
                entry.raw(),
            );
            let _ = image.boot_image(&entry);
        }
    }

    let mut budget: u32 = 200_000;
    let mut symlinks = Vec::new();
    let mut visited = 0u32;
    let mut complete = true;
    let namespaces: Vec<_> = image.namespaces().iter().collect();
    drop(image);
    for namespace in namespaces {
        if let Ok(mut view) = IsoFs::mount_namespace(&mut dev, MountOptions::new(), namespace) {
            walk(
                &mut view,
                &mut budget,
                &mut symlinks,
                &mut visited,
                &mut complete,
            );
        }
    }

    let vol_dev = MemDevice::new(bytes.clone(), BlockSize::new(512).unwrap());
    if let Ok(iso) = IsoFs::mount(vol_dev, MountOptions::new()) {
        let vol = Volume::new(iso);
        for path in symlinks.iter().take(MAX_SYMLINK_PATHS) {
            let _ = vol.symlink_metadata(path);
            let _ = vol.read_link(path);
        }
        if complete && visited <= MAX_TREE_ENTRIES {
            let _ = read_tree(&vol, "/");
            let _ = read_tree_with_options(
                &vol,
                "/",
                ReadTreeOptions::new().without_unsupported_symlinks(),
            );
        }
    }

    if complete && visited <= MAX_TREE_ENTRIES {
        bytes.resize(bytes.len().next_multiple_of(2048), 0);
        let session_dev = MemDevice::new(bytes, BlockSize::new(2048).unwrap());
        if let Ok(session) = Session::open(session_dev) {
            let _ = session.volume_blocks();
            let opts = session.options();
            let _ = hadris_iso::plan(session.tree(), &opts);
        }
    }
}

fuzz_target!(|data: &[u8]| {
    drive(data);
});
