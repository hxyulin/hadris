//! The embedded `Fat`: reading what `FatFs` wrote, writing what `FatFs`,
//! `check` and the host `fsck` accept, handles, the fold option, sync and
//! async parity, and dropped async futures.

#[path = "common/fatfs.rs"]
mod common;
#[path = "common/cancel.rs"]
mod shared;

use std::ops::ControlFlow;

use common::{CASES, Case, INNER_FILES, LONG_NAME, UNICODE_NAME, block_on};
use hadris_fat::embedded::sync::Fat;
use hadris_fat::embedded::{Dir, MountToken, Options};
use hadris_fat_raw::fold_unicode;
use hadris_fs::{
    Attributes, DateTime, DirCursor, ErrorKind, FileType, OpenOptions, SeekFrom, SetAttr,
};
use hadris_storage::{BlockSize, MemDevice};

type Dev = MemDevice<Vec<u8>>;

fn cases() -> impl Iterator<Item = Case> {
    CASES.into_iter().filter(|case| case.block == 512)
}

fn mount(token: &mut MountToken, case: Case, image: Vec<u8>) -> Fat<'_, Dev> {
    Fat::mount(common::device(case, image), token).unwrap()
}

fn names<const N: usize>(fat: &mut Fat<Dev, N>, dir: Dir) -> Vec<String> {
    let mut out = Vec::new();
    fat.list(dir, DirCursor::START, |entry| {
        out.push(entry.chars().collect());
        ControlFlow::Continue(())
    })
    .unwrap();
    out
}

fn read_file<const N: usize>(fat: &mut Fat<Dev, N>, dir: Dir, name: &str) -> Vec<u8> {
    let file = fat.open(dir, name, OpenOptions::new().read()).unwrap();
    let mut out = Vec::new();
    let mut chunk = [0u8; 700];
    loop {
        let n = fat.read(&file, &mut chunk).unwrap();
        if n == 0 {
            break;
        }
        out.extend_from_slice(&chunk[..n]);
    }
    fat.close(file).unwrap();
    out
}

fn write_file<const N: usize>(fat: &mut Fat<Dev, N>, dir: Dir, name: &str, data: &[u8]) {
    let file = fat
        .open(dir, name, OpenOptions::new().write().create().truncate())
        .unwrap();
    for chunk in data.chunks(1000) {
        assert_eq!(fat.write(&file, chunk).unwrap(), chunk.len());
    }
    fat.close(file).unwrap();
}

fn image(fat: Fat<Dev>) -> Vec<u8> {
    fat.unmount().unwrap().into_inner()
}

#[test]
fn reads_what_fatfs_wrote() {
    for case in cases() {
        let built = common::build(case);
        let mut fs = common::mount(case, &built);
        let mut mount_token_0 = MountToken::new();
        let mut fat = mount(&mut mount_token_0, case, built.clone());
        let root = fat.root();
        assert_eq!(
            names(&mut fat, root),
            common::names(&mut fs, "/"),
            "{}",
            case.name
        );
        for name in [
            "README.TXT",
            LONG_NAME,
            UNICODE_NAME,
            "frag.bin",
            "empty.dat",
        ] {
            assert_eq!(
                read_file(&mut fat, root, name),
                common::read(&mut fs, &format!("/{name}")),
                "{}: {name}",
                case.name
            );
        }
        assert_eq!(read_file(&mut fat, root, "readme.txt"), b"hello fat");
        let nested = fat.open_dir(root, "nested dir").unwrap();
        let inner = fat.open_dir(nested, "INNER").unwrap();
        assert_eq!(names(&mut fat, inner).len(), INNER_FILES);
        assert_eq!(
            read_file(&mut fat, inner, "deep.bin"),
            common::read(&mut fs, "/Nested Dir/inner/deep.bin")
        );
        assert_eq!(fat.open_dir(inner, "..").unwrap(), nested);
        assert_eq!(fat.open_dir(nested, "..").unwrap(), root);
        let mut buf = [0u8; 16];
        assert_eq!(fat.label(&mut buf).unwrap(), Some("HADRIS"));
        let meta = fat.metadata(root, "hidden.sys").unwrap();
        assert!(meta.attributes().contains(Attributes::HIDDEN));
        assert_eq!(
            fat.open_dir(root, "README.TXT").unwrap_err().kind(),
            ErrorKind::NotADirectory
        );
        assert_eq!(
            fat.open(root, "missing", OpenOptions::new().read())
                .unwrap_err()
                .kind(),
            ErrorKind::NotFound
        );
        let stats = fat.stats().unwrap();
        assert!(stats.free_blocks().unwrap() < stats.total_blocks());
    }
}

#[test]
fn lists_from_a_cursor_and_opens_listed_nodes() {
    let case = CASES[0];
    let mut mount_token_0 = MountToken::new();
    let mut fat = mount(&mut mount_token_0, case, common::build(case));
    let root = fat.root();
    let all = names(&mut fat, root);
    let mut seen = Vec::new();
    let mut cursor = DirCursor::START;
    loop {
        let mut next = None;
        fat.list(root, cursor, |entry| {
            seen.push(entry.chars().collect::<String>());
            next = Some((entry.next_cursor(), entry.node(), entry.file_type()));
            ControlFlow::Break(())
        })
        .unwrap();
        let Some((after, node, kind)) = next else {
            break;
        };
        if kind == FileType::File {
            let file = fat.open_node(node, OpenOptions::new().read()).unwrap();
            fat.close(file).unwrap();
        }
        cursor = after;
    }
    assert_eq!(seen, all);
}

#[test]
fn created_files_take_the_open_options_attributes() {
    let case = CASES[0];
    let mut token = MountToken::new();
    let mut fat = mount(&mut token, case, common::build(case));
    let root = fat.root();
    let time = DateTime::from_unix_seconds(1_700_000_000).unwrap();
    let attrs = SetAttr::new()
        .with_attributes(Attributes::HIDDEN)
        .with_modified(time);
    let file = fat
        .open(
            root,
            "made.txt",
            OpenOptions::new().write().create_new().with_attr(attrs),
        )
        .unwrap();
    fat.close(file).unwrap();
    let file = fat
        .open(root, "plain.txt", OpenOptions::new().write().create_new())
        .unwrap();
    fat.close(file).unwrap();
    fat.set_attr(root, "plain.txt", &attrs).unwrap();
    let made = fat.metadata(root, "made.txt").unwrap();
    let plain = fat.metadata(root, "plain.txt").unwrap();
    assert!(made.attributes().contains(Attributes::HIDDEN));
    assert_eq!(made.modified(), plain.modified());
    assert_eq!(made.attributes(), plain.attributes());
    let file = fat
        .open(
            root,
            "README.TXT",
            OpenOptions::new().write().create().with_attr(attrs),
        )
        .unwrap();
    fat.close(file).unwrap();
    assert!(
        !fat.metadata(root, "README.TXT")
            .unwrap()
            .attributes()
            .contains(Attributes::HIDDEN),
        "an existing file keeps its attributes"
    );
    common::fsck(&image(fat), "embedded create with attributes");
}

#[test]
fn nodes_outside_the_directories_are_invalid_handles() {
    let (fat16, fat32) = (CASES[1], CASES[2]);
    let mut token_16 = MountToken::new();
    let mut small = mount(&mut token_16, fat16, common::blank(fat16));
    let root = small.root();
    write_file(&mut small, root, "a", b"a");
    let mut node = None;
    small
        .list(root, DirCursor::START, |entry| {
            node = Some(entry.node());
            ControlFlow::Break(())
        })
        .unwrap();
    let node = node.unwrap();
    let small_geo = *small.info();
    let hadris_fat_raw::RootLocation::Fixed { start, .. } = small_geo.root() else {
        panic!("FAT16 has a fixed root");
    };
    let image = common::blank(fat32);
    let big_geo = hadris_fat_raw::parse_boot(image[..512].try_into().unwrap()).unwrap();
    assert!((big_geo.fat_start()..big_geo.data_start()).contains(&start));

    let mut token_32 = MountToken::new();
    let mut big = mount(&mut token_32, fat32, image);
    assert_eq!(
        big.open_node(node, OpenOptions::new().read().write())
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidHandle
    );
}

#[test]
fn stale_nodes_are_invalid_handles() {
    for case in cases() {
        let mut token = MountToken::new();
        let mut fat = mount(&mut token, case, common::blank(case));
        let root = fat.root();
        write_file(&mut fat, root, "a.txt", b"old");
        let mut listed = None;
        fat.list(root, DirCursor::START, |entry| {
            listed = Some(entry.node());
            ControlFlow::Break(())
        })
        .unwrap();
        let listed = listed.unwrap();
        fat.remove_file(root, "a.txt").unwrap();
        write_file(&mut fat, root, "a.txt", b"new data");
        let mut current = None;
        fat.list(root, DirCursor::START, |entry| {
            current = Some(entry.node());
            ControlFlow::Break(())
        })
        .unwrap();
        assert_eq!(
            fat.open_node(listed, OpenOptions::new().read().write())
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidHandle,
            "{}",
            case.name
        );
        assert_ne!(current.unwrap(), listed);
        let file = fat
            .open_node(current.unwrap(), OpenOptions::new().read())
            .unwrap();
        let mut buf = [0u8; 16];
        assert_eq!(fat.read(&file, &mut buf).unwrap(), 8);
        fat.close(file).unwrap();
    }
}

