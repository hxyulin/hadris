use super::*;

pub const BLOCK_COUNT: usize = 4096;
/// Blocks 0 to 93, without 62 and 63.
pub const USED: usize = 92;
/// One internal pool block holds the chunk-info block and one the bitmap.
pub const POOL_BITMAP: usize = 72;
pub const CIB: usize = 88;
pub const BITMAP: usize = 89;
pub const ORIGINAL: &[u8] = b"original file contents";

pub fn image() -> Vec<u8> {
    let mut image = vec![0; BLOCK_COUNT * BLOCK];
    let mut store = |address: usize, bytes: Vec<u8>| {
        image[address * BLOCK..(address + 1) * BLOCK].copy_from_slice(&bytes);
    };
    let w32 = |b: &mut [u8], at, n: u32| put(b, at, &n.to_le_bytes());
    let w64 = |b: &mut [u8], at, n: u64| put(b, at, &n.to_le_bytes());
    let physical = 0x4000_0000;
    let ephemeral = 0x8000_0000;
    let tree = |address, subtype, fixed, flags, records: &[Entry]| {
        let mut b = btree_node(address, true, true, 0, fixed, flags, false, records);
        w32(&mut b, 24, physical | 2);
        w32(&mut b, 28, subtype);
        seal(b)
    };
    let mut data = vec![0; BLOCK];
    data[..ORIGINAL.len()].copy_from_slice(ORIGINAL);
    store(61, data);
    let mut bitmap = vec![0; BLOCK];
    bitmap[..11].fill(0xff);
    bitmap[62 / 8] = 0x3f;
    bitmap[88 / 8] = 0x3f;
    store(BITMAP, bitmap);
    let mut pool_bitmap = vec![0; BLOCK];
    pool_bitmap[0] = 0b11;
    store(POOL_BITMAP, pool_bitmap);
    let mut cib = object(CIB as u64, 1, physical | 7);
    w32(&mut cib, 36, 1);
    w64(&mut cib, 40, 1);
    w32(&mut cib, 56, BLOCK_COUNT as u32);
    w32(&mut cib, 60, (BLOCK_COUNT - USED) as u32);
    w64(&mut cib, 64, BITMAP as u64);
    store(CIB, seal(cib));
    let mut reference = (1_u64 | (1_u64 << 60)).to_le_bytes().to_vec();
    reference.extend_from_slice(&16_u64.to_le_bytes());
    reference.extend_from_slice(&1_u32.to_le_bytes());
    store(
        64,
        tree(64, 15, None, 0x10 | 0x40, &[(fs_key(61, 2), reference)]),
    );
    store(65, tree(65, 16, None, 0x10, &[]));
    let mut root = inode_entry(2, 2, 0o040755, 0);
    root.1.truncate(92);
    w64(&mut root.1, 0, 1);
    let mut file = inode_entry(16, 16, 0o100644, ORIGINAL.len() as u64);
    put(&mut file.1, 94, &40_u16.to_le_bytes());
    file.1[97] = 0x20;
    w64(&mut file.1, 108, BLOCK as u64);
    let mut root_name = drec_entry_bytes(1, b"root", 2, false);
    put(&mut root_name.1, 16, &4_u16.to_le_bytes());
    let records = [
        root_name,
        root,
        drec_entry_bytes(2, b"existing", 16, false),
        file,
        (fs_key(16, 6), 1_u32.to_le_bytes().to_vec()),
        extent_entry(16, BLOCK as u64, 61),
    ];
    let mut fs = tree(1027, 14, None, 0x40, &records);
    w32(&mut fs, 24, 2);
    store(66, seal(fs));
    for (address, root_address, entries) in [
        (67, 68, vec![omap_entry(1027, 1, 66, 0)]),
        (70, 71, vec![omap_entry(1026, 1, 69, 0)]),
    ] {
        let mut omap = object(address, 1, physical | 11);
        w32(&mut omap, 40, physical | 2);
        w64(&mut omap, 48, root_address);
        store(address as usize, seal(omap));
        store(
            root_address as usize,
            tree(root_address, 11, Some((16, 16)), 0x10, &entries),
        );
    }
    let mut volume = object(1026, 1, 13);
    put(&mut volume, 32, b"APSB");
    w64(&mut volume, 88, 6);
    w32(&mut volume, 116, 2);
    w32(&mut volume, 120, physical | 2);
    w32(&mut volume, 124, physical | 2);
    for (at, value) in [
        (128, 67),
        (136, 1027),
        (144, 64),
        (152, 65),
        (176, 17),
        (184, 1),
        (224, 6),
        (264, 1),
    ] {
        w64(&mut volume, at, value);
    }
    put(&mut volume, 704, b"write-test");
    store(69, seal(volume));
    let mut sm = object(1024, 1, ephemeral | 5);
    for (at, value) in [
        (32, BLOCK as u32),
        (36, 32768),
        (40, 126),
        (44, 507),
        (64, 1),
        (80, 2568),
        (128, 2576),
        (148, 16),
        (160, 1),
        (164, 16),
        (320, 1 | (15 << 16)),
        (324, 2520),
        (328, 2528),
        (332, 2536),
        (336, 1),
        (340, 2520),
    ] {
        w32(&mut sm, at, value);
    }
    for (at, value) in [
        (48, BLOCK_COUNT as u64),
        (56, 1),
        (72, (BLOCK_COUNT - USED) as u64),
        (152, 6),
        (168, POOL_BITMAP as u64),
        (176, 88),
        (2520, 1),
        (2568, CIB as u64),
    ] {
        w64(&mut sm, at, value);
    }
    for slot in 0..16_u16 {
        let next = if matches!(slot, 0 | 15) {
            u16::MAX
        } else {
            slot + 1
        };
        put(&mut sm, 2536 + usize::from(slot) * 2, &next.to_le_bytes());
    }
    store(9, seal(sm));
    let mut reaper = object(1025, 1, ephemeral | 17);
    w64(&mut reaper, 32, 1);
    w32(&mut reaper, 64, 1);
    w32(&mut reaper, 108, (BLOCK - 112) as u32);
    store(10, seal(reaper));
    let mut map = object(1, 1, physical | 12);
    w32(&mut map, 32, 1);
    w32(&mut map, 36, 2);
    for (index, kind, oid, address) in [(0, 5, 1024, 9), (1, 17, 1025, 10)] {
        let at = 40 + index * 40;
        w32(&mut map, at, ephemeral | kind);
        w32(&mut map, at + 8, BLOCK as u32);
        w64(&mut map, at + 24, oid);
        w64(&mut map, at + 32, address);
    }
    store(1, seal(map));
    let mut nx = object(1, 1, ephemeral | 1);
    put(&mut nx, 32, b"NXSB");
    for (at, value) in [
        (36, BLOCK as u32),
        (104, 8),
        (108, 52),
        (128, 2),
        (132, 2),
        (140, 2),
        (148, 2),
        (180, 1),
    ] {
        w32(&mut nx, at, value);
    }
    for (at, value) in [
        (40, BLOCK_COUNT as u64),
        (64, 2),
        (88, 1028),
        (96, 2),
        (112, 1),
        (120, 9),
        (152, 1024),
        (160, 70),
        (168, 1025),
        (184, 1026),
    ] {
        w64(&mut nx, at, value);
    }
    let nx = seal(nx);
    store(2, nx.clone());
    store(0, nx);
    image
}

