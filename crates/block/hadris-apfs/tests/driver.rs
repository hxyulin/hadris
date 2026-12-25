mod common;

use common::*;
use hadris_apfs::{VolumeSelector, sync::ApfsFs};
use hadris_fs::sync::FileSystem;
use hadris_fs::{DirCursor, ErrorKind, FileType, MountOptions, Name, NodeId, OpenMode, SetAttr};
use hadris_storage::{BlockSize, MemDevice};

fn device(image: Vec<u8>) -> MemDevice<Vec<u8>> {
    MemDevice::new(image, BlockSize::new(BLOCK as u32).unwrap())
}

fn mount(image: Vec<u8>) -> ApfsFs<MemDevice<Vec<u8>>> {
    ApfsFs::mount(device(image), MountOptions::new()).unwrap()
}

#[test]
fn container_open_failure_returns_the_original_device() {
    let image = vec![0xa5; BLOCK * 2];
    let failure = hadris_apfs::sync::Container::open(device(image.clone())).unwrap_err();
    let (error, device) = failure.into_parts();
    assert_eq!(error.kind(), ErrorKind::NotRecognized);
    assert_eq!(device.into_inner(), image);
}

#[test]
fn generic_driver_contract_and_sealed_tree() {
    for image in [build_image(), build_image_variant(Variant::Sealed)] {
        let mut fs = mount(image);
        hadris_fs::sync::contract::check_read_only(&mut fs).unwrap();
    }
}

#[test]
fn native_xattrs_read_inline_and_stream_values_at_offsets() {
    let mut fs = mount(xattr_image(false));
    let file = fs.lookup(fs.root(), Name::new("file0.txt")).unwrap();
    let payload = file_contents(0);
    let mut attributes = Vec::new();
    fs.xattrs(file, |name, size| attributes.push((name.to_owned(), size)))
        .unwrap();
    assert_eq!(
        attributes,
        [
            ("user.inline".into(), 6),
            ("user.stream".into(), payload.len() as u64),
            ("user.missing".into(), payload.len() as u64),
            ("user.sparse".into(), payload.len() as u64)
        ]
    );
    let mut buf = [0xA5; 5];
    assert_eq!(fs.read_xattr(file, "user.inline", 3, &mut buf).unwrap(), 3);
    assert_eq!(&buf, b"ine\xA5\xA5");
    assert_eq!(
        fs.read_xattr(file, "user.stream", 4, &mut buf).unwrap(),
        buf.len()
    );
    assert_eq!(&buf, &payload[4..9]);
    assert_eq!(
        fs.read_xattr(file, "user.missing", 0, &mut buf)
            .unwrap_err()
            .kind(),
        ErrorKind::Corrupt
    );
    assert_eq!(&buf, &payload[4..9]);
    assert_eq!(fs.read_xattr(file, "user.sparse", 0, &mut buf).unwrap(), 5);
    assert_eq!(buf, [0; 5]);
    assert_eq!(
        fs.read_xattr(file, "user.stream", u64::MAX, &mut buf)
            .unwrap(),
        0
    );
    assert_eq!(
        fs.read_xattr(file, "USER.INLINE", 0, &mut buf)
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
}

#[test]
fn malformed_duplicate_symlink_target_is_corrupt() {
    let mut fs = mount(duplicate_symlink_image());
    let link = fs.lookup(fs.root(), Name::new("link")).unwrap();
    assert_eq!(fs.stat(link).unwrap_err().kind(), ErrorKind::Corrupt);
}

#[test]
fn duplicate_xattrs_fail_enumeration_and_named_reads() {
    let mut fs = mount(xattr_image(true));
    let file = fs.lookup(fs.root(), Name::new("file0.txt")).unwrap();
    let mut names = Vec::new();
    assert_eq!(
        fs.xattrs(file, |name, _| names.push(name.to_owned()))
            .unwrap_err()
            .kind(),
        ErrorKind::Corrupt
    );
    assert_eq!(names, ["user.inline"]);
    assert_eq!(
        fs.read_xattr(file, "user.inline", 0, &mut [0; 32])
            .unwrap_err()
            .kind(),
        ErrorKind::Corrupt
    );
}

#[test]
fn truncated_extent_damages_only_its_inode() {
    let mut fs = mount(truncated_extent_image());
    let root = fs.root();
    let damaged = fs.lookup(root, Name::new("file0.txt")).unwrap();
    let volume = fs.volume_superblock().clone();
    let container = fs.container_mut();
    let inode = container
        .inode_record(&volume, damaged.get())
        .unwrap()
        .unwrap();
    let error = container
        .file_extents(&volume, inode.private_id)
        .unwrap_err();
    assert_eq!(
        hadris_apfs::Detail::of(&error),
        Some(hadris_apfs::Detail::Structure)
    );

    let mut buf = [0xA5; 16];
    let error = fs.read(damaged, 0, &mut buf).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Corrupt);
    assert_eq!(hadris_apfs::Detail::of(&error), None);
    assert_eq!(buf, [0xA5; 16]);
    assert_eq!(fs.stat(damaged).unwrap_err().kind(), ErrorKind::Corrupt);

    let intact = fs.lookup(root, Name::new("file1.txt")).unwrap();
    let n = fs.read(intact, 0, &mut buf).unwrap();
    assert_eq!(&buf[..n], &file_contents(1)[..n]);
}

#[test]
fn volume_extent_preflight_follows_zero_byte_reads() {
    let mut container = hadris_apfs::sync::Container::open(device(build_image())).unwrap();
    let checkpoint = container.latest_superblock().unwrap();
    let volume = &container.volume_superblocks(&checkpoint).unwrap()[0];
    let extents = [block_extent(0, 1, IMAGE_BLOCKS as u64)];
    let mut out = [0xA5];
    assert_eq!(
        container
            .read_volume_extents_at(volume, &extents, 1, 1, &mut out)
            .unwrap(),
        0
    );
    assert_eq!(
        container
            .read_volume_extents_at(volume, &extents, 1, 0, &mut [])
            .unwrap(),
        0
    );
    assert_eq!(
        container
            .read_volume_extents_at(volume, &extents, 1, 0, &mut out)
            .unwrap_err()
            .kind(),
        ErrorKind::Corrupt
    );
    assert_eq!(out, [0xA5]);
}

