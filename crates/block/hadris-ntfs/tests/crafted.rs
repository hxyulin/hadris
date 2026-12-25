//! Crafted images: the driver contract, every mode, and malformed
//! structures that must fail with an error, never a panic.

use hadris_fs::Error;
use hadris_fs::MountOptions;
use hadris_fs::{DirCursor, ErrorKind, FileType, Name, NodeId};
use hadris_ntfs::Detail;
use hadris_ntfs::raw;
use hadris_ntfs::sync::NtfsFs;
use hadris_storage::{BlockSize, MemDevice};

#[path = "support/image.rs"]
mod image;
use image::*;
#[path = "support/paths.rs"]
mod paths;
use paths::PathOps;

fn device(image: Vec<u8>) -> MemDevice<Vec<u8>> {
    MemDevice::new(image, BlockSize::new(512).unwrap())
}

fn open(image: Vec<u8>) -> NtfsFs<MemDevice<Vec<u8>>> {
    NtfsFs::mount(device(image), MountOptions::new()).expect("crafted image must mount")
}

fn open_err(image: Vec<u8>) -> Error<core::convert::Infallible> {
    match NtfsFs::mount(device(image), MountOptions::new()) {
        Ok(_) => panic!("the image mounted"),
        Err(err) => err.into(),
    }
}
fn list(fs: &mut NtfsFs<MemDevice<Vec<u8>>>, path: &str) -> Vec<String> {
    fs.entries(path)
        .unwrap()
        .iter()
        .map(|entry| entry.name().to_str().unwrap().to_string())
        .collect()
}

fn name(s: &str) -> &Name {
    Name::new(s)
}

#[test]
fn crafted_image_mounts_and_walks() {
    let mut fs = open(base_image());
    assert_eq!(list(&mut fs, "/"), ["HELLO.TXT", "SUBDIR", "BIN.DAT"]);
    assert_eq!(fs.read_to_vec("/HELLO.TXT").unwrap(), b"hello ntfs");
    assert_eq!(fs.read_to_vec("/BIN.DAT").unwrap(), b"bin");
    assert!(list(&mut fs, "/SUBDIR").is_empty());
    assert_eq!(fs.metadata("/SUBDIR").unwrap().file_type(), FileType::Dir);
    assert_eq!(fs.volume_serial(), 0x1122_3344_5566_7788);
    assert_eq!(fs.cluster_size(), 512);
    assert_eq!(fs.mft_record_size(), 1024);
    let mut label = [0u8; 64];
    assert_eq!(fs.label(&mut label).unwrap(), Some("HADRIS"));
}

#[test]
fn volume_info_is_an_owned_snapshot_in_both_modes() {
    let fs = open(base_image());
    let info = fs.info();
    assert_eq!(info.volume_serial(), 0x1122_3344_5566_7788);
    assert_eq!(info.sector_size(), 512);
    assert_eq!(info.cluster_size(), 512);
    assert_eq!(info.mft_record_size(), 1024);
    assert_eq!(info.index_record_size(), 1024);
    assert_eq!(info.total_sectors(), 512);
    assert_eq!(info.was_dirty(), None);
    assert_eq!(info.was_hibernated(), Some(false));
    assert!(!info.used_mft_mirror());
    let _device = fs.unmount().unwrap();
    assert_eq!(info.volume_serial(), 0x1122_3344_5566_7788);

    #[cfg(feature = "async")]
    {
        let fs = block_on(hadris_ntfs::async_::NtfsFs::mount(
            device(base_image()),
            MountOptions::new(),
        ))
        .unwrap();
        assert_eq!(fs.info(), info);
    }
}

#[test]
fn mount_falls_back_to_the_mft_mirror() {
    let mut image = base_image();
    let mft = MFT_LCN * SECTOR;
    let mirror = 500 * SECTOR;
    image.copy_within(mft..mft + REC, mirror);
    image[56..64].copy_from_slice(&500u64.to_le_bytes());
    let mut bad_mapping = image.clone();
    let run = bad_mapping[mft..mft + REC]
        .windows(4)
        .position(|pair| pair == [0x11, (MFT_RECORDS * REC / SECTOR) as u8, MFT_LCN as u8, 0])
        .unwrap();
    bad_mapping[mft + run + 1] = 0;
    let mut recovered = open(bad_mapping);
    assert!(recovered.info().used_mft_mirror());
    assert_eq!(recovered.read_to_vec("/HELLO.TXT").unwrap(), b"hello ntfs");
    image[mft + SECTOR - 2] ^= 1;

    let mut fs = open(image.clone());
    assert!(fs.info().used_mft_mirror());
    assert_eq!(fs.read_to_vec("/HELLO.TXT").unwrap(), b"hello ntfs");
    assert!(fs.metadata("/$MFT").is_ok());

    #[cfg(feature = "async")]
    block_on(async {
        let fs = hadris_ntfs::async_::NtfsFs::mount(device(image.clone()), MountOptions::new())
            .await
            .unwrap();
        assert!(fs.info().used_mft_mirror());
    });

    image[mirror..mirror + 4].fill(0);
    assert_eq!(Detail::of(&open_err(image)), Some(Detail::UpdateSequence));
}

#[test]
fn mount_reports_dirty_and_hibernated_without_refusing_read_access() {
    let mut image = base_image();
    put(
        &mut image,
        raw::RECORD_VOLUME,
        &file_record(
            FILE,
            &[resident(
                raw::ATTR_VOLUME_INFORMATION,
                &[],
                &[0, 0, 0, 0, 0, 0, 0, 0, 3, 1, 1, 0],
            )],
        ),
    );
    let mut entries = index_entry(16, "hiberfil.sys", false, raw::FILE_NAME_WIN32);
    entries.extend(last_entry());
    put(
        &mut image,
        raw::RECORD_ROOT,
        &file_record(DIR, &[index_root(&entries, 1024)]),
    );
    put(
        &mut image,
        16,
        &file_record(FILE, &[resident(raw::ATTR_DATA, &[], b"hibr")]),
    );

    let info = open(image).info();
    assert_eq!(info.was_dirty(), Some(true));
    assert_eq!(info.was_hibernated(), Some(true));
}

#[test]
fn contract_holds_in_every_mode_and_tier() {
    let image = base_image();
    let mut fs = open(image.clone());
    hadris_fs::sync::contract::check_read_only(&mut fs).unwrap();
    let vol = hadris_fs::sync::Volume::new(open(image.clone()));
    hadris_fs::sync::contract::check_read_only(&mut *vol.lock().unwrap()).unwrap();
    let mut fs = open(allocation_image(1024, &[0x01], None));
    hadris_fs::sync::contract::check_read_only(&mut fs).unwrap();

    #[cfg(feature = "async")]
    block_on(async {
        let mut fs = hadris_ntfs::async_::NtfsFs::mount(device(image.clone()), MountOptions::new())
            .await
            .unwrap();
        hadris_fs::async_::contract::check_read_only(&mut fs)
            .await
            .unwrap();
        let fs = hadris_ntfs::async_::NtfsFs::mount(device(image), MountOptions::new())
            .await
            .unwrap();
        let vol = hadris_fs::async_::Volume::new(fs);
        hadris_fs::async_::contract::check_read_only(&mut *vol.lock().await.unwrap())
            .await
            .unwrap();
    });
}

#[test]
fn metadata_files_and_dos_aliases_are_hidden_but_found() {
    let mut fs = open(base_image());
    let root = fs.root();
    assert!(
        !list(&mut fs, "/")
            .iter()
            .any(|n| n.starts_with('$') || n == ".")
    );
    let mft = fs.lookup(root, name("$MFT")).unwrap();
    assert_eq!(mft.get() & 0xFFFF_FFFF_FFFF, raw::RECORD_MFT);
    let alias = fs.lookup(root, name("hello~1.txt")).unwrap();
    assert_eq!(alias, fs.lookup(root, name("HELLO.TXT")).unwrap());
}

#[test]
fn names_fold_case_through_upcase() {
    let mut fs = open(base_image());
    let root = fs.root();
    let hello = fs.lookup(root, name("HELLO.TXT")).unwrap();
    assert_eq!(fs.lookup(root, name("hello.txt")).unwrap(), hello);
    assert_eq!(fs.lookup(root, name("Hello.Txt")).unwrap(), hello);
    assert!(fs.lookup(root, name("BIN.DAT")).is_ok());
    let posix = fs.lookup(root, name("bin.dat")).unwrap_err();
    assert_eq!(posix.kind(), ErrorKind::NotFound);
    assert_eq!(
        fs.lookup(root, name("HELLO.TX")).unwrap_err().kind(),
        ErrorKind::NotFound
    );
}

