#[test]
fn bridge_compares_and_extracts() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    std::fs::create_dir_all(source.join("docs")).unwrap();
    std::fs::write(source.join("empty.txt"), []).unwrap();
    std::fs::write(
        source.join("docs/readme.txt"),
        b"hello from both namespaces",
    )
    .unwrap();
    let image = temp.path().join("bridge.iso");

    assert!(
        hadris("udf")
            .args(["bridge", source.to_str().unwrap(), "--output"])
            .arg(&image)
            .args(["--volume-name", "BRIDGE_TEST"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        hadris("udf")
            .arg("compare")
            .arg(&image)
            .status()
            .unwrap()
            .success()
    );

    let extracted = temp.path().join("extracted");
    let output = hadris("udf")
        .arg("extract")
        .arg(&image)
        .arg("--output")
        .arg(&extracted)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        std::fs::read(extracted.join("docs/readme.txt")).unwrap(),
        b"hello from both namespaces"
    );
}

#[test]
fn compare_exits_with_status_1_when_the_trees_differ() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("a.txt"), b"a").unwrap();
    let image = temp.path().join("bridge.iso");
    let created = hadris("udf")
        .args(["bridge", "--rock-ridge", "-o"])
        .arg(&image)
        .arg(&source)
        .output()
        .unwrap();
    assert!(created.status.success(), "{created:?}");

    let mut bytes = std::fs::read(&image).unwrap();
    let name = b"NM\x0a\x01\0a.txt";
    let at = bytes.windows(name.len()).position(|w| w == name).unwrap();
    bytes[at + 5] = b'b';
    std::fs::write(&image, bytes).unwrap();
    let output = hadris("udf").arg("compare").arg(&image).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
}

#[test]
fn bridge_and_compare_a_wide_deep_unicode_tree() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    let wide = source.join("wide");
    let deep = source.join("alpha/beta/gamma/delta");
    std::fs::create_dir_all(&wide).unwrap();
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::create_dir_all(source.join("sibling-one")).unwrap();
    std::fs::create_dir_all(source.join("sibling-two")).unwrap();
    std::fs::write(deep.join("文档.txt"), "wide Unicode name").unwrap();
    std::fs::write(source.join("café.txt"), "Latin-1 CS0 name").unwrap();
    std::fs::write(source.join("empty.bin"), []).unwrap();
    for index in 0..72 {
        std::fs::write(
            wide.join(format!("entry-{index:03}-long-name.txt")),
            format!("payload {index}"),
        )
        .unwrap();
    }

    let image = temp.path().join("complex.iso");
    let created = hadris("udf")
        .args(["bridge", source.to_str().unwrap(), "--output"])
        .arg(&image)
        .args(["--volume-name", "COMPLEX", "--revision", "2.01", "-J"])
        .output()
        .unwrap();
    assert!(
        created.status.success(),
        "create failed: {}",
        String::from_utf8_lossy(&created.stderr)
    );

    let verified = hadris("udf").arg("compare").arg(&image).output().unwrap();
    assert!(
        verified.status.success(),
        "verify failed: {}",
        String::from_utf8_lossy(&verified.stderr)
    );
    assert!(String::from_utf8_lossy(&verified.stdout).contains("shared entries"));
}

#[test]
fn bridge_supports_an_efi_only_boot_catalog() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("efi.img"), vec![0xA5; 4096]).unwrap();
    let image = temp.path().join("efi-only.iso");

    assert!(
        hadris("udf")
            .args(["bridge", source.to_str().unwrap(), "--output"])
            .arg(&image)
            .args(["--efi-boot", "efi.img"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        hadris("udf")
            .arg("info")
            .arg(&image)
            .status()
            .unwrap()
            .success()
    );
}

#[cfg(unix)]
#[test]
fn bridge_stores_symbolic_links_with_rock_ridge() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("target.txt"), b"target").unwrap();
    symlink("target.txt", source.join("link.txt")).unwrap();

    let output = hadris("udf")
        .args(["bridge", source.to_str().unwrap(), "--output"])
        .arg(temp.path().join("plain.iso"))
        .output()
        .unwrap();
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("link.txt"), "{stderr}");
    let compare = |name: &str| {
        hadris("udf")
            .arg("compare")
            .arg(temp.path().join(name))
            .output()
            .unwrap()
    };
    let missing = compare("plain.iso");
    assert_eq!(missing.status.code(), Some(1), "{missing:?}");

    let output = hadris("udf")
        .args(["bridge", "-R", source.to_str().unwrap(), "--output"])
        .arg(temp.path().join("rr.iso"))
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(!String::from_utf8_lossy(&output.stderr).contains("link.txt"));
    let matching = compare("rr.iso");
    assert!(matching.status.success(), "{matching:?}");
    assert!(String::from_utf8_lossy(&matching.stdout).contains("2 shared entries"));

    let image = temp.path().join("rr.iso");
    let mut bytes = std::fs::read(&image).unwrap();
    let link = b"SL\x11\x01\0\0\x0atarget.txt";
    let at = bytes.windows(link.len()).position(|w| w == link).unwrap();
    bytes[at + 7] = b'x';
    std::fs::write(image, bytes).unwrap();
    let changed = compare("rr.iso");
    assert_eq!(changed.status.code(), Some(1), "{changed:?}");
    assert!(String::from_utf8_lossy(&changed.stderr).contains("mismatch: link.txt"));
}

#[test]
fn compare_accepts_a_rock_ridge_image_with_relocated_directories() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    let deep = source.join("a/b/c/d/e/f/g/h/i");
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::write(deep.join("leaf.txt"), b"deep").unwrap();
    std::fs::write(source.join("top.txt"), b"top").unwrap();
    let image = temp.path().join("rr.iso");

    let created = hadris("udf")
        .args(["bridge", "-R", source.to_str().unwrap(), "--output"])
        .arg(&image)
        .output()
        .unwrap();
    assert!(created.status.success(), "{created:?}");
    let verified = hadris("udf").arg("compare").arg(&image).output().unwrap();
    assert!(verified.status.success(), "{verified:?}");
}

#[test]
fn failed_bridge_leaves_no_output_and_keeps_existing_files() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    std::fs::create_dir_all(source.join("1/2/3/4/5/6/7/8/9")).unwrap();
    let out = temp.path().join("out");
    std::fs::create_dir(&out).unwrap();

    let fresh = hadris("udf")
        .args(["bridge", source.to_str().unwrap(), "--output"])
        .arg(out.join("new.iso"))
        .output()
        .unwrap();
    assert!(!fresh.status.success(), "{fresh:?}");
    assert_eq!(std::fs::read_dir(&out).unwrap().count(), 0);

    let existing = out.join("keep.iso");
    std::fs::write(&existing, b"previous").unwrap();
    let replaced = hadris("udf")
        .args(["bridge", source.to_str().unwrap(), "--output"])
        .arg(&existing)
        .arg("--force")
        .output()
        .unwrap();
    assert!(!replaced.status.success(), "{replaced:?}");
    assert_eq!(std::fs::read(&existing).unwrap(), b"previous");
    assert_eq!(std::fs::read_dir(&out).unwrap().count(), 1);
}

/// The `hadris` binary with the format subcommand `format`.
fn hadris(format: &str) -> std::process::Command {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_hadris"));
    command.arg(format);
    command
}