#[test]
fn nodes_of_another_mount_are_invalid_handles() {
    let case = CASES[0];
    let image = common::build(case);
    let mut tokens = [MountToken::new(), MountToken::new()];
    let [first_token, second_token] = &mut tokens;
    let mut first = mount(first_token, case, image.clone());
    let mut second = mount(second_token, case, image);
    let mut node = None;
    first
        .list(first.root(), DirCursor::START, |entry| {
            if entry.file_type() == FileType::File {
                node = Some(entry.node());
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        })
        .unwrap();
    let node = node.unwrap();
    assert_eq!(
        second
            .open_node(node, OpenOptions::new().read())
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidHandle
    );
    let file = first.open_node(node, OpenOptions::new().read()).unwrap();
    first.close(file).unwrap();
}

#[test]
fn labels_serials_extents_and_stat_match_fatfs() {
    use hadris_fat::VolumeLabel;
    for case in cases() {
        let mut token = MountToken::new();
        let mut fat = mount(&mut token, case, common::build(case));
        let root = fat.root();
        let data = common::payload(40_000, 6);
        write_file(&mut fat, root, "mapped.bin", &data);
        fat.set_label(Some(VolumeLabel::new("embedded").unwrap()))
            .unwrap();
        let mut buf = [0u8; 16];
        assert_eq!(fat.label(&mut buf).unwrap(), Some("EMBEDDED"));
        let serial = fat.set_volume_serial(0x0bad_cafe);
        let file = fat
            .open(root, "mapped.bin", OpenOptions::new().read().write())
            .unwrap();
        fat.seek(&file, SeekFrom::End(0)).unwrap();
        fat.write(&file, b"tail").unwrap();
        let meta = fat.stat(&file).unwrap();
        assert_eq!(meta.len(), data.len() as u64 + 4, "{}", case.name);
        assert_eq!(meta.file_type(), FileType::File);
        let mut extents = Vec::new();
        let mut out = [hadris_fs::Extent::new(0, 0); 2];
        let mut from = 0;
        loop {
            let count = fat.extents(&file, from, &mut out).unwrap();
            if count == 0 {
                break;
            }
            extents.extend_from_slice(&out[..count]);
            let last = out[count - 1];
            from = last.file_offset() + last.len();
        }
        fat.close(file).unwrap();
        let after = image(fat);
        common::assert_checks_clean(case, &after, case.name);
        common::fsck(&after, case.name);

        let mut fs = common::mount(case, &after);
        let mut label = [0u8; 16];
        assert_eq!(fs.label(&mut label).unwrap(), Some("EMBEDDED"));
        match serial {
            Ok(()) => assert_eq!(fs.info().volume_serial(), Some(0x0bad_cafe)),
            Err(error) => {
                assert_eq!(error.kind(), ErrorKind::Unsupported);
                assert_eq!(fs.info().volume_serial(), None);
            }
        }
        use common::FsPaths;
        let node = fs.resolve_path("/mapped.bin").unwrap();
        let mut hosted = Vec::new();
        let mut from = 0;
        while fs.extents(node, from, &mut out[..1]).unwrap() == 1 {
            hosted.push(out[0]);
            from = out[0].file_offset() + out[0].len();
        }
        assert_eq!(extents, hosted, "{}", case.name);
        let mut mapped = Vec::new();
        for extent in &extents {
            let at = extent.offset() as usize;
            mapped.extend_from_slice(&after[at..at + extent.len() as usize]);
        }
        let mut expected = data.clone();
        expected.extend_from_slice(b"tail");
        assert_eq!(mapped, expected, "{}", case.name);

        let mut fat = mount(&mut token, case, after);
        fat.set_label(None).unwrap();
        assert_eq!(fat.label(&mut buf).unwrap(), None);
        let after = image(fat);
        common::assert_checks_clean(case, &after, case.name);
    }
}

#[test]
fn writes_what_fatfs_check_and_fsck_accept() {
    for case in cases() {
        let mut mount_token_0 = MountToken::new();
        let mut fat = mount(&mut mount_token_0, case, common::blank(case));
        let root = fat.root();
        let deep = fat.create_dir_all(root, "a/b/c").unwrap();
        assert_eq!(fat.create_dir_all(root, "/a//b/./c/").unwrap(), deep);
        let big = common::payload(70_000, 9);
        write_file(&mut fat, deep, "big file.bin", &big);
        write_file(&mut fat, root, "SHORT.TXT", b"short");
        write_file(&mut fat, root, "mixed Case name.txt", b"long");

        let log = fat
            .open(
                root,
                "log.txt",
                OpenOptions::new().write().create().append(),
            )
            .unwrap();
        fat.write(&log, b"one ").unwrap();
        fat.write(&log, b"two").unwrap();
        fat.close(log).unwrap();

        let file = fat
            .open(
                root,
                "sized.bin",
                OpenOptions::new().read().write().create(),
            )
            .unwrap();
        fat.set_len(&file, 9000).unwrap();
        fat.seek(&file, SeekFrom::Start(8000)).unwrap();
        fat.write(&file, b"end").unwrap();
        fat.set_len(&file, 8003).unwrap();
        assert_eq!(fat.seek(&file, SeekFrom::End(0)).unwrap(), 8003);
        fat.seek(&file, SeekFrom::Start(20_000)).unwrap();
        fat.write(&file, b"far").unwrap();
        fat.close(file).unwrap();

        let b = fat.open_dir(fat.root(), "a").unwrap();
        let b = fat.open_dir(b, "b").unwrap();
        fat.rename(b, "c", root, "moved c").unwrap();
        fat.rename(root, "SHORT.TXT", root, "short.txt").unwrap();
        fat.create_dir(root, "gone").unwrap();
        fat.remove_dir(root, "gone").unwrap();
        write_file(&mut fat, root, "temp.txt", b"temp");
        fat.remove_file(root, "temp.txt").unwrap();
        fat.set_attr(
            root,
            "short.txt",
            &SetAttr::new().with_attributes(Attributes::HIDDEN),
        )
        .unwrap();
        let bytes = image(fat);

        common::assert_checks_clean(case, &bytes, case.name);
        common::fsck(&bytes, case.name);
        let mut fs = common::mount(case, &bytes);
        assert_eq!(common::read(&mut fs, "/moved c/big file.bin"), big);
        assert_eq!(common::read(&mut fs, "/log.txt"), b"one two");
        assert_eq!(common::read(&mut fs, "/short.txt"), b"short");
        let sized = common::read(&mut fs, "/sized.bin");
        assert_eq!(sized.len(), 20_003);
        assert_eq!(&sized[8000..8003], b"end");
        assert!(sized[8003..20_000].iter().all(|&b| b == 0));
        assert_eq!(common::names(&mut fs, "/a/b"), Vec::<String>::new());
        assert!(!common::names(&mut fs, "/").contains(&"gone".to_owned()));
        let names = common::names(&mut fs, "/");
        assert!(names.contains(&"short.txt".to_owned()), "{names:?}");
        assert!(names.contains(&"mixed Case name.txt".to_owned()));
    }
}

#[test]
fn file_growth_and_truncation_cover_every_cluster_size() {
    use hadris_fat::FatOptions;

    for sector in [512, 4096] {
        for shift in 9..=15 {
            let cluster = 1usize << shift;
            if cluster < sector as usize {
                continue;
            }
            let case = Case { sector, ..CASES[0] };
            let before =
                common::formatted(case, FatOptions::new().with_cluster_size(cluster as u32))
                    .into_inner()
                    .into_inner();
            let mut token = MountToken::new();
            let mut fs = mount(&mut token, case, before);
            assert_eq!(fs.info().cluster_shift(), shift);
            let root = fs.root();
            let file = fs
                .open(
                    root,
                    "BOUND.BIN",
                    OpenOptions::new().read().write().create(),
                )
                .unwrap();
            let mut expected = Vec::new();
            for len in [
                0,
                1,
                cluster - 1,
                cluster,
                cluster + 1,
                2 * cluster - 1,
                2 * cluster,
                2 * cluster + 1,
                cluster,
                cluster - 1,
            ] {
                fs.set_len(&file, len as u64).unwrap();
                expected.resize(len, 0);
                if len != 0 {
                    fs.seek(&file, SeekFrom::Start((len - 1) as u64)).unwrap();
                    fs.write(&file, &[9]).unwrap();
                    expected[len - 1] = 9;
                }
                fs.seek(&file, SeekFrom::Start(0)).unwrap();
                let mut data = vec![0xCC; len + 17];
                assert_eq!(fs.read(&file, &mut data).unwrap(), len);
                assert_eq!(&data[..len], expected);
                assert_eq!(&data[len..], &[0xCC; 17]);
            }
            let end = 3 * cluster + 7;
            fs.seek(&file, SeekFrom::Start(end as u64)).unwrap();
            fs.write(&file, b"tail").unwrap();
            expected.resize(end, 0);
            expected.extend_from_slice(b"tail");
            fs.seek(&file, SeekFrom::Start(u32::MAX as u64 - 1))
                .unwrap();
            assert_eq!(
                fs.write(&file, &[1, 2]).unwrap_err().kind(),
                ErrorKind::NoSpace
            );
            assert_eq!(
                fs.set_len(&file, u32::MAX as u64).unwrap_err().kind(),
                ErrorKind::NoSpace
            );
            fs.seek(&file, SeekFrom::Start(u32::MAX as u64)).unwrap();
            assert_eq!(
                fs.write(&file, &[1]).unwrap_err().kind(),
                ErrorKind::FileTooLarge
            );
            fs.close(file).unwrap();
            let bytes = fs.unmount().unwrap().into_inner();
            common::assert_checks_clean(
                case,
                &bytes,
                &format!("sector {sector} cluster {cluster}"),
            );
            let mut hosted = common::mount(case, &bytes);
            assert_eq!(common::read(&mut hosted, "/BOUND.BIN"), expected);
        }
    }
}

#[test]
fn remove_dir_all_empties_a_tree() {
    let case = CASES[2];
    let mut mount_token_0 = MountToken::new();
    let mut fat = mount(&mut mount_token_0, case, common::blank(case));
    let root = fat.root();
    let free = fat.stats().unwrap().free_blocks().unwrap();
    let mut dir = fat.create_dir(root, "top").unwrap();
    for level in 0..20 {
        for i in 0..3 {
            write_file(
                &mut fat,
                dir,
                &format!("file {i}.bin"),
                &common::payload(3000, i),
            );
        }
        fat.create_dir(dir, "empty").unwrap();
        dir = fat.create_dir(dir, &format!("level {level}")).unwrap();
    }
    fat.remove_dir_all(root, "top").unwrap();
    assert_eq!(fat.stats().unwrap().free_blocks().unwrap(), free);
    assert_eq!(names(&mut fat, root), Vec::<String>::new());
    let bytes = image(fat);
    common::assert_checks_clean(case, &bytes, "remove_dir_all");
    common::fsck(&bytes, "remove_dir_all");
}

#[test]
fn directory_rules() {
    let case = CASES[1];
    let mut mount_token_0 = MountToken::new();
    let mut fat = mount(&mut mount_token_0, case, common::blank(case));
    let root = fat.root();
    let dir = fat.create_dir(root, "dir").unwrap();
    write_file(&mut fat, dir, "inside", b"x");
    let kind = |result: Result<(), hadris_fs::Error<_>>| result.unwrap_err().kind();
    assert_eq!(
        kind(fat.remove_dir(root, "dir")),
        ErrorKind::DirectoryNotEmpty
    );
    assert_eq!(kind(fat.remove_file(root, "dir")), ErrorKind::IsADirectory);
    assert_eq!(
        kind(fat.remove_dir(dir, "inside")),
        ErrorKind::NotADirectory
    );
    assert_eq!(
        fat.create_dir(root, "DIR").unwrap_err().kind(),
        ErrorKind::AlreadyExists
    );
    assert_eq!(
        fat.create_dir(root, "bad?name").unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(
        kind(fat.rename(root, "dir", dir, "self")),
        ErrorKind::InvalidInput
    );
    write_file(&mut fat, root, "other", b"y");
    assert_eq!(
        kind(fat.rename(root, "other", root, "DIR")),
        ErrorKind::IsADirectory
    );
    let open = fat.open(dir, "inside", OpenOptions::new().read()).unwrap();
    assert_eq!(kind(fat.remove_file(dir, "inside")), ErrorKind::Busy);
    fat.close(open).unwrap();
    fat.remove_file(dir, "inside").unwrap();
    fat.remove_dir(root, "dir").unwrap();
}

#[test]
fn rename_in_one_directory_does_not_reuse_the_short_name() {
    let case = CASES[1];
    let mut token = MountToken::new();
    let mut fat = mount(&mut token, case, common::blank(case));
    let root = fat.root();
    write_file(&mut fat, root, "long name one.txt", b"one");
    fat.rename(root, "long name one.txt", root, "long name two.txt")
        .unwrap();
    assert_eq!(read_file(&mut fat, root, "LONGNA~2.TXT"), b"one");
    fat.rename(root, "long name two.txt", root, "LONGNA~2.TXT")
        .unwrap();
    fat.rename(root, "LONGNA~2.TXT", root, "longna~2.txt")
        .unwrap();
    assert_eq!(names(&mut fat, root), ["longna~2.txt"]);
    common::fsck(&image(fat), "embedded rename within a directory");
}

#[test]
fn rename_replaces_an_existing_target() {
    let case = CASES[1];
    let mut token = MountToken::new();
    let mut fat = mount(&mut token, case, common::blank(case));
    let root = fat.root();
    write_file(&mut fat, root, "a long source name.txt", b"new");
    write_file(&mut fat, root, "target.txt", &[7; 5000]);
    fat.rename(root, "a long source name.txt", root, "TARGET.TXT")
        .unwrap();
    assert_eq!(read_file(&mut fat, root, "TARGET.TXT"), b"new");
    assert_eq!(names(&mut fat, root), ["TARGET.TXT"]);

    let full = fat.create_dir(root, "full").unwrap();
    write_file(&mut fat, full, "inside", b"x");
    let src = fat.create_dir(root, "src").unwrap();
    write_file(&mut fat, src, "kept", b"k");
    fat.create_dir(root, "empty").unwrap();
    let kind = |result: Result<(), hadris_fs::Error<_>>| result.unwrap_err().kind();
    assert_eq!(
        kind(fat.rename(root, "src", root, "full")),
        ErrorKind::DirectoryNotEmpty
    );
    assert_eq!(
        kind(fat.rename(root, "src", root, "TARGET.TXT")),
        ErrorKind::NotADirectory
    );
    fat.rename(root, "src", root, "empty").unwrap();
    let moved = fat.open_dir(root, "empty").unwrap();
    assert_eq!(read_file(&mut fat, moved, "kept"), b"k");

    write_file(&mut fat, full, "other", b"o");
    let open = fat.open(full, "inside", OpenOptions::new().read()).unwrap();
    assert_eq!(
        kind(fat.rename(full, "other", full, "inside")),
        ErrorKind::Busy
    );
    fat.close(open).unwrap();
    let bytes = image(fat);
    common::assert_checks_clean(case, &bytes, "embedded rename replace");
    common::fsck(&bytes, "embedded rename replace");
}

#[test]
fn handles_are_checked() {
    let case = CASES[0];
    let mut mount_token_0 = MountToken::new();
    let mut one = mount(&mut mount_token_0, case, common::blank(case));
    let mut mount_token_1 = MountToken::new();
    let mut two = mount(&mut mount_token_1, case, common::blank(case));
    let root = one.root();
    write_file(&mut one, root, "a", b"a");
    write_file(&mut two, root, "a", b"a");
    let file = one.open(root, "a", OpenOptions::new().read()).unwrap();
    let other = two.open(root, "a", OpenOptions::new().read()).unwrap();
    let mut buf = [0u8; 4];
    assert_eq!(
        two.read(&file, &mut buf).unwrap_err().kind(),
        ErrorKind::InvalidHandle
    );
    assert_eq!(
        one.write(&file, b"x").unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    one.close(file).unwrap();
    two.close(other).unwrap();

    let mut mount_token_2 = MountToken::new();
    let mut small: Fat<Dev, 2> = Fat::mount(
        common::device(case, common::blank(case)),
        &mut mount_token_2,
    )
    .unwrap();
    let root = small.root();
    let create = OpenOptions::new().write().create();
    let first = small.open(root, "first", create).unwrap();
    small.write(&first, &common::payload(5000, 1)).unwrap();
    drop(first);
    let second = small.open(root, "second", create).unwrap();
    assert_eq!(
        small.open(root, "third", create).unwrap_err().kind(),
        ErrorKind::LimitExceeded
    );
    small.close(second).unwrap();
    let bytes = small.unmount().unwrap().into_inner();
    let mut fs = common::mount(case, &bytes);
    assert_eq!(common::read(&mut fs, "/first"), common::payload(5000, 1));
    common::assert_checks_clean(case, &bytes, "dropped handle");
}

#[test]
fn unicode_folding_is_opt_in() {
    let case = CASES[0];
    let mut mount_token_0 = MountToken::new();
    let mut fat = mount(&mut mount_token_0, case, common::blank(case));
    let root = fat.root();
    write_file(&mut fat, root, "\u{E9}t\u{E9}.txt", b"summer");
    assert_eq!(
        fat.metadata(root, "\u{C9}T\u{C9}.TXT").unwrap_err().kind(),
        ErrorKind::NotFound
    );
    let bytes = image(fat);
    let options = Options::new().with_fold(fold_unicode);
    let mut mount_token_1 = MountToken::new();
    let mut fat: Fat<Dev> =
        Fat::mount_with(common::device(case, bytes), &mut mount_token_1, options).unwrap();
    let root = fat.root();
    assert_eq!(read_file(&mut fat, root, "\u{C9}T\u{C9}.TXT"), b"summer");
}

#[test]
fn refuses_other_block_sizes_and_honours_read_only() {
    let case = CASES[4];
    let mut mount_token_0 = MountToken::new();
    let err = Fat::<Dev>::mount(
        common::device(case, common::blank(case)),
        &mut mount_token_0,
    )
    .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Unsupported);

    let case = CASES[0];
    let options = Options::new().read_only();
    let mut mount_token_1 = MountToken::new();
    let mut fat: Fat<Dev> = Fat::mount_with(
        common::device(case, common::build(case)),
        &mut mount_token_1,
        options,
    )
    .unwrap();
    let root = fat.root();
    assert_eq!(
        fat.create_dir(root, "x").unwrap_err().kind(),
        ErrorKind::ReadOnly
    );
    assert_eq!(
        fat.open(root, "README.TXT", OpenOptions::new().write())
            .unwrap_err()
            .kind(),
        ErrorKind::ReadOnly
    );
    assert_eq!(read_file(&mut fat, root, "README.TXT"), b"hello fat");
}

fn fixed_clock() -> DateTime {
    DateTime::from_unix_seconds(1_700_000_000).unwrap()
}

/// The same operations in both modes give the same image.
#[test]
fn async_matches_sync() {
    use hadris_fat::embedded::async_::Fat as AsyncFat;

    let case = CASES[2];
    let options = Options::new().with_clock(fixed_clock);
    let data = common::payload(20_000, 7);

    let mut mount_token_0 = MountToken::new();
    let mut fat: Fat<Dev> = Fat::mount_with(
        common::device(case, common::blank(case)),
        &mut mount_token_0,
        options,
    )
    .unwrap();
    let root = fat.root();
    let dir = fat.create_dir_all(root, "x/y").unwrap();
    write_file(&mut fat, dir, "data.bin", &data);
    fat.rename(dir, "data.bin", root, "Data File.bin").unwrap();
    fat.remove_dir_all(root, "x").unwrap();
    let sync = image(fat);

    let asynced = block_on(async {
        let mut mount_token_1 = MountToken::new();
        let mut fat: AsyncFat<Dev> = AsyncFat::mount_with(
            common::device(case, common::blank(case)),
            &mut mount_token_1,
            options,
        )
        .await
        .unwrap();
        let root = fat.root();
        let dir = fat.create_dir_all(root, "x/y").await.unwrap();
        let file = fat
            .open(dir, "data.bin", OpenOptions::new().write().create())
            .await
            .unwrap();
        for chunk in data.chunks(1000) {
            fat.write(&file, chunk).await.unwrap();
        }
        fat.close(file).await.unwrap();
        fat.rename(dir, "data.bin", root, "Data File.bin")
            .await
            .unwrap();
        fat.remove_dir_all(root, "x").await.unwrap();
        fat.unmount().await.unwrap().into_inner()
    });
    assert_eq!(sync, asynced);
}

#[test]
#[cfg_attr(
    feature = "tracing",
    ignore = "resource budgets apply without hosted tracing spans"
)]
fn state_and_futures_stay_small() {
    use hadris_fat::embedded::async_::Fat as AsyncFat;

    assert!(size_of::<Fat<(), 4>>() < 2048);
    assert!(size_of::<hadris_fat::embedded::async_::Fat<(), 4>>() < 2048);
    let case = CASES[0];
    let empty = || MemDevice::new(Vec::new(), BlockSize::new(512).unwrap());
    let mut mount_token_0 = MountToken::new();
    let mount = AsyncFat::<Dev>::mount(empty(), &mut mount_token_0);
    assert!(size_of_val(&mount) < 2048, "mount {}", size_of_val(&mount));
    let mut mount_token_1 = MountToken::new();
    let mut fat: AsyncFat<Dev> = block_on(AsyncFat::mount(
        common::device(case, common::blank(case)),
        &mut mount_token_1,
    ))
    .unwrap();
    let root = fat.root();
    let create = fat.create_dir(root, "a long directory name");
    assert!(
        size_of_val(&create) < 3072,
        "create_dir {}",
        size_of_val(&create)
    );
    drop(create);
    let rename = fat.rename(root, "a", root, "b");
    assert!(
        size_of_val(&rename) < 3072,
        "rename {}",
        size_of_val(&rename)
    );
}