#[test]
fn an_unreadable_upcase_page_fails_only_folded_lookups() {
    let mut image = base_image();
    let runs = [
        0x11,
        0x01,
        UPCASE_LCN as u8,
        0x31,
        0x01,
        0xFF,
        0xFF,
        0x0F,
        0x02,
        0xFE,
        0x00,
        0x00,
    ];
    let upcase = non_resident(raw::ATTR_DATA, &[], 255, 131_072, 131_072, &runs);
    put(
        &mut image,
        raw::RECORD_UPCASE,
        &file_record(FILE, &[upcase]),
    );
    let mut entries = index_entry(20, "\u{100}BC.TXT", false, raw::FILE_NAME_WIN32);
    entries.extend(index_entry(16, "HELLO.TXT", false, raw::FILE_NAME_WIN32));
    entries.extend(last_entry());
    put(
        &mut image,
        raw::RECORD_ROOT,
        &file_record(DIR, &[named(5, ".", true), index_root(&entries, 1024)]),
    );
    let mut fs = open(image);
    let root = fs.root();
    assert!(fs.lookup(root, name("HELLO.TXT")).is_ok());
    assert_eq!(
        fs.lookup(root, name("hello.txt")).unwrap_err().kind(),
        ErrorKind::Corrupt
    );
}

#[test]
fn metadata_reports_times_attributes_and_links() {
    let mut fs = open(base_image());
    let meta = fs.metadata("/HELLO.TXT").unwrap();
    assert_eq!(meta.file_type(), FileType::File);
    assert_eq!(meta.len(), 10);
    assert_eq!(meta.nlink(), 1);
    let times = meta;
    assert_eq!(times.created().unwrap().unix_seconds(), 1_577_836_800);
    assert_eq!(times.modified().unwrap().unix_seconds(), 1_577_836_801);
    assert_eq!(times.changed().unwrap().unix_seconds(), 1_577_836_802);
    assert_eq!(times.accessed().unwrap().unix_seconds(), 1_577_836_803);
    assert_eq!(
        meta.attributes(),
        hadris_fs::Attributes::READ_ONLY | hadris_fs::Attributes::ARCHIVE
    );
    let root = fs.root();
    let sub = fs.lookup(root, name("SUBDIR")).unwrap();
    assert_eq!(fs.parent(sub).unwrap(), root);
    assert_eq!(fs.parent(root).unwrap(), root);
}

