//! Every read command against one image built by `create`.

use std::path::{Path, PathBuf};
use std::process::Output;

fn run(args: &[&str]) -> Output {
    hadris("fat").args(args).output().unwrap()
}

fn stdout_of(args: &[&str]) -> String {
    let output = run(args);
    assert!(output.status.success(), "{args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn text(path: &Path) -> &str {
    path.to_str().unwrap()
}

/// Host names in `dir`, as the host stores them.
fn host_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

struct Fixture {
    temp: tempfile::TempDir,
    image: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        Self::with_args(&[])
    }

    fn exfat() -> Self {
        Self::with_args(&["--fat-type", "exfat"])
    }

    fn with_args(extra: &[&str]) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        std::fs::create_dir_all(source.join("Sub/deep")).unwrap();
        std::fs::write(source.join("top.txt"), b"top").unwrap();
        std::fs::write(source.join("b"), b"b").unwrap();
        std::fs::write(source.join("a"), b"a").unwrap();
        std::fs::write(source.join("Sub/Inner.TXT"), b"inner").unwrap();
        std::fs::write(source.join("Sub/deep/data.bin"), vec![7u8; 10_000]).unwrap();
        let image = temp.path().join("disk.img");
        let mut args = vec!["create", text(&source), "--output", text(&image)];
        args.extend_from_slice(extra);
        let output = run(&args);
        assert!(output.status.success(), "{output:?}");
        Self { temp, image }
    }

    fn image(&self) -> &str {
        text(&self.image)
    }

    fn dir(&self, name: &str) -> PathBuf {
        self.temp.path().join(name)
    }
}

#[test]
fn listing_commands() {
    listing(&Fixture::new());
    listing(&Fixture::exfat());
}

fn listing(fx: &Fixture) {
    assert_eq!(
        stdout_of(&["ls", fx.image()]),
        "Sub/\na\nb\ntop.txt\n",
        "create imports in name order"
    );
    let long = stdout_of(&["ls", "--long", fx.image(), "/sub"]);
    assert!(long.contains("<DIR>  deep"), "{long}");
    assert!(long.contains("5  Inner.TXT"), "{long}");

    let tree = stdout_of(&["tree", fx.image()]);
    assert!(tree.starts_with("/\n"), "{tree}");
    assert!(tree.contains("├── Sub/\n"), "{tree}");
    assert!(tree.contains("│   └── deep/\n"), "{tree}");
    assert!(tree.contains("│       └── data.bin\n"), "{tree}");
    assert!(tree.contains("└── top.txt\n"), "{tree}");
    let shallow = stdout_of(&["tree", "--depth", "1", fx.image()]);
    assert!(
        shallow.contains("Sub/") && !shallow.contains("Inner.TXT"),
        "{shallow}"
    );

    let output = run(&["ls", fx.image(), "/missing"]);
    assert!(!output.status.success());
}

#[test]
fn report_commands() {
    let fx = Fixture::new();
    reports(&fx);
    let info = stdout_of(&["info", fx.image()]);
    assert!(info.contains("FAT Type:        Fat12"), "{info}");

    let fx = Fixture::exfat();
    reports(&fx);
    let info = stdout_of(&["info", fx.image()]);
    assert!(info.contains("FS Revision:     1.00"), "{info}");
}

fn reports(fx: &Fixture) {
    let info = stdout_of(&["info", fx.image()]);
    assert!(info.contains("Volume Label:    HADRIS"), "{info}");
    let stat = stdout_of(&["stat", fx.image()]);
    assert!(stat.contains("Files:             5"), "{stat}");
    let verify = stdout_of(&["verify", "--verbose", fx.image()]);
    assert!(verify.contains("Result: PASS"), "{verify}");
    let check = stdout_of(&["check", fx.image()]);
    assert!(check.contains("Result: PASS"), "{check}");

    let chain = stdout_of(&["chain", fx.image(), "/Sub/deep/data.bin"]);
    assert!(chain.contains("File size: 10000 bytes"), "{chain}");
    assert!(chain.contains("Fragments: 1"), "{chain}");
    let small = stdout_of(&["chain", fx.image(), "/top.txt"]);
    assert!(small.contains("Chain length: 1 clusters"), "{small}");

    let fragmentation = stdout_of(&["fragmentation", fx.image()]);
    assert!(
        fragmentation.contains("Total Files:             5"),
        "{fragmentation}"
    );
}