#[cfg(feature = "compression")]
#[test]
fn oversized_inline_compression_fails_preflight_in_both_read_apis() {
    let image = compressed_image(3, 4 * 1024 * 1024 + 1, &[], &[]);
    let mut container = hadris_apfs::sync::Container::open(device(image.clone())).unwrap();
    let checkpoint = container.latest_superblock().unwrap();
    let volume = &container.volume_superblocks(&checkpoint).unwrap()[0];
    assert_eq!(
        container
            .read_file(volume, 16, usize::MAX)
            .unwrap_err()
            .kind(),
        ErrorKind::LimitExceeded
    );
    let mut fs = mount(image);
    let file = fs.lookup(fs.root(), Name::new("file0.txt")).unwrap();
    assert_eq!(
        fs.read(file, 0, &mut [0]).unwrap_err().kind(),
        ErrorKind::LimitExceeded
    );
}

#[test]
fn snapshots_select_the_frozen_filesystem_by_name_and_xid() {
    use hadris_apfs::SnapshotSelector;

    let image = snapshot_image(SnapshotState::DataBearing);
    let mut live = mount(image.clone());
    let root = live.root();
    assert_eq!(
        live.lookup(root, Name::new("file0.txt"))
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
    for selector in [SnapshotSelector::Name("before"), SnapshotSelector::Xid(1)] {
        let mut snapshot =
            ApfsFs::mount_snapshot(device(image.clone()), MountOptions::new(), None, selector)
                .unwrap();
        assert_eq!(
            snapshot.volume_superblock().object.transaction_identifier,
            1
        );
        let file = snapshot
            .lookup(snapshot.root(), Name::new("file0.txt"))
            .unwrap();
        let mut out = [0; 64];
        let n = snapshot.read(file, 0, &mut out).unwrap();
        assert_eq!(&out[..n], file_contents(0));
    }
    let error = ApfsFs::mount_snapshot(
        device(image.clone()),
        MountOptions::new(),
        None,
        SnapshotSelector::Name("Before"),
    )
    .unwrap_err();
    assert_eq!(error.error().kind(), ErrorKind::NotFound);
    assert_eq!(error.into_device().into_inner(), image);
}

#[test]
fn completed_dataless_snapshots_are_rejected() {
    use hadris_apfs::SnapshotSelector;

    let image = snapshot_image(SnapshotState::Dataless);
    let mut live = mount(image.clone());
    live.lookup(live.root(), Name::new("file1.txt")).unwrap();
    for selector in [SnapshotSelector::Name("before"), SnapshotSelector::Xid(1)] {
        let Err(error) =
            ApfsFs::mount_snapshot(device(image.clone()), MountOptions::new(), None, selector)
        else {
            panic!("completed dataless snapshot mounted");
        };
        assert_eq!(error.error().kind(), ErrorKind::Unsupported);
        assert_eq!(error.error().message(), "dataless APFS snapshot");
        assert_eq!(error.into_device().into_inner(), image);
    }
}

#[test]
fn encrypted_snapshot_of_unencrypted_live_volume_is_rejected() {
    let image = snapshot_image(SnapshotState::Encrypted);
    let mut live = mount(image.clone());
    live.lookup(live.root(), Name::new("file1.txt")).unwrap();
    let Err(error) = ApfsFs::mount_snapshot(
        device(image.clone()),
        MountOptions::new(),
        None,
        hadris_apfs::SnapshotSelector::Xid(1),
    ) else {
        panic!("encrypted snapshot mounted");
    };
    assert_eq!(error.error().kind(), ErrorKind::Unsupported);
    assert_eq!(error.error().message(), "encrypted APFS snapshot");
    assert_eq!(error.into_device().into_inner(), image);
}

#[test]
fn object_map_hides_deleted_and_reverted_snapshots_during_cleanup() {
    use hadris_apfs::SnapshotSelector;

    for state in [
        SnapshotState::Deleted,
        SnapshotState::Reverted,
        SnapshotState::PendingRevert,
    ] {
        let image = snapshot_image(state);
        for selector in [SnapshotSelector::Name("before"), SnapshotSelector::Xid(1)] {
            let Err(error) =
                ApfsFs::mount_snapshot(device(image.clone()), MountOptions::new(), None, selector)
            else {
                panic!("deleted or reverted snapshot mounted");
            };
            assert_eq!(error.error().kind(), ErrorKind::NotFound);
        }
    }
}

#[test]
fn object_map_ignores_reverted_mappings_and_keeps_older_snapshots() {
    let image = snapshot_image(SnapshotState::NewerRevert);
    let mut live = mount(image.clone());
    live.lookup(live.root(), Name::new("file0.txt")).unwrap();
    let volume = live.volume_superblock().clone();
    let container = live.container_mut();
    let expected = container
        .resolve_volume_object(&volume, FS_ROOT_OID)
        .unwrap();
    let materialized = container.volume_object_map(&volume).unwrap();
    assert_eq!(materialized.resolve(FS_ROOT_OID), expected);
    assert_eq!(expected.unwrap().address, FS_ROOT_BLOCK);
    let mut snapshot = ApfsFs::mount_snapshot(
        device(image),
        MountOptions::new(),
        None,
        hadris_apfs::SnapshotSelector::Xid(1),
    )
    .unwrap();
    snapshot
        .lookup(snapshot.root(), Name::new("file0.txt"))
        .unwrap();
}

#[cfg(feature = "compression")]
#[test]
fn decmpfs_zlib_reads_inline_and_across_resource_chunks() {
    use miniz_oxide::deflate::compress_to_vec_zlib;

    let plain = b"a short compressed file";
    let encoded = compress_to_vec_zlib(plain, 6);
    let mut fs = mount(compressed_image(3, plain.len() as u64, &encoded, &[]));
    let file = fs.lookup(fs.root(), Name::new("file0.txt")).unwrap();
    assert_eq!(fs.stat(file).unwrap().len(), plain.len() as u64);
    fs.open(file, OpenMode::Read).unwrap();
    let mut out = [0; 32];
    let read = fs.read(file, 8, &mut out).unwrap();
    assert_eq!(&out[..read], &plain[8..]);

    let chunk = compress_to_vec_zlib(&[b'A'; 65536], 6);
    let tail = [0xFF, b'z', b'l', b'i', b'b'];
    let mut resource = vec![0; 256];
    resource[..4].copy_from_slice(&256u32.to_be_bytes());
    let size = 20 + chunk.len() + tail.len();
    resource[8..12].copy_from_slice(&((4 + size) as u32).to_be_bytes());
    resource.extend_from_slice(&(size as u32).to_be_bytes());
    resource.extend_from_slice(&2u32.to_le_bytes());
    resource.extend_from_slice(&20u32.to_le_bytes());
    resource.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
    resource.extend_from_slice(&((20 + chunk.len()) as u32).to_le_bytes());
    resource.extend_from_slice(&(tail.len() as u32).to_le_bytes());
    resource.extend_from_slice(&chunk);
    resource.extend_from_slice(&tail);
    let mut fs = mount(compressed_image(4, 65540, &[], &resource));
    let file = fs.lookup(fs.root(), Name::new("file0.txt")).unwrap();
    assert_eq!(fs.stat(file).unwrap().len(), 65540);
    assert_eq!(fs.read(file, 65534, &mut out).unwrap(), 6);
    assert_eq!(&out[..6], b"AAzlib");
    assert_eq!(fs.read(file, 65540, &mut out).unwrap(), 0);

    resource[256 + 8..256 + 12].copy_from_slice(&u32::MAX.to_le_bytes());
    let mut fs = mount(compressed_image(4, 65540, &[], &resource));
    let file = fs.lookup(fs.root(), Name::new("file0.txt")).unwrap();
    assert_eq!(
        fs.read(file, 0, &mut out).unwrap_err().kind(),
        ErrorKind::Corrupt
    );
    let sibling = fs.lookup(fs.root(), Name::new("file1.txt")).unwrap();
    let n = fs.read(sibling, 0, &mut out).unwrap();
    assert_eq!(&out[..n], file_contents(1));
}

#[cfg(feature = "lzfse")]
#[test]
fn decmpfs_reads_lzvn_and_lzfse_streams() {
    let lzvn = [0xe5, b'h', b'e', b'l', b'l', b'o', 6, 0, 0, 0, 0, 0, 0, 0];
    let plain = vec![b'b'; 8192];
    let mut lzfse = Vec::new();
    lzfse_rust::encode_bytes(&plain, &mut lzfse).unwrap();
    for (method, encoded, decoded) in [
        (7, lzvn.as_slice(), b"hello".as_slice()),
        (11, lzfse.as_slice(), &plain),
    ] {
        let mut fs = mount(compressed_image(method, decoded.len() as u64, encoded, &[]));
        let file = fs.lookup(fs.root(), Name::new("file0.txt")).unwrap();
        let mut out = [0; 4];
        assert_eq!(fs.read(file, 1, &mut out).unwrap(), 4);
        assert_eq!(&out, &decoded[1..5]);
    }
    let mut fork = 8u32.to_le_bytes().to_vec();
    fork.extend_from_slice(&(8 + lzvn.len() as u32).to_le_bytes());
    fork.extend_from_slice(&lzvn);
    let mut fs = mount(compressed_image(8, 5, &[], &fork));
    let file = fs.lookup(fs.root(), Name::new("file0.txt")).unwrap();
    let mut out = [0; 8];
    assert_eq!(fs.read(file, 2, &mut out).unwrap(), 3);
    assert_eq!(&out[..3], b"llo");
}

#[test]
fn vfs_cursors_ids_open_pins_and_random_reads() {
    let mut fs = mount(build_image());
    let root = fs.root();
    let mut cursor = DirCursor::START;
    let mut entries = Vec::new();
    while let Some(entry) = fs.readdir(root, cursor).unwrap() {
        cursor = entry.next_cursor();
        entries.push((entry.name().as_bytes().to_vec(), entry.node(), cursor));
    }
    assert_eq!(entries.len() as u64, FILE_COUNT);
    assert!(fs.readdir(root, cursor).unwrap().is_none());
    assert!(fs.readdir(root, cursor).unwrap().is_none());
    assert_eq!(
        fs.readdir(root, DirCursor::from_raw(u64::MAX))
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
    for (name, listed_id, resume) in &entries {
        let id = fs.lookup(root, Name::new(name)).unwrap();
        assert_eq!(id, *listed_id);
        let meta = fs.stat(id).unwrap();
        assert_eq!(meta.file_type(), FileType::File);
        assert_eq!(meta.nlink(), 1);
        fs.open(id, OpenMode::Read).unwrap();
        fs.forget(id, u64::MAX);
        let mut head = [0; 4];
        assert_eq!(fs.read(id, 4, &mut head).unwrap(), 4);
        assert_eq!(&head, b"ents");
        assert_eq!(fs.read(id, meta.len(), &mut head).unwrap(), 0);
        assert_eq!(fs.read(id, u64::MAX, &mut head).unwrap(), 0);
        fs.close(id).unwrap();
        let resumed = fs.readdir(root, *resume).unwrap();
        if let Some(resumed) = resumed {
            assert_ne!(resumed.node(), id);
        }
    }
    assert_eq!(fs.parent(root).unwrap(), root);
    let stats = fs.statfs().unwrap();
    assert_eq!(stats.total_blocks(), IMAGE_BLOCKS as u64);
    assert_eq!(stats.block_size(), BLOCK as u32);
    assert!(stats.free_blocks().unwrap() <= stats.total_blocks());
    let forged = NodeId::new(u64::MAX).unwrap();
    assert_eq!(
        fs.stat(forged).unwrap_err().kind(),
        ErrorKind::InvalidHandle
    );
    assert_eq!(
        fs.lookup(root, Name::new("missing")).unwrap_err().kind(),
        ErrorKind::NotFound
    );
    assert_eq!(
        fs.create(root, Name::new("new"), &SetAttr::new())
            .unwrap_err()
            .kind(),
        ErrorKind::ReadOnly
    );
}

#[test]
fn hardlinks_symlinks_and_sparse_files_share_v3_semantics() {
    let mut fs = mount(use_case_image());
    let root = fs.root();
    let original = fs.lookup(root, Name::new("file0.txt")).unwrap();
    let alias = fs.lookup(root, Name::new("alias.txt")).unwrap();
    assert_eq!(alias, original);
    let meta = fs.stat(alias).unwrap();
    assert_eq!(meta.nlink(), 2);
    assert_eq!(meta.permissions().bits(), 0o644);
    assert_eq!(meta.owner(), Some(hadris_fs::Owner::new(501, 20)));
    assert_eq!(meta.created().unwrap().unix_seconds(), 1_577_836_800);
    assert_eq!(meta.modified().unwrap().unix_seconds(), 1_577_836_801);
    assert_eq!(meta.changed().unwrap().unix_seconds(), 1_577_836_802);
    assert_eq!(meta.accessed().unwrap().unix_seconds(), 1_577_836_803);
    let link = fs.lookup(root, Name::new("link")).unwrap();
    assert_eq!(fs.stat(link).unwrap().file_type(), FileType::Symlink);
    let mut target = [0; 64];
    assert_eq!(fs.readlink(link, &mut target).unwrap(), b"file0.txt");
    let sparse = fs.lookup(root, Name::new("sparse.txt")).unwrap();
    let expected = holey_contents(0);
    let mut out = vec![0xff; expected.len() + 64];
    let n = fs.read(sparse, 0, &mut out).unwrap();
    assert_eq!(&out[..n], expected);
    let n = fs
        .read(sparse, (2 * BLOCK - 4) as u64, &mut target[..10])
        .unwrap();
    assert_eq!(&target[..n], &expected[2 * BLOCK - 4..2 * BLOCK + 6]);
    assert_eq!(
        fs.open(alias, OpenMode::Write).unwrap_err().kind(),
        ErrorKind::ReadOnly
    );
    assert_eq!(
        fs.write(alias, 0, b"new").unwrap_err().kind(),
        ErrorKind::ReadOnly
    );
    assert_eq!(
        fs.truncate(alias, 0).unwrap_err().kind(),
        ErrorKind::ReadOnly
    );
}

#[test]
fn multi_volume_mount_requires_an_explicit_selection_and_returns_the_device() {
    let image = multi_volume_image();
    let Err(error) = ApfsFs::mount(device(image.clone()), MountOptions::new()) else {
        panic!("an ambiguous container mounted");
    };
    assert_eq!(error.into_device().into_inner(), image);
    for selector in [
        VolumeSelector::Index(1),
        VolumeSelector::ObjectId(2048),
        VolumeSelector::Uuid([1; 16]),
        VolumeSelector::Name("Other"),
    ] {
        let mut fs =
            ApfsFs::mount_volume(device(image.clone()), MountOptions::new(), selector).unwrap();
        let root = fs.root();
        assert!(fs.lookup(root, Name::new("file5.txt")).is_ok());
    }
    let Err(error) = ApfsFs::mount_volume(
        device(image.clone()),
        MountOptions::new(),
        VolumeSelector::Index(2),
    ) else {
        panic!("a missing volume mounted");
    };
    assert_eq!(error.kind(), ErrorKind::NotFound);
    assert_eq!(error.into_device().into_inner(), image);
}

#[cfg(feature = "std")]
#[test]
fn volume_handles_list_read_seek_follow_links_and_extract() {
    use hadris_fs::sync::{Volume, read_tree};
    use hadris_fs::{OpenOptions, Resolve};
    use hadris_io::SeekFrom;

    let vol = Volume::with_resolve(mount(use_case_image()), Resolve::Follow);
    let mut dir = vol.read_dir("/").unwrap();
    let mut names = Vec::new();
    while let Some(entry) = dir.next_entry() {
        names.push(entry.unwrap().name().as_bytes().to_vec());
    }
    assert!(names.iter().any(|name| name == b"alias.txt"));
    let mut file = vol.open("/link", OpenOptions::new().read()).unwrap();
    file.seek(SeekFrom::Start(4)).unwrap();
    let mut buf = [0; 4];
    assert_eq!(file.read(&mut buf).unwrap(), 4);
    assert_eq!(&buf, b"ents");
    file.close().unwrap();
    assert_eq!(vol.read_link("/link").unwrap(), b"file0.txt");
    assert_eq!(
        vol.symlink_metadata("/link").unwrap().file_type(),
        FileType::Symlink
    );
    let tree = read_tree(&vol, "/").unwrap();
    assert!(tree.get("file0.txt").is_some());
    assert_eq!(tree.get("link").unwrap().target(), Some(&b"file0.txt"[..]));
    assert_eq!(
        vol.create_dir("/new").unwrap_err().kind(),
        ErrorKind::ReadOnly
    );
}

#[test]
fn duplicate_volume_names_do_not_pick_the_first_match() {
    let image = duplicate_volume_names_image();
    let Err(error) = ApfsFs::mount_volume(
        device(image.clone()),
        MountOptions::new(),
        VolumeSelector::Name("Test"),
    ) else {
        panic!("duplicate volume names silently mounted");
    };
    assert_eq!(error.into_device().into_inner(), image);
}

#[test]
fn huge_logical_files_allow_bounded_random_access() {
    let mut fs = mount(build_image_variant(Variant::HugeFile));
    let root = fs.root();
    let node = fs.lookup(root, Name::new("file0.txt")).unwrap();
    assert_eq!(fs.stat(node).unwrap().len(), u64::MAX);
    let mut buf = [0xff; 8];
    assert_eq!(fs.read(node, 0, &mut buf).unwrap(), 8);
    assert_eq!(&buf, &file_contents(0)[..8]);
    assert_eq!(fs.read(node, 1 << 50, &mut buf).unwrap(), 8);
    assert_eq!(buf, [0; 8]);
}

#[test]
fn unidentified_images_and_bad_checksums_have_distinct_errors() {
    let Err(error) = ApfsFs::mount(device(vec![0; BLOCK * IMAGE_BLOCKS]), MountOptions::new())
    else {
        panic!("an empty image mounted");
    };
    assert_eq!(error.kind(), ErrorKind::NotRecognized);
    for mut image in [
        build_image(),
        checkpoint_image(&[(21, 4, None, false), (22, 6, None, false)]),
    ] {
        image[500] ^= 1;
        let Err(error) = ApfsFs::mount(device(image), MountOptions::new()) else {
            panic!("a corrupt container mounted");
        };
        assert_eq!(error.kind(), ErrorKind::Corrupt);
        assert_eq!(
            hadris_apfs::Detail::of(error.error()),
            Some(hadris_apfs::Detail::Checksum)
        );
    }
}

#[test]
fn a_bad_block_zero_checksum_mounts_from_a_valid_checkpoint() {
    let mut image = checkpoint_image(&[(21, 4, None, true), (22, 6, None, false)]);
    image[500] ^= 1;
    image[72] ^= 1;
    let mut container = hadris_apfs::sync::Container::open(device(image.clone())).unwrap();
    let latest = container.latest_superblock().unwrap();
    assert_eq!(latest.object.transaction_identifier, 4);
    assert_eq!(container.superblock(), &latest);
    let mut fs = mount(image);
    hadris_fs::sync::contract::check_read_only(&mut fs).unwrap();
    assert_eq!(fs.checkpoint().object.transaction_identifier, 4);
}

#[test]
fn block_zero_geometry_is_checked_without_its_checksum() {
    let mut image = checkpoint_image(&[(21, 4, None, true)]);
    image[112..120].copy_from_slice(&(IMAGE_BLOCKS as u64 - 1).to_le_bytes());
    let checksum = hadris_apfs::types::checksum::fletcher64(&image[..BLOCK]).unwrap();
    image[..8].copy_from_slice(&checksum.to_le_bytes());
    let Err(error) = hadris_apfs::sync::Container::open(device(image)) else {
        panic!("a descriptor area outside the container opened");
    };
    assert_eq!(error.kind(), ErrorKind::Corrupt);
}

fn corrupt_newest_checkpoint_image(map: bool) -> Vec<u8> {
    use hadris_apfs::types::checksum::fletcher64;
    let mut image = checkpoint_image(&[(21, 4, None, true)]);
    let mut newest = image[..BLOCK].to_vec();
    newest[16..24].copy_from_slice(&6_u64.to_le_bytes());
    newest[136..140].copy_from_slice(&1_u32.to_le_bytes());
    newest[140..144].copy_from_slice(&2_u32.to_le_bytes());
    if !map {
        newest[160..168].copy_from_slice(&19_u64.to_le_bytes());
    }
    let checksum = fletcher64(&newest).unwrap();
    newest[..8].copy_from_slice(&checksum.to_le_bytes());
    image[23 * BLOCK..24 * BLOCK].copy_from_slice(&newest);
    let mut checkpoint_map = vec![0_u8; BLOCK];
    checkpoint_map[8..16].copy_from_slice(&22_u64.to_le_bytes());
    checkpoint_map[16..24].copy_from_slice(&6_u64.to_le_bytes());
    checkpoint_map[24..28].copy_from_slice(&(0x4000_000c_u32).to_le_bytes());
    checkpoint_map[32..36].copy_from_slice(&1_u32.to_le_bytes());
    let checksum = fletcher64(&checkpoint_map).unwrap();
    checkpoint_map[..8].copy_from_slice(&checksum.to_le_bytes());
    if map {
        checkpoint_map[100] ^= 1;
    }
    image[22 * BLOCK..23 * BLOCK].copy_from_slice(&checkpoint_map);
    image
}

#[test]
fn an_unverifiable_newest_checkpoint_falls_back_to_an_older_one() {
    for map in [true, false] {
        let image = corrupt_newest_checkpoint_image(map);
        assert_eq!(latest_xid(image.clone()), 4, "map corrupt: {map}");
        let mut fs = mount(image);
        hadris_fs::sync::contract::check_read_only(&mut fs).unwrap();
        assert_eq!(fs.checkpoint().object.transaction_identifier, 4);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DeviceFailure(u32);
impl core::fmt::Display for DeviceFailure {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "device failure {}", self.0)
    }
}
impl core::error::Error for DeviceFailure {}

struct ObservedDevice {
    inner: MemDevice<Vec<u8>>,
    reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    writes: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    fail: std::sync::Arc<std::sync::atomic::AtomicBool>,
}
impl hadris_io::ErrorType for ObservedDevice {
    type Error = DeviceFailure;
}
impl hadris_storage::sync::BlockDevice for ObservedDevice {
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
        use std::sync::atomic::Ordering::SeqCst;
        self.reads.fetch_add(1, SeqCst);
        if self.fail.load(SeqCst) {
            return Err(hadris_io::Error::device(
                DeviceFailure(73),
                "test read failed",
            ));
        }
        self.inner
            .read_blocks(first, buf)
            .map_err(|err| err.map_device(|never| match never {}))
    }
    fn write_blocks(
        &mut self,
        _: hadris_storage::BlockIndex,
        _: &[u8],
    ) -> Result<(), hadris_io::Error<Self::Error>> {
        self.writes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        panic!("read-only APFS attempted a device write")
    }
}

#[test]
fn adjacent_apfs_extents_share_a_device_read() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    };

    let mut image = build_image();
    image[14 * BLOCK..15 * BLOCK].fill(41);
    image[15 * BLOCK..16 * BLOCK].fill(87);
    let reads = Arc::new(AtomicUsize::new(0));
    let mut container = hadris_apfs::sync::Container::open(ObservedDevice {
        inner: device(image),
        reads: reads.clone(),
        writes: Arc::default(),
        fail: Arc::default(),
    })
    .unwrap();
    let extents = [block_extent(0, 1, 14), block_extent(BLOCK as u64, 1, 15)];
    let mut out = vec![0; 2 * BLOCK];
    let before = reads.load(SeqCst);
    assert_eq!(
        container
            .read_extents_at(&extents, out.len() as u64, 0, &mut out)
            .unwrap(),
        out.len()
    );
    assert_eq!(reads.load(SeqCst) - before, 1);
    assert!(out[..BLOCK].iter().all(|&byte| byte == 41));
    assert!(out[BLOCK..].iter().all(|&byte| byte == 87));
}