const RENAME_SOURCE: &str = "original long name.bin";
const RENAME_TARGET: &str = "renamed entry with another long name.bin";

fn rename_fixture(case: Case, directory: bool) -> Vec<u8> {
    let mut token = MountToken::new();
    let mut fat = mount(&mut token, case, common::blank(case));
    let root = fat.root();
    let source = fat.create_dir(root, "PARENT_A").unwrap();
    fat.create_dir(root, "PARENT_B").unwrap();
    let parent = if directory {
        fat.create_dir(source, RENAME_SOURCE).unwrap()
    } else {
        source
    };
    let name = if directory {
        "child.bin"
    } else {
        RENAME_SOURCE
    };
    let file = fat
        .open(parent, name, OpenOptions::new().write().create())
        .unwrap();
    fat.write(&file, &common::payload(9000, 17)).unwrap();
    fat.close(file).unwrap();
    fat.unmount().unwrap().into_inner()
}

fn rename_stale_fixture(case: Case, directory: bool, cross: bool) -> Vec<u8> {
    use common::FsPaths;
    let mut image = rename_fixture(case, directory);
    let mut token = MountToken::new();
    let mut fat = mount(&mut token, case, image.clone());
    let source = fat.open_dir(fat.root(), "PARENT_A").unwrap();
    let target = if cross {
        fat.open_dir(fat.root(), "PARENT_B").unwrap()
    } else {
        source
    };
    let file_parent = if directory {
        fat.open_dir(source, RENAME_SOURCE).unwrap()
    } else {
        source
    };
    let file_name = if directory {
        "child.bin"
    } else {
        RENAME_SOURCE
    };
    let file = fat
        .open(file_parent, file_name, OpenOptions::new().write().append())
        .unwrap();
    fat.write(&file, b"before").unwrap();
    fat.close(file).unwrap();
    fat.rename(source, RENAME_SOURCE, target, RENAME_TARGET)
        .unwrap();
    let renamed = fat.unmount().unwrap().into_inner();
    let mut fs = common::mount(case, &renamed);
    let parent = if cross { "PARENT_B" } else { "PARENT_A" };
    let node = fs
        .resolve_path(&format!("/{parent}/{RENAME_TARGET}"))
        .unwrap();
    let mut record = [hadris_fs::Extent::new(0, 0)];
    assert_eq!(fs.records(node, &mut record).unwrap(), 1);
    let at = record[0].offset() as usize;
    let expected = &renamed[at..at + 32];
    let mut fs = common::mount(case, &image);
    let node = fs.resolve_path(parent).unwrap();
    assert_eq!(fs.extents(node, 0, &mut record).unwrap(), 1);
    let first = record[0].offset() as usize;
    let end = (first..first + record[0].len() as usize)
        .step_by(32)
        .find(|&at| image[at] == 0)
        .unwrap();
    let destination = end + RENAME_TARGET.encode_utf16().count().div_ceil(13) * 32;
    image[destination..destination + 32].copy_from_slice(expected);
    image[destination + 32..destination + 64].copy_from_slice(expected);
    image[destination + 32..destination + 43].copy_from_slice(b"HIDDEN  BIN");
    common::assert_checks_clean(case, &image, "hidden stale rename entries");
    image
}

