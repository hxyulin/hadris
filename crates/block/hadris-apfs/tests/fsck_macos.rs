//! Checks written containers with Apple's `fsck_apfs`, which reads an image
//! file directly, so no container is attached or mounted once it is written to.
#![cfg(target_os = "macos")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use hadris_apfs::sync::{ApfsFs, format};
use hadris_apfs::{ApfsNode, ApfsOptions};
use hadris_fs::{ErrorKind, MountOptions, Name, NodeId, Permissions, RenameMode, SetAttr};
use hadris_storage::host::FileDevice;

#[path = "common/hdiutil.rs"]
mod hdiutil;

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

struct Image(PathBuf);

impl Drop for Image {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl Image {
    fn format(name: &str, size: u64, options: ApfsOptions) -> Self {
        let image = Self::create(name, size, options);
        image.check("formatted");
        image
    }

    fn create(name: &str, size: u64, options: ApfsOptions) -> Self {
        let path = std::env::temp_dir().join(format!(
            "hadris-apfs-fsck-{name}-{}.img",
            std::process::id()
        ));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let image = Self(path);
        let mut device = FileDevice::new(file).unwrap();
        format(&mut device, &options.with_size(size)).unwrap();
        image
    }

    /// Copies a volume that macOS makes and `populate` fills.
    fn from_macos(name: &str, populate: impl FnOnce(&Path)) -> Self {
        let made = hdiutil::build(name, "Case-sensitive APFS", |root, _| populate(root));
        let path = std::env::temp_dir().join(format!(
            "hadris-apfs-fsck-{name}-{}.img",
            std::process::id()
        ));
        let image = Self(path);
        fs::copy(&made.path, &image.0).unwrap();
        image
    }

    fn device(&self) -> FileDevice {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.0)
            .unwrap();
        FileDevice::new(file).unwrap()
    }

    fn mount(&self) -> ApfsFs<FileDevice> {
        ApfsFs::mount_writable(self.device(), MountOptions::new()).unwrap()
    }

    fn check(&self, step: &str) {
        if let Some(complaint) = self.complaint() {
            panic!("{step}: {complaint}");
        }
    }

    /// What `fsck_apfs` reports, if it is not entirely satisfied.
    fn complaint(&self) -> Option<String> {
        let output = Command::new("/sbin/fsck_apfs")
            .arg("-n")
            .arg(&self.0)
            .output()
            .unwrap();
        let log = [output.stdout, output.stderr].concat();
        let log = String::from_utf8_lossy(&log);
        // It warns about any path outside /dev before reading the image.
        let complaint = log.lines().any(|line| {
            (line.contains("warning:") || line.contains("error:"))
                && !line.ends_with("not a valid disk name/path")
        });
        (complaint || !output.status.success()).then(|| format!("{}\n{log}", output.status))
    }
}

/// What `fsck_apfs` reports about a container of `size` bytes made by macOS,
/// to tell a fault in ours from a limit of the installed tool.
fn apple_complaint(name: &str, size: u64) -> Option<String> {
    let path = std::env::temp_dir().join(format!(
        "hadris-apfs-fsck-apple-{name}-{}.dmg",
        std::process::id()
    ));
    let output = Command::new("hdiutil")
        .args(["create", "-quiet", "-layout", "NONE", "-type", "UDIF"])
        .args(["-fs", "Case-sensitive APFS", "-volname", "control"])
        .args(["-size", &format!("{}b", size / 512)])
        .arg(&path)
        .output()
        .unwrap();
    let image = Image(path);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    image.complaint()
}

fn pattern(len: usize, seed: usize) -> Vec<u8> {
    (0..len).map(|i| ((i + seed) % 249) as u8).collect()
}