#[test]
fn backend_payloads_survive_mount_and_read_failures_and_mutations_never_touch_storage() {
    use hadris_storage::sync::BlockDevice;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    };

    let reads = Arc::new(AtomicUsize::new(0));
    let writes = Arc::new(AtomicUsize::new(0));
    let fail = Arc::new(AtomicBool::new(true));
    let make = || ObservedDevice {
        inner: device(build_image()),
        reads: reads.clone(),
        writes: writes.clone(),
        fail: fail.clone(),
    };
    let Err(error) = ApfsFs::mount(make(), MountOptions::new()) else {
        panic!("failing storage mounted");
    };
    assert_eq!(error.kind(), ErrorKind::Io);
    assert_eq!(error.error().device_error(), Some(&DeviceFailure(73)));
    assert_eq!(error.into_device().block_count(), IMAGE_BLOCKS as u64);
    fail.store(false, SeqCst);
    let mut fs = ApfsFs::mount(make(), MountOptions::new()).unwrap();
    let root = fs.root();
    let node = fs.lookup(root, Name::new("file0.txt")).unwrap();
    let before = reads.load(SeqCst);
    assert_eq!(
        fs.open(node, OpenMode::Write).unwrap_err().kind(),
        ErrorKind::ReadOnly
    );
    assert_eq!(
        fs.write(node, 0, b"changed").unwrap_err().kind(),
        ErrorKind::ReadOnly
    );
    assert_eq!(
        fs.truncate(node, 0).unwrap_err().kind(),
        ErrorKind::ReadOnly
    );
    assert_eq!(
        fs.create(root, Name::new("new"), &SetAttr::new())
            .unwrap_err()
            .kind(),
        ErrorKind::ReadOnly
    );
    assert_eq!(reads.load(SeqCst), before);
    assert_eq!(writes.load(SeqCst), 0);
    fail.store(true, SeqCst);
    let error = fs.read(node, 0, &mut [0; 8]).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Io);
    assert_eq!(error.device_error(), Some(&DeviceFailure(73)));
}

