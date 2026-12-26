#![no_main]
//! Fuzz the APFS reader and experimental writable/encrypted/snapshot/compressed
//! paths: open an arbitrary container, walk every volume's directories, read
//! files (including decmpfs/zlib/LZVN/LZFSE), resolve symlinks, probe snapshot
//! and password mounts, and run bounded mutations when a container mounts
//! writable. Arbitrary bytes must never panic, abort or OOM.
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
use hadris_apfs::types::volume::APFS_FS_UNENCRYPTED;
use hadris_apfs::types::{FileExtentRecord, InodeRecord, OwnedEntry};
use hadris_apfs::{ApfsNode, ApfsOptions, SnapshotSelector, VolumeSelector};
use hadris_fs::{
    DirCursor, ErrorKind, FileType, MountOptions, Name, Permissions, RenameMode, SetAttr,
};
use hadris_io::Cursor;
use hadris_storage::sync::StreamDevice;
use hadris_storage::{BlockSize, MemDevice};

type Apfs<'a> = Container<StreamDevice<hadris_storage::ReadOnly<Cursor<'a>>>>;

const BYTE_BUDGET: usize = 64 * 1024 * 1024;
const FULL_READS: u32 = 16;
const BLOCK: usize = 4096;
const MAX_WRITE_OPS: usize = 6;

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

