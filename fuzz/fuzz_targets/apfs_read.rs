#![no_main]
//! Fuzz the APFS reader: open an arbitrary container, then walk every volume's
//! directories, read every file and resolve every symlink, through both
//! `Container` and `ApfsFs`. Arbitrary bytes must never panic/abort/OOM.
//!
//! Object checksums reject almost every mutated image, so an input without a
//! container superblock is a list of patches to a small valid container whose
//! checksums are then repaired. Each patch is a block index among the blocks
//! in use, a little-endian 16-bit offset, a length and that many bytes.
//!
//! Self-consistency oracle (failures are tagged `ORACLE:`): every file is read
//! twice and the bytes must match.

use std::sync::LazyLock;

use libfuzzer_sys::fuzz_target;

use hadris_apfs::sync::{format, ApfsFs, Container};
use hadris_apfs::types::checksum::{fletcher64, verify_object};
use hadris_apfs::types::filesystem::{
    parse_owned_directory_entries, stream_size, DT_DIR, DT_LNK, INODE_ROOT_DIRECTORY,
};
use hadris_apfs::types::{FileExtentRecord, InodeRecord, OwnedEntry};
use hadris_apfs::{ApfsNode, ApfsOptions};
use hadris_fs::{DirCursor, FileType, MountOptions};
use hadris_io::Cursor;
use hadris_storage::sync::StreamDevice;
use hadris_storage::{BlockCount, BlockGeometry, BlockSize, MemDevice};

type Apfs<'a> = Container<StreamDevice<hadris_storage::ReadOnly<Cursor<'a>>>>;

/// Total file bytes read per input, including zero-filled holes.
const BYTE_BUDGET: usize = 64 * 1024 * 1024;
/// Files and symlinks also read through the library lookups, which walk the
/// whole tree each time.
const FULL_READS: u32 = 16;

/// Reads a file from the volume's tree, already walked into `tree`, in
/// chunks charged to `bytes`. The size is fuzz-controlled, so no allocation
/// is sized from it.
fn read_pass(
    container: &mut Apfs<'_>,
    tree: &[OwnedEntry],
    inode: u64,
    bytes: &mut usize,
) -> Option<Vec<u8>> {
    let record = tree.iter().find_map(|entry| {
        InodeRecord::parse(&entry.key, &entry.value)
            .ok()
            .filter(|record| record.id == inode)
    })?;
    let mut extents: Vec<FileExtentRecord> = tree
        .iter()
        .filter_map(|entry| FileExtentRecord::parse(&entry.key, &entry.value).ok())
        .filter(|extent| extent.id == record.private_id)
        .collect();
    extents.sort_by_key(|extent| extent.logical_address);
    let size = stream_size(&record, &extents);
    let mut buf = [0u8; 64 * 1024];
    let mut out = Vec::new();
    while *bytes > 0 {
        let want = buf.len().min(*bytes);
        let n = container
            .read_extents_at(&extents, size, out.len() as u64, &mut buf[..want])
            .ok()?;
        if n == 0 {
            break;
        }
        *bytes -= n;
        out.extend_from_slice(&buf[..n]);
    }
    Some(out)
}

fn drive(data: &[u8]) {
    let geometry = BlockGeometry::new(
        BlockSize::new(512).unwrap(),
        BlockCount::new(data.len() as u64 / 512),
    );
    let Ok(mut container) = Container::open(StreamDevice::with_block_count(
        hadris_storage::ReadOnly::new(Cursor::new(data)),
        geometry.logical_block_size(),
        geometry.block_count().get(),
    )) else {
        return;
    };
    let Ok(latest) = container.latest_superblock() else {
        return;
    };
    let Ok(volumes) = container.volume_superblocks(&latest) else {
        return;
    };

    // A corrupt directory graph can fan out without bound, so cap the total
    // entries processed on any input. Each volume's tree is walked once.
    let mut budget: u32 = 2_000;
    let mut bytes = BYTE_BUDGET;
    let mut full_reads = FULL_READS;
    for volume in volumes.iter().take(4) {
        let Ok(tree) = container.filesystem_root_owned_entries(volume) else {
            continue;
        };
        let layout = volume.directory_key_layout();
        let mut stack = vec![(INODE_ROOT_DIRECTORY, 0u32)];
        while let Some((dir, depth)) = stack.pop() {
            if depth > 32 {
                continue;
            }
            for entry in parse_owned_directory_entries(tree.iter().cloned(), dir, layout) {
                if budget == 0 || bytes == 0 {
                    return;
                }
                budget -= 1;
                match entry.file_type() {
                    DT_DIR => stack.push((entry.file_id, depth + 1)),
                    DT_LNK if full_reads > 0 => {
                        full_reads -= 1;
                        let _ = container.symlink_target(volume, entry.file_id);
                    }
                    DT_LNK => {}
                    _ => {
                        if full_reads > 0 {
                            full_reads -= 1;
                            if let Ok(head) = container.read_file(volume, entry.file_id, 4096) {
                                bytes = bytes.saturating_sub(head.len());
                            }
                        }
                        let half = bytes / 2;
                        let mut first_budget = half;
                        let mut second_budget = half;
                        let first =
                            read_pass(&mut container, &tree, entry.file_id, &mut first_budget);
                        let second =
                            read_pass(&mut container, &tree, entry.file_id, &mut second_budget);
                        bytes -= (half - first_budget) + (half - second_budget);
                        assert_eq!(
                            first, second,
                            "ORACLE: repeated reads of {:?} disagree",
                            entry.name
                        );
                    }
                }
            }
        }
    }
}

