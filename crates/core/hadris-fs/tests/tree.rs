//! `read_tree` over a mounted volume and `ContentReader` in each mode.

#![cfg(all(feature = "sync", feature = "std"))]

mod common;

use common::sync::{MemFs, fixture};
use hadris_fs::sync::{ContentReader, Volume, read_tree};
use hadris_fs::{Content, ErrorKind, Extent, FileType, host};

fn read_all(content: &Content) -> Vec<u8> {
    let mut reader = ContentReader::open(content).unwrap();
    let mut out = vec![0u8; reader.len() as usize];
    reader.read_exact_at(0, &mut out).unwrap();
    out
}

#[test]
fn read_tree_reads_content_lazily_through_the_volume() {
    let vol = Volume::new(fixture());
    let tree = read_tree(&vol, "/").unwrap();
    let conf = tree.get("etc/conf").unwrap();
    assert_eq!(conf.content().unwrap().len(), 9);
    assert_eq!(read_all(conf.content().unwrap()), b"key=value");
    assert_eq!(tree.get("link").unwrap().target(), Some(&b"etc"[..]));
    assert_eq!(tree.get("etc/up").unwrap().file_type(), FileType::Symlink);
    assert_eq!(vol.lock().unwrap().open_files(), 0);

    let vol = match vol.into_inner() {
        Ok(_) => panic!("the tree holds the volume"),
        Err(vol) => vol,
    };
    let clone = tree.get("a.txt").unwrap().content().unwrap().clone();
    drop(tree);
    assert_eq!(read_all(&clone), b"root a");
    drop(clone);
    let fs = vol.into_inner().ok().unwrap();
    assert_eq!((fs.open_nodes(), fs.open_files()), (1, 0));
}

#[test]
fn read_tree_of_a_file_holds_that_file() {
    let vol = Volume::new(fixture());
    let tree = read_tree(&vol, "/etc/conf").unwrap();
    let names: Vec<_> = tree
        .root()
        .children()
        .map(|(name, _)| name.as_bytes().to_vec())
        .collect();
    assert_eq!(names, [b"conf".to_vec()]);
    let err = read_tree(&vol, "/missing").unwrap_err();
    assert_eq!(
        (err.kind(), err.path()),
        (ErrorKind::NotFound, Some(&b"/missing"[..]))
    );
    drop(tree);
    assert_eq!(vol.into_inner().ok().unwrap().open_nodes(), 1);
}

#[test]
fn read_tree_prefers_the_requested_hard_link_name() {
    let mut fs = fixture();
    fs.alias("/etc", "second", "/etc/conf");
    let vol = Volume::new(fs);
    let tree = read_tree(&vol, "/etc/second").unwrap();
    assert!(tree.get("conf").is_none());
    assert_eq!(
        read_all(tree.get("second").unwrap().content().unwrap()),
        b"key=value"
    );
}

#[test]
fn read_tree_stops_at_cycles_and_depth() {
    for (dir, target) in [("/etc", "/etc"), ("/etc", "/")] {
        let mut fs = fixture();
        fs.alias(dir, "back", target);
        let vol = Volume::new(fs);
        let err = read_tree(&vol, "/").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Corrupt, "{dir} -> {target}");
        assert_eq!(err.path(), Some(&b"/etc/back"[..]));
        assert_eq!(vol.into_inner().ok().unwrap().open_nodes(), 1);
    }
    let mut fs = MemFs::new();
    let mut path = String::new();
    for _ in 0..1023 {
        fs.add(
            if path.is_empty() { "/" } else { &path },
            "d",
            FileType::Dir,
            b"",
        );
        path.push_str("/d");
    }
    fs.add(&path, "child", FileType::Dir, b"");
    let vol = Volume::new(fs);
    let child = format!("{path}/child");
    let err = read_tree(&vol, "/").unwrap_err();
    assert_eq!(err.kind(), ErrorKind::LimitExceeded);
    assert_eq!(err.path(), Some(child.as_bytes()));

    vol.remove_dir(&child).unwrap();
    vol.lock().unwrap().alias(&path, "back", "/");
    let err = read_tree(&vol, "/").unwrap_err();
    let child = format!("{path}/back");
    assert_eq!(err.kind(), ErrorKind::LimitExceeded);
    assert_eq!(err.path(), Some(child.as_bytes()));
    let err = vol.walk("/").unwrap().find_map(Result::err).unwrap();
    assert_eq!(err.kind(), ErrorKind::Corrupt);
    assert_eq!(vol.into_inner().ok().unwrap().open_nodes(), 1);
}

#[test]
fn read_tree_reports_the_directory_that_failed_after_ascending() {
    for (after, directory) in [("/etc", ""), ("/etc/sub", "/etc")] {
        let mut fs = fixture();
        fs.add("/etc", "sub", FileType::Dir, b"");
        fs.fail_listing_after(after);
        let vol = Volume::new(fs);
        let err = read_tree(&vol, "/").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Io);
        assert_eq!(err.path(), Some(directory.as_bytes()));
        assert_eq!(vol.into_inner().ok().unwrap().open_nodes(), 1);
    }
}