#[test]
fn named_streams_are_listed_and_read() {
    let mut fs = open(base_image());
    let root = fs.root();
    let hello = fs.lookup(root, name("HELLO.TXT")).unwrap();
    let mut streams = Vec::new();
    fs.streams(hello, |name, len| streams.push((name.to_string(), len)))
        .unwrap();
    assert_eq!(streams, [("extra".to_string(), 9)]);
    let mut buf = [0u8; 16];
    let n = fs.read_stream_at(hello, "EXTRA", 5, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"data");
    assert_eq!(
        fs.read_stream_at(hello, "missing", 0, &mut buf)
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
}

#[test]
fn named_nonresident_stream_reads_initialized_bytes_and_zero_tail() {
    let mut image = base_image();
    let alternate = non_resident(
        raw::ATTR_DATA,
        &utf16("extra"),
        0,
        8,
        3,
        &[0x11, 0x01, BIN_LCN as u8, 0],
    );
    let attrs = [
        named(5, "HELLO.TXT", false),
        resident(raw::ATTR_DATA, &[], b"hello"),
        alternate,
    ];
    put(&mut image, 16, &file_record(FILE, &attrs));

    let mut fs = open(image);
    let node = fs.lookup(fs.root(), name("HELLO.TXT")).unwrap();
    let mut buf = [0xEE; 8];
    let n = fs.read_stream_at(node, "EXTRA", 1, &mut buf).unwrap();
    assert_eq!(n, 7);
    assert_eq!(buf, [b'i', b'n', 0, 0, 0, 0, 0, 0xEE]);
}

#[test]
fn attribute_list_uses_raw_names_to_read_named_streams() {
    let mut image = base_image();
    let malformed = [b'R', 0, 0, 0xd8];
    let mut attributes = list_entry(raw::ATTR_FILE_NAME, &[], 0, 16, 1);
    attributes.extend(list_entry(raw::ATTR_DATA, &[], 0, 16, 2));
    attributes.extend(list_entry(raw::ATTR_DATA, &utf16("extra"), 0, 22, 1));
    attributes.extend(list_entry(raw::ATTR_DATA, &malformed, 0, 22, 2));
    let base = [
        resident(raw::ATTR_ATTRIBUTE_LIST, &[], &attributes),
        with_id(named(5, "HELLO.TXT", false), 1),
        with_id(resident(raw::ATTR_DATA, &[], b"hello"), 2),
    ];
    let extension = [
        with_id(resident(raw::ATTR_DATA, &utf16("extra"), b"extra"), 1),
        with_id(resident(raw::ATTR_DATA, &malformed, b"kept"), 2),
    ];
    put(&mut image, 16, &file_record(FILE, &base));
    put(&mut image, 22, &extension_record(16, FILE, &extension));

    let mut fs = open(image);
    let node = fs.lookup(fs.root(), name("HELLO.TXT")).unwrap();
    let mut streams = Vec::new();
    fs.streams(node, |name, len| streams.push((name.to_owned(), len)))
        .unwrap();
    assert_eq!(
        streams,
        [("extra".to_owned(), 5), ("R\u{fffd}".to_owned(), 4)]
    );
    let mut buf = [0; 5];
    let len = fs.read_stream_at(node, "r\u{fffd}", 0, &mut buf).unwrap();
    assert_eq!(&buf[..len], b"kept");
    assert_eq!(fs.read_to_vec("/HELLO.TXT").unwrap(), b"hello");
}

#[test]
fn stats_count_free_clusters() {
    let mut fs = open(base_image());
    let stats = fs.statfs().unwrap();
    assert_eq!(stats.total_blocks(), (IMAGE_LEN / SECTOR) as u64);
    assert_eq!(
        stats.free_blocks().unwrap(),
        (IMAGE_LEN / SECTOR) as u64 - 160
    );
    assert_eq!(stats.block_size(), 512);
}

#[test]
fn index_blocks_are_listed_through_the_bitmap() {
    let mut fs = open(allocation_image(1024, &[0x01], None));
    assert_eq!(list(&mut fs, "/SUBDIR"), ["A.TXT", "B.TXT"]);
    assert_eq!(fs.read_to_vec("/SUBDIR/b.txt").unwrap(), b"bb");
    assert_eq!(
        fs.metadata("/SUBDIR/UNUSED.TXT").unwrap_err().kind(),
        ErrorKind::NotFound
    );

    let mut fs = open(allocation_image(1024, &[0x03], None));
    assert_eq!(list(&mut fs, "/SUBDIR"), ["A.TXT", "B.TXT", "UNUSED.TXT"]);
}

fn index_child(mut entry: Vec<u8>, vcn: u64) -> Vec<u8> {
    let len = (entry.len() + 8) as u16;
    let flags = u32::from_le_bytes(entry[12..16].try_into().unwrap()) | raw::INDEX_ENTRY_SUBNODE;
    entry[8..10].copy_from_slice(&len.to_le_bytes());
    entry[12..16].copy_from_slice(&flags.to_le_bytes());
    entry.extend_from_slice(&vcn.to_le_bytes());
    entry
}

#[test]
fn keyed_lookup_descends_only_the_relevant_index_blocks() {
    let mut left = index_entry(19, "A.TXT", false, raw::FILE_NAME_WIN32);
    left.extend(last_entry());
    let mut right = index_entry(21, "m.txt", false, raw::FILE_NAME_WIN32);
    right.extend(last_entry());
    let mut right = indx(&right);
    right[0x10..0x18].copy_from_slice(&2u64.to_le_bytes());
    let mut image = allocation_image(1024, &[3], Some([indx(&left), right]));
    let mut entries = index_child(index_entry(20, "M.TXT", false, raw::FILE_NAME_POSIX), 0);
    entries.extend(index_child(last_entry(), 2));
    let mut root = index_root(&entries, 1024);
    let value = usize::from(u16::from_le_bytes(root[20..22].try_into().unwrap()));
    root[value + 0x1C] = 1;
    let size = (2 * REC) as u64;
    let attributes = [
        named(5, "SUBDIR", true),
        root,
        non_resident(
            raw::ATTR_INDEX_ALLOCATION,
            &raw::I30,
            size / 512 - 1,
            size,
            size,
            &[0x21, 4, INDX_LCN as u8, 0, 0],
        ),
        resident(raw::ATTR_BITMAP, &raw::I30, &[3]),
    ];
    put(&mut image, 17, &file_record(DIR, &attributes));

    let mut fs = open(image.clone());
    let dir = fs.lookup(fs.root(), name("SUBDIR")).unwrap();
    assert_eq!(fs.lookup(dir, name("a.txt")).unwrap().get(), reference(19));
    assert_eq!(fs.lookup(dir, name("M.TXT")).unwrap().get(), reference(20));
    assert_eq!(fs.lookup(dir, name("m.txt")).unwrap().get(), reference(21));
    assert_eq!(fs.lookup(dir, name("M.Txt")).unwrap().get(), reference(21));

    let mut left = index_entry(19, "M.Txt", false, raw::FILE_NAME_POSIX);
    left.extend(last_entry());
    let right_at = INDX_LCN * SECTOR + REC;
    for damaged_offset in [0, 0x18, 0x48] {
        let mut tied = image.clone();
        tied[right_at + damaged_offset] = 0;
        tied[INDX_LCN * SECTOR..right_at].copy_from_slice(&indx(&left));
        let mut fs = open(tied);
        let dir = fs.lookup(fs.root(), name("SUBDIR")).unwrap();
        assert_eq!(fs.lookup(dir, name("M.Txt")).unwrap().get(), reference(19));
        assert_eq!(
            fs.lookup(dir, name("m.txt")).unwrap_err().kind(),
            ErrorKind::Corrupt
        );
    }

    image[right_at] ^= 1;
    let mut fs = open(image);
    let dir = fs.lookup(fs.root(), name("SUBDIR")).unwrap();
    assert_eq!(
        fs.lookup(dir, name("b.txt")).unwrap_err().kind(),
        ErrorKind::NotFound
    );
    assert_eq!(
        fs.lookup(dir, name("z.txt")).unwrap_err().kind(),
        ErrorKind::Corrupt
    );
}

#[test]
fn cursors_resume_across_index_blocks() {
    let mut fs = open(allocation_image(1024, &[0x03], None));
    let root = fs.root();
    let sub = fs.lookup(root, name("SUBDIR")).unwrap();
    let mut cursor = DirCursor::START;
    let mut stored = Vec::new();
    while let Some(entry) = fs.readdir(sub, cursor).unwrap() {
        cursor = entry.next_cursor();
        stored.push((cursor, entry.node()));
    }
    assert_eq!(stored.len(), 3);
    let resumed = stored[1].0;
    let next = fs.readdir(sub, resumed).unwrap().unwrap();
    assert_eq!(next.node(), stored[2].1);
    assert_eq!(next.name().as_bytes(), b"UNUSED.TXT");
    let end = next.next_cursor();
    assert!(fs.readdir(sub, end).unwrap().is_none());
    assert!(fs.readdir(sub, end).unwrap().is_none());
    assert!(end.into_raw() <= DirCursor::MAX_RAW);
}

#[test]
fn cursors_in_unused_index_blocks_resume_at_the_next_block_start() {
    let mut fs = open(allocation_image(1024, &[0x02], None));
    let dir = fs.lookup(fs.root(), name("SUBDIR")).unwrap();
    let cursor = DirCursor::from_raw((1 << 16) | 0xfffe);
    let entry = fs.readdir(dir, cursor).unwrap().unwrap();
    assert_eq!(entry.name().as_bytes(), b"UNUSED.TXT");
    assert_eq!(entry.next_cursor().into_raw() >> 16, 2);
    assert_eq!(fs.lookup(dir, name("unused.txt")).unwrap(), entry.node());
    assert_eq!(
        fs.lookup(dir, name("A.TXT")).unwrap_err().kind(),
        ErrorKind::NotFound
    );
    assert_eq!(
        fs.readdir(dir, cursor).unwrap().unwrap().node(),
        entry.node()
    );
    assert!(fs.readdir(dir, entry.next_cursor()).unwrap().is_none());
}

#[test]
fn open_rejects_bad_boot_sectors() {
    type Edit = fn(&mut Vec<u8>);
    let cases: [(Edit, ErrorKind); 8] = [
        (|i| i[3] = b'X', ErrorKind::NotRecognized),
        (|i| i[510] = 0, ErrorKind::NotRecognized),
        (
            |i| i[11..13].copy_from_slice(&1000u16.to_le_bytes()),
            ErrorKind::Corrupt,
        ),
        (|i| i[13] = 3, ErrorKind::Corrupt),
        (
            |i| i[48..56].copy_from_slice(&4096u64.to_le_bytes()),
            ErrorKind::Corrupt,
        ),
        (|i| i[64] = 0, ErrorKind::Corrupt),
        (|i| i[64] = (-13i8) as u8, ErrorKind::Unsupported),
        (
            |i| {
                i[40..48].copy_from_slice(&u64::MAX.to_le_bytes());
                i[48..56].copy_from_slice(&(1u64 << 60).to_le_bytes());
            },
            ErrorKind::Corrupt,
        ),
    ];
    for (edit, kind) in cases {
        let mut image = base_image();
        edit(&mut image);
        assert_eq!(open_err(image).kind(), kind);
    }
    let err = open_err(vec![0u8; 100]);
    assert_eq!(err.kind(), ErrorKind::NotRecognized);
    assert_eq!(Detail::of(&err), Some(Detail::BootSector));
    assert_eq!(open_err(boot_sector()).kind(), ErrorKind::Corrupt);
}

#[test]
fn open_refuses_blocks_above_4096_and_gives_the_device_back() {
    let dev = MemDevice::new(base_image(), BlockSize::new(8192).unwrap());
    let Err(err) = NtfsFs::mount(dev, MountOptions::new()) else {
        panic!("mounted");
    };
    let (err, dev) = err.into_parts();
    assert_eq!(err.kind(), ErrorKind::Unsupported);
    assert_eq!(dev.into_inner().len(), IMAGE_LEN);
}

#[test]
fn open_needs_a_directory_root_and_an_upcase_table() {
    let mut image = base_image();
    put(&mut image, raw::RECORD_ROOT, &file_record(FILE, &[]));
    assert_eq!(open_err(image).kind(), ErrorKind::Corrupt);

    let mut image = base_image();
    let short = non_resident(
        raw::ATTR_DATA,
        &[],
        0,
        512,
        512,
        &[0x11, 0x01, UPCASE_LCN as u8, 0],
    );
    put(&mut image, raw::RECORD_UPCASE, &file_record(FILE, &[short]));
    assert_eq!(open_err(image).kind(), ErrorKind::Corrupt);

    let mut image = base_image();
    let sparse = non_resident(
        raw::ATTR_DATA,
        &[],
        255,
        131_072,
        0,
        &[0x02, 0x00, 0x01, 0x00],
    );
    put(
        &mut image,
        raw::RECORD_UPCASE,
        &file_record(FILE, &[sparse]),
    );
    let mut fs = open(image);
    let root = fs.root();
    assert!(fs.lookup(root, name("HELLO.TXT")).is_ok());
    assert!(fs.lookup(root, name("hello.txt")).is_err());
}

#[test]
fn huge_run_lengths_fail_without_overflow() {
    let mut image = base_image();
    let mut runs = vec![0x18u8];
    runs.extend(u64::MAX.to_le_bytes());
    runs.extend([0x01, 0x00]);
    let bin = non_resident(raw::ATTR_DATA, &[], u64::MAX - 1, 4096, 4096, &runs);
    put(
        &mut image,
        18,
        &file_record(FILE, &[named(5, "BIN.DAT", false), bin]),
    );
    let mut fs = open(image);
    let err = fs.read_to_vec("/BIN.DAT").unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Corrupt);
}

#[test]
fn streams_past_the_volume_fail() {
    let mut image = base_image();
    let bin = non_resident(
        raw::ATTR_DATA,
        &[],
        0,
        512,
        512,
        &[0x31, 0x01, 0xFF, 0xFF, 0x7F, 0],
    );
    put(
        &mut image,
        18,
        &file_record(FILE, &[named(5, "BIN.DAT", false), bin]),
    );
    let mut fs = open(image);
    let err = fs.read_to_vec("/BIN.DAT").unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Corrupt);
}

#[test]
fn uninitialized_tails_and_sparse_runs_read_as_zeros() {
    let mut image = base_image();
    let bin = non_resident(
        raw::ATTR_DATA,
        &[],
        (1 << 41) - 1,
        1 << 50,
        3,
        &[0x11, 0x01, BIN_LCN as u8, 0],
    );
    put(
        &mut image,
        18,
        &file_record(FILE, &[named(5, "BIN.DAT", false), bin]),
    );
    let mut fs = open(image);
    let root = fs.root();
    let bin = fs.lookup(root, name("BIN.DAT")).unwrap();
    let mut buf = [0xEEu8; 8];
    assert_eq!(fs.read(bin, 0, &mut buf).unwrap(), 8);
    assert_eq!(&buf, b"bin\0\0\0\0\0");
    assert_eq!(fs.read(bin, 1 << 40, &mut buf).unwrap(), 8);
    assert_eq!(buf, [0; 8]);
    assert_eq!(fs.stat(bin).unwrap().len(), 1 << 50);
}