const BLOCK: usize = 4096;

struct Base {
    image: Vec<u8>,
    /// The blocks in use, and whether each is a checksummed object.
    blocks: Vec<(usize, bool)>,
}

static BASE: LazyLock<Base> = LazyLock::new(|| {
    let mut inner = ApfsNode::directory();
    for i in 0..40 {
        let name = format!("entry number {i:02}.txt");
        inner = inner
            .with_child(&name, ApfsNode::file(name.as_bytes()))
            .unwrap();
    }
    let root = ApfsNode::directory()
        .with_child("dir", inner)
        .and_then(|root| root.with_child("data.bin", ApfsNode::file(vec![0x5A; 3 * BLOCK + 7])))
        .and_then(|root| root.with_child("empty", ApfsNode::file(Vec::new())))
        .and_then(|root| root.with_child("link", ApfsNode::symlink("dir/entry number 01.txt")))
        .unwrap();
    let mut dev = MemDevice::new(vec![0; 1 << 20], BlockSize::new(512).unwrap());
    format(&mut dev, &ApfsOptions::new().with_root(root)).unwrap();
    let image = dev.into_inner();
    let blocks = image
        .chunks_exact(BLOCK)
        .enumerate()
        .filter(|(_, block)| block.iter().any(|&byte| byte != 0))
        .map(|(index, block)| (index, verify_object(block).is_ok()))
        .collect();
    Base { image, blocks }
});

fn patched(mut data: &[u8]) -> Vec<u8> {
    let Base { image, blocks } = &*BASE;
    let mut image = image.clone();
    while let [block, low, high, len, rest @ ..] = data {
        let start = blocks[usize::from(*block) % blocks.len()].0 * BLOCK
            + usize::from(u16::from_le_bytes([*low, *high])) % BLOCK;
        let len = usize::from(*len).min(rest.len()).min(image.len() - start);
        let (bytes, next) = rest.split_at(len);
        image[start..start + len].copy_from_slice(bytes);
        data = next;
    }
    for &(index, _) in blocks.iter().filter(|(_, object)| *object) {
        let block = &mut image[index * BLOCK..][..BLOCK];
        let sum = fletcher64(block).unwrap();
        block[..8].copy_from_slice(&sum.to_le_bytes());
    }
    image
}

fn walk(data: Vec<u8>) {
    let mut data = data;
    data.resize(data.len().next_multiple_of(512), 0);
    let dev = MemDevice::new(data, BlockSize::new(512).unwrap());
    let Ok(mut fs) = ApfsFs::mount(dev, MountOptions::new()) else {
        return;
    };
    let _ = fs.statfs();
    let mut buf = [0u8; 4096];
    let mut budget = 500u32;
    let mut stack = vec![(fs.root(), 0u32)];
    while let Some((dir, depth)) = stack.pop() {
        let mut cursor = DirCursor::START;
        while let Ok(Some(entry)) = fs.readdir(dir, cursor) {
            if budget == 0 {
                return;
            }
            budget -= 1;
            cursor = entry.next_cursor();
            let _ = fs.lookup(dir, entry.name());
            let _ = fs.stat(entry.node());
            let _ = fs.xattrs(entry.node(), |_, _| {});
            match entry.file_type() {
                FileType::Dir if depth < 32 => stack.push((entry.node(), depth + 1)),
                FileType::Symlink => {
                    let _ = fs.readlink(entry.node(), &mut buf);
                }
                _ => {
                    let _ = fs.read(entry.node(), 0, &mut buf);
                    let _ = fs.read(entry.node(), 4096, &mut buf);
                }
            }
        }
    }
}

fuzz_target!(|data: &[u8]| {
    let image = match data.get(32..36) {
        Some(b"NXSB") => data.to_vec(),
        _ => patched(data),
    };
    drive(&image);
    walk(image);
});
