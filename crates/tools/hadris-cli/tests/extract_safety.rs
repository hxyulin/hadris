//! Extraction safety and hardening regression tests for `hadris-cli`.

use std::path::Path;
use std::process::{Command, Output};

use hadris_fs::{Content, Node, Tree};
#[cfg(unix)]
use hadris_fs::{Permissions, SetAttr};
use hadris_iso::IsoOptions;
use hadris_storage::{BlockSize, MemDevice};

#[allow(dead_code)]
#[path = "../../../block/hadris-apfs/tests/common/mod.rs"]
mod apfs_common;

fn hadris(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hadris"))
        .args(args)
        .output()
        .unwrap()
}

fn write_iso(path: &Path, tree: &Tree) {
    let mut dev = MemDevice::new(vec![0u8; 2 * 1024 * 1024], BlockSize::new(2048).unwrap());
    hadris_iso::sync::write(&mut dev, tree, &IsoOptions::new().with_rock_ridge()).unwrap();
    std::fs::write(path, dev.into_inner()).unwrap();
}

/// Builds an APFS image containing `/docs` (mode `0o041777`, child `note.txt`
/// mode `0o104755`) and `/C:evil` (mode `0o040755`, child `x.txt`).
fn write_apfs_with_dirs(path: &Path) {
    use hadris_apfs::types::checksum::fletcher64;

    const BLOCK: usize = apfs_common::BLOCK;
    let mut image = apfs_common::write::image();

    let put =
        |b: &mut [u8], at: usize, bytes: &[u8]| b[at..at + bytes.len()].copy_from_slice(bytes);
    let w32 = |b: &mut [u8], at: usize, n: u32| put(b, at, &n.to_le_bytes());
    let w64 = |b: &mut [u8], at: usize, n: u64| put(b, at, &n.to_le_bytes());
    let fs_key = |id: u64, kind: u64| (id | (kind << 60)).to_le_bytes().to_vec();

    let inode = |id: u64, private_id: u64, mode: u16, size: u64| {
        let mut value = vec![0u8; 92];
        w64(&mut value, 0, 2);
        w64(&mut value, 8, private_id);
        put(&mut value, 80, &mode.to_le_bytes());
        if mode & 0xf000 == 0o100000 {
            value.extend_from_slice(&1_u16.to_le_bytes());
            value.extend_from_slice(&40_u16.to_le_bytes());
            value.push(8);
            value.push(0x20);
            value.extend_from_slice(&40_u16.to_le_bytes());
            let mut dstream = vec![0u8; 40];
            w64(&mut dstream, 0, size);
            w64(&mut dstream, 8, BLOCK as u64);
            value.extend_from_slice(&dstream);
        }
        (fs_key(id, 3), value)
    };

    let drec = |parent: u64, name: &[u8], file_id: u64, dtype: u16| {
        let mut entry = apfs_common::drec_entry_bytes(parent, name, file_id, false);
        put(&mut entry.1, 16, &dtype.to_le_bytes());
        entry
    };

    let extent = |private_id: u64, phys_block: u64| {
        let mut key = fs_key(private_id, 8);
        key.extend_from_slice(&0_u64.to_le_bytes());
        let mut value = (BLOCK as u64).to_le_bytes().to_vec();
        value.extend_from_slice(&phys_block.to_le_bytes());
        value.extend_from_slice(&0_u64.to_le_bytes());
        (key, value)
    };

    let mut root = inode(2, 2, 0o040755, 0);
    w64(&mut root.1, 0, 1);

    let mut docs_inode = inode(16, 16, 0o041777, 0);
    w64(&mut docs_inode.1, 0, 2);

    let mut note_inode = inode(17, 17, 0o104755, apfs_common::write::ORIGINAL.len() as u64);
    w64(&mut note_inode.1, 0, 16);

    let mut evil_inode = inode(18, 18, 0o040755, 0);
    w64(&mut evil_inode.1, 0, 2);

    let mut evil_file = inode(19, 19, 0o100644, apfs_common::write::ORIGINAL.len() as u64);
    w64(&mut evil_file.1, 0, 18);

    let records = [
        drec(1, b"root", 2, 4),
        root,
        drec(2, b"C:evil", 18, 4),
        drec(2, b"docs", 16, 4),
        docs_inode,
        drec(16, b"note.txt", 17, 8),
        note_inode,
        (fs_key(17, 6), 1_u32.to_le_bytes().to_vec()),
        extent(17, 61),
        evil_inode,
        drec(18, b"x.txt", 19, 8),
        evil_file,
        (fs_key(19, 6), 1_u32.to_le_bytes().to_vec()),
        extent(19, 61),
    ];

    let mut block = vec![0u8; BLOCK];
    w64(&mut block, 8, 1027);
    w64(&mut block, 16, 1);
    w32(&mut block, 24, 2);
    w32(&mut block, 28, 14);
    put(&mut block, 32, &3_u16.to_le_bytes());
    put(&mut block, 34, &0_u16.to_le_bytes());
    w32(&mut block, 36, records.len() as u32);
    put(&mut block, 40, &0_u16.to_le_bytes());
    put(&mut block, 42, &((records.len() * 8) as u16).to_le_bytes());

    let data_start = 56;
    let value_end = BLOCK - data_start - 40;
    let key_start = records.len() * 8;
    let mut key_off = 0;
    let mut value_off = 0;
    for (i, (key, value)) in records.iter().enumerate() {
        value_off += value.len();
        let toc = data_start + i * 8;
        put(&mut block, toc, &(key_off as u16).to_le_bytes());
        put(&mut block, toc + 2, &(key.len() as u16).to_le_bytes());
        put(&mut block, toc + 4, &(value_off as u16).to_le_bytes());
        put(&mut block, toc + 6, &(value.len() as u16).to_le_bytes());
        put(&mut block, data_start + key_start + key_off, key);
        put(&mut block, data_start + value_end - value_off, value);
        key_off += key.len();
    }
    let info = BLOCK - 40;
    w32(&mut block, info, 0x40);
    w32(&mut block, info + 4, BLOCK as u32);
    let checksum = fletcher64(&block).unwrap();
    w64(&mut block, 0, checksum);
    image[66 * BLOCK..67 * BLOCK].copy_from_slice(&block);

    std::fs::write(path, image).unwrap();
}

