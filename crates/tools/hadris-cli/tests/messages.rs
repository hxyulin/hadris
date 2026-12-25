//! Failures say what is wrong and which command or option helps.

use std::path::{Path, PathBuf};
use std::process::Command;

fn text(path: &Path) -> &str {
    path.to_str().unwrap()
}

/// The exit code of `hadris args` and its output.
fn run(args: &[&str]) -> (Option<i32>, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_hadris"))
        .args(args)
        .output()
        .unwrap();
    let mut all = output.stdout;
    all.extend(output.stderr);
    (
        output.status.code(),
        String::from_utf8_lossy(&all).into_owned(),
    )
}

fn source(temp: &Path) -> PathBuf {
    let source = temp.join("source");
    std::fs::create_dir_all(source.join("sub")).unwrap();
    std::fs::write(source.join("victim.txt"), vec![b'v'; 600]).unwrap();
    source
}

#[test]
fn verify_reports_a_damaged_rock_ridge_entry() {
    let temp = tempfile::tempdir().unwrap();
    let image = temp.path().join("disc.iso");
    let source = source(temp.path());
    let (code, output) = run(&["iso", "create", "-R", text(&source), "-o", text(&image)]);
    assert_eq!(code, Some(0), "{output}");
    let (code, output) = run(&["iso", "verify", text(&image)]);
    assert_eq!(code, Some(0), "{output}");

    let mut bytes = std::fs::read(&image).unwrap();
    let at = bytes.windows(10).position(|w| w == b"victim.txt").unwrap();
    assert_eq!(&bytes[at - 5..at - 3], b"NM");
    bytes[at - 2] = 9;
    std::fs::write(&image, bytes).unwrap();
    for extra in [&[][..], &["--strict"]] {
        let (code, output) = run(&[&["iso", "verify", text(&image)], extra].concat());
        assert_eq!(code, Some(1), "{output}");
        assert!(output.contains("/VICTIM.TXT"), "{output}");
    }
}

#[test]
fn cpio_archives_name_their_commands_and_directories() {
    let temp = tempfile::tempdir().unwrap();
    let archive = temp.path().join("a.cpio");
    let source = source(temp.path());
    let (code, output) = run(&["cpio", "create", text(&source), "-o", text(&archive)]);
    assert_eq!(code, Some(0), "{output}");
    let (code, output) = run(&["ls", text(&archive)]);
    assert_eq!(code, Some(3), "{output}");
    assert!(output.contains("use `hadris cpio`"), "{output}");
    let (code, output) = run(&["cpio", "cat", text(&archive), "sub"]);
    assert_eq!(code, Some(3), "{output}");
    assert!(output.contains("Is a directory: sub"), "{output}");
}

#[test]
fn fat_create_blames_the_size_only_for_a_full_image() {
    let temp = tempfile::tempdir().unwrap();
    let source = source(temp.path());
    let image = temp.path().join("disk.img");
    let create = |size: &str| {
        run(&[
            "fat",
            "create",
            text(&source),
            "-f",
            "-o",
            text(&image),
            "--size",
            size,
        ])
    };
    let (code, output) = create("4194305");
    assert_eq!(code, Some(0), "{output}");
    assert_eq!(std::fs::metadata(&image).unwrap().len(), 4_194_816);
    assert!(output.contains("4194816 bytes"), "{output}");

    std::fs::write(source.join("big"), vec![1; 5 << 20]).unwrap();
    let (code, output) = create("4194304");
    assert_eq!(code, Some(3), "{output}");
    assert!(output.contains("increase --size"), "{output}");
    std::fs::remove_file(source.join("big")).unwrap();

    #[cfg(unix)]
    {
        std::fs::write(source.join("trailing."), b"").unwrap();
        let (code, output) = create("4194304");
        assert_eq!(code, Some(3), "{output}");
        assert!(output.contains("/trailing."), "{output}");
        assert!(!output.contains("--size"), "{output}");
    }
}

/// The commands that build an image or archive from a source directory.
const CREATE: [(&[&str], &str); 6] = [
    (&["iso", "create", "-R"], "a.iso"),
    (&["iso", "mkisofs"], "mkisofs.iso"),
    (&["udf", "create"], "a.udf"),
    (&["udf", "bridge"], "bridge.iso"),
    (&["cpio", "create"], "a.cpio"),
    (&["fat", "create"], "a.img"),
];

