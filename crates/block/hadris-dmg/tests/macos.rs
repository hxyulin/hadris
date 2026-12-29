#![cfg(all(target_os = "macos", feature = "std", feature = "sync", not(miri)))]

use hadris_storage::{BlockIndex, BlockSize, host::FileDevice, sync::BlockDevice};
use std::io::Read;
use std::process::Command;

#[test]
#[ignore = "creates and converts a temporary APFS image with hdiutil"]
fn apple_partitioned_images() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let result = Command::new("hdiutil")
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    };
    run(&[
        "create",
        "-size",
        "64m",
        "-fs",
        "APFS",
        "-layout",
        "GPTSPUD",
        "-type",
        "UDIF",
        "source.dmg",
    ]);
    for format in ["UDRO", "UDCO", "UDZO", "UDBZ", "ULFO", "ULMO"] {
        match format {
            "UDBZ" if !cfg!(feature = "bzip2") => continue,
            "ULFO" if !cfg!(feature = "lzfse") => continue,
            "ULMO" if !cfg!(feature = "xz") => continue,
            _ => {}
        }
        let file = format!("{format}.dmg");
        run(&["convert", "source.dmg", "-format", format, "-o", &file]);
        let source =
            FileDevice::open_with_block_size(dir.path().join(file), BlockSize::new(1).unwrap())
                .unwrap();
        let mut disk = hadris_dmg::sync::open(source).unwrap();
        hadris_dmg::sync::verify(&mut disk).unwrap();
        let table = hadris_part::sync::read(&mut disk).unwrap();
        let apfs = table
            .partitions()
            .find(|part| {
                part.kind() == hadris_part::PartitionKind::Gpt(hadris_part::gpt::types::APPLE_APFS)
            })
            .unwrap();
        let partition = hadris_part::sync::open(&mut disk, &apfs).unwrap();
        let mut container = hadris_apfs::sync::Container::open(partition).unwrap();
        let checkpoint = container.latest_superblock().unwrap();
        assert_eq!(container.volume_superblocks(&checkpoint).unwrap().len(), 1);
        drop(container);
        let mut raw = std::fs::File::open(dir.path().join("source.dmg")).unwrap();
        assert_eq!(disk.block_count() * 512, raw.metadata().unwrap().len());
        let mut expected = vec![0; 128 * 1024];
        let mut actual = vec![0; expected.len()];
        for first in (0..disk.block_count()).step_by(256) {
            raw.read_exact(&mut expected).unwrap();
            disk.read_blocks(BlockIndex::new(first), &mut actual)
                .unwrap();
            assert!(actual == expected, "{format} differs at sector {first}");
        }
    }
}