fn check_rename_image(case: Case, image: &[u8], directory: bool, cross: bool, suffix: &[u8]) {
    use common::FsPaths;
    common::assert_checks_clean(case, image, "interrupted embedded rename");
    let mut fs = common::mount(case, image);
    let old = format!("/PARENT_A/{RENAME_SOURCE}");
    let new = format!(
        "/{}/{RENAME_TARGET}",
        if cross { "PARENT_B" } else { "PARENT_A" }
    );
    let source = fs.resolve_path(&old).is_ok();
    let target = fs.resolve_path(&new).is_ok();
    assert_ne!(source, target, "exactly one rename owner must remain");
    let mut path = if target { new } else { old };
    if directory {
        path.push_str("/child.bin");
    }
    let mut expected = common::payload(9000, 17);
    expected.extend_from_slice(suffix);
    assert_eq!(common::read(&mut fs, &path), expected);
}

mod cancel {
    use super::*;
    use hadris_fat::embedded::async_::Fat as AsyncFat;
    use hadris_io::{Error, ErrorType};
    use hadris_storage::BlockIndex;
    use hadris_storage::async_::BlockDevice;

    use super::shared::{Rng, run_for};

    /// A memory device whose transfers each yield once.
    struct Yielding(Dev);

    impl ErrorType for Yielding {
        type Error = core::convert::Infallible;
    }

    impl BlockDevice for Yielding {
        fn block_size(&self) -> BlockSize {
            BlockDevice::block_size(&self.0)
        }

        fn block_count(&self) -> u64 {
            BlockDevice::block_count(&self.0)
        }

        fn writable(&self) -> bool {
            BlockDevice::writable(&self.0)
        }

        type State = bool;
        fn poll_read_blocks(
            &mut self,
            state: &mut bool,
            cx: &mut core::task::Context<'_>,
            first: BlockIndex,
            buf: &mut [u8],
        ) -> core::task::Poll<Result<(), Error<Self::Error>>> {
            if !*state {
                *state = true;
                cx.waker().wake_by_ref();
                return core::task::Poll::Pending;
            }
            core::task::Poll::Ready(hadris_storage::sync::BlockDevice::read_blocks(
                &mut self.0,
                first,
                buf,
            ))
        }
        fn poll_write_blocks(
            &mut self,
            state: &mut bool,
            cx: &mut core::task::Context<'_>,
            first: BlockIndex,
            buf: &[u8],
        ) -> core::task::Poll<Result<(), Error<Self::Error>>> {
            if !*state {
                *state = true;
                cx.waker().wake_by_ref();
                return core::task::Poll::Pending;
            }
            core::task::Poll::Ready(hadris_storage::sync::BlockDevice::write_blocks(
                &mut self.0,
                first,
                buf,
            ))
        }
        fn poll_flush(
            &mut self,
            _: &mut bool,
            _: &mut core::task::Context<'_>,
        ) -> core::task::Poll<Result<(), Error<Self::Error>>> {
            core::task::Poll::Ready(Ok(()))
        }
        fn cancel(&mut self, _: &mut bool) {}
    }

    type Vol<'m> = AsyncFat<'m, Yielding, 16>;

    #[test]
    fn sync_releases_cancelled_open_and_close_slots() {
        let case = CASES[0];
        let image = common::build(case);
        for opening in [true, false] {
            let mut finished = false;
            for budget in 1..100 {
                let mut token = MountToken::new();
                let dev = Yielding(common::device(case, image.clone()));
                let mut fat: AsyncFat<Yielding, 1> =
                    block_on(AsyncFat::mount(dev, &mut token)).unwrap();
                let root = fat.root();
                let options = OpenOptions::new().write();
                if opening {
                    if let Some(result) =
                        run_for(fat.open(root, "README.TXT", options.truncate()), budget)
                    {
                        block_on(fat.close(result.unwrap())).unwrap();
                        finished = true;
                    }
                } else {
                    let file = block_on(fat.open(root, "README.TXT", options)).unwrap();
                    block_on(fat.write(&file, b"data")).unwrap();
                    if let Some(result) = run_for(fat.close(file), budget) {
                        result.unwrap();
                        finished = true;
                    }
                }
                block_on(fat.sync()).unwrap();
                let file = block_on(fat.open(root, "README.TXT", options)).unwrap();
                block_on(fat.close(file)).unwrap();
                if finished {
                    break;
                }
            }
            assert!(finished);
        }
    }