fn listing(fs: &mut ApfsFs<MemDevice<Vec<u8>>>) -> Vec<(Vec<u8>, NodeId, FileType)> {
    let root = fs.root();
    let mut cursor = DirCursor::START;
    let mut entries = Vec::new();
    while let Some(entry) = fs.readdir(root, cursor).unwrap() {
        cursor = entry.next_cursor();
        entries.push((
            entry.name().as_bytes().to_vec(),
            entry.node(),
            entry.metadata().file_type(),
        ));
    }
    entries
}

fn check_intact_files(fs: &mut ApfsFs<MemDevice<Vec<u8>>>, listed: &[(Vec<u8>, NodeId, FileType)]) {
    for index in 2..FILE_COUNT {
        let name = file_name(index);
        assert!(listed.iter().any(|(listed, ..)| listed == name.as_bytes()));
        let node = fs.lookup(fs.root(), Name::new(&name)).unwrap();
        let mut buf = vec![0; BLOCK];
        let n = fs.read(node, 0, &mut buf).unwrap();
        assert_eq!(&buf[..n], file_contents(index));
    }
}

#[test]
fn damaged_records_mount_and_fail_only_their_own_node() {
    for (case, listed_type) in [
        ("dangling", FileType::File),
        ("type", FileType::Dir),
        ("extent", FileType::File),
        ("mode", FileType::File),
        ("inode", FileType::File),
        ("dstream", FileType::File),
    ] {
        let mut fs = mount(invalid_directory_image(case));
        let listed = listing(&mut fs);
        check_intact_files(&mut fs, &listed);
        let (_, node, kind) = listed
            .iter()
            .find(|(name, ..)| name == b"file0.txt")
            .unwrap_or_else(|| panic!("{case}: damaged entry not listed"));
        assert_eq!(*kind, listed_type, "{case}");
        assert_eq!(fs.lookup(fs.root(), Name::new("file0.txt")).unwrap(), *node);
        assert_eq!(
            fs.stat(*node).unwrap_err().kind(),
            ErrorKind::Corrupt,
            "{case}"
        );
        assert_eq!(
            fs.read(*node, 0, &mut [0; 8]).unwrap_err().kind(),
            ErrorKind::Corrupt,
            "{case}"
        );
    }
}