#[cfg(unix)]
#[test]
fn iso_extract_selected_dir_refuses_existing_symlink_and_preserves_host_dir_mode() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let image = temp.path().join("disc.iso");
    let mut tree = Tree::new();
    tree.insert(
        "docs",
        Node::dir().with_attrs(SetAttr::new().with_permissions(Permissions::new(0o1777))),
    )
    .unwrap();
    tree.insert(
        "docs/suid.bin",
        Node::file(Content::bytes(b"payload"))
            .with_attrs(SetAttr::new().with_permissions(Permissions::new(0o4755))),
    )
    .unwrap();
    write_iso(&image, &tree);

    let outside = temp.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let out_link = temp.path().join("out_link");
    std::fs::create_dir_all(&out_link).unwrap();
    std::os::unix::fs::symlink(&outside, out_link.join("docs")).unwrap();

    let res = hadris(&[
        "iso",
        "extract",
        image.to_str().unwrap(),
        "-o",
        out_link.to_str().unwrap(),
        "-p",
        "/docs",
    ]);
    assert!(!res.status.success(), "{res:?}");
    assert!(!outside.join("suid.bin").exists());

    let out_existing = temp.path().join("out_existing");
    let existing_docs = out_existing.join("docs");
    std::fs::create_dir_all(&existing_docs).unwrap();
    std::fs::set_permissions(&existing_docs, std::fs::Permissions::from_mode(0o700)).unwrap();

    let res = hadris(&[
        "iso",
        "extract",
        image.to_str().unwrap(),
        "-o",
        out_existing.to_str().unwrap(),
        "-p",
        "/docs",
    ]);
    assert!(res.status.success(), "{res:?}");
    assert_eq!(
        std::fs::symlink_metadata(&existing_docs)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o700
    );
    assert_eq!(
        std::fs::symlink_metadata(existing_docs.join("suid.bin"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o755
    );

    let out_fresh = temp.path().join("out_fresh");
    let res = hadris(&[
        "iso",
        "extract",
        image.to_str().unwrap(),
        "-o",
        out_fresh.to_str().unwrap(),
        "-p",
        "/docs",
    ]);
    assert!(res.status.success(), "{res:?}");
    assert_eq!(
        std::fs::symlink_metadata(out_fresh.join("docs"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o777
    );
    assert_eq!(
        std::fs::symlink_metadata(out_fresh.join("docs/suid.bin"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o755
    );
}

#[test]
fn iso_extract_refuses_a_drive_prefixed_directory_only_on_windows() {
    let temp = tempfile::tempdir().unwrap();
    let image = temp.path().join("drive.iso");
    let mut tree = Tree::new();
    tree.insert("C:evil/file.txt", Node::file(Content::bytes(b"bad")))
        .unwrap();
    write_iso(&image, &tree);

    let out = temp.path().join("out");
    let res = hadris(&[
        "iso",
        "extract",
        image.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "-p",
        "/C:evil",
    ]);
    if cfg!(windows) {
        assert!(!res.status.success(), "{res:?}");
        assert!(!out.exists() || std::fs::read_dir(&out).unwrap().count() == 0);
        return;
    }
    assert!(res.status.success(), "{res:?}");
    assert_eq!(std::fs::read(out.join("C:evil/file.txt")).unwrap(), b"bad");
}

#[cfg(unix)]
#[test]
fn apfs_extract_selected_dir_refuses_symlink_strips_special_bits_and_rejects_drive_prefix() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let image = temp.path().join("dirs.apfs");
    write_apfs_with_dirs(&image);

    let outside = temp.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let out_link = temp.path().join("out_link");
    std::fs::create_dir_all(&out_link).unwrap();
    std::os::unix::fs::symlink(&outside, out_link.join("docs")).unwrap();

    let res = hadris(&[
        "apfs",
        "extract",
        image.to_str().unwrap(),
        "/docs",
        "-o",
        out_link.to_str().unwrap(),
    ]);
    assert!(!res.status.success(), "{res:?}");
    assert!(!outside.join("note.txt").exists());

    let out_existing = temp.path().join("out_existing");
    let existing_docs = out_existing.join("docs");
    std::fs::create_dir_all(&existing_docs).unwrap();
    std::fs::set_permissions(&existing_docs, std::fs::Permissions::from_mode(0o700)).unwrap();

    let res = hadris(&[
        "apfs",
        "extract",
        image.to_str().unwrap(),
        "/docs",
        "-o",
        out_existing.to_str().unwrap(),
    ]);
    assert!(res.status.success(), "{res:?}");
    assert_eq!(
        std::fs::symlink_metadata(&existing_docs)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o700
    );
    assert_eq!(
        std::fs::symlink_metadata(existing_docs.join("note.txt"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o755
    );
    assert_eq!(
        std::fs::read(existing_docs.join("note.txt")).unwrap(),
        apfs_common::write::ORIGINAL
    );

    let out_fresh = temp.path().join("out_fresh");
    let res = hadris(&[
        "apfs",
        "extract",
        image.to_str().unwrap(),
        "/docs",
        "-o",
        out_fresh.to_str().unwrap(),
    ]);
    assert!(res.status.success(), "{res:?}");
    assert_eq!(
        std::fs::symlink_metadata(out_fresh.join("docs"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o777
    );
    assert_eq!(
        std::fs::symlink_metadata(out_fresh.join("docs/note.txt"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o755
    );
}

#[test]
fn apfs_extract_refuses_a_drive_prefixed_directory_only_on_windows() {
    let temp = tempfile::tempdir().unwrap();
    let image = temp.path().join("dirs.apfs");
    write_apfs_with_dirs(&image);

    let out_evil = temp.path().join("out_evil");
    let res = hadris(&[
        "apfs",
        "extract",
        image.to_str().unwrap(),
        "/C:evil",
        "-o",
        out_evil.to_str().unwrap(),
    ]);
    if cfg!(windows) {
        assert!(!res.status.success(), "{res:?}");
        assert!(!out_evil.exists() || std::fs::read_dir(&out_evil).unwrap().count() == 0);
        return;
    }
    assert!(res.status.success(), "{res:?}");
    assert!(out_evil.join("C:evil/x.txt").is_file());
}