    #[test]
    fn rename_and_its_recovery_can_be_cancelled_at_every_await() {
        for case in cases() {
            for directory in [false, true] {
                for cross in [false, true] {
                    let image = rename_stale_fixture(case, directory, cross);
                    let mut recovery_cut = None;
                    let mut rollback_cut = None;
                    let mut finished = false;
                    for budget in 0..200 {
                        let mut token = MountToken::new();
                        let mut fat: Vol = block_on(AsyncFat::mount(
                            Yielding(common::device(case, image.clone())),
                            &mut token,
                        ))
                        .unwrap();
                        let source = block_on(fat.open_dir(fat.root(), "PARENT_A")).unwrap();
                        let target = if cross {
                            block_on(fat.open_dir(fat.root(), "PARENT_B")).unwrap()
                        } else {
                            source
                        };
                        let file_parent = if directory {
                            block_on(fat.open_dir(source, RENAME_SOURCE)).unwrap()
                        } else {
                            source
                        };
                        let file_name = if directory {
                            "child.bin"
                        } else {
                            RENAME_SOURCE
                        };
                        let file = block_on(fat.open(
                            file_parent,
                            file_name,
                            OpenOptions::new().read().write().append(),
                        ))
                        .unwrap();
                        block_on(fat.write(&file, b"before")).unwrap();
                        let result = run_for(
                            fat.rename(source, RENAME_SOURCE, target, RENAME_TARGET),
                            budget,
                        );
                        assert_eq!(
                            block_on(fat.metadata(target, "HIDDEN.BIN"))
                                .err()
                                .map(|error| error.kind()),
                            Some(ErrorKind::NotFound),
                            "{} directory={directory} cross={cross} budget={budget}",
                            case.name,
                        );
                        if result.is_none()
                            && block_on(fat.metadata(target, RENAME_TARGET)).is_err()
                        {
                            rollback_cut = Some(budget);
                        }
                        if result.is_none()
                            && block_on(fat.metadata(target, RENAME_TARGET)).is_ok()
                            && block_on(fat.metadata(source, RENAME_SOURCE)).is_ok()
                        {
                            recovery_cut = Some(budget);
                        }
                        block_on(fat.sync()).unwrap();
                        if directory {
                            let moved = block_on(fat.open_dir(target, RENAME_TARGET)).ok();
                            if let Some(moved) = moved {
                                assert_eq!(block_on(fat.open_dir(moved, "..")).unwrap(), target);
                            }
                        }
                        block_on(fat.write(&file, b"after")).unwrap();
                        block_on(fat.close(file)).unwrap();
                        let image = block_on(fat.unmount()).unwrap().0.into_inner();
                        check_rename_image(case, &image, directory, cross, b"beforeafter");
                        if let Some(result) = result {
                            result.unwrap();
                            finished = true;
                            break;
                        }
                    }
                    assert!(finished);
                    let recovery_cut =
                        recovery_cut.expect("must cancel after destination publication");
                    for recovery_cut in
                        [rollback_cut.expect("must interrupt rollback"), recovery_cut]
                    {
                        let mut finished = false;
                        for budget in 0..200 {
                            let mut token = MountToken::new();
                            let mut fat: Vol = block_on(AsyncFat::mount(
                                Yielding(common::device(case, image.clone())),
                                &mut token,
                            ))
                            .unwrap();
                            let source = block_on(fat.open_dir(fat.root(), "PARENT_A")).unwrap();
                            let target = if cross {
                                block_on(fat.open_dir(fat.root(), "PARENT_B")).unwrap()
                            } else {
                                source
                            };
                            let file_parent = if directory {
                                block_on(fat.open_dir(source, RENAME_SOURCE)).unwrap()
                            } else {
                                source
                            };
                            let file_name = if directory {
                                "child.bin"
                            } else {
                                RENAME_SOURCE
                            };
                            let file = block_on(fat.open(
                                file_parent,
                                file_name,
                                OpenOptions::new().read().write().append(),
                            ))
                            .unwrap();
                            block_on(fat.write(&file, b"before")).unwrap();
                            assert!(
                                run_for(
                                    fat.rename(source, RENAME_SOURCE, target, RENAME_TARGET),
                                    recovery_cut
                                )
                                .is_none()
                            );
                            let result = run_for(fat.sync(), budget);
                            block_on(fat.sync()).unwrap();
                            block_on(fat.write(&file, b"after")).unwrap();
                            block_on(fat.close(file)).unwrap();
                            let image = block_on(fat.unmount()).unwrap().0.into_inner();
                            check_rename_image(case, &image, directory, cross, b"beforeafter");
                            if let Some(result) = result {
                                result.unwrap();
                                finished = true;
                                break;
                            }
                        }
                        assert!(finished, "recovery must complete");
                    }
                }
            }
        }
    }

    async fn step(fat: &mut Vol<'_>, kind: u64, i: u64) -> Result<(), ErrorKind> {
        let root = fat.root();
        let dir_name = format!("directory {}", i % 3);
        let file = format!("file number {}.bin", i % 5);
        let dir = match fat.open_dir(root, &dir_name).await {
            Ok(dir) => dir,
            Err(_) if kind == 0 => fat
                .create_dir(root, &dir_name)
                .await
                .map_err(|err| err.kind())?,
            Err(err) => return Err(err.kind()),
        };
        let data: Vec<u8> = (0..(i as usize % 7) * 1500 + 700)
            .map(|b| (b as u8).wrapping_add(i as u8))
            .collect();
        match kind {
            0 | 1 => {
                let options = OpenOptions::new().write().create();
                let options = if kind == 1 {
                    options.append()
                } else {
                    options.truncate()
                };
                let handle = fat
                    .open(dir, &file, options)
                    .await
                    .map_err(|err| err.kind())?;
                fat.write(&handle, &data).await.map_err(|err| err.kind())?;
                fat.close(handle).await.map_err(|err| err.kind())
            }
            2 => {
                let handle = fat
                    .open(dir, &file, OpenOptions::new().write())
                    .await
                    .map_err(|err| err.kind())?;
                fat.set_len(&handle, (i % 4) * 900)
                    .await
                    .map_err(|err| err.kind())?;
                fat.close(handle).await.map_err(|err| err.kind())
            }
            3 => fat
                .rename(dir, &file, root, &format!("moved {i}.bin"))
                .await
                .map_err(|err| err.kind()),
            4 => fat.remove_file(dir, &file).await.map_err(|err| err.kind()),
            _ => fat
                .remove_dir_all(root, &dir_name)
                .await
                .map_err(|err| err.kind()),
        }
    }

    /// Every future dropped at a random await point leaves a volume that
    /// `check` and `fsck` find clean after the next `sync`.
    #[test]
    fn dropped_futures_leave_a_clean_volume() {
        for case in [CASES[0], CASES[2]] {
            let dev = Yielding(common::device(case, common::blank(case)));
            let mut mount_token_2 = MountToken::new();
            let mut fat: Vol = block_on(AsyncFat::mount(dev, &mut mount_token_2)).unwrap();
            let mut rng = Rng(0x5eed ^ case.size);
            for i in 0..400 {
                let kind = rng.below(6);
                let budget = rng.below(160) as usize;
                let _ = run_for(step(&mut fat, kind, i), budget);
                if i % 20 == 19 {
                    let dev = block_on(fat.unmount()).unwrap();
                    fat = block_on(AsyncFat::mount(dev, &mut mount_token_2)).unwrap();
                }
            }
            let bytes = block_on(fat.unmount()).unwrap().0.into_inner();
            common::assert_checks_clean(case, &bytes, case.name);
            common::fsck(&bytes, case.name);
        }
    }

    #[test]
    fn single_cluster_append_recovers_at_every_await() {
        for case in CASES[..3].iter().copied() {
            let blank = common::blank(case);
            let cluster = hadris_fat_raw::parse_boot(blank[..512].try_into().unwrap())
                .unwrap()
                .cluster_size() as usize;
            let mut token = MountToken::new();
            let mut fs = mount(&mut token, case, blank);
            let root = fs.root();
            write_file(&mut fs, root, "LOG.BIN", &vec![7; cluster]);
            let before = fs.unmount().unwrap().into_inner();
            for budget in 0..100 {
                let mut token = MountToken::new();
                let mut fs: Vol = block_on(AsyncFat::mount(
                    Yielding(common::device(case, before.clone())),
                    &mut token,
                ))
                .unwrap();
                let file =
                    block_on(fs.open(fs.root(), "LOG.BIN", OpenOptions::new().write().append()))
                        .unwrap();
                let result = run_for(fs.write(&file, &[9]), budget);
                block_on(fs.sync()).unwrap();
                block_on(fs.close(file)).unwrap();
                let image = block_on(fs.unmount()).unwrap().0.into_inner();
                common::assert_checks_clean(
                    case,
                    &image,
                    &format!("{} append budget {budget}", case.name),
                );
                let mut token = MountToken::new();
                let mut fs = mount(&mut token, case, image);
                let root = fs.root();
                let data = read_file(&mut fs, root, "LOG.BIN");
                assert_eq!(&data[..cluster], &vec![7; cluster]);
                assert_eq!(data.len(), cluster + usize::from(result.is_some()));
                if let Some(result) = result {
                    assert_eq!(result.unwrap(), 1);
                    assert_eq!(data[cluster], 9);
                    break;
                }
                assert!(budget < 99, "append never completed");
            }
        }
    }

    #[test]
    fn shrink_recovers_at_every_await() {
        for case in CASES[..3].iter().copied() {
            let blank = common::blank(case);
            let cluster = hadris_fat_raw::parse_boot(blank[..512].try_into().unwrap())
                .unwrap()
                .cluster_size() as usize;
            let old = common::payload(4 * cluster, 3);
            let mut token = MountToken::new();
            let mut fs = mount(&mut token, case, blank);
            let root = fs.root();
            write_file(&mut fs, root, "LOG.BIN", &old);
            let before = fs.unmount().unwrap().into_inner();
            for budget in 0..200 {
                let mut token = MountToken::new();
                let mut fs: Vol = block_on(AsyncFat::mount(
                    Yielding(common::device(case, before.clone())),
                    &mut token,
                ))
                .unwrap();
                let file =
                    block_on(fs.open(fs.root(), "LOG.BIN", OpenOptions::new().write())).unwrap();
                let result = run_for(fs.set_len(&file, cluster as u64 + 1), budget);
                block_on(fs.sync()).unwrap();
                block_on(fs.close(file)).unwrap();
                let image = block_on(fs.unmount()).unwrap().0.into_inner();
                common::assert_checks_clean(
                    case,
                    &image,
                    &format!("{} shrink budget {budget}", case.name),
                );
                let mut token = MountToken::new();
                let mut fs = mount(&mut token, case, image);
                let root = fs.root();
                let data = read_file(&mut fs, root, "LOG.BIN");
                assert_eq!(data[..], old[..data.len()]);
                if let Some(result) = result {
                    result.unwrap();
                    assert_eq!(data.len(), cluster + 1);
                    break;
                }
                assert!(budget < 199, "shrink never completed");
            }
        }
    }
}

#[test]
fn files_see_one_size() {
    let case = CASES[0];
    let mut mount_token_0 = MountToken::new();
    let mut fat = mount(&mut mount_token_0, case, common::blank(case));
    let root = fat.root();
    let writer = fat
        .open(root, "shared", OpenOptions::new().write().create())
        .unwrap();
    let reader = fat.open(root, "shared", OpenOptions::new().read()).unwrap();
    fat.write(&writer, b"hello").unwrap();
    let mut buf = [0u8; 8];
    assert_eq!(fat.read(&reader, &mut buf).unwrap(), 5);
    assert_eq!(&buf[..5], b"hello");
    assert_eq!(fat.metadata(root, "shared").unwrap().len(), 5);
    fat.close(writer).unwrap();
    fat.close(reader).unwrap();
}

mod interrupted {
    use super::*;
    use hadris_fat::Detail;
    use hadris_io::Error;
    use hadris_storage::BlockIndex;
    use hadris_storage::sync::BlockDevice;
    use std::cell::Cell;
    use std::rc::Rc;