#[test]
fn symlinks_with_malformed_stream_targets_list_and_fail_readlink() {
    let mut fs = mount(invalid_directory_image("symlink_stream"));
    let listed = listing(&mut fs);
    check_intact_files(&mut fs, &listed);
    let (_, node, kind) = listed.iter().find(|(name, ..)| name == b"link").unwrap();
    assert_eq!(*kind, FileType::Symlink);
    assert_eq!(fs.stat(*node).unwrap_err().kind(), ErrorKind::Corrupt);
    assert_eq!(
        fs.readlink(*node, &mut [0; 64]).unwrap_err().kind(),
        ErrorKind::Corrupt
    );
}

#[test]
fn names_are_not_folded_rejected_by_length_or_required_to_be_utf8() {
    let mut fs = mount(invalid_directory_image("duplicate"));
    let listed = listing(&mut fs);
    check_intact_files(&mut fs, &listed);
    for name in ["file0.txt", "FILE0.TXT"] {
        assert!(listed.iter().any(|(listed, ..)| listed == name.as_bytes()));
        let node = fs.lookup(fs.root(), Name::new(name)).unwrap();
        assert_eq!(fs.stat(node).unwrap().len(), file_contents(0).len() as u64);
    }

    let long = LONG_NAME.repeat(300);
    for (case, name) in [("utf8", &b"\xffile0.txt"[..]), ("long", long.as_bytes())] {
        let mut fs = mount(invalid_directory_image(case));
        let listed = listing(&mut fs);
        check_intact_files(&mut fs, &listed);
        let (_, node, _) = listed.iter().find(|(listed, ..)| listed == name).unwrap();
        assert_eq!(fs.lookup(fs.root(), Name::new(name)).unwrap(), *node);
        let mut buf = [0; 64];
        let n = fs.read(*node, 0, &mut buf).unwrap();
        assert_eq!(&buf[..n], file_contents(0));
    }
}