#[test]
fn corrupt_index_blocks_fail() {
    let cases = [
        allocation_image(4, &[0x01], None),
        allocation_image(u32::MAX, &[0x01], None),
        allocation_image(1024, &[], None),
        allocation_image(
            1024,
            &[0x01],
            Some([
                {
                    let mut bad = indx(&last_entry());
                    bad[510] ^= 0xFF;
                    bad
                },
                indx(&last_entry()),
            ]),
        ),
        allocation_image(1024, &[0x01], Some([vec![0u8; REC], indx(&last_entry())])),
    ];
    for image in cases {
        let mut fs = open(image);
        let root = fs.root();
        let sub = fs.lookup(root, name("SUBDIR")).unwrap();
        let mut cursor = DirCursor::START;
        let mut failed = false;
        for _ in 0..8 {
            match fs.readdir(sub, cursor) {
                Ok(Some(entry)) => cursor = entry.next_cursor(),
                Ok(None) => break,
                Err(err) => {
                    assert!(
                        matches!(err.kind(), ErrorKind::Corrupt | ErrorKind::Unsupported),
                        "{err:?}"
                    );
                    failed = true;
                    break;
                }
            }
        }
        assert!(failed);
    }
}

#[test]
fn huge_sparse_index_allocations_scan_only_the_stored_bitmap() {
    for bitmap in [
        HugeBitmap::Uninitialized(1),
        HugeBitmap::Sparse,
        HugeBitmap::Listed,
    ] {
        let mut fs = open(huge_index_image(bitmap, 0x01));
        assert_eq!(list(&mut fs, "/SUBDIR"), ["A.TXT", "B.TXT"], "{bitmap:?}");
        assert_eq!(fs.read_to_vec("/SUBDIR/b.txt").unwrap(), b"bb");
        assert_eq!(
            fs.metadata("/SUBDIR/UNUSED.TXT").unwrap_err().kind(),
            ErrorKind::NotFound
        );
        let root = fs.root();
        let sub = fs.lookup(root, name("SUBDIR")).unwrap();
        for node in [2, 3, 1 << 20, HUGE_BLOCKS, HUGE_BLOCKS + 1] {
            let cursor = DirCursor::from_raw(node << 16);
            assert!(fs.readdir(sub, cursor).unwrap().is_none(), "{bitmap:?}");
        }

        let mut fs = open(huge_index_image(bitmap, 0x03));
        assert_eq!(list(&mut fs, "/SUBDIR"), ["A.TXT", "B.TXT", "UNUSED.TXT"]);
        assert_eq!(fs.read_to_vec("/SUBDIR/unused.txt").unwrap(), b"x");
    }

    let mut fs = open(huge_index_image(HugeBitmap::Uninitialized(0), 0x01));
    assert!(list(&mut fs, "/SUBDIR").is_empty());
    assert_eq!(
        fs.metadata("/SUBDIR/A.TXT").unwrap_err().kind(),
        ErrorKind::NotFound
    );
}

#[test]
fn index_blocks_in_use_in_sparse_runs_are_corrupt() {
    let mut fs = open(huge_index_image(HugeBitmap::Sparse, 0x05));
    let root = fs.root();
    let sub = fs.lookup(root, name("SUBDIR")).unwrap();
    let mut cursor = DirCursor::START;
    let mut names = Vec::new();
    let err = loop {
        match fs.readdir(sub, cursor) {
            Ok(Some(entry)) => {
                names.push(entry.name().to_str().unwrap().to_string());
                cursor = entry.next_cursor();
            }
            Ok(None) => panic!("the listing ended"),
            Err(err) => break err,
        }
    };
    assert_eq!(names, ["A.TXT", "B.TXT"]);
    assert_eq!(err.kind(), ErrorKind::Corrupt);
    let b = fs.lookup(sub, name("B.TXT")).unwrap();
    assert_eq!(fs.read_to_vec("/SUBDIR/B.TXT").unwrap(), b"bb");
    assert_eq!(fs.stat(b).unwrap().len(), 2);
    assert_eq!(
        fs.lookup(sub, name("NONE.TXT")).unwrap_err().kind(),
        ErrorKind::Corrupt
    );
}

#[cfg(feature = "async")]
#[test]
fn async_modes_scan_only_the_stored_bitmap() {
    block_on(async {
        let mut fs = hadris_ntfs::async_::NtfsFs::mount(
            device(huge_index_image(HugeBitmap::Uninitialized(1), 0x01)),
            MountOptions::new(),
        )
        .await
        .unwrap();
        let root = fs.root();
        let sub = fs.lookup(root, name("SUBDIR")).await.unwrap();
        assert_eq!(
            fs.lookup(sub, name("UNUSED.TXT")).await.unwrap_err().kind(),
            ErrorKind::NotFound
        );
        let first = fs.readdir(sub, DirCursor::START).await.unwrap().unwrap();
        let second = fs.readdir(sub, first.next_cursor()).await.unwrap().unwrap();
        assert_eq!(second.name().as_bytes(), b"B.TXT");
        assert!(
            fs.readdir(sub, second.next_cursor())
                .await
                .unwrap()
                .is_none()
        );
    });
}

#[test]
fn forged_ids_are_invalid_handles() {
    let mut fs = open(base_image());
    for raw_id in [u64::MAX, 1 << 40, reference(16) + (1 << 48), reference(25)] {
        let err = fs.stat(NodeId::new(raw_id).unwrap()).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidHandle, "{raw_id:#x}");
    }
    let root = fs.root();
    let hello = fs.lookup(root, name("HELLO.TXT")).unwrap();
    assert_eq!(
        fs.readdir(hello, DirCursor::START).unwrap_err().kind(),
        ErrorKind::NotADirectory
    );
    assert_eq!(
        fs.read(root, 0, &mut [0u8; 4]).unwrap_err().kind(),
        ErrorKind::IsADirectory
    );
}

#[test]
fn a_listed_record_with_a_torn_fixup_is_corrupt_and_listed() {
    let mut image = base_image();
    let at = MFT_LCN * SECTOR + 16 * REC + SECTOR - 2;
    image[at] ^= 0xFF;
    let mut fs = open(image);
    let root = fs.root();
    let mut cursor = DirCursor::START;
    let mut listed = Vec::new();
    while let Some(entry) = fs.readdir(root, cursor).unwrap() {
        cursor = entry.next_cursor();
        listed.push((
            entry.name().to_str().unwrap().to_string(),
            entry.file_type(),
        ));
    }
    assert_eq!(
        listed,
        [
            ("HELLO.TXT".to_string(), FileType::File),
            ("SUBDIR".to_string(), FileType::Dir),
            ("BIN.DAT".to_string(), FileType::File),
        ]
    );
    let hello = fs.lookup(root, name("HELLO.TXT")).unwrap();
    let err = fs.stat(hello).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Corrupt);
    assert_eq!(Detail::of(&err), Some(Detail::UpdateSequence));
    let err = fs.open(hello, hadris_fs::OpenMode::Read).unwrap_err();
    assert_eq!(Detail::of(&err), Some(Detail::UpdateSequence));
    let forged = NodeId::new(reference(16) + (1 << 48)).unwrap();
    assert_eq!(
        fs.stat(forged).unwrap_err().kind(),
        ErrorKind::InvalidHandle
    );
    assert_eq!(fs.read_to_vec("/BIN.DAT").unwrap(), b"bin");
}

#[test]
fn attribute_lists_join_extension_records() {
    let (image, content) = listed_image(2);
    let mut fs = open(image.clone());
    assert_eq!(fs.read_to_vec("/BIN.DAT").unwrap(), content);
    let meta = fs.metadata("/BIN.DAT").unwrap();
    assert_eq!((meta.len(), meta.nlink()), (2000, 1));
    let root = fs.root();
    let bin = fs.lookup(root, name("BIN.DAT")).unwrap();
    let mut buf = [0u8; 100];
    assert_eq!(fs.read(bin, 1000, &mut buf).unwrap(), 100);
    assert_eq!(&buf[..], &content[1000..1100]);
    let mut streams = Vec::new();
    fs.streams(bin, |name, len| streams.push((name.to_string(), len)))
        .unwrap();
    assert_eq!(streams, [("alt".to_string(), 9)]);
    let n = fs.read_stream_at(bin, "ALT", 0, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"alternate");
    hadris_fs::sync::contract::check_read_only(&mut fs).unwrap();
    #[cfg(feature = "async")]
    block_on(async {
        let mut fs = hadris_ntfs::async_::NtfsFs::mount(device(image), MountOptions::new())
            .await
            .unwrap();
        assert_eq!(read_async(&mut fs, "/BIN.DAT").await, content);
    });
}