    /// A device that fails writes after `budget` writes.
    struct Faulty {
        inner: Dev,
        budget: Rc<Cell<usize>>,
    }

    impl hadris_io::ErrorType for Faulty {
        type Error = std::io::Error;
    }

    impl BlockDevice for Faulty {
        fn block_size(&self) -> BlockSize {
            self.inner.block_size()
        }

        fn block_count(&self) -> u64 {
            self.inner.block_count()
        }

        fn writable(&self) -> bool {
            self.inner.writable()
        }

        fn read_blocks(
            &mut self,
            first: BlockIndex,
            buf: &mut [u8],
        ) -> Result<(), Error<Self::Error>> {
            self.inner
                .read_blocks(first, buf)
                .map_err(|err| err.map_device(|never| match never {}))
        }

        fn write_blocks(
            &mut self,
            first: BlockIndex,
            buf: &[u8],
        ) -> Result<(), Error<Self::Error>> {
            if self.budget.get() == 0 {
                return Err(Error::device(std::io::Error::other("cut"), "write failed"));
            }
            self.budget.set(self.budget.get() - 1);
            self.inner
                .write_blocks(first, buf)
                .map_err(|err| err.map_device(|never| match never {}))
        }
    }

    #[test]
    fn rename_and_its_recovery_retry_after_every_failed_write() {
        for case in cases() {
            for directory in [false, true] {
                for cross in [false, true] {
                    let image = rename_stale_fixture(case, directory, cross);
                    let mut recovery_cut = None;
                    let mut rollback_cut = None;
                    let mut finished = false;
                    for budget in 0..100 {
                        let left = Rc::new(Cell::new(usize::MAX));
                        let dev = Faulty {
                            inner: common::device(case, image.clone()),
                            budget: left.clone(),
                        };
                        let mut token = MountToken::new();
                        let mut fat: Fat<Faulty, 16> = Fat::mount(dev, &mut token).unwrap();
                        let source = fat.open_dir(fat.root(), "PARENT_A").unwrap();
                        let target = if cross {
                            fat.open_dir(fat.root(), "PARENT_B").unwrap()
                        } else {
                            source
                        };
                        let file_parent = if directory {
                            fat.open_dir(source, RENAME_SOURCE).unwrap()
                        } else {
                            source
                        };
                        let file_name = if directory {
                            "child.bin"
                        } else {
                            RENAME_SOURCE
                        };
                        let file = fat
                            .open(
                                file_parent,
                                file_name,
                                OpenOptions::new().read().write().append(),
                            )
                            .unwrap();
                        fat.write(&file, b"before").unwrap();
                        left.set(budget);
                        let result = fat.rename(source, RENAME_SOURCE, target, RENAME_TARGET);
                        assert_eq!(
                            fat.metadata(target, "HIDDEN.BIN")
                                .err()
                                .map(|error| error.kind()),
                            Some(ErrorKind::NotFound),
                            "{} directory={directory} cross={cross} budget={budget}",
                            case.name,
                        );
                        if result.is_err() && fat.metadata(target, RENAME_TARGET).is_err() {
                            rollback_cut = Some(budget);
                        }
                        if result.is_err()
                            && fat.metadata(target, RENAME_TARGET).is_ok()
                            && fat.metadata(source, RENAME_SOURCE).is_ok()
                        {
                            recovery_cut = Some(budget);
                        }
                        left.set(usize::MAX);
                        fat.sync().unwrap();
                        if directory {
                            if let Ok(moved) = fat.open_dir(target, RENAME_TARGET) {
                                assert_eq!(fat.open_dir(moved, "..").unwrap(), target);
                            }
                        }
                        fat.write(&file, b"after").unwrap();
                        fat.close(file).unwrap();
                        let image = fat.unmount().unwrap().inner.into_inner();
                        check_rename_image(case, &image, directory, cross, b"beforeafter");
                        match result {
                            Ok(()) => {
                                finished = true;
                                break;
                            }
                            Err(error) => assert_eq!(error.kind(), ErrorKind::Io),
                        }
                    }
                    assert!(finished);
                    let recovery_cut =
                        recovery_cut.expect("must fail after destination publication");
                    for recovery_cut in
                        [rollback_cut.expect("must interrupt rollback"), recovery_cut]
                    {
                        let mut finished = false;
                        for budget in 0..100 {
                            let left = Rc::new(Cell::new(usize::MAX));
                            let dev = Faulty {
                                inner: common::device(case, image.clone()),
                                budget: left.clone(),
                            };
                            let mut token = MountToken::new();
                            let mut fat: Fat<Faulty, 16> = Fat::mount(dev, &mut token).unwrap();
                            let source = fat.open_dir(fat.root(), "PARENT_A").unwrap();
                            let target = if cross {
                                fat.open_dir(fat.root(), "PARENT_B").unwrap()
                            } else {
                                source
                            };
                            let file_parent = if directory {
                                fat.open_dir(source, RENAME_SOURCE).unwrap()
                            } else {
                                source
                            };
                            let file_name = if directory {
                                "child.bin"
                            } else {
                                RENAME_SOURCE
                            };
                            let file = fat
                                .open(
                                    file_parent,
                                    file_name,
                                    OpenOptions::new().read().write().append(),
                                )
                                .unwrap();
                            fat.write(&file, b"before").unwrap();
                            left.set(recovery_cut);
                            assert_eq!(
                                fat.rename(source, RENAME_SOURCE, target, RENAME_TARGET)
                                    .unwrap_err()
                                    .kind(),
                                ErrorKind::Io
                            );
                            left.set(budget);
                            let result = fat.sync();
                            left.set(usize::MAX);
                            fat.sync().unwrap();
                            fat.write(&file, b"after").unwrap();
                            fat.close(file).unwrap();
                            let image = fat.unmount().unwrap().inner.into_inner();
                            check_rename_image(case, &image, directory, cross, b"beforeafter");
                            match result {
                                Ok(()) => {
                                    finished = true;
                                    break;
                                }
                                Err(error) => assert_eq!(error.kind(), ErrorKind::Io),
                            }
                        }
                        assert!(finished);
                    }
                }
            }
        }
    }

    /// A replacing rename cut at any write keeps the target until the moved
    /// source is published under its name; `sync` then leaves either both
    /// files or the moved source alone.
    #[test]
    fn replacing_rename_keeps_the_target_after_every_failed_write() {
        let source = common::payload(9000, 3);
        let target = common::payload(5000, 4);
        for case in cases() {
            let mut token = MountToken::new();
            let mut fat = mount(&mut token, case, common::blank(case));
            let root = fat.root();
            write_file(&mut fat, root, "a long source name.bin", &source);
            write_file(&mut fat, root, "target.bin", &target);
            let image = image(fat);
            let mut finished = false;
            for budget in 0..100 {
                let left = Rc::new(Cell::new(budget));
                let dev = Faulty {
                    inner: common::device(case, image.clone()),
                    budget: left.clone(),
                };
                let mut token = MountToken::new();
                let mut fat: Fat<Faulty> = Fat::mount(dev, &mut token).unwrap();
                let root = fat.root();
                let result = fat.rename(root, "a long source name.bin", root, "TARGET.BIN");
                let what = format!("{} budget={budget}", case.name);
                if let Err(error) = &result {
                    assert_eq!(error.kind(), ErrorKind::Io, "{what}");
                    if fat.metadata(root, "a long source name.bin").is_ok() {
                        let meta = fat.metadata(root, "target.bin");
                        assert!(meta.is_ok(), "{what}: the target is gone");
                    }
                }
                left.set(usize::MAX);
                fat.sync().unwrap();
                let after = fat.unmount().unwrap().inner.into_inner();
                common::assert_checks_clean(case, &after, &what);
                let mut fs = common::mount(case, &after);
                let names = common::names(&mut fs, "/");
                if names.len() == 2 {
                    assert!(result.is_err(), "{what}");
                    assert_eq!(
                        common::read(&mut fs, "/a long source name.bin"),
                        source,
                        "{what}"
                    );
                    assert_eq!(common::read(&mut fs, "/target.bin"), target, "{what}");
                } else {
                    assert_eq!(names, ["TARGET.BIN"], "{what}");
                    assert_eq!(common::read(&mut fs, "/TARGET.BIN"), source, "{what}");
                }
                if result.is_ok() {
                    common::fsck(&after, &what);
                    finished = true;
                    break;
                }
            }
            assert!(finished, "{}", case.name);
        }
    }

    /// A power cut after any write of a replacing rename leaves a volume
    /// where the target's name resolves to the old target with the source
    /// still in place, or to the moved source.
    #[test]
    fn replacing_rename_resolves_by_name_after_a_power_cut() {
        let source = common::payload(9000, 3);
        let target = common::payload(5000, 4);
        for case in cases() {
            let mut token = MountToken::new();
            let mut fat = mount(&mut token, case, common::blank(case));
            let root = fat.root();
            write_file(&mut fat, root, "a long source name.bin", &source);
            write_file(&mut fat, root, "target.bin", &target);
            let image = image(fat);
            let mut finished = false;
            for budget in 0..100 {
                let dev = Faulty {
                    inner: common::device(case, image.clone()),
                    budget: Rc::new(Cell::new(budget)),
                };
                let mut token = MountToken::new();
                let mut fat: Fat<Faulty> = Fat::mount(dev, &mut token).unwrap();
                let root = fat.root();
                let result = fat.rename(root, "a long source name.bin", root, "TARGET.BIN");
                let cut = fat.into_inner().inner.into_inner();
                let what = format!("{} budget={budget}", case.name);
                use common::FsPaths;
                let mut fs = common::mount(case, &cut);
                let named = common::read(&mut fs, "/target.bin");
                if named == target {
                    assert!(result.is_err(), "{what}");
                    assert_eq!(
                        common::read(&mut fs, "/a long source name.bin"),
                        source,
                        "{what}"
                    );
                } else {
                    assert_eq!(named, source, "{what}: the name resolves to neither file");
                }
                if result.is_ok() {
                    assert!(
                        fs.resolve_path("/a long source name.bin").is_err(),
                        "{what}"
                    );
                    finished = true;
                    break;
                }
            }
            assert!(finished, "{}", case.name);
        }
    }