#[test]
fn canonically_equivalent_names_resolve_on_a_normalization_insensitive_volume() {
    let mut fs = mount(invalid_directory_image("long"));
    let composed = LONG_NAME.repeat(300);
    // The fixture's volume is normalization insensitive, so the same name
    // spelled with a combining accent names the same entry.
    let decomposed = "e\u{301}".repeat(300);
    assert_ne!(composed, decomposed);
    let node = fs.lookup(fs.root(), Name::new(&composed)).unwrap();
    assert_eq!(fs.lookup(fs.root(), Name::new(&decomposed)).unwrap(), node);
}

#[test]
fn case_insensitive_volumes_also_ignore_normalization() {
    // A default macOS volume sets only the case-insensitive bit.
    let mut image = invalid_directory_image("long");
    set_volume_incompatible_features(&mut image, 1);
    let mut fs = mount(image);
    let composed = LONG_NAME.repeat(300);
    let decomposed = "e\u{301}".repeat(300);
    let node = fs.lookup(fs.root(), Name::new(&composed)).unwrap();
    assert_eq!(fs.lookup(fs.root(), Name::new(&decomposed)).unwrap(), node);
}

#[test]
fn listing_a_directory_does_not_fill_the_node_limit() {
    let mut fs = ApfsFs::mount(
        device(build_image()),
        MountOptions::new().with_node_limit(2),
    )
    .unwrap();
    let root = fs.root();
    let mut cursor = DirCursor::START;
    let mut listed = 0;
    while let Some(entry) = fs.readdir(root, cursor).unwrap() {
        cursor = entry.next_cursor();
        assert_eq!(entry.metadata().len(), file_contents(listed).len() as u64);
        listed += 1;
    }
    assert_eq!(listed, FILE_COUNT);
    // The listing held nothing, so the limit still has room for a lookup.
    assert_eq!(
        fs.lookup(root, Name::new("file0.txt")).unwrap(),
        NodeId::new(16).unwrap()
    );
}