fn populated() -> ApfsNode {
    let mut docs = ApfsNode::directory();
    for (index, len) in [0, 1, 4096, 4097, 300_000].into_iter().enumerate() {
        docs.add(&format!("f{index}"), ApfsNode::file(pattern(len, index)))
            .unwrap();
    }
    docs.add("\u{e9}t\u{e9}", ApfsNode::file(b"nfc")).unwrap();
    let mut many = ApfsNode::directory();
    for index in 0..700 {
        many.add(&format!("n{index:04}"), ApfsNode::file([index as u8; 3]))
            .unwrap();
    }
    let mut root = ApfsNode::directory().with_mode(0o750).with_owner(501, 20);
    root.add("docs", docs).unwrap();
    root.add("link", ApfsNode::symlink("docs/f1")).unwrap();
    root.add("many", many).unwrap();
    root
}

#[test]
fn formatted_containers_of_every_shape_pass() {
    let mut failures = Vec::new();
    for (name, size) in [
        ("1-mib", MIB),
        ("2-mib", 2 * MIB),
        ("4-mib", 4 * MIB),
        ("8-mib", 8 * MIB),
        ("one-chunk", 128 * MIB),
        ("two-chunks", 129 * MIB),
        ("several-chunks", GIB),
        ("several-cibs", 20 * GIB),
        ("past-the-avoided-blocks", 130 * GIB),
    ] {
        if let Some(complaint) = Image::create(name, size, ApfsOptions::new()).complaint() {
            let apple = apple_complaint(name, size);
            // macOS 26 cannot open containers of 1 or 2 MiB, its own included.
            let unreadable = |log: &str| log.contains("failed to open with error");
            if unreadable(&complaint) && apple.as_deref().is_some_and(unreadable) {
                eprintln!("{name}: skipped, this fsck_apfs cannot open the size");
                continue;
            }
            failures.push(format!("{name}: {complaint}\nmade by macOS: {apple:?}"));
        }
    }
    for insensitive in [true, false] {
        let options = ApfsOptions::new()
            .with_label("Populated")
            .with_normalization_insensitive(insensitive)
            .with_root(populated());
        let name = format!("populated-{insensitive}");
        if let Some(complaint) = Image::create(&name, 64 * MIB, options).complaint() {
            failures.push(format!("{name}: {complaint}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn every_kind_of_mutation_passes() {
    for (name, insensitive) in [("hashed", true), ("plain", false)] {
        let options = ApfsOptions::new()
            .with_normalization_insensitive(insensitive)
            .with_root(populated());
        let image = Image::format(&format!("mutated-{name}"), 64 * MIB, options);
        let mut fs = image.mount();
        let root = fs.root();
        let docs = fs.lookup(root, Name::new("docs")).unwrap();

        let dir = fs.mkdir(root, Name::new("new"), &SetAttr::new()).unwrap();
        let file = fs.create(dir, Name::new("file"), &SetAttr::new()).unwrap();
        image.check("created");
        fs.write(file, 0, &pattern(50_000, 3)).unwrap();
        image.check("written");
        fs.write(file, 4000, &pattern(9000, 5)).unwrap();
        image.check("overwritten");
        fs.truncate(file, 10_001).unwrap();
        image.check("truncated");
        fs.truncate(file, 2 * MIB + 1).unwrap();
        image.check("extended");
        fs.write(file, MIB + 17, b"island").unwrap();
        image.check("sparse");
        let hollow = fs
            .create(dir, Name::new("hollow"), &SetAttr::new())
            .unwrap();
        fs.truncate(hollow, 5 * GIB).unwrap();
        image.check("hollow");
        fs.write(hollow, 4 * GIB, b"far").unwrap();
        image.check("far write");
        fs.unmount().unwrap();
        fs = image.mount();
        for name in ["file", "hollow"] {
            fs.lookup(dir, Name::new(name)).unwrap();
        }
        fs.truncate(file, 0).unwrap();
        image.check("emptied");
        let mode = SetAttr::new().with_permissions(Permissions::new(0o600));
        fs.setattr(file, &mode).unwrap();
        image.check("changed mode");
        let replace = RenameMode::Replace;
        fs.rename(dir, Name::new("file"), docs, Name::new("moved"), replace)
            .unwrap();
        image.check("moved");
        fs.forget(file, u64::MAX);
        fs.rename(docs, Name::new("f4"), docs, Name::new("moved"), replace)
            .unwrap();
        image.check("replaced");
        fs.forget(hollow, u64::MAX);
        fs.unlink(dir, Name::new("hollow")).unwrap();
        fs.unlink(root, Name::new("link")).unwrap();
        image.check("unlinked");
        fs.forget(dir, u64::MAX);
        fs.rmdir(root, Name::new("new")).unwrap();
        image.check("removed");
        fs.unmount().unwrap();
        image.mount().unmount().unwrap();
        image.check("reopened");
    }
}

#[test]
fn many_transactions_keep_every_ring_and_bitmap_consistent() {
    for (name, size) in [("one-chunk", 16 * MIB), ("chunks", 300 * MIB)] {
        let image = Image::format(
            &format!("churn-{name}"),
            size,
            ApfsOptions::new().with_root(populated()),
        );
        let mut fs = image.mount();
        let root = fs.root();
        let mut files: Vec<(NodeId, String)> = Vec::new();
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut random = |bound: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % bound
        };
        for step in 0..240 {
            let pick = random(files.len().max(1) as u64) as usize;
            match random(10) {
                _ if files.is_empty() => {
                    let file = fs
                        .create(root, Name::new("first"), &SetAttr::new())
                        .unwrap();
                    files.push((file, String::from("first")));
                }
                0 | 1 if files.len() < 20 => {
                    let name = format!("file-{step}");
                    let file = fs.create(root, Name::new(&name), &SetAttr::new()).unwrap();
                    files.push((file, name));
                }
                2 => {
                    let (file, name) = files.swap_remove(pick);
                    fs.forget(file, u64::MAX);
                    fs.unlink(root, Name::new(&name)).unwrap();
                }
                3 => fs.truncate(files[pick].0, random(200_000)).unwrap(),
                4 => {
                    let name = format!("renamed-{step}");
                    let mode = RenameMode::Replace;
                    fs.rename(
                        root,
                        Name::new(&files[pick].1),
                        root,
                        Name::new(&name),
                        mode,
                    )
                    .unwrap();
                    files[pick].1 = name;
                }
                _ => {
                    let data = pattern(1 + random(40_000) as usize, step);
                    fs.write(files[pick].0, random(150_000), &data).unwrap();
                }
            }
            if step % 24 == 23 {
                image.check(&format!("{name}, step {step}"));
                fs.unmount().unwrap();
                fs = image.mount();
            }
        }
    }
}

#[test]
fn writing_into_untouched_chunks_passes() {
    let image = Image::format("fresh-chunks", 20 * GIB, ApfsOptions::new());
    let mut fs = image.mount();
    let file = fs
        .create(fs.root(), Name::new("big"), &SetAttr::new())
        .unwrap();
    let data = pattern(60 * MIB as usize, 1);
    for index in 0..3 {
        fs.write(file, index * 60 * MIB, &data).unwrap();
    }
    image.check("grown");
    fs.truncate(file, 1).unwrap();
    fs.unmount().unwrap();
    image.check("shrunk");
}

fn run(program: &str, args: &[&str], path: &Path) {
    let status = Command::new(program).args(args).arg(path).status().unwrap();
    assert!(status.success(), "{program} {args:?} failed");
}

#[test]
fn changing_a_volume_made_by_macos_passes() {
    let names: Vec<_> = (0..400).map(|index| format!("n{index}")).collect();
    let image = Image::from_macos("macos", |root| {
        fs::create_dir_all(root.join("docs/deep")).unwrap();
        fs::write(root.join("docs/deep/file"), pattern(300_000, 1)).unwrap();
        fs::write(root.join("emptied"), b"gone").unwrap();
        fs::write(root.join("emptied"), b"").unwrap();
        std::os::unix::fs::symlink("docs/deep/file", root.join("link")).unwrap();
        fs::File::create(root.join("hollow"))
            .and_then(|file| file.set_len(3 * MIB))
            .unwrap();
        fs::write(root.join("tagged"), pattern(5000, 2)).unwrap();
        run("xattr", &["-w", "user.note", "kept"], &root.join("tagged"));
        run(
            "chmod",
            &["+a", "everyone deny delete"],
            &root.join("tagged"),
        );
        for name in &names {
            fs::write(root.join("docs").join(name), name).unwrap();
        }
        run("sync", &[], Path::new("/"));
        for name in names.iter().step_by(2) {
            fs::remove_file(root.join("docs").join(name)).unwrap();
        }
    });
    image.check("made by macOS");
    let mut fs = image.mount();
    let root = fs.root();
    let docs = fs.lookup(root, Name::new("docs")).unwrap();
    let file = fs.create(docs, Name::new("new"), &SetAttr::new()).unwrap();
    image.check("created");
    fs.write(file, 3 * MIB, &pattern(50_000, 3)).unwrap();
    image.check("written");
    for (name, offset) in [("emptied", 0), ("hollow", MIB), ("tagged", 4000)] {
        let node = fs.lookup(root, Name::new(name)).unwrap();
        fs.write(node, offset, &pattern(6000, 4)).unwrap();
        image.check(name);
    }
    let replace = RenameMode::Replace;
    fs.rename(root, Name::new("hollow"), docs, Name::new("n1"), replace)
        .unwrap();
    image.check("replaced");
    fs.unlink(root, Name::new("link")).unwrap();
    image.check("unlinked");
    fs.unmount().unwrap();

    let mut fs = image.mount();
    let docs = fs.lookup(root, Name::new("docs")).unwrap();
    for name in names.iter().skip(3).step_by(2) {
        let node = fs.lookup(docs, Name::new(name)).unwrap();
        let mut data = [0; 8];
        let len = fs.read(node, 0, &mut data).unwrap();
        assert_eq!(&data[..len], name.as_bytes());
        fs.forget(node, u64::MAX);
        fs.unlink(docs, Name::new(name)).unwrap();
    }
    image.check("emptied the directory");
    let deep = fs.lookup(docs, Name::new("deep")).unwrap();
    let file = fs.lookup(deep, Name::new("file")).unwrap();
    let mut data = vec![0; 300_000];
    assert_eq!(fs.read(file, 0, &mut data).unwrap(), data.len());
    assert!(data == pattern(300_000, 1));
    let tagged = fs.lookup(root, Name::new("tagged")).unwrap();
    let mut note = [0; 4];
    fs.read_xattr(tagged, "user.note", 0, &mut note).unwrap();
    assert_eq!(&note, b"kept");
    fs.forget(tagged, u64::MAX);
    fs.unlink(root, Name::new("tagged")).unwrap();
    fs.unmount().unwrap();
    image.check("unlinked with attributes");
}

#[test]
fn macos_volumes_with_unsupported_files_are_refused_untouched() {
    for (name, program, args) in [
        ("linked", "ln", &["{file}"][..]),
        ("cloned", "cp", &["-c", "{file}"]),
    ] {
        let image = Image::from_macos(name, |root| {
            let file = root.join("file");
            fs::write(&file, pattern(9000, 1)).unwrap();
            let file = file.to_str().unwrap();
            let args: Vec<_> = args
                .iter()
                .map(|arg| if *arg == "{file}" { file } else { arg })
                .collect();
            run(program, &args, &root.join("other"));
        });
        let before = fs::read(&image.0).unwrap();
        let error = ApfsFs::mount_writable(image.device(), MountOptions::new()).unwrap_err();
        assert_eq!(error.into_parts().0.kind(), ErrorKind::Unsupported);
        assert!(fs::read(&image.0).unwrap() == before, "{name}");
    }
}