#[test]
fn extract_uses_the_stored_name() {
    extract_stored_name(&Fixture::new());
    extract_stored_name(&Fixture::exfat());
}

fn extract_stored_name(fx: &Fixture) {
    let out = fx.dir("file");
    stdout_of(&[
        "extract",
        fx.image(),
        "-o",
        text(&out),
        "-p",
        "/SUB/inner.txt",
    ]);
    assert_eq!(host_names(&out), ["Inner.TXT"]);
    assert_eq!(std::fs::read(out.join("Inner.TXT")).unwrap(), b"inner");

    let out = fx.dir("dir");
    stdout_of(&["extract", fx.image(), "-o", text(&out), "-p", "/sub/"]);
    assert_eq!(host_names(&out), ["Sub"]);
    assert_eq!(host_names(&out.join("Sub")), ["Inner.TXT", "deep"]);
    assert_eq!(
        std::fs::read(out.join("Sub/deep/data.bin")).unwrap(),
        vec![7u8; 10_000]
    );
}

#[test]
fn extract_stays_inside_the_output_directory() {
    let fx = Fixture::new();
    let nested = fx.dir("nested");
    let out = nested.join("out");

    stdout_of(&["extract", fx.image(), "-o", text(&out), "-p", "/Sub/.."]);
    assert_eq!(host_names(&nested), ["out"]);
    assert_eq!(host_names(&out), ["Sub", "a", "b", "top.txt"]);

    let out = fx.dir("dotted");
    stdout_of(&[
        "extract",
        fx.image(),
        "-o",
        text(&out),
        "-p",
        "/Sub/deep/../.",
    ]);
    assert_eq!(host_names(&out), ["Sub"]);

    let output = run(&["extract", fx.image(), "-o", text(&out), "-p", "/missing"]);
    assert!(!output.status.success());
}

#[test]
fn cat_and_list_alias_on_exfat() {
    let fx = Fixture::exfat();
    assert_eq!(stdout_of(&["cat", fx.image(), "/sub/inner.txt"]), "inner");
    assert_eq!(stdout_of(&["list", fx.image()]), "Sub/\na\nb\ntop.txt\n");
}

#[test]
fn verify_fails_on_a_damaged_image() {
    let fx = Fixture::new();
    let mut bytes = std::fs::read(&fx.image).unwrap();
    // Mark every cluster of the first FAT used past the reserved entries,
    // which leaves lost clusters and a FAT copy mismatch.
    let fat = 512 * usize::from(u16::from_le_bytes([bytes[14], bytes[15]]));
    for byte in &mut bytes[fat + 3..fat + 512] {
        *byte = 0xFF;
    }
    std::fs::write(&fx.image, bytes).unwrap();
    let output = run(&["verify", fx.image()]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("Result: FAIL"), "{stdout}");
}

#[test]
fn verify_passes_with_a_notice() {
    let fx = Fixture::exfat();
    let mut bytes = std::fs::read(&fx.image).unwrap();
    const PERCENT_IN_USE: usize = 112;
    bytes[PERCENT_IN_USE] = 99;
    std::fs::write(&fx.image, bytes).unwrap();
    let stdout = stdout_of(&["verify", fx.image()]);
    assert!(stdout.contains("Result: PASS"), "{stdout}");
    assert!(stdout.contains("Notices:"), "{stdout}");
    assert!(!stdout.contains("Issues:"), "{stdout}");
}