#[test]
fn attribute_list_gaps_fail() {
    let (image, content) = listed_image(3);
    let mut fs = open(image);
    let root = fs.root();
    let bin = fs.lookup(root, name("BIN.DAT")).unwrap();
    let mut buf = [0u8; 1024];
    assert_eq!(fs.read(bin, 0, &mut buf).unwrap(), 1024);
    assert_eq!(&buf[..], &content[..1024]);
    assert_eq!(
        fs.read(bin, 1024, &mut buf).unwrap_err().kind(),
        ErrorKind::Corrupt
    );
}

#[test]
fn duplicate_attribute_list_offsets_fail_before_reading_payload() {
    let (image, _) = listed_image(0);
    let mut fs = open(image.clone());
    let file = fs.lookup(fs.root(), name("BIN.DAT")).unwrap();
    let mut buf = [0xa5; 8];
    let error = fs.read(file, 0, &mut buf).unwrap_err();
    assert_eq!(Detail::of(&error), Some(Detail::AttributeList));
    assert_eq!(buf, [0xa5; 8]);

    #[cfg(feature = "async")]
    block_on(async {
        let mut fs = hadris_ntfs::async_::NtfsFs::mount(device(image), MountOptions::new())
            .await
            .unwrap();
        let file = fs.lookup(fs.root(), name("BIN.DAT")).await.unwrap();
        let error = fs.read(file, 0, &mut buf).await.unwrap_err();
        assert_eq!(Detail::of(&error), Some(Detail::AttributeList));
        assert_eq!(buf, [0xa5; 8]);
    });
}

#[test]
fn fragmented_mft_is_followed() {
    let mut fs = open(fragmented_mft_image());
    assert_eq!(list(&mut fs, "/"), ["HELLO.TXT", "SUBDIR", "BIN.DAT"]);
    assert_eq!(fs.read_to_vec("/HELLO.TXT").unwrap(), b"hello ntfs");
    hadris_fs::sync::contract::check_read_only(&mut fs).unwrap();
}

#[test]
fn index_roots_in_extension_records_are_followed() {
    let mut image = base_image();
    let mut entries_list = list_entry(raw::ATTR_FILE_NAME, &[], 0, 17, 1);
    entries_list.extend(list_entry(raw::ATTR_INDEX_ROOT, &raw::I30, 0, 24, 0));
    let sub = [
        with_id(named(5, "SUBDIR", true), 1),
        resident(raw::ATTR_ATTRIBUTE_LIST, &[], &entries_list),
    ];
    put(&mut image, 17, &file_record(DIR, &sub));
    let mut entries = index_entry(19, "INNER.TXT", false, raw::FILE_NAME_WIN32);
    entries.extend(last_entry());
    put(
        &mut image,
        24,
        &extension_record(17, FILE, &[index_root(&entries, 1024)]),
    );
    let inner = [
        named(17, "INNER.TXT", false),
        resident(raw::ATTR_DATA, &[], b"inner"),
    ];
    put(&mut image, 19, &file_record(FILE, &inner));
    let mut fs = open(image.clone());
    assert_eq!(list(&mut fs, "/SUBDIR"), ["INNER.TXT"]);
    assert_eq!(fs.read_to_vec("/SUBDIR/inner.txt").unwrap(), b"inner");
    hadris_fs::sync::contract::check_read_only(&mut fs).unwrap();

    put(&mut image, 24, &extension_record(17, FILE, &[]));
    let mut fs = open(image);
    let root = fs.root();
    let sub = fs.lookup(root, name("SUBDIR")).unwrap();
    let err = fs.lookup(sub, name("INNER.TXT")).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Corrupt);
}

#[test]
fn unsupported_compression_and_encryption_are_reported() {
    for flag in [raw::ATTR_FLAG_COMPRESSED, raw::ATTR_FLAG_ENCRYPTED] {
        let mut image = base_image();
        let mut bin = non_resident(
            raw::ATTR_DATA,
            &[],
            0,
            3,
            3,
            &[0x11, 0x01, BIN_LCN as u8, 0],
        );
        bin[0x0C..0x0E].copy_from_slice(&flag.to_le_bytes());
        put(
            &mut image,
            18,
            &file_record(FILE, &[named(5, "BIN.DAT", false), bin]),
        );
        let mut fs = open(image);
        assert_eq!(
            fs.read_to_vec("/BIN.DAT").unwrap_err().kind(),
            ErrorKind::Unsupported
        );
        assert_eq!(fs.metadata("/BIN.DAT").unwrap().len(), 3);
    }
}

fn compressed_attribute(mut attr: Vec<u8>, allocated: u64) -> Vec<u8> {
    attr[0x0C..0x0E].copy_from_slice(&raw::ATTR_FLAG_COMPRESSED.to_le_bytes());
    attr[0x22] = 4;
    attr[0x28..0x30].copy_from_slice(&allocated.to_le_bytes());
    attr
}

#[test]
fn lznt1_reads_compressed_sparse_and_stored_units_at_offsets() {
    let mut image = base_image();
    let unit = 16 * SECTOR;
    let lcn = 130;
    let data_at = lcn * SECTOR;
    let stored_at = (lcn + 16) * SECTOR;
    let packed = [
        0x03, 0xB0, 0x02, b'A', 0xFC, 0x0F, 0x03, 0xB0, 0x02, b'B', 0xFC, 0x0F,
    ];
    image[data_at..data_at + packed.len()].copy_from_slice(&packed);
    image[stored_at..stored_at + unit].fill(b'C');
    let runs = [0x21, 1, lcn as u8, 0, 0x01, 31, 0x11, 16, 16, 0];
    let size = (unit * 3) as u64;
    let initialized = (unit * 2 + 3000) as u64;
    let data = compressed_attribute(
        non_resident(raw::ATTR_DATA, &[], 47, size, initialized, &runs),
        size,
    );
    put(
        &mut image,
        18,
        &file_record(FILE, &[named(5, "BIN.DAT", false), data]),
    );
    let mut fs = open(image.clone());
    let file = fs.lookup(fs.root(), name("BIN.DAT")).unwrap();
    let mut range = [0; 20];
    assert_eq!(fs.read(file, 4090, &mut range).unwrap(), 20);
    assert_eq!(&range[..6], &[b'A'; 6]);
    assert_eq!(&range[6..], &[b'B'; 14]);
    let bytes = fs.read_to_vec("/BIN.DAT").unwrap();
    assert_eq!(bytes.len(), size as usize);
    assert_eq!(&bytes[..4096], &[b'A'; 4096]);
    assert_eq!(&bytes[4096..unit], &[b'B'; 4096]);
    assert_eq!(&bytes[unit..unit * 2], &[0; 8192]);
    assert_eq!(&bytes[unit * 2..initialized as usize], &[b'C'; 3000]);
    assert!(bytes[initialized as usize..].iter().all(|&byte| byte == 0));
    image[data_at + 5] = 0xF0;
    let mut fs = open(image);
    let file = fs.lookup(fs.root(), name("BIN.DAT")).unwrap();
    assert_eq!(
        Detail::of(&fs.read(file, 0, &mut range).unwrap_err()),
        Some(Detail::CompressionData)
    );
}

#[test]
fn lznt1_units_can_span_attribute_list_extents() {
    let mut image = base_image();
    let size = 8192;
    let first = non_resident(raw::ATTR_DATA, &[], 0, size, size, &[0x21, 1, 130, 0, 0]);
    let first = with_id(compressed_attribute(first, size), 1);
    let second = non_resident(raw::ATTR_DATA, &[], 15, 0, 0, &[0x01, 15, 0]);
    let second = starting_at(compressed_attribute(second, 0), 1);
    let mut entries = list_entry(raw::ATTR_FILE_NAME, &[], 0, 18, 2);
    entries.extend(list_entry(raw::ATTR_DATA, &[], 0, 18, 1));
    entries.extend(list_entry(raw::ATTR_DATA, &[], 1, 22, 0));
    let list = resident(raw::ATTR_ATTRIBUTE_LIST, &[], &entries);
    put(
        &mut image,
        18,
        &file_record(FILE, &[list, with_id(named(5, "BIN.DAT", false), 2), first]),
    );
    put(
        &mut image,
        22,
        &extension_record(18, FILE, std::slice::from_ref(&second)),
    );
    let packed = [
        0x03, 0xB0, 0x02, b'A', 0xFC, 0x0F, 0x03, 0xB0, 0x02, b'B', 0xFC, 0x0F,
    ];
    image[130 * SECTOR..130 * SECTOR + packed.len()].copy_from_slice(&packed);
    let mut fs = open(image.clone());
    let bytes = fs.read_to_vec("/BIN.DAT").unwrap();
    assert_eq!(&bytes[..4096], &[b'A'; 4096]);
    assert_eq!(&bytes[4096..], &[b'B'; 4096]);

    let mut wrong_flags = second.clone();
    wrong_flags[0x0C] = 3;
    for (attr, detail) in [
        (wrong_flags, Detail::Compressed),
        (starting_at(second, 2), Detail::AttributeList),
    ] {
        put(&mut image, 22, &extension_record(18, FILE, &[attr]));
        let mut fs = open(image.clone());
        let error = fs.read_to_vec("/BIN.DAT").unwrap_err();
        assert_eq!(Detail::of(&error), Some(detail));
    }
}

