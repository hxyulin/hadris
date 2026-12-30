//! Security and hardening regression tests for `hadris_fs::host`.

#![cfg(all(feature = "sync", feature = "std"))]

#[cfg(windows)]
use hadris_fs::ErrorKind;
use hadris_fs::host;
#[cfg(unix)]
use hadris_fs::host::{OnError, Symlinks, TreeOptions};
#[cfg(unix)]
use hadris_fs::sync::ContentReader;
use hadris_fs::{Content, Node, Tree};
#[cfg(unix)]
use hadris_fs::{DateTime, Permissions, SetAttr};

#[cfg(unix)]
#[test]
fn write_tree_strips_special_bits_on_files_and_dirs() {
    use std::os::unix::fs::PermissionsExt;

    let scratch = tempfile::tempdir().unwrap();
    let out = scratch.path().join("out");
    let mut tree = Tree::new();
    tree.insert(
        "sticky_dir",
        Node::dir().with_attrs(SetAttr::new().with_permissions(Permissions::new(0o1777))),
    )
    .unwrap();
    tree.insert(
        "sticky_dir/sgid_dir",
        Node::dir().with_attrs(SetAttr::new().with_permissions(Permissions::new(0o2750))),
    )
    .unwrap();
    tree.insert(
        "sticky_dir/sgid_dir/suid_bin",
        Node::file(Content::bytes(b"payload"))
            .with_attrs(SetAttr::new().with_permissions(Permissions::new(0o6755))),
    )
    .unwrap();

    host::write_tree(&out, &tree).unwrap();

    let mode = |rel: &str| {
        std::fs::symlink_metadata(out.join(rel))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777
    };
    assert_eq!(mode("sticky_dir"), 0o777);
    assert_eq!(mode("sticky_dir/sgid_dir"), 0o750);
    assert_eq!(mode("sticky_dir/sgid_dir/suid_bin"), 0o755);
}

#[cfg(unix)]
#[test]
fn write_tree_preserves_preexisting_directory_permissions_and_times() {
    use std::os::unix::fs::PermissionsExt;

    let scratch = tempfile::tempdir().unwrap();
    let out = scratch.path().join("out");
    let existing = out.join("existing");
    std::fs::create_dir_all(&existing).unwrap();
    std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o700)).unwrap();

    let tree_time = DateTime::from_unix_seconds(1_500_000_000).unwrap();
    let mut tree = Tree::new();
    tree.insert(
        "existing",
        Node::dir().with_attrs(
            SetAttr::new()
                .with_permissions(Permissions::new(0o1777))
                .with_modified(tree_time),
        ),
    )
    .unwrap();
    tree.insert("existing/child.txt", Node::file(Content::bytes(b"ok")))
        .unwrap();
    tree.insert(
        "existing/new_sub",
        Node::dir().with_attrs(
            SetAttr::new()
                .with_permissions(Permissions::new(0o1750))
                .with_modified(tree_time),
        ),
    )
    .unwrap();
    tree.insert(
        "existing/new_sub/file.txt",
        Node::file(Content::bytes(b"nested")),
    )
    .unwrap();

    host::write_tree(&out, &tree).unwrap();

    let existing_meta = std::fs::symlink_metadata(&existing).unwrap();
    assert_eq!(existing_meta.permissions().mode() & 0o7777, 0o700);
    assert_ne!(
        existing_meta
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
        1_500_000_000
    );

    let new_sub_meta = std::fs::symlink_metadata(existing.join("new_sub")).unwrap();
    assert_eq!(new_sub_meta.permissions().mode() & 0o7777, 0o750);
    assert_eq!(
        new_sub_meta
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
        1_500_000_000
    );
}

#[cfg(unix)]
#[test]
fn write_tree_keeps_names_that_only_look_like_drive_prefixes() {
    let scratch = tempfile::tempdir().unwrap();
    let mut tree = Tree::new();
    for name in ["dosdevices/c:", "a:b.txt"] {
        tree.insert(name, Node::file(Content::bytes(b"x"))).unwrap();
    }
    host::write_tree(scratch.path(), &tree).unwrap();
    for name in ["dosdevices/c:", "a:b.txt"] {
        assert_eq!(std::fs::read(scratch.path().join(name)).unwrap(), b"x");
    }
}