fn drive(data: &[u8]) -> (bool, Vec<(u32, [u8; 16], Vec<u64>)>) {
    let mut encrypted_hint = false;
    let mut volume_meta = Vec::new();
    let Ok(mut container) = Container::open(StreamDevice::with_block_count(
        hadris_storage::ReadOnly::new(Cursor::new(data)),
        BlockSize::new(512).unwrap(),
        data.len() as u64 / 512,
    )) else {
        return (encrypted_hint, volume_meta);
    };
    let Ok(latest) = container.latest_superblock() else {
        return (encrypted_hint, volume_meta);
    };
    if latest.flags & 4 != 0 {
        encrypted_hint = true;
    }
    let Ok(volumes) = container.volume_superblocks(&latest) else {
        return (encrypted_hint, volume_meta);
    };

    let mut budget: u32 = 2_000;
    let mut bytes = BYTE_BUDGET;
    let mut full_reads = FULL_READS;
    for volume in volumes.iter().take(4) {
        if volume.flags & APFS_FS_UNENCRYPTED == 0 {
            encrypted_hint = true;
        }
        let mut snap_xids = Vec::new();
        if volume.snapshot_metadata_tree_oid != 0 {
            if let Ok(entries) = container.btree_leaf_entries(volume.snapshot_metadata_tree_oid) {
                for entry in entries.iter().take(4) {
                    if entry.key.len() >= 8 {
                        let raw = u64::from_le_bytes(entry.key[..8].try_into().unwrap());
                        let xid = raw & 0x0fff_ffff_ffff_ffff;
                        if xid != 0 {
                            snap_xids.push(xid);
                        }
                    }
                }
            }
        }
        volume_meta.push((volume.fs_index, volume.volume_id, snap_xids));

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
                    return (encrypted_hint, volume_meta);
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
                            let _ = container.file_size(volume, entry.file_id);
                            if let Ok(head) = container.read_file(volume, entry.file_id, 65_536) {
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
    (encrypted_hint, volume_meta)
}

struct Base {
    image: Vec<u8>,
    blocks: Vec<(usize, bool)>,
}

impl Base {
    fn from_image(image: Vec<u8>) -> Self {
        let blocks = image
            .chunks_exact(BLOCK)
            .enumerate()
            .filter(|(_, block)| block.iter().any(|&byte| byte != 0))
            .map(|(index, block)| (index, verify_object(block).is_ok()))
            .collect();
        Self { image, blocks }
    }
}

fn put(block: &mut [u8], offset: usize, bytes: &[u8]) {
    block[offset..offset + bytes.len()].copy_from_slice(bytes);
}

fn obj(oid: u64, xid: u64, kind: u32) -> Vec<u8> {
    let mut block = vec![0u8; BLOCK];
    put(&mut block, 8, &oid.to_le_bytes());
    put(&mut block, 16, &xid.to_le_bytes());
    put(&mut block, 24, &kind.to_le_bytes());
    block
}

fn seal(mut block: Vec<u8>) -> Vec<u8> {
    let checksum = fletcher64(&block).unwrap();
    put(&mut block, 0, &checksum.to_le_bytes());
    block
}

fn btree_leaf(
    oid: u64,
    xid: u64,
    fixed: Option<(u32, u32)>,
    tree_flags: u32,
    entries: &[(Vec<u8>, Vec<u8>)],
) -> Vec<u8> {
    let mut block = obj(oid, xid, 2);
    let mut flags = 3u16;
    if fixed.is_some() {
        flags |= 4;
    }
    put(&mut block, 32, &flags.to_le_bytes());
    put(&mut block, 36, &(entries.len() as u32).to_le_bytes());
    let toc_entry = if fixed.is_some() { 4 } else { 8 };
    put(
        &mut block,
        42,
        &((entries.len() * toc_entry) as u16).to_le_bytes(),
    );
    let data_start = 56;
    let value_end = BLOCK - data_start - 40;
    let key_start = entries.len() * toc_entry;
    let mut key_off = 0;
    let mut value_off = 0;
    for (i, (key, value)) in entries.iter().enumerate() {
        value_off += value.len();
        let toc = data_start + i * toc_entry;
        if fixed.is_some() {
            put(&mut block, toc, &(key_off as u16).to_le_bytes());
            put(&mut block, toc + 2, &(value_off as u16).to_le_bytes());
        } else {
            put(&mut block, toc, &(key_off as u16).to_le_bytes());
            put(&mut block, toc + 2, &(key.len() as u16).to_le_bytes());
            put(&mut block, toc + 4, &(value_off as u16).to_le_bytes());
            put(&mut block, toc + 6, &(value.len() as u16).to_le_bytes());
        }
        put(&mut block, data_start + key_start + key_off, key);
        put(&mut block, data_start + value_end - value_off, value);
        key_off += key.len();
    }
    let info = BLOCK - 40;
    let (ks, vs) = fixed.unwrap_or((0, 0));
    put(&mut block, info, &tree_flags.to_le_bytes());
    put(&mut block, info + 4, &(BLOCK as u32).to_le_bytes());
    put(&mut block, info + 8, &ks.to_le_bytes());
    put(&mut block, info + 12, &vs.to_le_bytes());
    seal(block)
}

fn omap_kv(oid: u64, xid: u64, addr: u64) -> (Vec<u8>, Vec<u8>) {
    let mut k = oid.to_le_bytes().to_vec();
    k.extend_from_slice(&xid.to_le_bytes());
    let mut v = 0u32.to_le_bytes().to_vec();
    v.extend_from_slice(&(BLOCK as u32).to_le_bytes());
    v.extend_from_slice(&addr.to_le_bytes());
    (k, v)
}

fn fs_key(id: u64, ty: u64) -> Vec<u8> {
    (id | (ty << 60)).to_le_bytes().to_vec()
}

fn inode_kv(
    id: u64,
    private_id: u64,
    mode: u16,
    compressed: bool,
    size: u64,
) -> (Vec<u8>, Vec<u8>) {
    let mut v = vec![0u8; 92];
    put(&mut v, 0, &2u64.to_le_bytes());
    put(&mut v, 8, &private_id.to_le_bytes());
    put(&mut v, 56, &1i32.to_le_bytes());
    if compressed {
        put(&mut v, 68, &0x20u32.to_le_bytes());
    }
    put(&mut v, 80, &mode.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&0u16.to_le_bytes());
    v.extend_from_slice(&[8, 0]);
    v.extend_from_slice(&40u16.to_le_bytes());
    let mut dstream = vec![0u8; 40];
    put(&mut dstream, 0, &size.to_le_bytes());
    v.extend_from_slice(&dstream);
    (fs_key(id, 3), v)
}

fn drec_kv(parent: u64, name: &str, file_id: u64) -> (Vec<u8>, Vec<u8>) {
    let mut k = fs_key(parent, 9);
    k.extend_from_slice(&((name.len() + 1) as u16).to_le_bytes());
    k.extend_from_slice(name.as_bytes());
    k.push(0);
    let mut v = file_id.to_le_bytes().to_vec();
    v.extend_from_slice(&0u64.to_le_bytes());
    v.extend_from_slice(&8u16.to_le_bytes());
    (k, v)
}

fn xattr_kv(id: u64, name: &str, flags: u16, data: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut k = fs_key(id, 4);
    k.extend_from_slice(&((name.len() + 1) as u16).to_le_bytes());
    k.extend_from_slice(name.as_bytes());
    k.push(0);
    let mut v = flags.to_le_bytes().to_vec();
    v.extend_from_slice(&(data.len() as u16).to_le_bytes());
    v.extend_from_slice(data);
    (k, v)
}

fn extent_kv(private_id: u64, len: u64, phys: u64) -> (Vec<u8>, Vec<u8>) {
    let mut k = fs_key(private_id, 8);
    k.extend_from_slice(&0u64.to_le_bytes());
    let mut v = len.to_le_bytes().to_vec();
    v.extend_from_slice(&phys.to_le_bytes());
    v.extend_from_slice(&0u64.to_le_bytes());
    (k, v)
}

fn decmpfs_attr(method: u32, size: u64, payload: &[u8]) -> Vec<u8> {
    let mut attr = b"fpmc".to_vec();
    attr.extend_from_slice(&method.to_le_bytes());
    attr.extend_from_slice(&size.to_le_bytes());
    attr.extend_from_slice(payload);
    attr
}

fn build_compressed_snapshot_template() -> Base {
    const BLOCKS: usize = 24;
    const VOL_OID: u64 = 1026;
    const FS_OID: u64 = 1027;
    let mut image = vec![0u8; BLOCKS * BLOCK];
    let mut write_block = |idx: usize, data: Vec<u8>| {
        image[idx * BLOCK..(idx + 1) * BLOCK].copy_from_slice(&data);
    };

    let mut sb = obj(1, 5, 1);
    put(&mut sb, 32, b"NXSB");
    put(&mut sb, 36, &(BLOCK as u32).to_le_bytes());
    put(&mut sb, 40, &(BLOCKS as u64).to_le_bytes());
    put(&mut sb, 96, &6u64.to_le_bytes());
    put(&mut sb, 152, &1u64.to_le_bytes());
    put(&mut sb, 160, &1u64.to_le_bytes());
    put(&mut sb, 184, &VOL_OID.to_le_bytes());
    put(&mut sb, 1264, &4u64.to_le_bytes());
    write_block(0, seal(sb));

    let mut comap = obj(1, 5, 11);
    put(&mut comap, 48, &2u64.to_le_bytes());
    write_block(1, seal(comap));
    write_block(
        2,
        btree_leaf(2, 5, Some((16, 16)), 0x10, &[omap_kv(VOL_OID, 5, 3)]),
    );

    let mut vol = obj(VOL_OID, 5, 13);
    put(&mut vol, 32, b"APSB");
    put(&mut vol, 128, &4u64.to_le_bytes());
    put(&mut vol, 136, &FS_OID.to_le_bytes());
    put(&mut vol, 144, &11u64.to_le_bytes());
    put(&mut vol, 152, &10u64.to_le_bytes());
    put(&mut vol, 264, &1u64.to_le_bytes());
    put(&mut vol, 704, b"CompSnap\0");
    write_block(3, seal(vol));

    let mut vomap = obj(4, 5, 11);
    put(&mut vomap, 36, &1u32.to_le_bytes());
    put(&mut vomap, 44, &0x4000_0002u32.to_le_bytes());
    put(&mut vomap, 48, &5u64.to_le_bytes());
    put(&mut vomap, 56, &13u64.to_le_bytes());
    put(&mut vomap, 64, &1u64.to_le_bytes());
    write_block(4, seal(vomap));
    write_block(
        5,
        btree_leaf(
            5,
            5,
            Some((16, 16)),
            0x10,
            &[omap_kv(FS_OID, 1, 7), omap_kv(FS_OID, 5, 6)],
        ),
    );

    // Valid zlib("hello"), LZVN raw-stored ("hello"), and LZFSE uncompressed ("hello")
    let zlib_hello: &[u8] = &[
        0x78, 0x9c, 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x07, 0x00, 0x06, 0x2c, 0x02, 0x15,
    ];
    let lzvn_hello: &[u8] = b"\x06hello";
    let mut lzfse_hello = b"bvx-\x05\x00\x00\x00hello".to_vec();
    lzfse_hello.extend_from_slice(b"bvx$");

    // Resource fork for method 12 (offset table + single LZFSE block)
    let mut rfork = Vec::new();
    rfork.extend_from_slice(&8u32.to_le_bytes());
    rfork.extend_from_slice(&((8 + lzfse_hello.len()) as u32).to_le_bytes());
    rfork.extend_from_slice(&lzfse_hello);
    let mut rfork_block = vec![0u8; BLOCK];
    rfork_block[..rfork.len()].copy_from_slice(&rfork);
    write_block(14, rfork_block);

    let mut rfork_stream = [0u8; 48];
    put(&mut rfork_stream, 0, &200u64.to_le_bytes());
    put(&mut rfork_stream, 8, &(rfork.len() as u64).to_le_bytes());

    let mut live_records = vec![
        inode_kv(2, 2, 0o040755, false, 0),
        drec_kv(2, "stored.txt", 16),
        drec_kv(2, "zlib.txt", 17),
        drec_kv(2, "lzvn.txt", 18),
        drec_kv(2, "lzfse.txt", 19),
        drec_kv(2, "rfork.txt", 20),
        inode_kv(16, 100, 0o100644, true, 5),
        xattr_kv(16, "com.apple.decmpfs", 2, &decmpfs_attr(1, 5, b"hello")),
        inode_kv(17, 101, 0o100644, true, 5),
        xattr_kv(17, "com.apple.decmpfs", 2, &decmpfs_attr(3, 5, zlib_hello)),
        inode_kv(18, 102, 0o100644, true, 5),
        xattr_kv(18, "com.apple.decmpfs", 2, &decmpfs_attr(7, 5, lzvn_hello)),
        inode_kv(19, 103, 0o100644, true, 5),
        xattr_kv(
            19,
            "com.apple.decmpfs",
            2,
            &decmpfs_attr(11, 5, &lzfse_hello),
        ),
        inode_kv(20, 104, 0o100644, true, 5),
        xattr_kv(20, "com.apple.decmpfs", 2, &decmpfs_attr(12, 5, &[])),
        xattr_kv(20, "com.apple.ResourceFork", 1, &rfork_stream),
        extent_kv(200, BLOCK as u64, 14),
    ];
    live_records.sort_by_key(|(k, _)| {
        let raw = u64::from_le_bytes(k[..8].try_into().unwrap());
        (raw & 0x0fff_ffff_ffff_ffff, raw >> 60)
    });
    write_block(6, btree_leaf(FS_OID, 5, None, 0, &live_records));

    let mut snap_records = vec![
        inode_kv(2, 2, 0o040755, false, 0),
        drec_kv(2, "old.txt", 16),
        inode_kv(16, 100, 0o100644, true, 5),
        xattr_kv(16, "com.apple.decmpfs", 2, &decmpfs_attr(3, 5, zlib_hello)),
    ];
    snap_records.sort_by_key(|(k, _)| {
        let raw = u64::from_le_bytes(k[..8].try_into().unwrap());
        (raw & 0x0fff_ffff_ffff_ffff, raw >> 60)
    });
    write_block(7, btree_leaf(FS_OID, 1, None, 0, &snap_records));

    // Snapshot volume superblock at block 12 (xid 1)
    let mut snap_vol = obj(12, 1, 13);
    put(&mut snap_vol, 32, b"APSB");
    put(&mut snap_vol, 128, &4u64.to_le_bytes());
    put(&mut snap_vol, 136, &FS_OID.to_le_bytes());
    put(&mut snap_vol, 264, &1u64.to_le_bytes());
    put(&mut snap_vol, 704, b"CompSnap\0");
    write_block(12, seal(snap_vol));

    // Empty extentref tree at block 11
    let mut extref = btree_leaf(11, 5, Some((8, 20)), 0x10, &[]);
    put(&mut extref, 24, &0x4000_0002u32.to_le_bytes());
    put(&mut extref, 28, &0x0fu32.to_le_bytes());
    write_block(11, seal(extref));

    // Snapshot metadata tree at block 10
    let mut meta_val = vec![0u8; 50];
    put(&mut meta_val, 0, &11u64.to_le_bytes());
    put(&mut meta_val, 8, &12u64.to_le_bytes());
    put(&mut meta_val, 40, &0x4000_0002u32.to_le_bytes());
    put(&mut meta_val, 48, &7u16.to_le_bytes());
    meta_val.extend_from_slice(b"before\0");
    let mut name_key = fs_key((1 << 60) - 1, 11);
    name_key.extend_from_slice(&7u16.to_le_bytes());
    name_key.extend_from_slice(b"before\0");
    write_block(
        10,
        btree_leaf(
            10,
            5,
            None,
            0x10,
            &[
                (fs_key(1, 1), meta_val),
                (name_key, 1u64.to_le_bytes().to_vec()),
            ],
        ),
    );

    // Object map snapshot tree at block 13
    let mut omap_snap = btree_leaf(
        13,
        5,
        Some((8, 16)),
        0x10,
        &[(1u64.to_le_bytes().to_vec(), vec![0u8; 16])],
    );
    put(&mut omap_snap, 24, &0x4000_0002u32.to_le_bytes());
    put(&mut omap_snap, 28, &0x13u32.to_le_bytes());
    write_block(13, seal(omap_snap));

    Base::from_image(image)
}

fn build_encrypted_template() -> Base {
    let mut base = build_compressed_snapshot_template();
    let image = &mut base.image;
    put(&mut image[0..BLOCK], 1264, &4u64.to_le_bytes());
    put(&mut image[0..BLOCK], 1296, &15u64.to_le_bytes());
    put(&mut image[0..BLOCK], 1304, &1u64.to_le_bytes());
    let sum = fletcher64(&image[0..BLOCK]).unwrap();
    put(&mut image[0..BLOCK], 0, &sum.to_le_bytes());

    put(&mut image[3 * BLOCK..4 * BLOCK], 264, &8u64.to_le_bytes());
    let sum = fletcher64(&image[3 * BLOCK..4 * BLOCK]).unwrap();
    put(&mut image[3 * BLOCK..4 * BLOCK], 0, &sum.to_le_bytes());

    // Place a non-zero block at the keylocker address so patch mutations hit it.
    image[15 * BLOCK] = 1;
    Base::from_image(base.image)
}

static BASES: LazyLock<[Base; 3]> = LazyLock::new(|| {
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
    [
        Base::from_image(dev.into_inner()),
        build_compressed_snapshot_template(),
        build_encrypted_template(),
    ]
});

fn patched(data: &[u8]) -> Vec<u8> {
    let (&selector, mut data) = data.split_first().unwrap_or((&0, &[]));
    let Base { image, blocks } = &BASES[usize::from(selector) % BASES.len()];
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

fn walk_fs(fs: &mut ApfsFs<MemDevice<Vec<u8>>>, mut budget: u32, max_depth: u32) {
    let _ = fs.statfs();
    let mut buf = [0u8; 8192];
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
                FileType::Dir if depth < max_depth => stack.push((entry.node(), depth + 1)),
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

fn exercise_writable(image: &[u8], ops: &[u8]) {
    let dev = MemDevice::new(image.to_vec(), BlockSize::new(512).unwrap());
    let Ok(mut fs) = ApfsFs::mount_writable(dev, MountOptions::new().with_node_limit(128)) else {
        return;
    };
    let root = fs.root();
    let mut nodes = vec![root];
    let names = [
        Name::new("fuzz_a"),
        Name::new("fuzz_b"),
        Name::new("fuzz_dir"),
        Name::new("fuzz_c"),
    ];
    for chunk in ops.chunks(4).take(MAX_WRITE_OPS) {
        let op = chunk[0] % 8;
        let name = names[usize::from(chunk.get(1).copied().unwrap_or(0)) % names.len()];
        let arg = usize::from(chunk.get(2).copied().unwrap_or(0));
        let arg2 = usize::from(chunk.get(3).copied().unwrap_or(0));
        let target = nodes[arg % nodes.len()];
        match op {
            0 => {
                if let Ok(node) = fs.create(root, name, &SetAttr::new()) {
                    nodes.push(node);
                }
            }
            1 => {
                if let Ok(dir) = fs.mkdir(root, name, &SetAttr::new()) {
                    nodes.push(dir);
                }
            }
            2 => {
                let len = (arg2 * 16).min(4096);
                let payload = vec![chunk[0]; len];
                let _ = fs.write(target, u64::from(arg as u32) * 32, &payload);
            }
            3 => {
                let _ = fs.truncate(target, u64::from(arg2 as u32) * 32);
            }
            4 => {
                let _ = fs.setattr(
                    target,
                    &SetAttr::new().with_permissions(Permissions::new(0o644)),
                );
            }
            5 => {
                let dst = names[(arg + 1) % names.len()];
                let _ = fs.rename(root, name, root, dst, RenameMode::Replace);
            }
            6 => {
                let _ = fs.unlink(root, name);
            }
            _ => {
                let _ = fs.rmdir(root, name);
            }
        }
    }
    let _ = fs.sync();
    if let Ok(dev) = fs.unmount() {
        if let Ok(mut ro) = ApfsFs::mount(dev, MountOptions::new().with_node_limit(128)) {
            walk_fs(&mut ro, 64, 8);
        }
    }
}

fn exercise_fs(
    image: Vec<u8>,
    encrypted_hint: bool,
    volume_meta: &[(u32, [u8; 16], Vec<u64>)],
    raw_input: &[u8],
) {
    let mut image = image;
    image.resize(image.len().next_multiple_of(512), 0);
    let password = &raw_input[..raw_input.len().min(64)];
    let dev = MemDevice::new(image.clone(), BlockSize::new(512).unwrap());
    let opts = MountOptions::new().with_node_limit(256);
    match ApfsFs::mount(dev, opts.clone()) {
        Ok(mut fs) => {
            walk_fs(&mut fs, 500, 32);
            let _ = fs.unmount();
        }
        Err(err) => {
            if err.kind() == ErrorKind::Unsupported || encrypted_hint {
                let dev = err.into_device();
                if let Ok(mut fs) = ApfsFs::mount_with_password(dev, opts.clone(), password, None) {
                    walk_fs(&mut fs, 128, 16);
                }
            }
        }
    }

    if encrypted_hint {
        if let Some(&(index, uuid, _)) = volume_meta.first() {
            let dev = MemDevice::new(image.clone(), BlockSize::new(512).unwrap());
            if let Ok(mut fs) = ApfsFs::mount_volume_with_password(
                dev,
                MountOptions::new().with_node_limit(128),
                VolumeSelector::Index(index),
                password,
                Some(uuid),
            ) {
                walk_fs(&mut fs, 128, 16);
            }
        }
    }

    if let Some(&(index, _, ref xids)) = volume_meta.first() {
        let mut selectors: Vec<SnapshotSelector<'_>> = vec![SnapshotSelector::Name("before")];
        for &xid in xids.iter().take(2) {
            selectors.push(SnapshotSelector::Xid(xid));
        }
        for selector in selectors {
            let dev = MemDevice::new(image.clone(), BlockSize::new(512).unwrap());
            if let Ok(mut snap) = ApfsFs::mount_snapshot(
                dev,
                MountOptions::new().with_node_limit(128),
                Some(VolumeSelector::Index(index)),
                selector,
            ) {
                walk_fs(&mut snap, 128, 16);
            }
        }
    }

    exercise_writable(&image, raw_input);
}

fuzz_target!(|data: &[u8]| {
    let image = match data.get(32..36) {
        Some(b"NXSB") => data.to_vec(),
        _ => patched(data),
    };
    let (encrypted_hint, volume_meta) = drive(&image);
    exercise_fs(image, encrypted_hint, &volume_meta, data);
});