#[test]
fn lznt1_accepts_single_byte_end_padding_and_rejects_truncated_chunks() {
    let mut image = base_image();
    let lcn = 130;
    let data_at = lcn * SECTOR;
    let size = 8192;
    let attr = compressed_attribute(
        non_resident(
            raw::ATTR_DATA,
            &[],
            15,
            size,
            size,
            &[0x21, 1, lcn as u8, 0, 0x01, 15, 0],
        ),
        size,
    );
    put(
        &mut image,
        18,
        &file_record(FILE, &[named(5, "BIN.DAT", false), attr]),
    );
    image[data_at..data_at + 2].copy_from_slice(&0xB1FCu16.to_le_bytes());
    image[data_at + 3] = b'A';
    image[data_at + SECTOR - 1] = 0xFF;
    let mut fs = open(image.clone());
    let bytes = fs.read_to_vec("/BIN.DAT").unwrap();
    assert_eq!(bytes[0], b'A');
    assert!(bytes[1..].iter().all(|&byte| byte == 0));

    image[data_at..data_at + 2].copy_from_slice(&0xB1FEu16.to_le_bytes());
    let mut fs = open(image);
    assert_eq!(
        Detail::of(&fs.read_to_vec("/BIN.DAT").unwrap_err()),
        Some(Detail::CompressionData)
    );
}

#[test]
fn unknown_compression_formats_are_rejected_with_and_without_an_open_cache() {
    for format in [2, 3] {
        let mut image = base_image();
        let mut attr = non_resident(raw::ATTR_DATA, &[], 0, 3, 3, &[0x11, 1, BIN_LCN as u8, 0]);
        attr[0x0C] = format;
        put(
            &mut image,
            18,
            &file_record(FILE, &[named(5, "BIN.DAT", false), attr]),
        );
        let mut fs = open(image);
        let file = fs.lookup(fs.root(), name("BIN.DAT")).unwrap();
        let mut data = [0; 3];
        assert_eq!(
            Detail::of(&fs.read(file, 0, &mut data).unwrap_err()),
            Some(Detail::Compressed)
        );
        fs.open(file, hadris_fs::OpenMode::Read).unwrap();
        assert_eq!(
            Detail::of(&fs.read(file, 0, &mut data).unwrap_err()),
            Some(Detail::Compressed)
        );
    }
}

#[test]
fn wof_and_dedup_reparse_points_are_unsupported() {
    for (tag, unsupported) in [
        (raw::IO_REPARSE_TAG_WOF, true),
        (raw::IO_REPARSE_TAG_DEDUP, true),
        (0x8000_001B, false),
    ] {
        let mut image = base_image();
        let bin = non_resident(
            raw::ATTR_DATA,
            &[],
            0,
            3,
            3,
            &[0x11, 0x01, BIN_LCN as u8, 0],
        );
        let mut value = tag.to_le_bytes().to_vec();
        value.extend_from_slice(&[0; 4]);
        let reparse = resident(raw::ATTR_REPARSE_POINT, &[], &value);
        put(
            &mut image,
            18,
            &file_record(FILE, &[named(5, "BIN.DAT", false), bin, reparse]),
        );
        let mut fs = open(image);
        let result = fs.read_to_vec("/BIN.DAT");
        if unsupported {
            let err = result.unwrap_err();
            assert_eq!(err.kind(), ErrorKind::Unsupported);
            assert_eq!(Detail::of(&err), Some(Detail::ReparseData));
        } else {
            assert_eq!(result.unwrap(), b"bin");
        }
    }
}

fn reparse_link(tag: u32, relative: bool, target: &str) -> Vec<u8> {
    resident(
        raw::ATTR_REPARSE_POINT,
        &[],
        &reparse_value(tag, relative, target),
    )
}

fn reparse_value(tag: u32, relative: bool, target: &str) -> Vec<u8> {
    let target = utf16(target);
    let mut value = vec![
        0;
        if tag == raw::IO_REPARSE_TAG_SYMLINK {
            20
        } else {
            16
        }
    ];
    let data_len = (value.len() - 8 + target.len()) as u16;
    value[..4].copy_from_slice(&tag.to_le_bytes());
    value[4..6].copy_from_slice(&data_len.to_le_bytes());
    value[10..12].copy_from_slice(&(target.len() as u16).to_le_bytes());
    if relative {
        value[16] = 1;
    }
    value.extend(target);
    value
}

#[test]
fn oversized_windows_links_can_be_skipped_during_export() {
    let mut image = base_image();
    put(
        &mut image,
        18,
        &file_record(
            FILE,
            &[
                named(5, "BIN.DAT", false),
                reparse_link(raw::IO_REPARSE_TAG_SYMLINK, false, r"D:\docs"),
            ],
        ),
    );
    let target = format!(r"\??\D:\{}", "a".repeat(4200));
    let reparse = reparse_value(raw::IO_REPARSE_TAG_MOUNT_POINT, false, &target);
    let lcn = 130;
    let at = lcn * SECTOR;
    image[at..at + reparse.len()].copy_from_slice(&reparse);
    let clusters = reparse.len().div_ceil(SECTOR);
    let attr = non_resident(
        raw::ATTR_REPARSE_POINT,
        &[],
        (clusters - 1) as u64,
        reparse.len() as u64,
        reparse.len() as u64,
        &[0x21, clusters as u8, lcn as u8, 0, 0],
    );
    put(
        &mut image,
        17,
        &file_record(DIR, &[named(5, "SUBDIR", true), attr]),
    );
    let mut fs = open(image);
    let file = fs.lookup(fs.root(), name("BIN.DAT")).unwrap();
    let junction = fs.lookup(fs.root(), name("SUBDIR")).unwrap();
    assert_eq!(
        fs.readlink(file, &mut []).unwrap_err().kind(),
        ErrorKind::Unsupported
    );
    assert_eq!(fs.stat(junction).unwrap().len(), target.len() as u64);
    let vol = hadris_fs::sync::Volume::new(fs);
    let options = hadris_fs::ReadTreeOptions::new().without_unsupported_symlinks();
    let tree = hadris_fs::sync::read_tree_with_options(&vol, "/", options).unwrap();
    assert!(tree.get("BIN.DAT").is_none());
    assert!(tree.get("SUBDIR").is_none());
    assert!(tree.get("HELLO.TXT").is_some());
}

#[test]
fn reparse_links_keep_windows_targets_separate_from_volume_paths() {
    let mut image = base_image();
    put(
        &mut image,
        18,
        &file_record(
            FILE,
            &[
                named(5, "BIN.DAT", false),
                reparse_link(raw::IO_REPARSE_TAG_SYMLINK, true, r".\HELLO.TXT"),
            ],
        ),
    );
    put(
        &mut image,
        17,
        &file_record(
            DIR,
            &[
                named(5, "SUBDIR", true),
                reparse_link(raw::IO_REPARSE_TAG_MOUNT_POINT, false, r"\??\D:\docs"),
            ],
        ),
    );
    let mut fs = open(image);
    let root = fs.root();
    let file = fs.lookup(root, name("BIN.DAT")).unwrap();
    assert_eq!(fs.stat(file).unwrap().file_type(), FileType::Symlink);
    let mut buf = [0; 64];
    assert_eq!(fs.readlink(file, &mut buf).unwrap(), b"./HELLO.TXT");
    assert_eq!(fs.stat(file).unwrap().len(), 11);
    let hello = fs.lookup(root, name("HELLO.TXT")).unwrap();
    assert_eq!(
        hadris_fs::sync::FileSystem::resolve(&mut fs, b"/BIN.DAT", hadris_fs::Resolve::Follow)
            .unwrap(),
        hello
    );
    assert_eq!(
        fs.readlink(file, &mut buf[..2]).unwrap_err().kind(),
        ErrorKind::LimitExceeded
    );
    assert_eq!(
        fs.read(file, 0, &mut buf).unwrap_err().kind(),
        ErrorKind::Symlink
    );
    let junction = fs.lookup(root, name("SUBDIR")).unwrap();
    assert_eq!(fs.stat(junction).unwrap().file_type(), FileType::Symlink);
    assert_eq!(
        fs.read_windows_link(junction, &mut buf).unwrap(),
        r"\??\D:\docs"
    );
    assert_eq!(
        fs.readlink(junction, &mut buf).unwrap_err().kind(),
        ErrorKind::Unsupported
    );
    let vol = hadris_fs::sync::Volume::new(fs);
    assert_eq!(
        hadris_fs::sync::read_tree(&vol, "/").err().unwrap().kind(),
        ErrorKind::Unsupported
    );
    let options = hadris_fs::ReadTreeOptions::new().without_unsupported_symlinks();
    let tree = hadris_fs::sync::read_tree_with_options(&vol, "/", options).unwrap();
    assert!(tree.get("SUBDIR").is_none());
    assert!(tree.get("HELLO.TXT").is_some());
    assert_eq!(
        tree.get("BIN.DAT").unwrap().target(),
        Some(&b"./HELLO.TXT"[..])
    );
}