#[cfg(windows)]
#[test]
fn write_tree_rejects_drive_prefixed_names() {
    let scratch = tempfile::tempdir().unwrap();
    for bad in ["C:", "C:evil", "c:sub"] {
        let mut tree = Tree::new();
        tree.insert(bad, Node::file(Content::bytes(b"x"))).unwrap();
        let err = host::write_tree(scratch.path(), &tree).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput, "{bad:?}");
    }
    assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn read_tree_refuses_symlink_swap_during_traversal() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    for policy in [Symlinks::Keep, Symlinks::Skip, Symlinks::Fail] {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("src");
        let outside = scratch.path().join("outside");
        let backup = scratch.path().join("backup");
        std::fs::create_dir_all(root.join("dir")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(root.join("dir/inside.txt"), b"inside").unwrap();
        std::fs::write(root.join("z_trigger"), b"t").unwrap();
        std::fs::write(outside.join("secret.txt"), b"TOPSECRET").unwrap();

        let swapped = Arc::new(AtomicBool::new(false));
        let swapped_cb = Arc::clone(&swapped);
        let dir_path = root.join("dir");
        let outside_cb = outside.clone();
        let backup_cb = backup.clone();

        let options = TreeOptions::new()
            .with_symlinks(policy)
            .with_exclude(move |path| {
                if path.file_name().is_some_and(|name| name == "z_trigger")
                    && !swapped_cb.swap(true, Ordering::SeqCst)
                {
                    std::fs::rename(&dir_path, &backup_cb).unwrap();
                    std::os::unix::fs::symlink(&outside_cb, &dir_path).unwrap();
                    return true;
                }
                false
            });

        let err = host::read_tree(&root, &options).unwrap_err();
        assert!(swapped.load(Ordering::SeqCst));
        assert!(err.host_path().is_some(), "{policy:?}: {err}");

        let skip_options = TreeOptions::new()
            .with_symlinks(policy)
            .with_on_error(OnError::Skip);
        let (tree, skipped) = host::read_tree(&root, &skip_options).unwrap();
        assert!(tree.get("dir/secret.txt").is_none(), "{policy:?}");
        if policy == Symlinks::Fail {
            assert!(!skipped.is_empty());
        }
    }
}

#[cfg(unix)]
#[test]
fn read_tree_refuses_symlink_swap_before_deferred_reads() {
    for policy in [Symlinks::Keep, Symlinks::Skip, Symlinks::Fail] {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("src");
        let outside = scratch.path().join("outside");
        let backup = scratch.path().join("backup");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(root.join("sub/file.txt"), b"public12").unwrap();
        std::fs::write(root.join("leaf.txt"), b"public34").unwrap();
        std::fs::write(outside.join("file.txt"), b"SECRET12").unwrap();
        std::fs::write(outside.join("leaf.txt"), b"SECRET34").unwrap();

        let (tree, skipped) =
            host::read_tree(&root, &TreeOptions::new().with_symlinks(policy)).unwrap();
        assert!(skipped.is_empty());

        std::fs::remove_file(root.join("leaf.txt")).unwrap();
        std::os::unix::fs::symlink(outside.join("leaf.txt"), root.join("leaf.txt")).unwrap();

        std::fs::rename(root.join("sub"), &backup).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("sub")).unwrap();

        for rel in ["leaf.txt", "sub/file.txt"] {
            let content = tree.get(rel).unwrap().content().unwrap();
            let mut reader = ContentReader::open(content).unwrap();
            let mut buf = [0u8; 8];
            let err = reader.read_exact_at(0, &mut buf).unwrap_err();
            assert!(err.host_path().is_some(), "{policy:?} {rel}: {err}");
            assert_ne!(&buf, b"SECRET12");
            assert_ne!(&buf, b"SECRET34");
        }
    }
}

#[cfg(unix)]
#[test]
fn read_tree_follow_policy_still_follows_external_symlinks() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().join("src");
    let outside = scratch.path().join("outside");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("ext.txt"), b"external").unwrap();
    std::os::unix::fs::symlink(&outside, root.join("linked")).unwrap();

    let (tree, skipped) =
        host::read_tree(&root, &TreeOptions::new().with_symlinks(Symlinks::Follow)).unwrap();
    assert!(skipped.is_empty());
    let content = tree.get("linked/ext.txt").unwrap().content().unwrap();
    let mut reader = ContentReader::open(content).unwrap();
    let mut buf = vec![0u8; 8];
    reader.read_exact_at(0, &mut buf).unwrap();
    assert_eq!(&buf, b"external");
}
