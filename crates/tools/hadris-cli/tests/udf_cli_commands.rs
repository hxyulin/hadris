//! Read commands against an image built by `create`.

use std::path::Path;
use std::process::Output;

fn run(args: &[&str]) -> Output {
    hadris("udf").args(args).output().unwrap()
}

fn stdout_of(args: &[&str]) -> String {
    let output = run(args);
    assert!(output.status.success(), "{args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn text(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn host_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn image(temp: &Path) -> String {
    let source = temp.join("source");
    std::fs::create_dir_all(source.join("docs/deep")).unwrap();
    std::fs::write(source.join("readme.txt"), b"readme").unwrap();
    std::fs::write(source.join("docs/guide.txt"), b"guide").unwrap();
    std::fs::write(source.join("docs/deep/data.bin"), vec![3u8; 70_000]).unwrap();
    let image = temp.join("disc.udf");
    stdout_of(&["create", "-o", text(&image), text(&source)]);
    text(&image).to_string()
}

#[test]
fn tree_keeps_the_start_spelling_and_obeys_depth() {
    let temp = tempfile::tempdir().unwrap();
    let image = image(temp.path());

    assert_eq!(
        stdout_of(&["tree", &image, "/docs/", "--depth", "0"]),
        "/docs/\n"
    );
    for path in ["/missing", "/readme.txt"] {
        let output = run(&["tree", &image, path, "--depth", "0"]);
        assert_eq!(output.status.code(), Some(3), "{output:?}");
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains(path));
    }
    assert_eq!(
        stdout_of(&["tree", &image, "/docs/", "--depth", "1"]),
        "/docs/\n├── guide.txt\n└── deep/\n",
    );
    assert_eq!(
        stdout_of(&["tree", &image, "/docs/"]),
        "/docs/\n├── guide.txt\n└── deep/\n    └── data.bin\n",
    );

    let mut bytes = std::fs::read(&image).unwrap();
    let name = b"\x08data.bin";
    let fid = bytes
        .windows(38 + name.len())
        .position(|window| window.starts_with(&257u16.to_le_bytes()) && window.ends_with(name))
        .unwrap();
    bytes[fid + 4] ^= 1;
    std::fs::write(&image, bytes).unwrap();
    let output = run(&["tree", &image, "/docs/"]);
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert_eq!(
        output.stdout,
        "/docs/\n├── guide.txt\n└── deep/\n".as_bytes()
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("/docs/deep: invalid file identifier descriptor"),
        "{stderr}"
    );
}

#[test]
fn info_only_shows_unknown_recording_space_when_requested_for_an_image() {
    let temp = tempfile::tempdir().unwrap();
    let image = image(temp.path());

    assert!(!stdout_of(&["info", &image]).contains("Recording space:"));
    let output = stdout_of(&["info", &image, "--recording-space"]);
    assert!(output.contains("Recording space:   unknown"), "{output}");

    for locate in ["--partition", "--offset"] {
        let output = run(&["info", &image, "--recording-space", locate, "0"]);
        assert_eq!(output.status.code(), Some(2), "{output:?}");
    }
}

#[test]
fn extract_merges_the_root_and_names_other_paths() {
    let temp = tempfile::tempdir().unwrap();
    let image = image(temp.path());

    let all = temp.path().join("all");
    stdout_of(&["extract", &image, "-o", text(&all)]);
    assert_eq!(host_names(&all), ["docs", "readme.txt"]);
    assert_eq!(
        std::fs::read(all.join("docs/deep/data.bin")).unwrap(),
        vec![3u8; 70_000]
    );

    let dir = temp.path().join("dir");
    stdout_of(&["extract", &image, "-o", text(&dir), "-p", "/docs"]);
    assert_eq!(host_names(&dir), ["docs"]);
    assert_eq!(host_names(&dir.join("docs")), ["deep", "guide.txt"]);

    let file = temp.path().join("file");
    stdout_of(&[
        "extract",
        &image,
        "-o",
        text(&file),
        "-p",
        "/docs/guide.txt",
    ]);
    assert_eq!(std::fs::read(file.join("guide.txt")).unwrap(), b"guide");

    assert!(
        !run(&["extract", &image, "-o", text(&file), "-p", "/missing"])
            .status
            .success()
    );
}

#[test]
fn extract_reports_the_destination() {
    let temp = tempfile::tempdir().unwrap();
    let image = image(temp.path());
    let out = temp.path().join("out");
    let shown = stdout_of(&["extract", "-v", &image, "-o", text(&out), "-p", "/docs"]);
    let dest = out.join("docs");
    assert_eq!(
        shown,
        format!(
            "Extracting /docs to {0}\nExtracted /docs to {0}\n",
            dest.display()
        )
    );
    let all = temp.path().join("all");
    let shown = stdout_of(&["extract", &image, "-o", text(&all)]);
    assert_eq!(shown, format!("Extracted / to {}\n", all.display()));

    let missing = run(&["extract", &image, "-o", text(&out), "-p", "/missing"]);
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(
        stderr.starts_with("Error: Not found: /missing: "),
        "{stderr}"
    );
}

#[test]
fn cat_list_alias_and_check() {
    let temp = tempfile::tempdir().unwrap();
    let image = image(temp.path());

    assert_eq!(stdout_of(&["cat", &image, "/docs/guide.txt"]), "guide");
    let data = run(&["cat", &image, "/docs/deep/data.bin"]);
    assert!(data.status.success(), "{:?}", data.stderr);
    assert_eq!(data.stdout, vec![3; 70_000]);
    let mut listed: Vec<String> = stdout_of(&["list", &image])
        .lines()
        .map(str::to_string)
        .collect();
    listed.sort();
    assert_eq!(listed, ["docs/", "readme.txt"]);
    let all = stdout_of(&["ls", "-a", &image, "/docs"]);
    assert!(all.starts_with("./\n../\n"), "{all}");
    assert_eq!(all.lines().count(), 4, "{all}");
    let check = stdout_of(&["check", &image]);
    assert!(
        check.contains("3 files, 2 directories, 0 errors"),
        "{check}"
    );
}

/// The `hadris` binary with the format subcommand `format`.
fn hadris(format: &str) -> std::process::Command {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_hadris"));
    command.arg(format);
    command
}