/// Fills the block device at `HADRIS_TEST_WRITABLE_DISK`, whose contents are
/// lost. Skips when unset, unless `HADRIS_REQUIRE_TEST_DISK` is set on Linux or
/// macOS.
#[test]
fn create_fills_a_block_device() {
    let Some(disk) = std::env::var_os("HADRIS_TEST_WRITABLE_DISK") else {
        assert!(
            !cfg!(any(target_os = "linux", target_os = "macos"))
                || std::env::var_os("HADRIS_REQUIRE_TEST_DISK").is_none(),
            "HADRIS_TEST_WRITABLE_DISK is not set"
        );
        eprintln!("skipped: HADRIS_TEST_WRITABLE_DISK is not set");
        return;
    };
    let disk = disk.to_str().unwrap();
    let fx = Fixture::new();
    let source = fx.temp.path().join("source");
    let sized = run(&[
        "create",
        text(&source),
        "--output",
        disk,
        "--force",
        "--size",
        "1048576",
    ]);
    assert_eq!(sized.status.code(), Some(3), "{sized:?}");
    for kind in ["fat16", "exfat"] {
        let args = [
            "create",
            text(&source),
            "--output",
            disk,
            "--force",
            "--fat-type",
            kind,
        ];
        stdout_of(&args);
        assert_eq!(stdout_of(&["cat", disk, "/sub/inner.txt"]), "inner");
        stdout_of(&["verify", disk]);
    }
}

/// The `hadris` binary with the format subcommand `format`.
fn hadris(format: &str) -> std::process::Command {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_hadris"));
    command.arg(format);
    command
}

#[test]
fn extract_cache_settings_are_configurable() {
    let fx = Fixture::new();
    let settings: &[&[&str]] = &[
        &[],
        &["--no-cache"],
        &["--no-directory-hint"],
        &["--read-ahead-blocks", "0"],
        &["--read-ahead-blocks", "1"],
        &["--read-ahead-blocks", "128"],
        &[
            "--cache-blocks",
            "1",
            "--cache-chain-positions",
            "1",
            "--cache-directory-entries",
            "1",
        ],
        &[
            "--cache-blocks",
            "0",
            "--cache-chain-positions",
            "0",
            "--cache-directory-entries",
            "0",
        ],
    ];
    for (i, flags) in settings.iter().enumerate() {
        let out = fx.dir(&format!("cached-{i}"));
        let mut args = vec!["extract", fx.image(), "-o", text(&out)];
        args.extend_from_slice(flags);
        stdout_of(&args);
        assert_eq!(host_names(&out), ["Sub", "a", "b", "top.txt"]);
        assert_eq!(
            std::fs::read(out.join("Sub/deep/data.bin")).unwrap(),
            vec![7u8; 10_000]
        );
        assert_eq!(std::fs::read(out.join("Sub/Inner.TXT")).unwrap(), b"inner");
    }
    let out = fx.dir("conflict");
    let result = run(&[
        "extract",
        fx.image(),
        "-o",
        text(&out),
        "--no-cache",
        "--cache-blocks",
        "0",
    ]);
    assert!(!result.status.success());
    assert!(!out.exists());
    let result = run(&[
        "extract",
        fx.image(),
        "-o",
        text(&out),
        "--no-cache",
        "--read-ahead-blocks",
        "0",
    ]);
    assert!(!result.status.success());
    assert!(!out.exists());
}

#[test]
fn extract_refuses_fat_cache_settings_on_exfat() {
    let fx = Fixture::exfat();
    let out = fx.dir("unsupported-cache");
    let result = run(&[
        "extract",
        fx.image(),
        "-o",
        text(&out),
        "--cache-directory-entries",
        "1",
    ]);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("not exFAT"));
    assert!(!out.exists());
    stdout_of(&["extract", fx.image(), "-o", text(&out), "--no-cache"]);
    assert_eq!(std::fs::read(out.join("top.txt")).unwrap(), b"top");
}

#[test]
fn exfat_extraction_accepts_storage_read_ahead() {
    let fx = Fixture::exfat();
    let out = fx.dir("read-ahead");
    stdout_of(&[
        "extract",
        fx.image(),
        "-o",
        text(&out),
        "--read-ahead-blocks",
        "128",
    ]);
    assert_eq!(std::fs::read(out.join("top.txt")).unwrap(), b"top");
    assert_eq!(
        std::fs::read(out.join("Sub/deep/data.bin")).unwrap(),
        vec![7u8; 10_000]
    );
}

