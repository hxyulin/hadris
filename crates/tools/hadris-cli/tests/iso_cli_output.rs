//! Output and boot catalog behavior for ISO creation commands.

use std::path::Path;
use std::process::Output;

fn create(source: &Path, image: &Path, extra: &[&str]) -> Output {
    hadris("iso")
        .arg("create")
        .args(extra)
        .arg("-o")
        .arg(image)
        .arg(source)
        .output()
        .unwrap()
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn failed_create_keeps_the_existing_output() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("a.txt"), b"a").unwrap();
    let out = temp.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let image = out.join("keep.iso");
    std::fs::write(&image, b"previous contents").unwrap();

    let output = create(&source, &image, &["-V", &"A".repeat(40)]);
    assert!(!output.status.success(), "{output:?}");
    assert_eq!(std::fs::read(&image).unwrap(), b"previous contents");
    assert_eq!(names(&out), ["keep.iso"]);
}

#[test]
fn failed_create_leaves_no_output() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    std::fs::create_dir_all(source.join("1/2/3/4/5/6/7/8/9")).unwrap();
    let out = temp.path().join("out");
    std::fs::create_dir(&out).unwrap();

    let output = create(&source, &out.join("deep.iso"), &[]);
    assert!(!output.status.success(), "{output:?}");
    assert!(names(&out).is_empty(), "{:?}", names(&out));
}

#[test]
fn create_replaces_an_existing_output_only_with_force() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("a.txt"), b"a").unwrap();
    let out = temp.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let image = out.join("disc.iso");
    std::fs::write(&image, b"stale").unwrap();

    let refused = create(&source, &image, &[]);
    assert!(!refused.status.success(), "{refused:?}");
    assert_eq!(std::fs::read(&image).unwrap(), b"stale");

    let output = create(&source, &image, &["--force"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(names(&out), ["disc.iso"]);
    let len = std::fs::metadata(&image).unwrap().len();
    assert!(len >= 32 * 2048 && len % 2048 == 0, "{len}");
}

#[test]
fn create_and_mkisofs_preserve_their_boot_flag_defaults() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    std::fs::create_dir_all(source.join("boot")).unwrap();
    std::fs::write(source.join("boot/image.img"), [0; 6144]).unwrap();

    let info = |image: &Path| {
        let output = hadris("iso").arg("info").arg(image).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let create_image = temp.path().join("create.iso");
    let output = create(&source, &create_image, &["--efi-boot", "boot\\image.img"]);
    assert!(output.status.success(), "{output:?}");
    assert!(info(&create_image).contains("Efi NoEmulation:"));

    let mkisofs_image = temp.path().join("mkisofs.iso");
    let mkisofs = |extra: &[&str]| {
        hadris("iso")
            .arg("mkisofs")
            .args(extra)
            .arg("-o")
            .arg(&mkisofs_image)
            .arg(&source)
            .output()
            .unwrap()
    };
    let output = mkisofs(&["--efi-boot", "boot\\image.img"]);
    assert!(output.status.success(), "{output:?}");
    assert!(info(&mkisofs_image).contains("Efi NoEmulation:"));

    let bios = ["-b", "boot\\image.img", "--boot-load-size", "0", "--force"];
    let output = create(&source, &create_image, &bios);
    assert!(output.status.success(), "{output:?}");
    assert!(
        info(&create_image)
            .lines()
            .any(|line| { line.contains("X86 NoEmulation:") && line.ends_with(", 12 sectors") })
    );

    let output = mkisofs(&bios);
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("boot image missing or unfit")
    );
}

/// The `hadris` binary with the format subcommand `format`.
fn hadris(format: &str) -> std::process::Command {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_hadris"));
    command.arg(format);
    command
}