/// Object identifiers of the free-queue trees in [`macos_image`].
pub const QUEUES: [u64; 2] = [1028, 1029];
/// A free block that the main free queue of [`macos_image`] holds.
pub const QUEUED: usize = 200;
/// The leaf of the main free queue that holds [`QUEUED`].
pub const QUEUE_LEAF: usize = 14;
pub const FINDER_INFO: [u8; 32] = [7; 32];

/// Changes `block` of `image` and updates its checksum.
pub fn edit(image: &mut [u8], block: usize, change: impl FnOnce(&mut Vec<u8>)) {
    let range = block * BLOCK..(block + 1) * BLOCK;
    let mut bytes = image[range.clone()].to_vec();
    change(&mut bytes);
    image[range].copy_from_slice(&seal(bytes));
}

/// [`image`] with what macOS adds to a volume: a feature flag, newer volume
/// fields, embedded attributes, an emptied file that keeps its stream, adjacent
/// extents sharing a reference, blocks in both free queues, one of them two
/// levels deep, and a checkpoint map that takes two blocks.
pub fn macos_image() -> Vec<u8> {
    let mut image = image();
    let w32 = |b: &mut [u8], at, n: u32| put(b, at, &n.to_le_bytes());
    let w64 = |b: &mut [u8], at, n: u64| put(b, at, &n.to_le_bytes());
    let ephemeral = 0x8000_0000;

    let mut root = inode_entry(2, 2, 0o040755, 0);
    root.1.truncate(92);
    w64(&mut root.1, 0, 1);
    w32(&mut root.1, 56, 3);
    let file = |id, size: u64| {
        let mut file = inode_entry(id, id, 0o100644, size);
        put(&mut file.1, 94, &40_u16.to_le_bytes());
        file.1[97] = 0x20;
        w64(&mut file.1, 108, size.next_multiple_of(BLOCK as u64));
        file
    };
    let mut tagged = file(16, ORIGINAL.len() as u64);
    w64(&mut tagged.1, 48, 0x8100);
    let mut finder_info = fs_key(16, 4);
    finder_info.extend_from_slice(&21_u16.to_le_bytes());
    finder_info.extend_from_slice(b"com.apple.FinderInfo\0");
    let stream = |id| (fs_key(id, 6), 1_u32.to_le_bytes().to_vec());
    let mut root_name = drec_entry_bytes(1, b"root", 2, false);
    put(&mut root_name.1, 16, &4_u16.to_le_bytes());
    let mut second = extent_entry(17, BLOCK as u64, 94);
    w64(&mut second.0, 8, BLOCK as u64);
    let records = [
        root_name,
        root,
        drec_entry_bytes(2, b"emptied", 18, false),
        drec_entry_bytes(2, b"existing", 16, false),
        drec_entry_bytes(2, b"swapped", 17, false),
        tagged,
        (finder_info, [&[2, 0, 32, 0][..], &FINDER_INFO].concat()),
        stream(16),
        extent_entry(16, BLOCK as u64, 61),
        file(17, 2 * BLOCK as u64),
        stream(17),
        extent_entry(17, BLOCK as u64, 95),
        second,
        file(18, 0),
        stream(18),
    ];
    edit(&mut image, 66, |b| {
        *b = btree_node(1027, true, true, 0, None, 0x42, false, &records);
        w32(b, 28, 14);
    });
    let reference = |block, count: u64, owner: u64| {
        let mut value = (count | (1 << 60)).to_le_bytes().to_vec();
        value.extend_from_slice(&owner.to_le_bytes());
        value.extend_from_slice(&1_u32.to_le_bytes());
        (fs_key(block, 2), value)
    };
    edit(&mut image, 64, |b| {
        let references = [reference(61, 1, 16), reference(94, 2, 17)];
        *b = btree_node(64, true, true, 0, None, 0x52, false, &references);
        w32(b, 24, 0x4000_0002);
        w32(b, 28, 15);
    });
    image[94 * BLOCK..95 * BLOCK].fill(b'2');
    image[95 * BLOCK..96 * BLOCK].fill(b'1');

    edit(&mut image, 69, |b| {
        for (at, value) in [
            (40, 2),
            (88, 8),
            (176, 19),
            (184, 3),
            (984, 16),
            (992, 1),
            (1040, 0x4000_0002_4000_0002),
            (1056, 1),
            (1064, 0x2_0000_0010),
            (1104, 2),
            (1120, 1),
            (1128, 12),
        ] {
            w64(b, at, value);
        }
    });

    let queued = |block: u64, count: Option<u64>| {
        let key = [1_u64.to_le_bytes(), block.to_le_bytes()].concat();
        (key, count.map_or(Vec::new(), |n| n.to_le_bytes().to_vec()))
    };
    let child = |entry: &Entry, oid: u64| (entry.0.clone(), oid.to_le_bytes().to_vec());
    let pair = queued(62, Some(2));
    let ghost = queued(QUEUED as u64, None);
    let index = [child(&pair, 1030), child(&ghost, 1031)];
    for (block, oid, root, leaf, records) in [
        (11, QUEUES[0], true, true, &[queued(90, Some(2))][..]),
        (12, QUEUES[1], true, false, &index),
        (13, 1030, false, true, &[pair]),
        (QUEUE_LEAF, 1031, false, true, &[ghost]),
    ] {
        edit(&mut image, block, |b| {
            let fixed = Some((16, 8));
            *b = btree_node(
                oid,
                root,
                leaf,
                u16::from(!leaf),
                fixed,
                0xe,
                false,
                records,
            );
            w32(b, 24, ephemeral | if root { 2 } else { 3 });
            w32(b, 28, 9);
            if block == QUEUE_LEAF {
                put(b, 58, &u16::MAX.to_le_bytes());
            }
        });
    }
    image[POOL_BITMAP * BLOCK] = 0b1111;
    for block in [62, 63, 94, 95, QUEUED] {
        image[BITMAP * BLOCK + block / 8] |= 1 << (block % 8);
    }
    let free = (BLOCK_COUNT - USED - 5) as u64;
    edit(&mut image, CIB, |b| w32(b, 60, free as u32));
    edit(&mut image, 9, |b| {
        for (at, value) in [
            (72, free),
            (200, 2),
            (208, QUEUES[0]),
            (216, 1),
            (224, 1),
            (240, 3),
            (248, QUEUES[1]),
            (256, 1),
            (264, 4),
        ] {
            w64(b, at, value);
        }
    });

    let superblock = image[2 * BLOCK..3 * BLOCK].to_vec();
    let map = |block: u64, last, objects: [(u32, u32, u64, u64); 3]| {
        let mut b = object(block, 1, 0x4000_000c);
        w32(&mut b, 32, last);
        w32(&mut b, 36, 3);
        for (at, (kind, subtype, oid, address)) in (40..).step_by(40).zip(objects) {
            w32(&mut b, at, ephemeral | kind);
            w32(&mut b, at + 4, subtype);
            w32(&mut b, at + 8, BLOCK as u32);
            w64(&mut b, at + 24, oid);
            w64(&mut b, at + 32, address);
        }
        b
    };
    edit(&mut image, 1, |b| {
        *b = map(
            1,
            0,
            [(5, 0, 1024, 9), (17, 0, 1025, 10), (2, 9, QUEUES[0], 11)],
        );
    });
    edit(&mut image, 2, |b| {
        *b = map(
            2,
            1,
            [
                (2, 9, QUEUES[1], 12),
                (3, 9, 1030, 13),
                (3, 9, 1031, QUEUE_LEAF as u64),
            ],
        );
    });
    for block in [0, 3] {
        edit(&mut image, block, |b| {
            b.copy_from_slice(&superblock);
            w64(b, 88, 1032);
            for (at, value) in [(128, 3), (132, 6), (140, 3), (148, 6)] {
                w32(b, at, value);
            }
        });
    }
    image
}
