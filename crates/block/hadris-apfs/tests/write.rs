#![cfg(all(feature = "write", any(feature = "sync", feature = "async")))]

mod common;
#[cfg(feature = "sync")]
#[path = "common/write_fault.rs"]
mod write_fault;
use common::write as fixture;

use common::BLOCK;
use hadris_fs::{ErrorKind, MountOptions, Name, SetAttr};
#[cfg(feature = "sync")]
use hadris_fs::{OpenMode, Permissions, RenameMode};
use hadris_storage::{BlockSize, MemDevice};

fn device(image: Vec<u8>) -> MemDevice<Vec<u8>> {
    MemDevice::new(image, BlockSize::new(BLOCK as u32).unwrap())
}

#[cfg(feature = "sync")]
mod sync {
    use super::*;
    use hadris_apfs::sync::ApfsFs;

    fn reopen(fs: ApfsFs<MemDevice<Vec<u8>>>) -> ApfsFs<MemDevice<Vec<u8>>> {
        ApfsFs::mount_writable(fs.into_container().into_inner(), MountOptions::new()).unwrap()
    }

    #[test]
    fn empty_unicode_file_survives_reopen() {
        let mut fs = ApfsFs::mount_writable(device(fixture::image()), MountOptions::new()).unwrap();
        let root = fs.root();
        let node = fs.create(root, Name::new("δ"), &SetAttr::new()).unwrap();
        let mut fs = reopen(fs);
        assert_eq!(fs.lookup(root, Name::new("δ")).unwrap(), node);
        let stat = fs.stat(node).unwrap();
        assert_eq!(stat.len(), 0);
        assert_eq!(stat.allocated(), 0);
        let mut bytes = [0xff; 8];
        assert_eq!(fs.read(node, 0, &mut bytes).unwrap(), 0);
        assert_eq!(bytes, [0xff; 8]);
    }

    #[test]
    fn mutations_survive_checkpoint_ring_wrap_and_reopen() {
        let mut fs = ApfsFs::mount_writable(device(fixture::image()), MountOptions::new()).unwrap();
        let root = fs.root();
        let original = fs.lookup(root, Name::new("existing")).unwrap();
        let mut bytes = [0; 64];
        let n = fs.read(original, 0, &mut bytes).unwrap();
        assert_eq!(&bytes[..n], fixture::ORIGINAL);
        let dir = fs
            .mkdir(root, Name::new("newdir"), &SetAttr::new())
            .unwrap();
        let file = fs.create(dir, Name::new("file"), &SetAttr::new()).unwrap();
        let payload: Vec<_> = (0..BLOCK * 3 + 17).map(|i| (i % 251) as u8).collect();
        assert_eq!(fs.write(file, 7, &payload).unwrap(), payload.len());
        fs.fsync(file).unwrap();
        fs = reopen(fs);
        let mut actual = vec![0xff; payload.len() + 7];
        assert_eq!(fs.read(file, 0, &mut actual).unwrap(), actual.len());
        assert_eq!(&actual[..7], &[0; 7]);
        assert_eq!(&actual[7..], payload);
        fs.truncate(file, BLOCK as u64 + 3).unwrap();
        fs.truncate(file, BLOCK as u64 * 2).unwrap();
        fs.setattr(
            file,
            &SetAttr::new().with_permissions(Permissions::new(0o600)),
        )
        .unwrap();
        fs.rename(
            dir,
            Name::new("file"),
            root,
            Name::new("renamed"),
            RenameMode::Replace,
        )
        .unwrap();
        fs = reopen(fs);
        assert_eq!(fs.lookup(root, Name::new("renamed")).unwrap(), file);
        assert_eq!(
            fs.lookup(dir, Name::new("file")).unwrap_err().kind(),
            ErrorKind::NotFound
        );
        assert_eq!(fs.stat(file).unwrap().permissions().bits(), 0o600);
        let mut actual = vec![0xff; BLOCK * 2];
        assert_eq!(fs.read(file, 0, &mut actual).unwrap(), BLOCK * 2);
        assert_eq!(&actual[..7], &[0; 7]);
        assert_eq!(&actual[7..BLOCK + 3], &payload[..BLOCK - 4]);
        assert!(actual[BLOCK + 3..].iter().all(|&byte| byte == 0));
        fs.open(file, OpenMode::Read).unwrap();
        assert_eq!(
            fs.unlink(root, Name::new("renamed")).unwrap_err().kind(),
            ErrorKind::Busy
        );
        fs.close(file).unwrap();
        fs.forget(file, u64::MAX);
        fs.unlink(root, Name::new("renamed")).unwrap();
        fs.forget(dir, u64::MAX);
        fs.rmdir(root, Name::new("newdir")).unwrap();
        fs.sync().unwrap();
        fs = reopen(fs);
        assert_eq!(
            fs.lookup(root, Name::new("renamed")).unwrap_err().kind(),
            ErrorKind::NotFound
        );
        assert_eq!(
            fs.lookup(root, Name::new("newdir")).unwrap_err().kind(),
            ErrorKind::NotFound
        );
        let n = fs.read(original, 0, &mut bytes).unwrap();
        assert_eq!(&bytes[..n], fixture::ORIGINAL);
    }

