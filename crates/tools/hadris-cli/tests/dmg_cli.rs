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

#[path = "../../../block/hadris-hfsplus/tests/common/mod.rs"]
mod hfsplus;

#[test]
fn long_volume_label_and_incidental_trailer_signature() {
    let tmp = tempfile::tempdir().unwrap();
    let label = "界".repeat(255);
    let mut raw = hfsplus::labeled(&label);
    raw.extend(b"koly");
    raw.extend([0; 508]);
    fs::write(tmp.path().join("volume"), raw).unwrap();
    let stat = run(tmp.path(), &["stat", "volume"]);
    assert!(stat.status.success(), "{stat:?}");
    assert!(String::from_utf8(stat.stdout).unwrap().contains(&label));
}

#[test]
fn raw_and_compressed_hfsplus() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let raw = hfsplus::image();
    fs::write(dir.join("volume.img"), &raw).unwrap();
    fs::write(dir.join("volume.dmg"), image(&raw)).unwrap();
    for file in ["volume.img", "volume.dmg"] {
        let info = run(dir, &["detect", file]);
        assert!(info.status.success(), "{info:?}");
        assert!(info.stdout.ends_with(b"HFS+\n"));
        let stat = run(dir, &["stat", file]);
        assert!(stat.status.success(), "{stat:?}");
        assert!(String::from_utf8(stat.stdout).unwrap().contains("Sample"));
        let cat = run(dir, &["cat", file, "/docs/Café.txt"]);
        assert!(cat.status.success(), "{cat:?}");
        assert_eq!(cat.stdout.len(), 4100);
        assert!(cat.stdout.ends_with(b"tail"));
    }
    let list = run(dir, &["ls", "volume.dmg"]);
    assert!(list.status.success(), "{list:?}");
    assert!(String::from_utf8(list.stdout).unwrap().contains("Docs/"));
    let extract = run(
        dir,
        &["extract", "volume.dmg", "-p", "/Docs", "-o", "files"],
    );
    assert!(extract.status.success(), "{extract:?}");
    let file = fs::read_dir(dir.join("files/Docs"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert!(fs::read(file.path()).unwrap().ends_with(b"tail"));
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "creates a partitioned HFS+ image with hdiutil"]
fn macos_hfsplus_dmg() {
    use std::os::unix::fs::{MetadataExt, symlink};
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::create_dir_all(dir.join("input/Docs")).unwrap();
    let content = b"shared data";
    fs::write(dir.join("input/Docs/Café.txt"), content).unwrap();
    fs::hard_link(dir.join("input/Docs/Café.txt"), dir.join("input/link")).unwrap();
    symlink("Docs/Café.txt", dir.join("input/alias")).unwrap();
    let output = Command::new("hdiutil")
        .current_dir(dir)
        .args([
            "create",
            "-quiet",
            "-fs",
            "HFS+",
            "-volname",
            "Sample",
            "-srcfolder",
            "input",
            "-layout",
            "GPTSPUD",
            "-format",
            "UDZO",
            "sample.dmg",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let check = run(dir, &["dmg", "check", "sample.dmg"]);
    assert!(check.status.success(), "{check:?}");
    let cat = run(dir, &["cat", "sample.dmg", "/docs/Café.txt"]);
    assert!(cat.status.success(), "{cat:?}");
    assert_eq!(cat.stdout, content);
    let extract = run(dir, &["extract", "sample.dmg", "-o", "out"]);
    assert!(extract.status.success(), "{extract:?}");
    let extracted = fs::read_dir(dir.join("out/Docs"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(fs::read(extracted.path()).unwrap(), content);
    assert_eq!(
        extracted.metadata().unwrap().ino(),
        fs::metadata(dir.join("out/link")).unwrap().ino()
    );
    assert_eq!(
        fs::read_link(dir.join("out/alias")).unwrap(),
        std::path::Path::new("Docs/Café.txt")
    );
}

#[test]
fn apple_map_with_compressed_file_and_resource_fork() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let volume = hfsplus::compressed(1, 5, b"hello", b"resource");
    let mut disk = vec![0; 1024];
    disk[..4].copy_from_slice(b"ER\x02\0");
    disk[512..514].copy_from_slice(b"PM");
    disk[516..520].copy_from_slice(&1u32.to_be_bytes());
    disk[520..524].copy_from_slice(&2u32.to_be_bytes());
    disk[524..528].copy_from_slice(&((volume.len() / 512) as u32).to_be_bytes());
    disk[560..569].copy_from_slice(b"Apple_HFS");
    disk.extend(volume);
    fs::write(dir.join("disk"), image(&disk)).unwrap();
    let detect = run(dir, &["detect", "disk"]);
    assert_eq!(detect.stdout, b"DMG (UDIF)\nApple Partition Map\n");
    let data = run(dir, &["cat", "disk", "/file", "--partition", "0"]);
    assert!(data.status.success(), "{data:?}");
    assert_eq!(data.stdout, b"hello");
    let fork = run(dir, &["cat", "disk", "/file", "--resource-fork"]);
    assert!(fork.status.success(), "{fork:?}");
    assert_eq!(fork.stdout, b"resource");
    assert!(!run(dir, &["dmg", "verify", "disk"]).status.success());
}

#[test]
#[ignore = "requires the installer fixtures listed in the CLI README"]
fn real_app_installers() {
    let fixtures = std::path::PathBuf::from(std::env::var_os("HADRIS_INSTALLER_DIR").unwrap())
        .canonicalize()
        .unwrap();
    for (image, app) in [("vlc.dmg", "VLC"), ("rect.dmg", "Rectangle")] {
        let tmp = tempfile::tempdir().unwrap();
        let file = fixtures.join(image);
        let path = file.to_str().unwrap();
        let success = |args: &[&str]| {
            let out = run(tmp.path(), args);
            assert!(out.status.success(), "{args:?}: {out:?}");
            out.stdout
        };
        success(&["dmg", "verify", path]);
        let bundle = format!("{app}.app");
        let listing = String::from_utf8(success(&["ls", path])).unwrap();
        assert!(listing.lines().any(|s| s == format!("{bundle}/")));
        let info = success(&["cat", path, &format!("/{bundle}/Contents/Info.plist")]);
        assert!(!info.is_empty());
        success(&["extract", path, "-p", &format!("/{bundle}"), "-o", "out"]);
        let contents = tmp.path().join("out").join(&bundle).join("Contents");
        assert_eq!(fs::read(contents.join("Info.plist")).unwrap(), info);
        assert!(contents.join("MacOS").join(app).metadata().unwrap().len() > 0);
    }
}
