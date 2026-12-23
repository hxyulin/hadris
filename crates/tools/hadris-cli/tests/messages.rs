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

/// The `create` commands of every format, with the image each one writes.
const CREATE: [(&[&str], &str); 4] = [
    (&["iso", "create", "-R"], "a.iso"),
    (&["udf", "create"], "a.udf"),
    (&["cpio", "create"], "a.cpio"),
    (&["fat", "create"], "a.img"),
];

#[cfg(unix)]
#[test]
fn create_fails_on_an_unreadable_directory() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let source = source(temp.path());
    let sub = source.join("sub");
    let chmod = |mode| {
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    chmod(0);
    if std::fs::read_dir(&sub).is_ok() {
        eprintln!("skipped: root reads every directory");
        return;
    }
    let results = CREATE.map(|(command, name)| {
        let image = temp.path().join(name);
        let (code, output) = run(&[command, &[text(&source), "-o", text(&image)]].concat());
        (code, output, image.exists())
    });
    chmod(0o755);
    for (code, output, exists) in results {
        assert_eq!(code, Some(3), "{output}");
        assert!(output.contains("/sub"), "{output}");
        assert!(!exists, "{output}");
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
                .args([text(&source), "-f", "-o", text(&image)])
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