#[test]
fn node_limit_caps_the_nodes_held() {
    let mut fs = ApfsFs::mount(
        device(build_image()),
        MountOptions::new().with_node_limit(2),
    )
    .unwrap();
    // The root and one file fit; the next node does not.
    assert_eq!(
        fs.lookup(fs.root(), Name::new("file0.txt")).unwrap(),
        NodeId::new(16).unwrap()
    );
    assert_eq!(
        fs.lookup(fs.root(), Name::new("file1.txt"))
            .unwrap_err()
            .kind(),
        ErrorKind::LimitExceeded
    );
    assert_eq!(
        fs.stat(NodeId::new(16).unwrap()).unwrap().len(),
        file_contents(0).len() as u64
    );
    // Forgetting a node frees the room its records held.
    fs.forget(NodeId::new(16).unwrap(), 1);
    assert_eq!(
        fs.lookup(fs.root(), Name::new("file1.txt")).unwrap(),
        NodeId::new(17).unwrap()
    );
}

fn checkpoint_image(copies: &[(usize, u64, Option<u8>, bool)]) -> Vec<u8> {
    use hadris_apfs::types::checksum::fletcher64;
    let mut image = build_image();
    let mut zero = image[..BLOCK].to_vec();
    zero[104..108].copy_from_slice(&3_u32.to_le_bytes());
    zero[112..120].copy_from_slice(&21_u64.to_le_bytes());
    zero[136..140].copy_from_slice(&2_u32.to_le_bytes());
    zero[140..144].copy_from_slice(&1_u32.to_le_bytes());
    let seal = |block: &mut Vec<u8>| {
        let checksum = fletcher64(block).unwrap();
        block[..8].copy_from_slice(&checksum.to_le_bytes());
    };
    seal(&mut zero);
    image[..BLOCK].copy_from_slice(&zero);
    for &(index, xid, uuid, valid) in copies {
        let mut copy = zero.clone();
        copy[16..24].copy_from_slice(&xid.to_le_bytes());
        if let Some(byte) = uuid {
            copy[72] = byte;
        }
        seal(&mut copy);
        if !valid {
            copy[0] ^= 1;
        }
        image[index * BLOCK..(index + 1) * BLOCK].copy_from_slice(&copy);
    }
    image
}

fn latest_xid(image: Vec<u8>) -> u64 {
    let mut container = hadris_apfs::sync::Container::open(device(image)).unwrap();
    container
        .latest_superblock()
        .unwrap()
        .object
        .transaction_identifier
}

#[test]
fn mount_takes_the_newest_valid_checkpoint_in_the_whole_descriptor_area() {
    let image = checkpoint_image(&[
        (23, 2, None, true),
        (21, 4, None, true),
        (22, 6, None, false),
    ]);
    assert_eq!(latest_xid(image.clone()), 4);
    let mut fs = mount(image);
    hadris_fs::sync::contract::check_read_only(&mut fs).unwrap();

    let image = checkpoint_image(&[
        (23, 2, None, true),
        (21, 4, None, true),
        (22, 6, Some(0xAA), true),
    ]);
    assert_eq!(latest_xid(image), 4);

    let image = checkpoint_image(&[(23, 2, None, false), (22, 6, Some(0xAA), true)]);
    assert_eq!(latest_xid(image), 1);
}

#[test]
fn checkpoint_maps_wrap_and_resolve_the_ephemeral_space_manager() {
    let mut image = checkpoint_image(&[]);
    reseal(&mut image, 18, 8, 1);
    for (block, oid, address) in [(23, 18_u64, 1), (21, 1, 18)] {
        let bytes = &mut image[block * BLOCK..(block + 1) * BLOCK];
        bytes[8..16].copy_from_slice(&(block as u64).to_le_bytes());
        bytes[16..24].copy_from_slice(&1_u64.to_le_bytes());
        bytes[24..28].copy_from_slice(&0x4000_000c_u32.to_le_bytes());
        let kind = if oid == 1 { 0x8000_0005_u32 } else { 11 };
        bytes[40..44].copy_from_slice(&kind.to_le_bytes());
        bytes[36..40].copy_from_slice(&1_u32.to_le_bytes());
        bytes[64..72].copy_from_slice(&oid.to_le_bytes());
        reseal(&mut image, block, 72, address);
    }
    let mut container = hadris_apfs::sync::Container::open(device(image)).unwrap();
    let mut checkpoint = container.superblock().clone();
    checkpoint.checkpoint_descriptor_area_length = 2;
    let mappings = container.checkpoint_mappings(&checkpoint).unwrap();
    let addresses: Vec<_> = mappings.iter().map(|mapping| mapping.address).collect();
    assert_eq!(addresses, [1, 18]);

    checkpoint.object_map_oid = 18;
    let object_map = container.object_map(&checkpoint).unwrap();
    assert_eq!(object_map.object.identifier, 1);

    checkpoint.space_manager_oid = 1;
    let summary = container.space_manager_summary(&checkpoint).unwrap();
    assert_eq!(summary.object.identifier, 1);
    assert_eq!(summary.main_device.free_count, 4);
}