#[cfg(unix)]
#[test]
fn create_fails_on_unreadable_directories_and_files() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let source = source(temp.path());
    std::fs::write(source.join("sub/empty"), []).unwrap();
    for name in ["sub", "victim.txt", "sub/empty"] {
        let path = source.join(name);
        let meta = path.metadata().unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let readable = if meta.is_dir() {
            std::fs::read_dir(&path).is_ok()
        } else {
            std::fs::File::open(&path).is_ok()
        };
        if readable {
            std::fs::set_permissions(&path, meta.permissions()).unwrap();
            eprintln!("skipped: {name} is readable with mode 000");
            continue;
        }
        let results = CREATE.map(|(command, file)| {
            let image = temp.path().join(file);
            let (code, output) = run(&[command, &[text(&source), "-o", text(&image)]].concat());
            (command, code, output, image.exists())
        });
        std::fs::set_permissions(&path, meta.permissions()).unwrap();
        for (command, code, output, exists) in results {
            assert_eq!(code, Some(3), "{command:?} {name}: {output}");
            assert!(
                output.contains(&format!("/{name}")),
                "{command:?}: {output}"
            );
            assert!(!exists, "{command:?}: {output}");
        }
    }
}

#[cfg(unix)]
#[test]
fn force_refuses_output_symlinks() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let source = source(temp.path());
    let target = temp.path().join("existing");
    std::fs::write(&target, b"keep").unwrap();
    let missing = temp.path().join("missing");
    let link = temp.path().join("output");
    for destination in [target.as_path(), missing.as_path(), Path::new("/dev/null")] {
        symlink(destination, &link).unwrap();
        let (code, output) = run(&["iso", "create", text(&source), "--force", "-o", text(&link)]);
        assert_eq!(code, Some(3), "{output}");
        assert!(output.contains("symbolic link"), "{output}");
        assert_eq!(std::fs::read_link(&link).unwrap(), destination);
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");
        assert!(!missing.exists());
        std::fs::remove_file(&link).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn stdout_write_failures_exit_with_status_3() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixDatagram;

    let temp = tempfile::tempdir().unwrap();
    let source = source(temp.path());
    for format in ["cpio", "iso", "udf", "fat"] {
        let image = temp.path().join(format);
        let image = text(&image);
        let (code, output) = run(&[format, "create", text(&source), "-o", image]);
        assert_eq!(code, Some(0), "{output}");
        let fails = |args: &[&str]| {
            // An unconnected datagram socket rejects writes without raising SIGPIPE.
            let stdout = OwnedFd::from(UnixDatagram::unbound().unwrap());
            let output = Command::new(env!("CARGO_BIN_EXE_hadris"))
                .args(args)
                .stdout(stdout)
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(3), "{args:?}: {output:?}");
            assert!(
                output.stderr.starts_with(b"Error: "),
                "{args:?}: {output:?}"
            );
        };
        if format == "cpio" {
            fails(&["cpio", "cat", image, "victim.txt"]);
        } else {
            fails(&[format, "ls", image]);
            fails(&[format, "tree", image]);
            if format == "fat" {
                fails(&["fat", "stat", image]);
                fails(&["ls", image, "-l"]);
                fails(&["stat", image]);
            } else {
                fails(&[format, "ls", image, "-la"]);
            }
        }
    }
}

#[test]
fn source_date_epoch_limits_file_times() {
    use std::time::{Duration, SystemTime};

    let temp = tempfile::tempdir().unwrap();
    let source = source(temp.path());
    let build = |days: u64| {
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000 + days * 86_400);
        let times = std::fs::FileTimes::new()
            .set_accessed(time)
            .set_modified(time);
        let file = std::fs::File::options()
            .write(true)
            .open(source.join("victim.txt"))
            .unwrap();
        file.set_times(times).unwrap();
        CREATE.map(|(command, name)| {
            let image = temp.path().join(name);
            let output = Command::new(env!("CARGO_BIN_EXE_hadris"))
                .env("SOURCE_DATE_EPOCH", "1500000000")
                .args(command)
                .args([text(&source), "--force", "-o", text(&image)])
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            std::fs::read(image).unwrap()
        })
    };
    let (first, second) = (build(0), build(1));
    for (index, (_, name)) in CREATE.iter().enumerate() {
        assert!(first[index] == second[index], "{name}");
    }
}
