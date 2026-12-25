//! Read commands against an image built by `create`.

use std::path::Path;
use std::process::Output;

fn run(args: &[&str]) -> Output {
    hadris("iso").args(args).output().unwrap()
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
    let image = temp.join("disc.iso");
    stdout_of(&[
        "create",
        "--joliet",
        "--rock-ridge",
        "-o",
        text(&image),
        text(&source),
    ]);
    text(&image).to_string()
}

#[test]
fn tree_prints_optical_names_and_respects_depth() {
    let temp = tempfile::tempdir().unwrap();
    let image = image(temp.path());

    assert_eq!(stdout_of(&["tree", &image, "--depth", "0"]), "/\n");
    for path in ["/missing", "/readme.txt"] {
        let output = run(&["tree", &image, path, "--depth", "0"]);
        assert_eq!(output.status.code(), Some(3), "{output:?}");
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains(path));
    }
    assert_eq!(
        stdout_of(&["tree", &image, "--depth", "1"]),
        "/\n├── docs/\n└── readme.txt\n"
    );
    assert_eq!(
        stdout_of(&["tree", &image, "/docs"]),
        "/docs\n├── deep/\n│   └── data.bin\n└── guide.txt\n"
    );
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

    let primary = temp.path().join("primary");
    stdout_of(&[
        "extract",
        &image,
        "-o",
        text(&primary),
        "-p",
        "/DOCS/GUIDE.TXT",
    ]);
    assert_eq!(host_names(&primary), ["GUIDE.TXT"]);

    assert!(
        !run(&["extract", &image, "-o", text(&file), "-p", "/missing"])
            .status
            .success()
    );
}

#[test]
fn extract_reports_the_tree_and_destination() {
    let temp = tempfile::tempdir().unwrap();
    let image = image(temp.path());
    let out = temp.path().join("out");
    let shown = stdout_of(&["extract", "-v", &image, "-o", text(&out), "-p", "/docs"]);
    let dest = out.join("docs");
    assert_eq!(
        shown,
        format!(
            "Extracting /docs from the RockRidge tree to {0}\nExtracted /docs to {0}\n",
            dest.display()
        )
    );
    let shown = stdout_of(&["extract", &image, "-o", text(&out), "-p", "/readme.txt"]);
    assert_eq!(
        shown,
        format!(
            "Extracted /readme.txt to {}\n",
            out.join("readme.txt").display()
        )
    );

    let missing = run(&["extract", &image, "-o", text(&out), "-p", "/missing"]);
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(
        stderr.starts_with("Error: Not found: /missing: "),
        "{stderr}"
    );
}

#[test]
fn cat_list_alias_and_strict_check() {
    let temp = tempfile::tempdir().unwrap();
    let image = image(temp.path());

    assert_eq!(stdout_of(&["cat", &image, "/docs/guide.txt"]), "guide");
    assert_eq!(stdout_of(&["list", &image]), "docs/\nreadme.txt\n");
    let check = stdout_of(&["check", "--strict", &image]);
    assert!(check.contains("Verification passed"), "{check}");
}

#[test]
fn strict_verify_rejects_unbounded_path_table_without_allocating() {
    let temp = tempfile::tempdir().unwrap();
    let iso_path = image(temp.path());
    let original = std::fs::read(&iso_path).unwrap();
    let pvd = 16 * 2048;

    // 4 GiB path_table_size in a small image.
    let mut huge_size = original.clone();
    huge_size[pvd + 132..pvd + 136].copy_from_slice(&u32::MAX.to_le_bytes());
    huge_size[pvd + 136..pvd + 140].copy_from_slice(&u32::MAX.to_be_bytes());
    let huge_path = temp.path().join("huge_pt.iso");
    std::fs::write(&huge_path, huge_size).unwrap();
    let out = run(&["check", "--strict", text(&huge_path)]);
    assert!(!out.status.success(), "{out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Path table"), "{stdout}");

    // Out-of-bounds type_l_path_table LBA.
    let mut bad_lba = original;
    bad_lba[pvd + 140..pvd + 144].copy_from_slice(&u32::MAX.to_le_bytes());
    let lba_path = temp.path().join("bad_lba.iso");
    std::fs::write(&lba_path, bad_lba).unwrap();
    let out = run(&["check", "--strict", text(&lba_path)]);
    assert!(!out.status.success(), "{out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Path table"), "{stdout}");
}

/// The `hadris` binary with the format subcommand `format`.
fn hadris(format: &str) -> std::process::Command {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_hadris"));
    command.arg(format);
    command
}