#[test]
fn direct_space_manager_must_match_the_checkpoint() {
    for (offset, value) in [(8, 17), (16, 2), (24, 11)] {
        let mut image = build_image();
        reseal(&mut image, 18, offset, value);
        let mut container = hadris_apfs::sync::Container::open(device(image)).unwrap();
        let checkpoint = container.superblock().clone();
        let error = container.space_manager_summary(&checkpoint).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Corrupt);
        assert!(container.space_manager_chunk_infos(&checkpoint).is_err());
    }
}

fn reseal(image: &mut [u8], block: usize, offset: usize, value: u64) {
    let block = &mut image[block * BLOCK..(block + 1) * BLOCK];
    block[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    let checksum = hadris_apfs::types::checksum::fletcher64(block).unwrap();
    block[..8].copy_from_slice(&checksum.to_le_bytes());
}

fn read_all_files(fs: &mut ApfsFs<MemDevice<Vec<u8>>>) {
    let root = fs.root();
    for index in 0..FILE_COUNT {
        let node = fs.lookup(root, Name::new(&file_name(index))).unwrap();
        let mut buf = vec![0; BLOCK];
        let n = fs.read(node, 0, &mut buf).unwrap();
        assert_eq!(&buf[..n], file_contents(index));
    }
}

#[test]
fn directory_keys_follow_the_volume_name_features() {
    let mut fs = mount(build_image_variant(Variant::PlainKeys));
    hadris_fs::sync::contract::check_read_only(&mut fs).unwrap();
    read_all_files(&mut fs);
    for flags in [1, 8, 9] {
        let mut image = build_image();
        set_volume_incompatible_features(&mut image, flags);
        read_all_files(&mut mount(image));
    }
}

#[test]
fn sealed_volumes_read_extents_from_the_file_extent_tree() {
    let mut fs = mount(build_image_variant(Variant::SealedFext));
    hadris_fs::sync::contract::check_read_only(&mut fs).unwrap();
    read_all_files(&mut fs);
}

#[test]
fn unreadable_incompatible_features_refuse_the_mount() {
    for (block, offset, flags) in [
        (0, 64, 0x1),
        (0, 64, 0x100),
        (0, 64, 0x200),
        (3, 56, DEFAULT_VOLUME_INCOMPAT | 0x10),
        (3, 56, DEFAULT_VOLUME_INCOMPAT | 0x40),
        (3, 56, DEFAULT_VOLUME_INCOMPAT | 0x80),
        (3, 56, DEFAULT_VOLUME_INCOMPAT | (1 << 63)),
    ] {
        let mut image = build_image();
        reseal(&mut image, block, offset, flags);
        let Err(error) = ApfsFs::mount(device(image.clone()), MountOptions::new()) else {
            panic!("incompatible feature {flags:#x} mounted");
        };
        assert_eq!(error.kind(), ErrorKind::Unsupported, "{flags:#x}");
        assert_eq!(
            hadris_apfs::Detail::of(error.error()),
            Some(hadris_apfs::Detail::Feature)
        );
        assert_eq!(error.into_device().into_inner(), image);
    }
    for (block, offset, flags) in [(0, 64, 0x2), (3, 56, DEFAULT_VOLUME_INCOMPAT | 0x2 | 0x4)] {
        let mut image = build_image();
        reseal(&mut image, block, offset, flags);
        read_all_files(&mut mount(image));
    }
}

#[cfg(feature = "compression")]
fn offset_fork(chunk: &[u8]) -> Vec<u8> {
    let mut fork = 8u32.to_le_bytes().to_vec();
    fork.extend_from_slice(&(8 + chunk.len() as u32).to_le_bytes());
    fork.extend_from_slice(chunk);
    fork
}

#[cfg(feature = "compression")]
#[test]
fn resource_fork_accepts_a_full_stored_chunk_and_rejects_excess_bytes() {
    let mut random = 1u32;
    let plain: Vec<_> = (0..65536)
        .map(|_| {
            random ^= random << 13;
            random ^= random >> 17;
            random ^= random << 5;
            random as u8
        })
        .collect();
    let mut chunk = vec![0xcc];
    chunk.extend_from_slice(&plain);
    let mut fs = mount(compressed_image(10, 65536, &[], &offset_fork(&chunk)));
    let file = fs.lookup(fs.root(), Name::new("file0.txt")).unwrap();
    let mut out = vec![0; 65536];
    assert_eq!(fs.read(file, 0, &mut out).unwrap(), plain.len());
    assert_eq!(out, plain);
    chunk.push(0);
    let mut fs = mount(compressed_image(10, 65536, &[], &offset_fork(&chunk)));
    let file = fs.lookup(fs.root(), Name::new("file0.txt")).unwrap();
    assert_eq!(
        fs.read(file, 0, &mut out).unwrap_err().kind(),
        ErrorKind::Corrupt
    );
}

#[cfg(feature = "lzfse")]
#[test]
fn rust_lzfse_encoder_round_trips_a_resource_fork() {
    let plain = b"compressed resource fork\n".repeat(2700);
    let mut chunk = Vec::new();
    lzfse_rust::encode_bytes(&plain[..65536], &mut chunk).unwrap();
    let mut fs = mount(compressed_image(12, 65536, &[], &offset_fork(&chunk)));
    let file = fs.lookup(fs.root(), Name::new("file0.txt")).unwrap();
    let mut out = vec![0; 65536];
    assert_eq!(fs.read(file, 0, &mut out).unwrap(), out.len());
    assert_eq!(out, plain[..65536]);
}