#[test]
fn a_malformed_link_is_listed_but_fails_validation() {
    let mut image = base_image();
    let mut reparse = reparse_link(raw::IO_REPARSE_TAG_SYMLINK, true, "HELLO.TXT");
    reparse[24 + 8] = 1;
    put(
        &mut image,
        18,
        &file_record(FILE, &[named(5, "BIN.DAT", false), reparse]),
    );
    let mut fs = open(image);
    let node = fs.lookup(fs.root(), name("BIN.DAT")).unwrap();
    assert_eq!(
        Detail::of(&fs.stat(node).unwrap_err()),
        Some(Detail::ReparseLink)
    );
    let entries = fs.entries("/").unwrap();
    assert!(
        !entries
            .iter()
            .find(|entry| entry.node() == node)
            .unwrap()
            .has_complete_metadata()
    );
}

#[test]
fn large_streams_read_across_runs() {
    let mut image = base_image();
    let len = 3 * SECTOR + 100;
    let runs = [
        0x21,
        0x02,
        STREAM_LCN as u8,
        0,
        0x01,
        0x01,
        0x11,
        0x01,
        0x05,
        0x00,
    ];
    let big = non_resident(raw::ATTR_DATA, &[], 3, len as u64, len as u64, &runs);
    put(
        &mut image,
        18,
        &file_record(FILE, &[named(5, "BIN.DAT", false), big]),
    );
    let content: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
    image[STREAM_LCN * SECTOR..(STREAM_LCN + 2) * SECTOR].copy_from_slice(&content[..2 * SECTOR]);
    let third = (STREAM_LCN + 5) * SECTOR;
    image[third..third + 100].copy_from_slice(&content[3 * SECTOR..]);
    let mut expected = content.clone();
    expected[2 * SECTOR..3 * SECTOR].fill(0);
    let mut fs = open(image);
    assert_eq!(fs.read_to_vec("/BIN.DAT").unwrap(), expected);
    let root = fs.root();
    let bin = fs.lookup(root, name("BIN.DAT")).unwrap();
    let mut buf = [0u8; 700];
    assert_eq!(fs.read(bin, 400, &mut buf).unwrap(), 700);
    assert_eq!(&buf[..], &expected[400..1100]);
}

#[cfg(feature = "async")]
#[test]
fn async_modes_walk_and_reject_corruption() {
    block_on(async {
        let mut fs = hadris_ntfs::async_::NtfsFs::mount(device(base_image()), MountOptions::new())
            .await
            .unwrap();
        assert_eq!(read_async(&mut fs, "/HELLO.TXT").await, b"hello ntfs");
        let mut fs = hadris_ntfs::async_::NtfsFs::mount(
            device(allocation_image(u32::MAX, &[1], None)),
            MountOptions::new(),
        )
        .await
        .unwrap();
        let root = fs.root();
        let sub = fs.lookup(root, name("SUBDIR")).await.unwrap();
        assert!(fs.readdir(sub, DirCursor::START).await.is_err());
    });
}

#[cfg(feature = "async")]
async fn read_async<F: hadris_fs::async_::FileSystem>(fs: &mut F, path: &str) -> Vec<u8> {
    let node = fs
        .resolve(path.as_bytes(), hadris_fs::Resolve::Lexical)
        .await
        .unwrap();
    fs.open(node, hadris_fs::OpenMode::Read).await.unwrap();
    let mut out = Vec::new();
    let mut chunk = [0u8; 512];
    loop {
        match fs.read(node, out.len() as u64, &mut chunk).await.unwrap() {
            0 => break,
            n => out.extend_from_slice(&chunk[..n]),
        }
    }
    fs.close(node).await.unwrap();
    fs.forget(node, 1);
    out
}

#[cfg(feature = "async")]
fn block_on<F: core::future::Future>(future: F) -> F::Output {
    use core::task::{Context, Poll, Waker};
    let mut future = core::pin::pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(out) = future.as_mut().poll(&mut cx) {
            return out;
        }
    }
}

#[test]
fn declared_volume_must_fit_the_device() {
    for sectors in [(IMAGE_LEN / SECTOR + 1) as u64, u64::MAX] {
        let mut image = base_image();
        image[40..48].copy_from_slice(&sectors.to_le_bytes());
        assert_eq!(Detail::of(&open_err(image.clone())), Some(Detail::Geometry));
        #[cfg(feature = "async")]
        block_on(async {
            let err = hadris_ntfs::async_::NtfsFs::mount(device(image), MountOptions::new())
                .await
                .unwrap_err();
            assert_eq!(Detail::of(&err.into_error()), Some(Detail::Geometry));
        });
    }
}

#[test]
fn mapping_pairs_cannot_read_the_device_tail_outside_the_volume() {
    for (lcn, clusters, valid) in [(399u16, 1u8, true), (400, 1, false), (399, 2, false)] {
        let mut image = base_image();
        image[40..48].copy_from_slice(&400u64.to_le_bytes());
        image[lcn as usize * SECTOR..lcn as usize * SECTOR + SECTOR].fill(0xA5);
        let [low, high] = lcn.to_le_bytes();
        let bin = non_resident(
            raw::ATTR_DATA,
            &[],
            u64::from(clusters - 1),
            512,
            512,
            &[0x21, clusters, low, high, 0],
        );
        put(
            &mut image,
            18,
            &file_record(FILE, &[named(5, "BIN.DAT", false), bin]),
        );
        let mut fs = open(image.clone());
        let node = fs.lookup(fs.root(), name("BIN.DAT")).unwrap();
        let mut out = [0xCC; 16];
        let result = fs.read(node, 0, &mut out);
        if valid {
            assert_eq!(result.unwrap(), out.len());
            assert_eq!(out, [0xA5; 16]);
        } else {
            assert_eq!(result.unwrap_err().kind(), ErrorKind::Corrupt);
            assert_eq!(out, [0xCC; 16]);
        }
        #[cfg(feature = "async")]
        block_on(async {
            let mut fs = hadris_ntfs::async_::NtfsFs::mount(device(image), MountOptions::new())
                .await
                .unwrap();
            let node = fs.lookup(fs.root(), name("BIN.DAT")).await.unwrap();
            let mut out = [0xCC; 16];
            let result = fs.read(node, 0, &mut out).await;
            if valid {
                assert_eq!(result.unwrap(), out.len());
                assert_eq!(out, [0xA5; 16]);
            } else {
                assert_eq!(result.unwrap_err().kind(), ErrorKind::Corrupt);
                assert_eq!(out, [0xCC; 16]);
            }
        });
    }
}

#[test]
fn initial_mft_record_must_fit_the_declared_volume() {
    let mut image = base_image();
    let record = image[MFT_LCN * SECTOR..MFT_LCN * SECTOR + REC].to_vec();
    image[399 * SECTOR..399 * SECTOR + REC].copy_from_slice(&record);
    image[40..48].copy_from_slice(&400u64.to_le_bytes());
    image[48..56].copy_from_slice(&399u64.to_le_bytes());
    assert_eq!(
        Detail::of(&open_err(image.clone())),
        Some(Detail::OutsideVolume)
    );
    #[cfg(feature = "async")]
    block_on(async {
        let err = hadris_ntfs::async_::NtfsFs::mount(device(image), MountOptions::new())
            .await
            .unwrap_err();
        assert_eq!(Detail::of(err.error()), Some(Detail::OutsideVolume));
    });
}

#[cfg(feature = "alloc")]
struct CountingDevice {
    inner: MemDevice<Vec<u8>>,
    reads: usize,
}

#[cfg(feature = "alloc")]
impl hadris_io::ErrorType for CountingDevice {
    type Error = core::convert::Infallible;
}

#[cfg(feature = "alloc")]
impl hadris_storage::sync::BlockDevice for CountingDevice {
    fn block_size(&self) -> BlockSize {
        self.inner.block_size()
    }

    fn block_count(&self) -> u64 {
        self.inner.block_count()
    }

    fn read_blocks(
        &mut self,
        first: hadris_storage::BlockIndex,
        buf: &mut [u8],
    ) -> Result<(), hadris_io::Error<Self::Error>> {
        self.reads += 1;
        self.inner.read_blocks(first, buf)
    }
}

