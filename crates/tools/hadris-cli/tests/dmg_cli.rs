use std::fs;
use std::process::{Command, Output};

use miniz_oxide::deflate::compress_to_vec_zlib;

#[allow(dead_code)]
#[path = "../../../block/hadris-apfs/tests/common/mod.rs"]
mod apfs;
#[path = "../../../block/hadris-dmg/tests/common/mod.rs"]
mod dmg;

fn image(raw: &[u8]) -> Vec<u8> {
    let payload = compress_to_vec_zlib(raw, 6);
    let n = (raw.len() / 512) as u64;
    let len = payload.len() as u64;
    dmg::wrap(
        &payload,
        n,
        &[(0x8000_0005, 0, n, 0, len), (u32::MAX, n, 0, len, 0)],
        |_| {},
    )
}

fn run(dir: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hadris"))
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn compressed_apfs_without_extension() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let raw = apfs::build_image();
    let wrapped = image(&raw);
    fs::write(dir.join("disk"), &wrapped).unwrap();
    let success = |args: &[&str]| {
        let out = run(dir, args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        out.stdout
    };
    let found = success(&["detect", "disk"]);
    assert!(found.starts_with(b"DMG (UDIF)\nAPFS container\n"));
    let info = success(&["dmg", "info", "disk"]);
    assert!(String::from_utf8(info).unwrap().contains("zlib"));
    for args in [
        &["cat", "disk", "/file0.txt"][..],
        &["apfs", "cat", "disk", "/file0.txt"],
    ] {
        assert_eq!(success(args), apfs::file_contents(0));
    }
    success(&["ls", "disk"]);
    success(&["stat", "disk", "/file0.txt"]);
    success(&["extract", "disk", "-p", "/file0.txt", "-o", "out"]);
    assert_eq!(
        fs::read(dir.join("out/file0.txt")).unwrap(),
        apfs::file_contents(0)
    );
    success(&["dmg", "convert", "disk", "-o", "raw"]);
    assert_eq!(fs::read(dir.join("raw")).unwrap(), raw);
    assert!(
        !run(dir, &["dmg", "convert", "disk", "-o", "raw"])
            .status
            .success()
    );
    assert!(
        !run(dir, &["dmg", "convert", "disk", "-o", "disk", "--force"])
            .status
            .success()
    );
    assert_eq!(fs::read(dir.join("disk")).unwrap(), wrapped);
}

#[test]
fn partition_selection_uses_decoded_sectors() {
    use hadris::part::{Disk, Gpt, GptEntry, Guid};
    use hadris::storage::{BlockSize, MemDevice};

    let tmp = tempfile::tempdir().unwrap();
    let size = BlockSize::new(512).unwrap();
    let mut disk = MemDevice::new(vec![0; 4096 * 512], size);
    let mut gpt = Gpt::new(Guid::from_bytes([1; 16]), 4096, size).unwrap();
    let container = apfs::build_image();
    gpt.add(GptEntry::new(
        hadris::part::gpt::types::APPLE_APFS,
        Guid::from_bytes([2; 16]),
        2048,
        (container.len() / 512) as u64,
    ))
    .unwrap();
    disk.get_mut()[2048 * 512..][..container.len()].copy_from_slice(&container);
    hadris::part::sync::write(&mut disk, &Disk::new(gpt)).unwrap();
    fs::write(tmp.path().join("disk.dmg"), image(&disk.into_inner())).unwrap();
    for args in [
        &["cat", "disk.dmg", "/file0.txt"][..],
        &["cat", "disk.dmg", "/file0.txt", "--partition", "0"],
        &["cat", "disk.dmg", "/file0.txt", "--offset", "1048576"],
        &["apfs", "cat", "disk.dmg", "/file0.txt", "--gpt"],
    ] {
        let output = run(tmp.path(), args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert_eq!(output.stdout, apfs::file_contents(0));
    }
}

#[test]
fn invalid_input_does_not_replace_the_output() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut bytes = image(&[0; 4096]);
    bytes[17] ^= 1;
    fs::write(dir.join("bad.dmg"), &bytes).unwrap();
    fs::write(dir.join("kept"), b"keep me").unwrap();
    let output = run(dir, &["dmg", "convert", "bad.dmg", "-o", "kept", "--force"]);
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(fs::read(dir.join("kept")).unwrap(), b"keep me");
    let n = bytes.len();
    bytes[n - 512 + 216] = 0xff;
    fs::write(dir.join("bad.dmg"), bytes).unwrap();
    let output = run(dir, &["detect", "bad.dmg"]);
    assert_eq!(output.status.code(), Some(3));
    assert!(String::from_utf8(output.stderr).unwrap().contains("DMG"));
    assert!(!run(dir, &["dmg", "info", "kept"]).status.success());
}