#[test]
fn content_reader_reads_every_kind() {
    let mut buf = [0u8; 8];
    let bytes = Content::bytes("hello");
    let mut reader = ContentReader::open(&bytes).unwrap();
    assert_eq!((reader.len(), reader.read_at(1, &mut buf).unwrap()), (5, 4));
    assert_eq!(&buf[..4], b"ello");
    assert_eq!(reader.read_at(5, &mut buf).unwrap(), 0);
    assert_eq!(
        reader.read_exact_at(1, &mut buf).unwrap_err().kind(),
        ErrorKind::Corrupt
    );

    let path = std::env::temp_dir().join(format!("hadris-content-{}", std::process::id()));
    std::fs::write(&path, b"from the host").unwrap();
    let host = host::file(&path).unwrap();
    assert_eq!(host.len(), 13);
    let mut reader = ContentReader::open(&host).unwrap();
    reader.read_exact_at(5, &mut buf).unwrap();
    assert_eq!(&buf, b"the host");
    std::fs::write(&path, b"changed").unwrap();
    let err = ContentReader::open(&host).unwrap_err();
    assert_eq!(
        (err.kind(), err.host_path()),
        (ErrorKind::Corrupt, Some(path.as_path()))
    );
    std::fs::remove_file(&path).unwrap();
    assert_eq!(host::file(&path).unwrap_err().kind(), ErrorKind::NotFound);
    assert_eq!(
        host::file(std::env::temp_dir()).unwrap_err().kind(),
        ErrorKind::IsADirectory
    );

    let stored = Content::stored([Extent::new(0, 4)]).unwrap();
    assert_eq!(
        ContentReader::open(&stored).unwrap_err().kind(),
        ErrorKind::Unsupported
    );
}

/// A disk device read as file content has the device's length, not the 0
/// that its metadata reports. Uses the device CI attaches at
/// `HADRIS_TEST_DISK` with `HADRIS_TEST_DISK_LEN` bytes, and skips when it
/// is unset unless `HADRIS_REQUIRE_TEST_DISK` is set.
#[test]
fn content_path_reads_a_disk_device() {
    let Some(disk) = std::env::var_os("HADRIS_TEST_DISK") else {
        assert!(
            std::env::var_os("HADRIS_REQUIRE_TEST_DISK").is_none(),
            "HADRIS_REQUIRE_TEST_DISK is set but HADRIS_TEST_DISK is not"
        );
        eprintln!("skipped: HADRIS_TEST_DISK is not set");
        return;
    };
    let len: u64 = std::env::var("HADRIS_TEST_DISK_LEN")
        .expect("HADRIS_TEST_DISK_LEN")
        .parse()
        .unwrap();
    let content = host::file(disk).unwrap();
    let mut reader = ContentReader::open(&content).unwrap();
    assert_eq!(reader.len(), len);
    let size: usize = std::env::var("HADRIS_TEST_DISK_BLOCK_SIZE")
        .unwrap_or_else(|_| String::from("512"))
        .parse()
        .unwrap();
    let mut block = vec![0u8; size];
    reader.read_exact_at(len - size as u64, &mut block).unwrap();
}

#[cfg(feature = "async")]
#[test]
fn lazy_content_is_read_in_its_own_mode() {
    use common::asynch;
    use hadris_fs::async_::{
        ContentReader as AsyncReader, SendVolume, Sendable, read_tree as read_tree_async,
    };

    let vol = SendVolume::new(Sendable::new(asynch::fixture()));
    let tree = common::block_on(read_tree_async(&vol, "/")).unwrap();
    let content = tree.get("etc/conf").unwrap().content().unwrap();
    let mut buf = [0u8; 16];
    let mut reader = common::block_on(AsyncReader::open(content)).unwrap();
    assert_eq!(common::block_on(reader.read_at(4, &mut buf)).unwrap(), 5);
    assert_eq!(&buf[..5], b"value");
    assert_eq!(
        ContentReader::open(content).unwrap_err().kind(),
        ErrorKind::Unsupported
    );

    let sync_vol = Volume::new(fixture());
    let sync_tree = read_tree(&sync_vol, "/").unwrap();
    let sync_content = sync_tree.get("a.txt").unwrap().content().unwrap();
    assert_eq!(
        common::block_on(AsyncReader::open(sync_content))
            .unwrap_err()
            .kind(),
        ErrorKind::Unsupported
    );
    let path = std::env::temp_dir().join(format!("hadris-async-content-{}", std::process::id()));
    std::fs::write(&path, b"x").unwrap();
    let host = host::file(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    assert_eq!(
        common::block_on(AsyncReader::open(&host))
            .unwrap_err()
            .kind(),
        ErrorKind::Unsupported
    );
    drop(tree);
    assert_eq!(
        common::block_on(vol.into_inner())
            .ok()
            .unwrap()
            .open_nodes(),
        1
    );
}

#[test]
fn read_tree_takes_metadata_from_the_listing() {
    let vol = Volume::new(fixture());
    let before = vol.lock().unwrap().lookups_and_stats();
    let tree = read_tree(&vol, "/").unwrap();
    let after = vol.lock().unwrap().lookups_and_stats();
    assert_eq!(
        (after.0 - before.0, after.1 - before.1),
        (7, 1),
        "one lookup per file and symlink, one stat for the top"
    );
    assert_eq!(tree.get("etc/conf").unwrap().content().unwrap().len(), 9);
    drop(tree);
    assert_eq!(vol.into_inner().ok().unwrap().open_nodes(), 1);
}

#[test]
fn read_tree_fails_at_an_entry_listed_as_damaged() {
    for path in ["/etc/conf", "/link"] {
        let mut fs = fixture();
        fs.damage(path);
        let vol = Volume::new(fs);
        let err = read_tree(&vol, "/").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Corrupt, "{path}");
        assert_eq!(err.path(), Some(path.as_bytes()));
        assert_eq!(vol.into_inner().ok().unwrap().open_nodes(), 1);
    }
}

#[test]
fn read_tree_refuses_a_directory_with_two_names() {
    let mut fs = fixture();
    fs.alias("/", "zz", "/etc");
    let vol = Volume::new(fs);
    let err = read_tree(&vol, "/").unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Corrupt);
    assert_eq!(err.path(), Some(&b"/zz"[..]));
    assert_eq!(vol.into_inner().ok().unwrap().open_nodes(), 1);
}