    /// The slot of a file whose `close` failed is freed by the next `sync`
    /// that writes its size.
    #[test]
    fn sync_frees_the_slot_of_a_failed_close() {
        for case in cases() {
            let left = Rc::new(Cell::new(usize::MAX));
            let dev = Faulty {
                inner: common::device(case, common::blank(case)),
                budget: left.clone(),
            };
            let mut token = MountToken::new();
            let mut fat: Fat<Faulty, 1> = Fat::mount(dev, &mut token).unwrap();
            let root = fat.root();
            let write = OpenOptions::new().write().create();
            let file = fat.open(root, "log.bin", write).unwrap();
            fat.write(&file, &[5; 700]).unwrap();
            left.set(0);
            assert_eq!(fat.close(file).unwrap_err().kind(), ErrorKind::Io);
            left.set(usize::MAX);
            assert_eq!(
                fat.open(root, "other", write).unwrap_err().kind(),
                ErrorKind::LimitExceeded
            );
            fat.sync().unwrap();
            let other = fat.open(root, "other", write).unwrap();
            fat.close(other).unwrap();
            assert_eq!(fat.metadata(root, "log.bin").unwrap().len(), 700);
            let after = fat.unmount().unwrap().inner.into_inner();
            common::assert_checks_clean(case, &after, case.name);
        }
    }

    /// A device whose write number `fail` fails once, after reaching the
    /// medium when `land` is set, as a write whose outcome is unknown.
    struct FailAt {
        inner: Dev,
        fail: Rc<Cell<Option<usize>>>,
        land: bool,
    }

    impl hadris_io::ErrorType for FailAt {
        type Error = core::convert::Infallible;
    }

    impl BlockDevice for FailAt {
        fn block_size(&self) -> BlockSize {
            self.inner.block_size()
        }

        fn block_count(&self) -> u64 {
            self.inner.block_count()
        }

        fn writable(&self) -> bool {
            self.inner.writable()
        }

        fn read_blocks(
            &mut self,
            first: BlockIndex,
            buf: &mut [u8],
        ) -> Result<(), Error<Self::Error>> {
            self.inner.read_blocks(first, buf)
        }

        fn write_blocks(
            &mut self,
            first: BlockIndex,
            buf: &[u8],
        ) -> Result<(), Error<Self::Error>> {
            match self.fail.get() {
                Some(0) => {
                    self.fail.set(None);
                    if self.land {
                        self.inner.write_blocks(first, buf)?;
                    }
                    Err(Error::new(ErrorKind::Io, "injected write failure"))
                }
                Some(left) => {
                    self.fail.set(Some(left - 1));
                    self.inner.write_blocks(first, buf)
                }
                None => self.inner.write_blocks(first, buf),
            }
        }
    }

    #[test]
    fn landed_zero_shrink_reconciles_both_open_files() {
        let case = CASES[0];
        let fail = Rc::new(Cell::new(None));
        let dev = FailAt {
            inner: common::device(case, common::blank(case)),
            fail: fail.clone(),
            land: true,
        };
        let mut token = MountToken::new();
        let mut fat: Fat<FailAt, 2> = Fat::mount(dev, &mut token).unwrap();
        let root = fat.root();
        let options = OpenOptions::new().read().write().create();
        let a = fat.open(root, "LOG.BIN", options).unwrap();
        let b = fat.open(root, "LOG.BIN", options).unwrap();
        fat.write(&a, &[7; 2048]).unwrap();
        fat.read(&b, &mut [0; 1024]).unwrap();
        fail.set(Some(0));
        assert_eq!(fat.set_len(&a, 0).unwrap_err().kind(), ErrorKind::Io);
        fat.sync().unwrap();
        for file in [&a, &b] {
            assert_eq!(fat.seek(file, SeekFrom::End(0)).unwrap(), 0);
            assert_eq!(fat.read(file, &mut [0]).unwrap(), 0);
        }
        fat.write(&b, b"new").unwrap();
        let mut data = [0; 3];
        assert_eq!(fat.read(&a, &mut data).unwrap(), 3);
        assert_eq!(&data, b"new");
        fat.close(a).unwrap();
        fat.close(b).unwrap();
        let image = fat.unmount().unwrap().inner.into_inner();
        common::assert_checks_clean(case, &image, "zero shrink");
    }

    #[test]
    fn interrupted_removal_retires_the_directory_handle() {
        let case = CASES[0];
        let fail = Rc::new(Cell::new(None));
        let dev = FailAt {
            inner: common::device(case, common::blank(case)),
            fail: fail.clone(),
            land: true,
        };
        let mut token = MountToken::new();
        let mut fat: Fat<FailAt> = Fat::mount(dev, &mut token).unwrap();
        let root = fat.root();
        let gone = fat.create_dir(root, "GONE").unwrap();
        fail.set(Some(0));
        assert_eq!(
            fat.remove_dir(root, "GONE").unwrap_err().kind(),
            ErrorKind::Io
        );
        fat.sync().unwrap();
        assert_eq!(
            fat.open_dir(gone, ".").unwrap_err().kind(),
            ErrorKind::InvalidHandle
        );
        let image = fat.unmount().unwrap().inner.into_inner();
        common::assert_checks_clean(case, &image, "directory retirement");
    }

    /// A shrink to a non-zero length whose write fails at any step, landed
    /// or not, leaves the old file or the shrunk one, with no lost clusters
    /// once `sync` has recovered.
    #[test]
    fn shrink_recovers_from_a_failed_write_at_every_step() {
        for case in cases().take(3) {
            let blank = common::blank(case);
            let cluster = hadris_fat_raw::parse_boot(blank[..512].try_into().unwrap())
                .unwrap()
                .cluster_size() as usize;
            let old = common::payload(4 * cluster, 3);
            let mut token = MountToken::new();
            let mut fat = mount(&mut token, case, blank);
            let root = fat.root();
            write_file(&mut fat, root, "LOG.BIN", &old);
            let before = image(fat);
            for land in [false, true] {
                let mut completed = false;
                for writes in 0..40 {
                    let what = format!("{} land {land} write {writes}", case.name);
                    let fail = Rc::new(Cell::new(None));
                    let dev = FailAt {
                        inner: common::device(case, before.clone()),
                        fail: fail.clone(),
                        land,
                    };
                    let mut token = MountToken::new();
                    let mut fat: Fat<FailAt> = Fat::mount(dev, &mut token).unwrap();
                    let file = fat
                        .open(fat.root(), "LOG.BIN", OpenOptions::new().write())
                        .unwrap();
                    fail.set(Some(writes));
                    let result = fat.set_len(&file, cluster as u64 + 1);
                    fail.set(None);
                    fat.sync().unwrap();
                    fat.close(file).unwrap();
                    let after = fat.unmount().unwrap().inner.into_inner();
                    let (_, found) =
                        common::check_dev(&mut common::device(case, after.clone()), 8192);
                    let found: Vec<_> = found
                        .into_iter()
                        .filter(|found| found.detail != Detail::FreeCount)
                        .collect();
                    assert_eq!(found, [], "{what}");
                    let data = common::read(&mut common::mount(case, &after), "/LOG.BIN");
                    assert!(
                        data.len() == old.len() || data.len() == cluster + 1,
                        "{what}: length {}",
                        data.len()
                    );
                    assert_eq!(data[..], old[..data.len()], "{what}");
                    if result.is_ok() {
                        assert_eq!(data.len(), cluster + 1, "{what}");
                        completed = true;
                        break;
                    }
                }
                assert!(completed, "{} land {land}: never completed", case.name);
            }
        }
    }

    fn run(fat: &mut Fat<Faulty>, op: u32) -> Result<(), hadris_fs::Error<std::io::Error>> {
        let root = fat.root();
        let write = OpenOptions::new().write();
        match op {
            0 => fat.create_dir(root, "a new directory").map(|_| ()),
            1 => fat.remove_file(root, LONG_NAME),
            2 => fat.rename(root, LONG_NAME, root, "Renamed file.txt"),
            3 => {
                let nested = fat.open_dir(root, "Nested Dir")?;
                fat.rename(nested, "inner", root, "Moved inner")
            }
            4 => {
                let file = fat.open(root, "new file.bin", write.create())?;
                fat.write(&file, &[7u8; 20_000])?;
                fat.close(file)
            }
            5 => {
                let file = fat.open(root, "frag.bin", write)?;
                fat.seek(&file, SeekFrom::Start(50_000))?;
                fat.write(&file, &[3u8; 20_000])?;
                fat.close(file)
            }
            6 => {
                let file = fat.open(root, "frag.bin", write)?;
                fat.set_len(&file, 1)?;
                fat.close(file)
            }
            7 => {
                let file = fat.open(root, "frag.bin", write)?;
                fat.set_len(&file, 90_000)?;
                fat.close(file)
            }
            _ => fat.remove_dir_all(root, "Nested Dir"),
        }
    }

    fn findings(case: Case, image: &[u8]) -> Vec<Detail> {
        let mut dev = common::device(case, image.to_vec());
        common::check_dev(&mut dev, 8192)
            .1
            .into_iter()
            .map(|found| found.detail)
            .collect()
    }

    /// Cutting each operation after each of its writes leaves only what a
    /// power cut may leave, and `sync` on the same `Fat` afterwards cleans
    /// up every interrupted operation.
    #[test]
    fn cut_operations_leave_repairable_volumes() {
        use Detail as K;
        for case in [CASES[0], CASES[2]] {
            let before = common::build(case);
            for op in 0..9 {
                let allowed: &[Detail] = match op {
                    2 | 3 => &[K::CrossLink, K::OrphanLfn, K::DotEntries, K::LostClusters],
                    4..=7 => &[K::LostClusters, K::SizeMismatch, K::OrphanLfn],
                    _ => &[K::LostClusters, K::OrphanLfn],
                };
                for budget in 0.. {
                    let left = Rc::new(Cell::new(budget));
                    let dev = Faulty {
                        inner: common::device(case, before.clone()),
                        budget: left.clone(),
                    };
                    let mut mount_token_1 = MountToken::new();
                    let mut fat: Fat<Faulty> = Fat::mount(dev, &mut mount_token_1).unwrap();
                    let result = run(&mut fat, op);
                    let context = format!("{} op {op} budget {budget}", case.name);
                    let cut = fat.into_inner();
                    let image = cut.inner.into_inner();
                    for detail in findings(case, &image) {
                        assert!(
                            allowed.contains(&detail)
                                || [K::FatCopiesDiffer, K::FreeCount, K::Dirty].contains(&detail),
                            "{context}: {detail:?}"
                        );
                    }
                    let left = Rc::new(Cell::new(budget));
                    let dev = Faulty {
                        inner: common::device(case, before.clone()),
                        budget: left.clone(),
                    };
                    let mut mount_token_2 = MountToken::new();
                    let mut fat: Fat<Faulty> = Fat::mount(dev, &mut mount_token_2).unwrap();
                    let again = run(&mut fat, op);
                    assert_eq!(again.is_ok(), result.is_ok(), "{context}");
                    left.set(usize::MAX);
                    fat.sync().unwrap();
                    let synced = fat.into_inner().inner.into_inner();
                    assert_eq!(findings(case, &synced), [], "{context} then sync");
                    if result.is_ok() {
                        break;
                    }
                }
            }
        }
    }