#[test]
fn fixed_root_chain_and_directory_loops_fail_cleanly() {
    let fx = Fixture::new();
    let output = run(&["chain", fx.image(), "/"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("fixed FAT12/16 root directory"), "{stderr}");

    let mut image = std::fs::read(fx.image()).unwrap();
    let entry = |image: &[u8], name: &[u8; 11]| {
        (0..image.len())
            .step_by(32)
            .find(|&at| &image[at..at + 11] == name && image[at + 11] & 0x10 != 0)
            .unwrap()
    };
    let sub = entry(&image, b"SUB        ");
    let deep = entry(&image, b"DEEP       ");
    let cluster = [image[sub + 26], image[sub + 27]];
    image[deep + 26..deep + 28].copy_from_slice(&cluster);
    let looped = fx.dir("looped.img");
    std::fs::write(&looped, image).unwrap();
    for command in ["tree", "stat", "fragmentation"] {
        let output = run(&[command, text(&looped)]);
        assert!(!output.status.success(), "{command}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("Directory loop"), "{command}: {stderr}");
    }
    assert!(
        run(&["tree", "--depth", "2", text(&looped)])
            .status
            .success()
    );
    let output = run(&["tree", "--depth", "3", text(&looped)]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Directory loop at /Sub/deep/deep"));
}

/// A source tree whose file `f` was modified at 2001-09-09 01:46:40 UTC.
fn dated_source(temp: &Path) -> PathBuf {
    let source = temp.join("source");
    std::fs::create_dir_all(source.join("dir")).unwrap();
    std::fs::write(source.join("f"), b"f").unwrap();
    set_times(&source);
    source
}

fn set_times(source: &Path) {
    let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    let times = std::fs::FileTimes::new()
        .set_accessed(time)
        .set_modified(time);
    let mut options = std::fs::OpenOptions::new();
    #[cfg(not(windows))]
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        options
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
    }
    for path in ["f", "dir"] {
        options
            .open(source.join(path))
            .unwrap()
            .set_times(times)
            .unwrap();
    }
}

#[cfg(unix)]
#[test]
fn fat_times_are_local() {
    let temp = tempfile::tempdir().unwrap();
    let source = dated_source(temp.path());
    let image = temp.path().join("disk.img");
    let local = |command: &str, args: &[&str]| {
        let output = hadris(command)
            .env_remove("SOURCE_DATE_EPOCH")
            .env("TZ", "XXX-8")
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    local("fat", &["create", text(&source), "-o", text(&image)]);

    let bytes = std::fs::read(&image).unwrap();
    let at = (0..bytes.len())
        .step_by(32)
        .find(|&at| &bytes[at..at + 11] == b"F          ")
        .unwrap();
    let time = u16::from_le_bytes([bytes[at + 22], bytes[at + 23]]);
    assert_eq!((time >> 11, time >> 5 & 63), (9, 46));

    for command in ["fat", "generic"] {
        let out = temp.path().join(command);
        let args = ["extract", text(&image), "-o", text(&out)];
        match command {
            "fat" => local("fat", &args),
            _ => local("extract", &args[1..]),
        }
        let modified = |path: &Path| std::fs::metadata(path).unwrap().modified().unwrap();
        assert_eq!(modified(&out.join("f")), modified(&source.join("f")));
    }
}

#[test]
fn source_date_epoch_makes_fat_images_reproducible() {
    let temp = tempfile::tempdir().unwrap();
    let source = dated_source(temp.path());
    for kind in ["fat12", "fat16", "fat32", "exfat"] {
        let build = |name: &str, zone: &str| {
            let image = temp.path().join(format!("{kind}-{name}"));
            // The previous build's reads may have changed the access times.
            set_times(&source);
            let output = hadris("fat")
                .env("SOURCE_DATE_EPOCH", "1000000000")
                .env("TZ", zone)
                .args(["create", text(&source), "--fat-type", kind])
                .args(["-o", text(&image)])
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            std::fs::read(image).unwrap()
        };
        let first = build("first", "XXX-8");
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(first == build("second", "YYY5"), "{kind}");
    }
}