    #[test]
    fn ordinary_mount_never_enables_writes() {
        let mut fs = ApfsFs::mount(device(common::build_image()), MountOptions::new()).unwrap();
        assert_eq!(
            fs.create(fs.root(), Name::new("no"), &SetAttr::new())
                .unwrap_err()
                .kind(),
            ErrorKind::ReadOnly
        );
        assert_eq!(
            fs.into_container().into_inner().into_inner(),
            common::build_image()
        );
    }
    #[test]
    fn unsupported_volume_features_are_rejected_without_writes() {
        for (offset, value) in [(40, 1_u64), (56, 1), (216, 1), (264, 0), (1072, 1)] {
            let mut image = fixture::image();
            let volume = &mut image[69 * BLOCK..70 * BLOCK];
            volume[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
            let checksum = hadris_apfs::types::checksum::fletcher64(volume).unwrap();
            volume[..8].copy_from_slice(&checksum.to_le_bytes());
            let error =
                ApfsFs::mount_writable(device(image.clone()), MountOptions::new()).unwrap_err();
            let (error, device) = error.into_parts();
            assert_eq!(error.kind(), ErrorKind::Unsupported, "offset {offset}");
            assert_eq!(device.into_inner(), image);
        }
    }

    fn seal_block(image: &mut [u8], block: usize) {
        let bytes = &mut image[block * BLOCK..(block + 1) * BLOCK];
        let checksum = hadris_apfs::types::checksum::fletcher64(bytes).unwrap();
        bytes[..8].copy_from_slice(&checksum.to_le_bytes());
    }

    #[test]
    fn live_extent_marked_free_is_rejected_before_writing() {
        let mut image = fixture::image();
        image[fixture::BITMAP * BLOCK + 61 / 8] &= !(1 << (61 % 8));
        let free = (fixture::BLOCK_COUNT - fixture::USED + 1) as u64;
        let cib = fixture::CIB * BLOCK;
        image[cib + 60..cib + 64].copy_from_slice(&(free as u32).to_le_bytes());
        image[9 * BLOCK + 72..9 * BLOCK + 80].copy_from_slice(&free.to_le_bytes());
        seal_block(&mut image, fixture::CIB);
        seal_block(&mut image, 9);
        let (error, device) = ApfsFs::mount_writable(device(image.clone()), MountOptions::new())
            .unwrap_err()
            .into_parts();
        assert_eq!(error.kind(), ErrorKind::Corrupt);
        assert_eq!(device.into_inner(), image);
    }

    #[test]
    fn a_damaged_internal_pool_is_rejected_before_writing() {
        let pool_bitmap = fixture::POOL_BITMAP * BLOCK;
        let spaceman = 9 * BLOCK;
        for (at, value, kind) in [
            (pool_bitmap, 0b001, ErrorKind::Corrupt),
            (pool_bitmap, 0b111, ErrorKind::Corrupt),
            (spaceman + 152, 5, ErrorKind::Unsupported),
            (spaceman + 320, 0, ErrorKind::Unsupported),
            (spaceman + 322, 14, ErrorKind::Unsupported),
            (spaceman + 328, 0xd0, ErrorKind::Unsupported),
            (spaceman + 2528, 1, ErrorKind::Unsupported),
            (spaceman + 2538, 1, ErrorKind::Unsupported),
            (spaceman + 144, 2, ErrorKind::Unsupported),
            (spaceman + 200, 1, ErrorKind::Corrupt),
            (spaceman + 240, 1, ErrorKind::Corrupt),
            (spaceman + 280, 1, ErrorKind::Unsupported),
        ] {
            let mut image = fixture::image();
            image[at] = value;
            seal_block(&mut image, 9);
            let (error, device) =
                ApfsFs::mount_writable(device(image.clone()), MountOptions::new())
                    .unwrap_err()
                    .into_parts();
            assert_eq!(error.kind(), kind, "byte {at} set to {value}");
            assert_eq!(device.into_inner(), image);
        }
    }

    fn contents(fs: &mut ApfsFs<MemDevice<Vec<u8>>>, name: &str) -> Vec<u8> {
        let node = fs.lookup(fs.root(), Name::new(name)).unwrap();
        let mut data = vec![0; fs.stat(node).unwrap().len() as usize];
        let len = data.len();
        assert_eq!(fs.read(node, 0, &mut data).unwrap(), len);
        data
    }

    #[test]
    fn a_volume_laid_out_by_macos_stays_writable() {
        let image = fixture::macos_image();
        let swapped = [[b'1'; BLOCK], [b'2'; BLOCK]].concat();
        let mut fs = ApfsFs::mount_writable(device(image.clone()), MountOptions::new()).unwrap();
        assert_eq!(
            fs.lookup(fs.root(), Name::new("emptied")).unwrap().get(),
            18
        );
        fs = ApfsFs::mount_writable(fs.into_inner(), MountOptions::new()).unwrap();
        assert_eq!(contents(&mut fs, "swapped"), swapped);
        let disk = fs.into_inner().into_inner();
        assert!(disk == image, "mounting changed the container");

        let mut fs = ApfsFs::mount_writable(device(disk), MountOptions::new()).unwrap();
        for round in 0..12 {
            let root = fs.root();
            let emptied = fs.lookup(root, Name::new("emptied")).unwrap();
            fs.write(emptied, round * 5000, &[round as u8; 5000])
                .unwrap();
            fs = reopen(fs);
            assert_eq!(contents(&mut fs, "existing"), fixture::ORIGINAL);
            assert_eq!(contents(&mut fs, "swapped"), swapped);
            let written = contents(&mut fs, "emptied");
            assert_eq!(written.len() as u64, (round + 1) * 5000);
            assert!(written.ends_with(&[round as u8; 5000]));
        }
        let existing = fs.lookup(fs.root(), Name::new("existing")).unwrap();
        let mut info = [0; 32];
        fs.read_xattr(existing, "com.apple.FinderInfo", 0, &mut info)
            .unwrap();
        assert_eq!(info, fixture::FINDER_INFO);

        let mut container = fs.into_container();
        let checkpoint = container.latest_superblock().unwrap();
        let mappings = container.checkpoint_mappings(&checkpoint).unwrap();
        let objects: Vec<_> = mappings
            .iter()
            .map(|m| (m.object_type, m.object_subtype, m.container_identifier))
            .collect();
        assert_eq!(
            objects,
            [
                (0x8000_0005, 0, 1024),
                (0x8000_0011, 0, 1025),
                (0x8000_0002, 9, fixture::QUEUES[0]),
                (0x8000_0002, 9, fixture::QUEUES[1]),
            ]
        );
        let disk = container.into_inner().into_inner();
        let spaceman = &disk[mappings[0].address as usize * BLOCK..][..BLOCK];
        assert_eq!((u64_at(spaceman, 200), u64_at(spaceman, 240)), (0, 0));
        for queue in &mappings[2..] {
            let root = &disk[queue.address as usize * BLOCK..][..BLOCK];
            assert_eq!(&root[36..40], &[0; 4], "records left in the queue");
        }

        let mut fs = ApfsFs::mount_writable(device(disk), MountOptions::new()).unwrap();
        for name in ["emptied", "existing", "swapped"] {
            fs.unlink(fs.root(), Name::new(name)).unwrap();
        }
        reopen(fs);
    }

    #[test]
    fn queued_blocks_are_free_for_the_next_transaction() {
        let mut image = fixture::macos_image();
        let bitmap = fixture::BITMAP * BLOCK;
        image[bitmap..bitmap + fixture::BLOCK_COUNT / 8].fill(0xff);
        // The transaction needs nine blocks, and three of them are queued.
        let spare: Vec<usize> = (300..306).collect();
        for block in &spare {
            image[bitmap + block / 8] &= !(1 << (block % 8));
        }
        fixture::edit(&mut image, fixture::CIB, |b| {
            b[60..64].copy_from_slice(&6_u32.to_le_bytes())
        });
        fixture::edit(&mut image, 9, |b| {
            b[72..80].copy_from_slice(&6_u64.to_le_bytes())
        });
        let mut fs = ApfsFs::mount_writable(device(image), MountOptions::new()).unwrap();
        let node = fs.lookup(fs.root(), Name::new("existing")).unwrap();
        fs.write(node, 0, &[b'x'; 2 * BLOCK]).unwrap();
        let mut fs = reopen(fs);
        assert_eq!(contents(&mut fs, "existing"), [b'x'; 2 * BLOCK]);
    }

    #[test]
    fn a_damaged_free_queue_is_rejected_before_writing() {
        type Damage = fn(&mut Vec<u8>);
        let cases: [(&str, usize, Damage); 6] = [
            ("a queued block is in use", fixture::QUEUE_LEAF, |b| {
                let at = b
                    .windows(8)
                    .position(|w| w == (fixture::QUEUED as u64).to_le_bytes());
                b[at.unwrap()] = 61;
            }),
            ("a queued block is free", fixture::QUEUE_LEAF, |b| {
                let at = b
                    .windows(8)
                    .position(|w| w == (fixture::QUEUED as u64).to_le_bytes());
                b[at.unwrap()] = 201;
            }),
            (
                "the record is from a later checkpoint",
                fixture::QUEUE_LEAF,
                |b| b[60] = 9,
            ),
            ("the count is wrong", 9, |b| b[240] = 4),
            ("a tree is missing", 9, |b| b[248] = 99),
            ("a tree is not in the queues", 9, |b| b[200..224].fill(0)),
        ];
        for (name, block, damage) in cases {
            let mut image = fixture::macos_image();
            fixture::edit(&mut image, block, damage);
            let (error, device) =
                ApfsFs::mount_writable(device(image.clone()), MountOptions::new())
                    .unwrap_err()
                    .into_parts();
            assert!(
                matches!(error.kind(), ErrorKind::Corrupt | ErrorKind::Unsupported),
                "{name}: {error:?}"
            );
            assert!(device.into_inner() == image, "{name}");
        }
    }

    #[test]
    fn oversized_data_ring_start_is_rejected_before_mapping_arithmetic() {
        let mut image = fixture::image();
        for block in [0, 2] {
            fixture::edit(&mut image, block, |bytes| {
                bytes[144..148].copy_from_slice(&u32::MAX.to_le_bytes());
            });
        }
        let (error, dev) = ApfsFs::mount_writable(device(image.clone()), MountOptions::new())
            .unwrap_err()
            .into_parts();
        assert_eq!(error.kind(), ErrorKind::Unsupported);
        assert_eq!(dev.into_inner(), image);
    }

    #[test]
    fn checkpoint_superblock_in_inactive_slot_is_rejected() {
        let mut image = fixture::image();
        // Move the superblock from active slot 1 (block 2) to inactive slot 4 (block 5).
        let sb = image[2 * BLOCK..3 * BLOCK].to_vec();
        image[2 * BLOCK..3 * BLOCK].fill(0);
        image[5 * BLOCK..6 * BLOCK].copy_from_slice(&sb);
        let (error, dev) = ApfsFs::mount_writable(device(image.clone()), MountOptions::new())
            .unwrap_err()
            .into_parts();
        assert_eq!(error.kind(), ErrorKind::Corrupt);
        assert_eq!(dev.into_inner(), image);
    }

    #[test]
    fn exhausted_allocation_leaves_the_current_checkpoint_unchanged() {
        let mut image = fixture::image();
        let bitmap = fixture::BITMAP * BLOCK;
        image[bitmap..bitmap + fixture::BLOCK_COUNT / 8].fill(0xff);
        image[fixture::CIB * BLOCK + 60..fixture::CIB * BLOCK + 64].fill(0);
        image[9 * BLOCK + 72..9 * BLOCK + 80].fill(0);
        seal_block(&mut image, fixture::CIB);
        seal_block(&mut image, 9);
        let mut fs = ApfsFs::mount_writable(device(image.clone()), MountOptions::new()).unwrap();
        let node = fs.lookup(fs.root(), Name::new("existing")).unwrap();
        assert_eq!(
            fs.write(node, 0, b"changed").unwrap_err().kind(),
            ErrorKind::NoSpace
        );
        assert_eq!(fs.into_inner().into_inner(), image);
    }

    #[test]
    fn interrupted_checkpoint_reopens_as_one_complete_version() {
        use crate::write_fault::FaultDevice;
        for image in [fixture::image(), fixture::macos_image()] {
            let replacement = vec![0x5a; BLOCK * 2 + 31];
            let new_disk = || FaultDevice::from_bytes(image.clone());
            let mount_events = ApfsFs::mount_writable(new_disk(), MountOptions::new())
                .unwrap()
                .into_inner()
                .events;
            assert!(mount_events > 0);
            let mut baseline = ApfsFs::mount_writable(new_disk(), MountOptions::new()).unwrap();
            let node = baseline
                .lookup(baseline.root(), Name::new("existing"))
                .unwrap();
            baseline.write(node, 0, &replacement).unwrap();
            let events = baseline.into_inner().events;
            // The last two events are the superblock write and its flush.
            let publish = events - 2;
            for (fail_at, torn) in
                (mount_events..events).flat_map(|event| [(event, false), (event, true)])
            {
                let mut disk = new_disk();
                disk.fail_at = Some(fail_at);
                disk.torn = torn;
                let mut fs = ApfsFs::mount_writable(disk, MountOptions::new()).unwrap();
                let node = fs.lookup(fs.root(), Name::new("existing")).unwrap();
                assert_eq!(
                    fs.write(node, 0, &replacement).unwrap_err().kind(),
                    ErrorKind::Io,
                    "event {fail_at}"
                );
                assert_eq!(
                    fs.write(node, 0, b"retry").unwrap_err().kind(),
                    ErrorKind::ReadOnly
                );
                let disk = fs.into_inner();
                if fail_at == publish && !torn {
                    assert!(disk.pending.is_empty(), "published before the flush");
                }
                for (index, image) in disk.crash_images().into_iter().enumerate() {
                    let mut fs = ApfsFs::mount(device(image), MountOptions::new()).unwrap();
                    let node = fs.lookup(fs.root(), Name::new("existing")).unwrap();
                    let len = fs.stat(node).unwrap().len() as usize;
                    let mut bytes = vec![0; len];
                    assert_eq!(fs.read(node, 0, &mut bytes).unwrap(), len);
                    if fail_at < publish || index == 0 {
                        assert_eq!(bytes, fixture::ORIGINAL, "event {fail_at}, image {index}");
                    } else if fail_at > publish {
                        assert!(bytes == replacement, "event {fail_at}, image {index}");
                    } else {
                        assert!(
                            bytes == fixture::ORIGINAL || bytes == replacement,
                            "mixed transaction at event {fail_at}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn space_reclamation_survives_more_than_twice_container_capacity() {
        // Container is 16 MiB (4096 blocks); write and overwrite > 36 MiB total.
        let mut fs = ApfsFs::mount_writable(device(fixture::image()), MountOptions::new()).unwrap();
        let root = fs.root();
        let file = fs
            .create(root, Name::new("cycle"), &SetAttr::new())
            .unwrap();
        let chunk = vec![0x3c; BLOCK * 64]; // 256 KiB per write
        for round in 0..150_u8 {
            let payload = vec![round; chunk.len()];
            assert_eq!(fs.write(file, 0, &payload).unwrap(), payload.len());
            if round % 25 == 24 {
                let tmp = fs.create(root, Name::new("tmp"), &SetAttr::new()).unwrap();
                fs.write(tmp, 0, &payload).unwrap();
                fs.forget(tmp, u64::MAX);
                fs.unlink(root, Name::new("tmp")).unwrap();
            }
        }
        fs = reopen(fs);
        let file = fs.lookup(root, Name::new("cycle")).unwrap();
        let mut actual = vec![0; chunk.len()];
        assert_eq!(fs.read(file, 0, &mut actual).unwrap(), chunk.len());
        assert!(actual.iter().all(|&b| b == 149));
    }

    #[test]
    fn sparse_writes_and_truncate_do_not_allocate_holes() {
        let mut fs = ApfsFs::mount_writable(device(fixture::image()), MountOptions::new()).unwrap();
        let root = fs.root();
        let file = fs
            .create(root, Name::new("sparse"), &SetAttr::new())
            .unwrap();
        let hole_offset = 1_u64 << 20;
        let tail = b"tail-bytes";
        assert_eq!(fs.write(file, hole_offset, tail).unwrap(), tail.len());

        let stat = fs.stat(file).unwrap();
        assert_eq!(stat.len(), hole_offset + tail.len() as u64);
        assert_eq!(stat.allocated(), BLOCK as u64);

        let mut head = [0xff; 64];
        assert_eq!(fs.read(file, 0, &mut head).unwrap(), 64);
        assert!(head.iter().all(|&b| b == 0));

        // Write into the middle of the hole: allocates only one more block.
        assert_eq!(fs.write(file, (BLOCK * 10) as u64, b"mid").unwrap(), 3);
        let stat = fs.stat(file).unwrap();
        assert_eq!(stat.allocated(), (BLOCK * 2) as u64);

        fs = reopen(fs);
        let mut check = [0; 3];
        assert_eq!(fs.read(file, (BLOCK * 10) as u64, &mut check).unwrap(), 3);
        assert_eq!(&check, b"mid");
        let mut check_tail = [0; 10];
        assert_eq!(fs.read(file, hole_offset, &mut check_tail).unwrap(), 10);
        assert_eq!(&check_tail, tail);

        fs.truncate(file, 0).unwrap();
        assert_eq!(fs.stat(file).unwrap().allocated(), 0);
    }

    /// The raw records of one kind that `id` owns.
    fn raw_records(
        fs: ApfsFs<MemDevice<Vec<u8>>>,
        id: u64,
        kind: u8,
    ) -> (ApfsFs<MemDevice<Vec<u8>>>, Vec<Vec<u8>>) {
        let mut container = fs.into_container();
        let checkpoint = container.latest_superblock().unwrap();
        let volume = container.volume_superblocks(&checkpoint).unwrap().remove(0);
        let records = container
            .filesystem_records(&volume, id, kind)
            .unwrap()
            .into_iter()
            .map(|record| [record.key, record.value].concat())
            .collect();
        let fs = ApfsFs::mount_writable(container.into_inner(), MountOptions::new()).unwrap();
        (fs, records)
    }

    fn u64_at(data: &[u8], at: usize) -> u64 {
        u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
    }

    #[test]
    fn holes_are_recorded_as_unallocated_extents() {
        let block = BLOCK as u64;
        let mut fs = ApfsFs::mount_writable(device(fixture::image()), MountOptions::new()).unwrap();
        let root = fs.root();
        let file = fs
            .create(root, Name::new("holes"), &SetAttr::new())
            .unwrap();
        fs.write(file, block * 2, b"middle").unwrap();
        fs.truncate(file, block * 5 + 1).unwrap();
        let (fs, extents) = raw_records(fs, file.get(), 8);
        let layout: Vec<_> = extents
            .iter()
            .map(|e| (u64_at(e, 8), u64_at(e, 16), u64_at(e, 24) != 0))
            .collect();
        assert_eq!(
            layout,
            [
                (0, block * 2, false),
                (block * 2, block, true),
                (block * 3, block * 3, false)
            ]
        );
        let (mut fs, inode) = raw_records(fs, file.get(), 3);
        let inode = &inode[0][8..];
        assert_eq!(u64_at(inode, 48), 0x8200);
        assert_eq!(u64_at(inode, inode.len() - 8), block * 5);
        assert_eq!(&inode[104..108], &[13, 0x28, 8, 0]);

        // Filling the holes makes the file ordinary again.
        fs.write(file, 0, &vec![1; BLOCK * 6]).unwrap();
        let (mut fs, inode) = raw_records(fs, file.get(), 3);
        assert_eq!(u64_at(&inode[0][8..], 48), 0x8000);
        fs.truncate(file, 0).unwrap();
        fs.truncate(file, block * 3).unwrap();
        let (fs, extents) = raw_records(fs, file.get(), 8);
        assert_eq!(extents.len(), 1);
        assert_eq!(u64_at(&extents[0], 24), 0);
        let mut fs = reopen(fs);
        assert_eq!(fs.stat(file).unwrap().allocated(), 0);
        fs.forget(file, u64::MAX);
        fs.unlink(root, Name::new("holes")).unwrap();
        reopen(fs);
    }

    #[test]
    fn a_hole_larger_than_the_container_stays_writable() {
        let largest = (1_u64 << 56) - BLOCK as u64;
        let mut fs = ApfsFs::mount_writable(device(fixture::image()), MountOptions::new()).unwrap();
        let root = fs.root();
        let file = fs.create(root, Name::new("huge"), &SetAttr::new()).unwrap();
        assert_eq!(
            fs.truncate(file, largest + 1).unwrap_err().kind(),
            ErrorKind::FileTooLarge
        );
        for len in [(fixture::BLOCK_COUNT as u64 + 1) * BLOCK as u64, largest] {
            fs.truncate(file, len).unwrap();
            fs = reopen(fs);
            assert_eq!(fs.stat(file).unwrap().len(), len);
            assert_eq!(fs.stat(file).unwrap().allocated(), 0);
        }
        fs.write(file, largest - 3, b"end").unwrap();
        fs = reopen(fs);
        let mut end = [0; 8];
        assert_eq!(fs.read(file, largest - 3, &mut end).unwrap(), 3);
        assert_eq!(&end[..3], b"end");
        fs.truncate(file, 1).unwrap();
        fs = reopen(fs);
        fs.unlink(root, Name::new("huge")).unwrap();
    }

    #[test]
    fn inode_counters_follow_the_changes_made() {
        let mut fs = ApfsFs::mount_writable(device(fixture::image()), MountOptions::new()).unwrap();
        let root = fs.root();
        let file = fs
            .create(root, Name::new("counted"), &SetAttr::new())
            .unwrap();
        fs.write(file, 0, &[7; 100]).unwrap();
        fs.write(file, 0, b"x").unwrap();
        fs.truncate(file, 5000).unwrap();
        fs.setattr(
            file,
            &SetAttr::new().with_permissions(Permissions::new(0o600)),
        )
        .unwrap();
        fs.rename(
            root,
            Name::new("counted"),
            root,
            Name::new("count"),
            RenameMode::Replace,
        )
        .unwrap();
        let (fs, inode) = raw_records(fs, file.get(), 3);
        let inode = &inode[0][8..];
        let generation = u32::from_le_bytes(inode[64..68].try_into().unwrap());
        assert_eq!(generation, 6);
        // The stream follows three descriptors and the eight-byte name.
        let stream = 96 + 3 * 4 + 8;
        assert_eq!(u64_at(inode, stream), 5000);
        assert_eq!(u64_at(inode, stream + 24), 101);
        assert_eq!(u64_at(inode, stream + 32), 0);
        drop(fs);
    }

    #[test]
    fn unsupported_attributes_are_ignored_on_create_only() {
        use hadris_fs::Attributes;
        let hidden = SetAttr::new().with_attributes(Attributes::HIDDEN);
        let mut fs = ApfsFs::mount_writable(device(fixture::image()), MountOptions::new()).unwrap();
        let root = fs.root();
        let file = fs.create(root, Name::new("f"), &hidden).unwrap();
        fs.mkdir(root, Name::new("d"), &hidden).unwrap();
        assert_eq!(
            fs.setattr(file, &hidden).unwrap_err().kind(),
            ErrorKind::Unsupported
        );
        fs.setattr(file, &SetAttr::new()).unwrap();
    }

    #[test]
    fn a_created_node_keeps_its_place_under_the_node_limit() {
        let options = MountOptions::new().with_node_limit(2);
        let mut fs = ApfsFs::mount_writable(device(fixture::image()), options).unwrap();
        let root = fs.root();
        let new = fs.create(root, Name::new("new"), &SetAttr::new()).unwrap();
        assert_eq!(
            fs.lookup(root, Name::new("existing")).unwrap_err().kind(),
            ErrorKind::LimitExceeded
        );
        assert_eq!(fs.stat(new).unwrap().len(), 0);
        fs.forget(new, 1);
        fs.lookup(root, Name::new("existing")).unwrap();
    }

    #[test]
    fn fsync_on_a_read_only_mount_ignores_the_node() {
        let mut fs = ApfsFs::mount(device(fixture::image()), MountOptions::new()).unwrap();
        let stale = hadris_fs::NodeId::new(9999).unwrap();
        fs.fsync(stale).unwrap();
        let mut fs = ApfsFs::mount_writable(fs.into_inner(), MountOptions::new()).unwrap();
        assert_eq!(
            fs.fsync(stale).unwrap_err().kind(),
            ErrorKind::InvalidHandle
        );
    }

    #[test]
    fn cached_writes_avoid_rmw_and_coalesce_contiguous_blocks() {
        use hadris_storage::sync::BlockDevice;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct SharedCountingDevice {
            inner: MemDevice<Vec<u8>>,
            reads: Arc<AtomicUsize>,
            write_calls: Arc<AtomicUsize>,
            blocks_written: Arc<AtomicUsize>,
        }
        impl hadris_io::ErrorType for SharedCountingDevice {
            type Error = core::convert::Infallible;
        }
        impl BlockDevice for SharedCountingDevice {
            fn block_size(&self) -> BlockSize {
                self.inner.block_size()
            }
            fn block_count(&self) -> u64 {
                self.inner.block_count()
            }
            fn writable(&self) -> bool {
                true
            }
            fn read_blocks(
                &mut self,
                first: hadris_storage::BlockIndex,
                buf: &mut [u8],
            ) -> Result<(), hadris_io::Error<Self::Error>> {
                self.reads.fetch_add(1, Ordering::Relaxed);
                self.inner.read_blocks(first, buf)
            }
            fn write_blocks(
                &mut self,
                first: hadris_storage::BlockIndex,
                buf: &[u8],
            ) -> Result<(), hadris_io::Error<Self::Error>> {
                self.write_calls.fetch_add(1, Ordering::Relaxed);
                self.blocks_written
                    .fetch_add(buf.len() / BLOCK, Ordering::Relaxed);
                self.inner.write_blocks(first, buf)
            }
            fn flush(&mut self) -> Result<(), hadris_io::Error<Self::Error>> {
                self.inner.flush()
            }
        }

        // > 32,768 blocks so the container spans 2 bitmap chunks.
        let blocks = 40_960;
        let mut raw = device(vec![0; blocks * BLOCK]);
        hadris_apfs::sync::format(&mut raw, &hadris_apfs::ApfsOptions::new()).unwrap();
        let reads = Arc::new(AtomicUsize::new(0));
        let write_calls = Arc::new(AtomicUsize::new(0));
        let blocks_written = Arc::new(AtomicUsize::new(0));
        let dev = SharedCountingDevice {
            inner: raw,
            reads: Arc::clone(&reads),
            write_calls: Arc::clone(&write_calls),
            blocks_written: Arc::clone(&blocks_written),
        };
        let mut fs = ApfsFs::mount_writable(dev, MountOptions::new()).unwrap();
        let file = fs
            .create(fs.root(), Name::new("big"), &SetAttr::new())
            .unwrap();
        let payload = vec![0xab; BLOCK * 16];
        fs.write(file, 0, &payload).unwrap();

        reads.store(0, Ordering::Relaxed);
        write_calls.store(0, Ordering::Relaxed);
        blocks_written.store(0, Ordering::Relaxed);
        let replacement = vec![0xcd; BLOCK * 16];
        fs.write(file, 0, &replacement).unwrap();

        assert_eq!(
            reads.load(Ordering::Relaxed),
            0,
            "expected 0 reads on cached full-block overwrite"
        );
        let calls = write_calls.load(Ordering::Relaxed);
        let written = blocks_written.load(Ordering::Relaxed);
        assert!(
            (16..35).contains(&written),
            "unexpected blocks written: {written}"
        );
        assert!(
            calls <= 10,
            "expected coalesced writes (calls={calls}, blocks_written={written})"
        );
        let mut back = vec![0; BLOCK * 16];
        assert_eq!(fs.read(file, 0, &mut back).unwrap(), back.len());
        assert_eq!(back, replacement);
    }

    #[test]
    fn clock_timestamps_and_inode_name_xfield_are_maintained() {
        use std::sync::atomic::{AtomicI64, Ordering};
        struct StepClock(AtomicI64);
        impl hadris_fs::Clock for StepClock {
            fn now(&self) -> hadris_fs::DateTime {
                let secs = self.0.fetch_add(10, Ordering::Relaxed);
                hadris_fs::DateTime::from_unix_seconds(secs).unwrap()
            }
        }
        static CLOCK: StepClock = StepClock(AtomicI64::new(1_700_000_000));
        let opts = MountOptions::new().with_clock(&CLOCK);
        let mut fs = ApfsFs::mount_writable(device(fixture::image()), opts).unwrap();
        let root = fs.root();
        let created = fs
            .create(root, Name::new("timed.txt"), &SetAttr::new())
            .unwrap();
        let st_create = fs.stat(created).unwrap();
        let t_create = st_create.created().unwrap().unix_seconds();
        assert!(t_create >= 1_700_000_000);
        assert_eq!(
            fs.stat(root).unwrap().modified().unwrap().unix_seconds(),
            t_create
        );

        fs.write(created, 0, b"data").unwrap();
        let st_write = fs.stat(created).unwrap();
        assert!(st_write.modified().unwrap().unix_seconds() > t_create);

        fs.rename(
            root,
            Name::new("timed.txt"),
            root,
            Name::new("renamed.txt"),
            RenameMode::Replace,
        )
        .unwrap();
        let st_rename = fs.stat(created).unwrap();
        assert!(
            st_rename.changed().unwrap().unix_seconds()
                > st_write.changed().unwrap().unix_seconds()
        );

        let dev = fs.into_inner();
        let mut container = hadris_apfs::sync::Container::open(dev).unwrap();
        let cp = container.latest_superblock().unwrap();
        let vol = container.volume_superblocks(&cp).unwrap().remove(0);
        let recs = container
            .filesystem_records(&vol, created.get(), 3)
            .unwrap();
        assert_eq!(recs.len(), 1);
        let val = &recs[0].value;
        // Verify INO_EXT_TYPE_NAME (type 4) holds "renamed.txt\0".
        assert!(
            val.windows(b"renamed.txt\0".len())
                .any(|w| w == b"renamed.txt\0")
        );
    }
}

#[cfg(feature = "async")]
mod asynchronous {
    use super::*;
    use hadris_apfs::async_::ApfsFs;
    use std::task::{Context, Poll, Waker};

    fn block_on<F: Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        let mut context = Context::from_waker(Waker::noop());
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(result) => return result,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    #[test]
    fn asynchronous_write_growth_and_reopen() {
        block_on(async {
            let mut fs =
                ApfsFs::mount_writable(device(fixture::macos_image()), MountOptions::new())
                    .await
                    .unwrap();
            let root = fs.root();
            let node = fs
                .create(root, Name::new("async"), &SetAttr::new())
                .await
                .unwrap();
            let expected = vec![0x73; BLOCK * 2 + 9];
            fs.write(node, 3, &expected).await.unwrap();
            let disk = fs.unmount().await.unwrap();
            let mut fs = ApfsFs::mount_writable(disk, MountOptions::new())
                .await
                .unwrap();
            assert_eq!(fs.lookup(root, Name::new("async")).await.unwrap(), node);
            let mut actual = vec![0xff; expected.len() + 3];
            assert_eq!(fs.read(node, 0, &mut actual).await.unwrap(), actual.len());
            assert_eq!(&actual[..3], &[0; 3]);
            assert_eq!(&actual[3..], expected);
            fs.truncate(node, 0).await.unwrap();
            fs.forget(node, u64::MAX);
            fs.unlink(root, Name::new("async")).await.unwrap();
            let mut fs = ApfsFs::mount(fs.into_inner(), MountOptions::new())
                .await
                .unwrap();
            assert_eq!(
                fs.lookup(root, Name::new("async"))
                    .await
                    .unwrap_err()
                    .kind(),
                ErrorKind::NotFound
            );
        });
    }

    struct PendingDevice(MemDevice<Vec<u8>>);
    impl hadris_io::ErrorType for PendingDevice {
        type Error = core::convert::Infallible;
    }
    impl hadris_storage::async_::BlockDevice for PendingDevice {
        type State = ();
        fn cancel(&mut self, _: &mut ()) {}
        fn block_size(&self) -> BlockSize {
            BlockSize::new(BLOCK as u32).unwrap()
        }
        fn block_count(&self) -> u64 {
            fixture::BLOCK_COUNT as u64
        }
        fn writable(&self) -> bool {
            true
        }
        fn poll_read_blocks(
            &mut self,
            state: &mut (),
            cx: &mut Context<'_>,
            first: hadris_storage::BlockIndex,
            buf: &mut [u8],
        ) -> Poll<Result<(), hadris_io::Error<Self::Error>>> {
            hadris_storage::async_::BlockDevice::poll_read_blocks(
                &mut self.0,
                state,
                cx,
                first,
                buf,
            )
        }
        fn poll_write_blocks(
            &mut self,
            _: &mut (),
            _: &mut Context<'_>,
            _: hadris_storage::BlockIndex,
            _: &[u8],
        ) -> Poll<Result<(), hadris_io::Error<Self::Error>>> {
            Poll::Pending
        }
    }

    #[test]
    fn cancelled_write_requires_reopening_before_another_mutation() {
        block_on(async {
            let mut fs = ApfsFs::mount_writable(
                PendingDevice(device(fixture::image())),
                MountOptions::new(),
            )
            .await
            .unwrap();
            let node = fs.lookup(fs.root(), Name::new("existing")).await.unwrap();
            {
                let mut transaction = std::pin::pin!(fs.write(node, 0, b"changed"));
                let mut context = Context::from_waker(Waker::noop());
                assert!(transaction.as_mut().poll(&mut context).is_pending());
            }
            assert_eq!(
                fs.write(node, 0, b"retry").await.unwrap_err().kind(),
                ErrorKind::ReadOnly
            );
            let mut fs = ApfsFs::mount(fs.into_inner().0, MountOptions::new())
                .await
                .unwrap();
            let mut bytes = [0; 64];
            let n = fs.read(node, 0, &mut bytes).await.unwrap();
            assert_eq!(&bytes[..n], fixture::ORIGINAL);
        });
    }
}