    #[test]
    fn single_cluster_append_recovers_after_each_failed_write() {
        for case in CASES[..3].iter().copied() {
            let blank = common::blank(case);
            let cluster = hadris_fat_raw::parse_boot(blank[..512].try_into().unwrap())
                .unwrap()
                .cluster_size() as usize;
            let mut token = MountToken::new();
            let mut fs = mount(&mut token, case, blank);
            let root = fs.root();
            write_file(&mut fs, root, "LOG.BIN", &vec![7; cluster]);
            let before = fs.unmount().unwrap().into_inner();
            for budget in 0..10 {
                let left = Rc::new(Cell::new(usize::MAX));
                let dev = Faulty {
                    inner: common::device(case, before.clone()),
                    budget: left.clone(),
                };
                let mut token = MountToken::new();
                let mut fs: Fat<Faulty> = Fat::mount(dev, &mut token).unwrap();
                let file = fs
                    .open(fs.root(), "LOG.BIN", OpenOptions::new().write().append())
                    .unwrap();
                left.set(budget);
                let result = fs.write(&file, &[9]);
                left.set(usize::MAX);
                fs.sync().unwrap();
                fs.close(file).unwrap();
                let image = fs.unmount().unwrap().inner.into_inner();
                assert_eq!(
                    findings(case, &image),
                    [],
                    "{} append budget {budget}",
                    case.name
                );
                let mut token = MountToken::new();
                let mut fs = mount(&mut token, case, image);
                let root = fs.root();
                let data = read_file(&mut fs, root, "LOG.BIN");
                assert_eq!(&data[..cluster], &vec![7; cluster]);
                assert_eq!(data.len(), cluster + usize::from(result.is_ok()));
                if result.is_ok() {
                    assert_eq!(data[cluster], 9);
                    break;
                }
                assert!(budget < 9, "append never completed");
            }
        }
    }
}

#[test]
fn mount_identity_survives_moves_and_ignores_disk_serials() {
    let case = CASES[0];
    let mut tokens = [MountToken::new(), MountToken::new()];
    let [first_token, second_token] = &mut tokens;
    let image_with_serial = |serial| {
        let mut fs = common::mount(case, &common::build(case));
        fs.set_volume_serial(serial).unwrap();
        fs.into_inner().into_inner()
    };
    let mut first = mount(first_token, case, image_with_serial(0));
    let mut second = mount(second_token, case, image_with_serial(4099));
    let a = first
        .open(first.root(), "README.TXT", OpenOptions::new().read())
        .unwrap();
    let b = first
        .open(first.root(), "empty.dat", OpenOptions::new().read())
        .unwrap();
    let foreign = second
        .open(second.root(), "README.TXT", OpenOptions::new().read())
        .unwrap();
    let mut moved = first;
    let mut buf = [0; 16];
    assert_eq!(
        second.read(&a, &mut buf).unwrap_err().kind(),
        ErrorKind::InvalidHandle
    );
    assert_eq!(
        moved.read(&foreign, &mut buf).unwrap_err().kind(),
        ErrorKind::InvalidHandle
    );
    assert_eq!(moved.read(&a, &mut buf).unwrap(), 9);
    assert_eq!(moved.read(&b, &mut buf).unwrap(), 0);
    moved.close(a).unwrap();
    moved.close(b).unwrap();
    second.close(foreign).unwrap();
    let dev = moved.unmount().unwrap();
    let mut remounted: Fat<_> = Fat::mount(dev, first_token).unwrap();
    let file = remounted
        .open(remounted.root(), "README.TXT", OpenOptions::new().read())
        .unwrap();
    assert_eq!(remounted.read(&file, &mut buf).unwrap(), 9);
    remounted.close(file).unwrap();
}

#[test]
fn unmount_after_a_refusal_fails_while_sizes_are_unwritten() {
    use common::script::Scripted;

    let case = CASES[0];
    let before = common::build(case);
    for dirty in [true, false] {
        let (dev, script) = Scripted::new(common::device(case, before.clone()));
        let mut token = MountToken::new();
        let mut fat: Fat<Scripted> = Fat::mount(dev, &mut token).unwrap();
        let root = fat.root();
        let file = fat
            .open(root, "README.TXT", OpenOptions::new().write())
            .unwrap();
        if dirty {
            fat.seek(&file, SeekFrom::End(0)).unwrap();
            assert_eq!(fat.write(&file, &[1u8; 5000]).unwrap(), 5000);
        }
        script.borrow_mut().refuse = true;
        assert_eq!(
            fat.create_dir(root, "x").unwrap_err().kind(),
            ErrorKind::ReadOnly
        );
        assert!(fat.is_read_only());
        if !dirty {
            fat.close(file).unwrap();
            assert_eq!(fat.sync().map_err(|err| err.kind()), Ok(()));
            fat.unmount().unwrap();
            continue;
        }
        assert_eq!(fat.flush(&file).unwrap_err().kind(), ErrorKind::ReadOnly);
        assert_eq!(fat.close(file).unwrap_err().kind(), ErrorKind::ReadOnly);
        assert_eq!(fat.sync().unwrap_err().kind(), ErrorKind::ReadOnly);
        let err = fat.unmount().unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ReadOnly);
        let image = err.into_device().into_image();
        let mut token = MountToken::new();
        let mut fresh = mount(&mut token, case, image);
        let root = fresh.root();
        assert_eq!(read_file(&mut fresh, root, "README.TXT"), b"hello fat");
    }
    let options = Options::new().read_only();
    let mut token = MountToken::new();
    let fat: Fat<Dev> = Fat::mount_with(common::device(case, before), &mut token, options).unwrap();
    fat.unmount().unwrap();
}

#[test]
fn a_file_may_share_the_label_name() {
    use hadris_fat::{FatOptions, VolumeLabel};
    for case in cases() {
        let options = FatOptions::new().with_label(VolumeLabel::new("MYDISK").unwrap());
        let before = common::formatted(case, options).into_inner().into_inner();
        let mut token = MountToken::new();
        let mut fat = mount(&mut token, case, before);
        let root = fat.root();
        write_file(&mut fat, root, "MYDISK", b"disk");
        assert_eq!(names(&mut fat, root), ["MYDISK"]);
        let mut buf = [0u8; 32];
        assert_eq!(fat.label(&mut buf).unwrap(), Some("MYDISK"));
        let after = image(fat);
        common::assert_checks_clean(case, &after, case.name);
        let mut fs = common::mount(case, &after);
        assert_eq!(common::names(&mut fs, "/"), ["MYDISK"]);
    }
}

#[test]
fn dirs_of_removed_directories_fail() {
    for case in cases() {
        let mut token = MountToken::new();
        let mut fat = mount(&mut token, case, common::blank(case));
        let root = fat.root();
        let live = fat.create_dir(root, "live").unwrap();
        let gone = fat.create_dir(root, "gone").unwrap();
        fat.remove_dir(root, "gone").unwrap();
        let stale = |fat: &mut Fat<Dev>| {
            let create = OpenOptions::new().write().create();
            [
                fat.open(gone, "new", create).err().map(|err| err.kind()),
                fat.create_dir(gone, "sub").err().map(|err| err.kind()),
                fat.open_dir(gone, ".").err().map(|err| err.kind()),
                fat.metadata(gone, "x").err().map(|err| err.kind()),
                fat.list(gone, DirCursor::START, |_| ControlFlow::Continue(()))
                    .err()
                    .map(|err| err.kind()),
            ]
        };
        assert_eq!(
            stale(&mut fat),
            [Some(ErrorKind::InvalidHandle); 5],
            "{}",
            case.name
        );
        let replaced = fat.create_dir(root, "replaced").unwrap();
        let moved = fat.create_dir(root, "moved").unwrap();
        fat.rename(root, "moved", root, "replaced").unwrap();
        assert_eq!(
            fat.open_dir(replaced, ".").unwrap_err().kind(),
            ErrorKind::InvalidHandle
        );
        assert_eq!(fat.open_dir(moved, ".").unwrap(), moved);

        let stats = fat.stats().unwrap();
        let len = stats.free_blocks().unwrap() as usize * stats.block_size() as usize;
        let data = common::payload(len, 9);
        let file = fat
            .open(root, "fill", OpenOptions::new().write().create())
            .unwrap();
        for chunk in data.chunks(64 * 1024) {
            assert_eq!(fat.write(&file, chunk).unwrap(), chunk.len());
        }
        fat.close(file).unwrap();
        assert_eq!(
            fat.stats().unwrap().free_blocks().unwrap(),
            0,
            "{}",
            case.name
        );
        assert_eq!(
            stale(&mut fat),
            [Some(ErrorKind::InvalidHandle); 5],
            "{}",
            case.name
        );
        assert_eq!(read_file(&mut fat, root, "fill"), data, "{}", case.name);
        let mut listed = names(&mut fat, root);
        listed.sort();
        assert_eq!(listed, ["fill", "live", "replaced"]);
        assert_eq!(fat.open_dir(root, "replaced").unwrap(), moved);
        assert_eq!(names(&mut fat, live), Vec::<String>::new());
        assert_eq!(fat.open_dir(live, ".").unwrap(), live);
        let bytes = image(fat);
        common::assert_checks_clean(case, &bytes, "stale dir");
    }
}