#[cfg(feature = "alloc")]
#[test]
fn listing_reuses_the_directory_index_and_its_allocated_block() {
    let dev = CountingDevice {
        inner: device(allocation_image(1024, &[0x03], None)),
        reads: 0,
    };
    let mut fs = NtfsFs::mount(dev, MountOptions::new()).unwrap();
    let dir = fs.lookup(fs.root(), name("SUBDIR")).unwrap();
    let first = fs.readdir(dir, DirCursor::START).unwrap().unwrap();
    let before = fs.device().reads;
    let second = fs.readdir(dir, first.next_cursor()).unwrap().unwrap();
    let listing_reads = fs.device().reads - before;
    assert_eq!(second.name().as_bytes(), b"B.TXT");
    let before = fs.device().reads;
    assert_eq!(second.metadata(), &fs.stat(second.node()).unwrap());
    assert_eq!(listing_reads, fs.device().reads - before);
    let before = fs.device().reads;
    let repeated = fs.readdir(dir, first.next_cursor()).unwrap().unwrap();
    assert_eq!(repeated.metadata(), second.metadata());
    assert_eq!(fs.device().reads, before);
}

#[cfg(feature = "alloc")]
#[test]
fn interleaved_open_reads_reuse_extension_records_until_close() {
    let (image, contents) = listed_image(2);
    let dev = CountingDevice {
        inner: device(image),
        reads: 0,
    };
    let mut fs = NtfsFs::mount(dev, MountOptions::new()).unwrap();
    let bin = fs.lookup(fs.root(), name("BIN.DAT")).unwrap();
    let hello = fs.lookup(fs.root(), name("HELLO.TXT")).unwrap();
    let mut buf = [0; 32];
    fs.open(bin, hadris_fs::OpenMode::Read).unwrap();
    assert_eq!(fs.read(bin, 1010, &mut buf).unwrap(), buf.len());
    fs.open(hello, hadris_fs::OpenMode::Read).unwrap();
    assert!(fs.read(hello, 0, &mut buf).unwrap() > 0);
    let before = fs.device().reads;
    assert_eq!(fs.read(bin, 1010, &mut buf).unwrap(), buf.len());
    assert_eq!(buf, contents[1010..1042]);
    let cached = fs.device().reads - before;
    assert_eq!(
        cached, 2,
        "only the payload from each extent should be read"
    );
    fs.close(bin).unwrap();
    let before = fs.device().reads;
    assert_eq!(fs.read(bin, 1010, &mut buf).unwrap(), buf.len());
    assert!(cached < fs.device().reads - before);
}

#[test]
fn internal_root_without_allocation_or_zero_block_size_fails_mount_instead_of_panicking() {
    let entries = index_child(last_entry(), 0);
    for block_size in [0u32, 1024u32] {
        let mut image = base_image();
        let mut root = index_root(&entries, block_size);
        let value = usize::from(u16::from_le_bytes(root[20..22].try_into().unwrap()));
        root[value + 0x1C] = 1;
        put(
            &mut image,
            raw::RECORD_ROOT,
            &file_record(DIR, &[named(5, ".", true), root]),
        );

        let err = open_err(image.clone());
        assert_eq!(err.kind(), ErrorKind::Corrupt);
        assert_eq!(Detail::of(&err), Some(Detail::Index));

        #[cfg(feature = "async")]
        block_on(async {
            let err = hadris_ntfs::async_::NtfsFs::mount(device(image), MountOptions::new())
                .await
                .unwrap_err();
            assert_eq!(err.error().kind(), ErrorKind::Corrupt);
            assert_eq!(Detail::of(err.error()), Some(Detail::Index));
        });
    }

    // Internal root with allocation but missing bitmap is also rejected.
    let mut image = base_image();
    let mut root = index_root(&entries, 1024);
    let value = usize::from(u16::from_le_bytes(root[20..22].try_into().unwrap()));
    root[value + 0x1C] = 1;
    let alloc_attr = non_resident(
        raw::ATTR_INDEX_ALLOCATION,
        &raw::I30,
        1,
        1024,
        1024,
        &[0x21, 2, INDX_LCN as u8, 0, 0],
    );
    put(
        &mut image,
        raw::RECORD_ROOT,
        &file_record(DIR, &[named(5, ".", true), root, alloc_attr]),
    );
    let err = open_err(image);
    assert_eq!(Detail::of(&err), Some(Detail::Index));

    // Subdirectory with an internal root and zero block size / no allocation fails lookup with Detail::Index.
    let mut image = base_image();
    let mut root = index_root(&entries, 0);
    let value = usize::from(u16::from_le_bytes(root[20..22].try_into().unwrap()));
    root[value + 0x1C] = 1;
    put(
        &mut image,
        17,
        &file_record(DIR, &[named(5, "SUBDIR", true), root]),
    );
    let mut fs = open(image);
    let sub = fs.lookup(fs.root(), name("SUBDIR")).unwrap();
    let err = fs.lookup(sub, name("missing.txt")).unwrap_err();
    assert_eq!(Detail::of(&err), Some(Detail::Index));
}

#[test]
fn attribute_list_validates_extension_base_record_and_stream_name() {
    let first = non_resident(raw::ATTR_DATA, &[], 1, 2000, 2000, &[0x21, 0x02, 150, 0, 0]);
    let second = starting_at(
        non_resident(raw::ATTR_DATA, &[], 3, 0, 0, &[0x21, 0x02, 160, 0, 0]),
        2,
    );

    // 1. Extension record with zero or wrong base_file_record is rejected on ordinary and cached reads.
    for bad_base in [0u64, reference(16), 18 | (u64::from(SEQ + 1) << 48)] {
        let (mut image, _) = listed_image(2);
        put(
            &mut image,
            23,
            &file_record_with_base(bad_base, FILE, std::slice::from_ref(&second)),
        );
        let mut fs = open(image.clone());
        let bin = fs.lookup(fs.root(), name("BIN.DAT")).unwrap();
        let mut buf = [0u8; 32];
        let err = fs.read(bin, 1024, &mut buf).unwrap_err();
        assert_eq!(Detail::of(&err), Some(Detail::AttributeList));

        fs.open(bin, hadris_fs::OpenMode::Read).unwrap();
        let err = fs.read(bin, 1024, &mut buf).unwrap_err();
        assert_eq!(Detail::of(&err), Some(Detail::AttributeList));
        fs.close(bin).unwrap();
    }

    // 2. Extension record whose attribute stream name disagrees with the attribute list is rejected
    //    on ordinary reads, cached extension reads (cache hit), and named stream reads.
    let (mut image, _) = listed_image(2);
    let wrong_name_second = with_id(
        starting_at(
            non_resident(
                raw::ATTR_DATA,
                &utf16("other"),
                3,
                0,
                0,
                &[0x21, 0x02, 160, 0, 0],
            ),
            2,
        ),
        1,
    );
    let alt_wrong_name = with_id(resident(raw::ATTR_DATA, &utf16("wrong"), b"alternate"), 2);
    put(
        &mut image,
        22,
        &extension_record(
            18,
            FILE,
            &[with_id(first, 0), wrong_name_second, alt_wrong_name],
        ),
    );
    let mut list = list_entry(raw::ATTR_FILE_NAME, &[], 0, 18, 3);
    list.extend(list_entry(raw::ATTR_DATA, &[], 0, 22, 0));
    list.extend(list_entry(raw::ATTR_DATA, &[], 2, 22, 1));
    list.extend(list_entry(raw::ATTR_DATA, &utf16("alt"), 0, 22, 2));
    let base = [
        resident(raw::ATTR_ATTRIBUTE_LIST, &[], &list),
        with_id(named(5, "BIN.DAT", false), 3),
    ];
    put(&mut image, 18, &file_record(FILE, &base));

    let mut fs = open(image);
    let bin = fs.lookup(fs.root(), name("BIN.DAT")).unwrap();
    let mut buf = [0u8; 32];
    // Ordinary read hits wrong-named second extent.
    assert_eq!(
        Detail::of(&fs.read(bin, 1024, &mut buf).unwrap_err()),
        Some(Detail::AttributeList)
    );
    // Named stream listing and read hit wrong-named stream.
    assert_eq!(
        Detail::of(&fs.streams(bin, |_, _| {}).unwrap_err()),
        Some(Detail::AttributeList)
    );
    assert_eq!(
        Detail::of(&fs.read_stream_at(bin, "alt", 0, &mut buf).unwrap_err()),
        Some(Detail::AttributeList)
    );
    // Opened read caches extension record 22 on extent 0, then hits cache on extent 1 and rejects mismatched name.
    fs.open(bin, hadris_fs::OpenMode::Read).unwrap();
    assert_eq!(fs.read(bin, 0, &mut buf).unwrap(), buf.len());
    assert_eq!(
        Detail::of(&fs.read(bin, 1024, &mut buf).unwrap_err()),
        Some(Detail::AttributeList)
    );
    fs.close(bin).unwrap();
}
