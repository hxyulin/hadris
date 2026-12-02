//! `ExFatFs` reads volumes laid out in ways its own writer does not
//! produce: other tools' images, contiguous allocations, entry sets across
//! clusters, fragmented system structures and short valid data lengths.

#[path = "common/exfat.rs"]
mod common;
use common::FsPaths;
use hadris_fs::MountOptions;

use common::{Geometry, Tool, clean, fsck, fsck_with, le32, put32};
use hadris_fat::exfat::Detail;
use hadris_fat::exfat::sync::ExFatFs;
use hadris_fs::{DirCursor, ErrorKind, FileType, Name};

type Patch = Box<dyn Fn(&mut Vec<u8>)>;
type Damage = fn(&mut [u8]);

fn mount_err(image: Vec<u8>) -> ErrorKind {
    mount_detail(image).0
}

fn mount_detail(image: Vec<u8>) -> (ErrorKind, Option<Detail>) {
    let err = ExFatFs::mount(common::device(image, 512), MountOptions::new()).unwrap_err();
    (err.kind(), Detail::of(err.error()))
}

#[test]
fn mount_rejects_bad_boot_sectors() {
    let base = common::image(common::small(4 << 20, 4096));
    let geo = Geometry::of(&base);
    let patches: [(&str, Patch); 11] = [
        ("name", Box::new(|i| i[3] = b'F')),
        ("signature", Box::new(|i| i[510] = 0)),
        ("must be zero", Box::new(|i| i[20] = 1)),
        ("sector shift", Box::new(|i| i[108] = 8)),
        ("cluster shift", Box::new(|i| i[109] = 20)),
        ("three FATs", Box::new(|i| i[110] = 3)),
        ("revision", Box::new(|i| i[105] = 2)),
        ("no clusters", Box::new(|i| put32(i, 92, 0))),
        ("root", Box::new(|i| put32(i, 96, 1))),
        (
            "volume length",
            Box::new(|i| i[72..80].copy_from_slice(&(1u64 << 40).to_le_bytes())),
        ),
        (
            "no bitmap",
            Box::new(move |i| {
                let at = geo.root_entries(i, 0x81)[0];
                i[at] = 0x01;
            }),
        ),
    ];
    for (what, patch) in patches {
        let mut image = base.clone();
        patch(&mut image);
        common::seal_boot(&mut image, 512);
        let want = match what {
            "name" => ErrorKind::NotRecognized,
            _ => ErrorKind::Corrupt,
        };
        let detail = match what {
            "no bitmap" => Detail::Bitmap,
            _ => Detail::BootSector,
        };
        assert_eq!(mount_detail(image), (want, Some(detail)), "{what}");
    }
    let mut image = base.clone();
    let at = geo.root_entries(&image, 0x82)[0];
    put32(&mut image, at + 20, 0);
    assert_eq!(
        mount_detail(image),
        (ErrorKind::Corrupt, Some(Detail::UpcaseTable)),
        "up-case table"
    );
    let err =
        ExFatFs::mount(common::device(vec![0u8; 1 << 20], 512), MountOptions::new()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::NotRecognized);
    assert_eq!(
        err.into_device().into_inner().len(),
        1 << 20,
        "the device comes back"
    );
}

#[test]
fn damaged_main_boot_regions_mount_from_the_backup() {
    let mut fs = common::small(4 << 20, 4096);
    let root = fs.root();
    let node = common::write(&mut fs, root, "kept.txt", b"backup");
    fs.forget(node, 1);
    fs.sync().unwrap();
    let base = common::image(fs);
    let damages: [(&str, Damage); 3] = [
        ("checksum", |i| i[11 * 512] ^= 1),
        ("boot code", |i| i[200] ^= 1),
        ("name", |i| i[3] = b'F'),
    ];
    for (what, damage) in damages {
        let mut image = base.clone();
        damage(&mut image);
        let mut fs =
            ExFatFs::mount(common::device(image.clone(), 512), MountOptions::new()).unwrap();
        assert!(fs.is_read_only(), "{what}");
        assert_eq!(fs.read_to_vec("/kept.txt").unwrap(), b"backup", "{what}");
        let root = fs.root();
        let created = fs.create(
            root,
            hadris_fs::Name::new("new.txt"),
            &hadris_fs::SetAttr::new(),
        );
        assert_eq!(created.unwrap_err().kind(), ErrorKind::ReadOnly, "{what}");
        damage(&mut image[12 * 512..]);
        let want = match what {
            "name" => ErrorKind::NotRecognized,
            _ => ErrorKind::Corrupt,
        };
        assert_eq!(mount_err(image), want, "{what} in both");
    }
}

#[test]
fn backup_boot_mounts_the_backup_region() {
    let mut fs = common::small(4 << 20, 4096);
    let root = fs.root();
    let node = common::write(&mut fs, root, "kept.txt", b"backup");
    fs.forget(node, 1);
    fs.sync().unwrap();
    let image = common::image(fs);
    let backup = MountOptions::new().backup_boot();
    let mut fs = ExFatFs::mount(common::device(image.clone(), 512), backup.clone()).unwrap();
    assert!(fs.is_read_only());
    assert_eq!(fs.read_to_vec("/kept.txt").unwrap(), b"backup");
    let mut damaged = image;
    damaged[12 * 512 + 200] ^= 1;
    assert!(ExFatFs::mount(common::device(damaged.clone(), 512), MountOptions::new()).is_ok());
    let err = ExFatFs::mount(common::device(damaged, 512), backup).unwrap_err();
    assert_eq!(err.error().kind(), ErrorKind::Corrupt);
}

#[test]
fn reads_a_macos_image() {
    let image = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/exfat_partition.img"
    ))
    .unwrap();
    let mut fs = common::mount(&image);
    assert_eq!(fs.label_text().unwrap().unwrap(), "TESTEXFAT");
    assert_eq!(fs.read_to_vec("/hello.txt").unwrap(), b"Hello, exFAT\\!\n");
    assert_eq!(
        fs.read_to_vec("/SUBDIR/Nested.TXT").unwrap(),
        b"Nested file\n"
    );
    let names = common::names(&mut fs, "/");
    assert!(
        names.contains(&"hello.txt".to_owned()) && names.contains(&"subdir".to_owned()),
        "{names:?}"
    );
    let root = fs.root();
    let node = common::write(&mut fs, root, "added.txt", b"from hadris");
    fs.forget(node, 1);
    fs.unlink(root, hadris_fs::Name::new("hello.txt")).unwrap();
    fs.sync().unwrap();
    clean(&mut fs, "macOS image");
    fsck(&common::image(fs), "macOS image");
}

#[test]
fn contiguous_files_are_read() {
    let mut fs = common::small(8 << 20, 512);
    let root = fs.root();
    let data = common::payload(10_000, 7);
    let node = common::write(&mut fs, root, "contig.bin", &data);
    fs.forget(node, 1);
    let dir = common::mkdir(&mut fs, root, "cdir");
    for i in 0..40 {
        let node = common::write(&mut fs, dir, &format!("entry {i:02}"), b"");
        fs.forget(node, 1);
    }
    fs.forget(dir, 1);
    fs.sync().unwrap();
    let mut image = common::image(fs);
    let geo = Geometry::of(&image);
    let set = geo.set(&image, geo.root, "contig.bin");
    geo.unchain(&mut image, &set);
    let set = geo.set(&image, geo.root, "cdir");
    geo.unchain(&mut image, &set);
    let mut fs = common::mount(&image);
    assert_eq!(fs.read_to_vec("/contig.bin").unwrap(), data);
    assert_eq!(common::names(&mut fs, "/cdir").len(), 40);
    assert_eq!(fs.read_to_vec("/cdir/ENTRY 39").unwrap(), b"");
    clean(&mut fs, "contiguous");
    fsck(&image, "contiguous");
}

#[test]
fn entry_sets_cross_clusters() {
    let mut fs = common::small(8 << 20, 512);
    let root = fs.root();
    let dir = common::mkdir(&mut fs, root, "sets");
    let mut names = Vec::new();
    for i in 0..60 {
        let name = format!("a name that needs three entries {i:02}");
        let node = common::write(&mut fs, dir, &name, name.as_bytes());
        fs.forget(node, 1);
        names.push(name);
        if i % 7 == 3 {
            let spacer = common::write(&mut fs, root, &format!("spacer {i}"), &[1; 600]);
            fs.forget(spacer, 1);
        }
    }
    fs.forget(dir, 1);
    fs.sync().unwrap();
    let image = common::image(fs);
    let geo = Geometry::of(&image);
    let set = geo.set(&image, geo.root, "sets");
    let slots = geo.slots(&image, le32(&image, set[1] + 20));
    let mut far = 0;
    for (index, &at) in slots.iter().enumerate() {
        if image[at] == 0x85 {
            let count = 1 + image[at + 1] as usize;
            if slots[index..index + count]
                .windows(2)
                .any(|pair| pair[1] != pair[0] + 32)
            {
                far += 1;
            }
        }
    }
    assert!(
        far > 0,
        "some set must cross into a cluster that does not follow"
    );

    let mut fs = common::mount(&image);
    assert_eq!(common::names(&mut fs, "/sets"), names);
    let dir = fs.resolve_path("/sets").unwrap();
    let mut cursor = DirCursor::START;
    while let Some(entry) = fs.readdir(dir, cursor).unwrap() {
        cursor = entry.next_cursor();
        let meta = fs.stat(entry.node()).unwrap();
        assert_eq!(meta.file_type(), FileType::File);
        assert_eq!(meta.len(), entry.name().len() as u64);
        let mut data = vec![0u8; entry.name().len()];
        fs.read(entry.node(), 0, &mut data).unwrap();
        assert_eq!(data, entry.name().as_bytes());
    }
    for name in &names {
        let upper = name.to_uppercase();
        assert_eq!(
            fs.read_to_vec(&format!("/sets/{upper}")).unwrap(),
            name.as_bytes()
        );
    }
    let node = fs.resolve_path(&format!("/sets/{}", names[40])).unwrap();
    let parent = fs.parent(node);
    assert!(parent.is_err(), "a file has no parent directory to report");
    fs.forget(node, 1);
    fs.forget(dir, 1);
    clean(&mut fs, "crossing sets");
    fsck(&image, "crossing sets");
}

#[test]
fn valid_data_length_reads_zeros() {
    let mut fs = common::small(4 << 20, 4096);
    let root = fs.root();
    let node = common::write(&mut fs, root, "vdl.bin", &[0xAA; 1000]);
    fs.truncate(node, 10_000).unwrap();
    let mut buf = vec![0xFFu8; 10_000];
    assert_eq!(fs.read(node, 0, &mut buf).unwrap(), 10_000);
    assert!(buf[..1000].iter().all(|&b| b == 0xAA) && buf[1000..].iter().all(|&b| b == 0));
    fs.sync().unwrap();
    let image = common::image(fs);
    let geo = Geometry::of(&image);
    let set = geo.set(&image, geo.root, "vdl.bin");
    let stream = set[1];
    assert_eq!(
        u64::from_le_bytes(image[stream + 8..stream + 16].try_into().unwrap()),
        1000
    );
    assert_eq!(
        u64::from_le_bytes(image[stream + 24..stream + 32].try_into().unwrap()),
        10_000
    );
    fsck(&image, "short valid data length");

    let mut fs = common::mount(&image);
    let node = fs.resolve_path("/vdl.bin").unwrap();
    fs.write(node, 5000, b"x").unwrap();
    fs.sync().unwrap();
    let data = fs.read_to_vec("/vdl.bin").unwrap();
    assert_eq!(data.len(), 10_000);
    assert!(data[1000..5000].iter().all(|&b| b == 0));
    assert_eq!(data[5000], b'x');
    fs.forget(node, 1);
    let mut image = common::image(fs);
    let set = geo.set(&image, geo.root, "vdl.bin");
    assert_eq!(
        u64::from_le_bytes(image[set[1] + 8..set[1] + 16].try_into().unwrap()),
        5001
    );

    image[set[1] + 8..set[1] + 16].copy_from_slice(&100u64.to_le_bytes());
    geo.reseal(&mut image, &set);
    let mut fs = common::mount(&image);
    let data = fs.read_to_vec("/vdl.bin").unwrap();
    assert!(data[..100].iter().all(|&b| b == 0xAA) && data[100..].iter().all(|&b| b == 0));
}

#[test]
fn fragmented_bitmap_and_upcase_table() {
    let mut image = common::image(common::small(8 << 20, 512));
    let geo = Geometry::of(&image);
    let bitmap = le32(&image, geo.root_entries(&image, 0x81)[0] + 20);
    let upcase = le32(&image, geo.root_entries(&image, 0x82)[0] + 20);
    assert_eq!(geo.chain(&image, bitmap).len(), 4);
    geo.relocate(&mut image, bitmap, 2, geo.count - 10);
    geo.relocate(&mut image, upcase, 5, geo.count - 20);
    geo.relocate(&mut image, upcase, 11, geo.count - 30);
    // exfatprogs 1.2.9 reads the bitmap and up-case table as if they were
    // contiguous, so only macOS `fsck_exfat` can check these images.
    fsck_with(&image, "fragmented system structures", &[Tool::MacOs]);

    let mut fs = common::mount(&image);
    clean(&mut fs, "fragmented system structures");
    let root = fs.root();
    let greek = "\u{3B1}\u{3B2}\u{3B3} \u{430}\u{431}\u{432} \u{FF41}.txt";
    let node = common::write(&mut fs, root, greek, b"greek");
    fs.forget(node, 1);
    let upper = "\u{391}\u{392}\u{393} \u{410}\u{411}\u{412} \u{FF21}.TXT";
    assert_eq!(fs.read_to_vec(&format!("/{upper}")).unwrap(), b"greek");
    let big = common::payload(5 << 20, 9);
    let node = common::write(&mut fs, root, "big.bin", &big);
    fs.forget(node, 1);
    fs.sync().unwrap();
    assert_eq!(fs.read_to_vec("/big.bin").unwrap(), big);
    clean(&mut fs, "filled");
    let image = common::image(fs);
    assert!(
        Geometry::of(&image)
            .chain(&image, bitmap)
            .contains(&(geo.count - 10))
    );
    fsck_with(
        &image,
        "filled past the moved bitmap cluster",
        &[Tool::MacOs],
    );
}

#[test]
fn fragmented_extents_resume_after_each_output_slot() {
    let image = common::build();
    let mut fs = common::mount(&image);
    let node = fs.resolve_path("/frag.bin").unwrap();
    let data = fs.read_to_vec("/frag.bin").unwrap();
    let mut out = [hadris_fs::Extent::new(0, 0)];
    let mut from = 0;
    let mut runs = 0;
    while from < data.len() {
        assert_eq!(fs.extents(node, from as u64, &mut out).unwrap(), 1);
        let extent = out[0];
        assert_eq!(extent.file_offset(), from as u64);
        assert!(!extent.is_empty() && !extent.is_unwritten());
        let bytes = &image[extent.offset() as usize..extent.end() as usize];
        assert_eq!(bytes, &data[from..from + bytes.len()]);
        from += bytes.len();
        runs += 1;
    }
    assert!(runs > 1);
    assert_eq!(fs.extents(node, from as u64, &mut out).unwrap(), 0);
}

#[test]
fn cyclic_chains_are_corrupt_instead_of_repeating() {
    let image = common::build();
    let geo = Geometry::of(&image);
    let (inner, deep) = {
        let mut fs = common::mount(&image);
        let inner = fs.resolve_path("/Nested Dir/inner").unwrap();
        let deep = fs.resolve_path("/Nested Dir/inner/deep.bin").unwrap();
        (common::chain(&mut fs, inner), common::chain(&mut fs, deep))
    };
    assert!(inner.len() > 2 && deep.len() > 4);

    let mut dir_image = image.clone();
    geo.set_fat(&mut dir_image, inner[1], inner[0]);
    let mut fs = common::mount(&dir_image);
    let dir = fs.resolve_path("/Nested Dir/inner").unwrap();
    let mut cursor = DirCursor::START;
    let listed = loop {
        match fs.readdir(dir, cursor) {
            Ok(Some(entry)) => cursor = entry.next_cursor(),
            Ok(None) => break Ok(()),
            Err(err) => break Err(err.kind()),
        }
    };
    assert_eq!(listed, Err(ErrorKind::Corrupt));
    let (_, found) = common::check_dev(&mut common::device(dir_image.clone(), 512), 4096);
    assert!(
        found
            .iter()
            .any(|f| f.detail == hadris_fat::exfat::Detail::CyclicChain),
        "{found:?}"
    );

    let mut file_image = image.clone();
    geo.set_fat(&mut file_image, deep[3], deep[1]);
    let mut fs = common::mount(&file_image);
    let file = fs.resolve_path("/Nested Dir/inner/deep.bin").unwrap();
    let mut chunk = [0u8; 777];
    let mut at = 0;
    let read = loop {
        match fs.read(file, at, &mut chunk) {
            Ok(0) => break Ok(()),
            Ok(n) => at += n as u64,
            Err(err) => break Err(err.kind()),
        }
    };
    assert_eq!(read, Err(ErrorKind::Corrupt));
    let mut all = vec![0u8; 70_000];
    assert_eq!(
        fs.read(file, 0, &mut all).map_err(|err| err.kind()),
        Err(ErrorKind::Corrupt)
    );
}

#[test]
fn contiguous_runs_respect_valid_data_and_heap_bounds() {
    for cluster in [512, 4096] {
        let data = common::payload(131_123, 23);
        let mut fs = common::small(4 << 20, cluster);
        let root = fs.root();
        common::write(&mut fs, root, "runs.bin", &data);
        fs.sync().unwrap();
        let mut image = common::image(fs);
        let geo = Geometry::of(&image);
        let set = geo.set(&image, geo.root, "runs.bin");
        geo.unchain(&mut image, &set);
        let valid = 65_537usize;
        image[set[1] + 8..set[1] + 16].copy_from_slice(&(valid as u64).to_le_bytes());
        geo.reseal(&mut image, &set);
        let mut fs = common::mount(&image);
        let node = fs.resolve_path("runs.bin").unwrap();
        for offset in [0, 513, 32_769, 65_535, 65_537, 100_000] {
            let mut out = vec![0xcc; data.len()];
            let n = fs.read(node, offset as u64, &mut out).unwrap();
            assert_eq!(n, data.len() - offset);
            for (i, &byte) in out[..n].iter().enumerate() {
                assert_eq!(
                    byte,
                    if offset + i < valid {
                        data[offset + i]
                    } else {
                        0
                    }
                );
            }
            assert!(out[n..].iter().all(|&byte| byte == 0xcc));
        }
        put32(&mut image, set[1] + 20, geo.count + 1);
        geo.reseal(&mut image, &set);
        let mut fs = common::mount(&image);
        let node = fs.resolve_path("runs.bin").unwrap();
        assert_eq!(
            fs.read(node, 0, &mut [0; 65536]).unwrap_err().kind(),
            ErrorKind::Corrupt
        );
    }
}

/// Points the stream entry of `set` at the allocation of `target`'s.
fn alias(geo: &Geometry, image: &mut [u8], set: &[usize], target: &[usize]) {
    let (from, to) = (target[1], set[1]);
    image[to + 1] = image[from + 1];
    let fields: Vec<u8> = image[from + 8..from + 32].to_vec();
    image[to + 8..to + 32].copy_from_slice(&fields);
    geo.reseal(image, set);
}

/// The first unpinned directory id `readdir` lists in `path`.
fn listed_dir(fs: &mut common::Fs, path: &str) -> hadris_fs::NodeId {
    let dir = fs.resolve_path(path).unwrap();
    let entry = fs.readdir(dir, DirCursor::START).unwrap().unwrap();
    fs.forget(dir, 1);
    entry.node()
}

fn search_errors(image: &[u8]) -> (ErrorKind, ErrorKind) {
    let mut fs = common::mount(image);
    let z = listed_dir(&mut fs, "/outer");
    let parent = fs.parent(z).map(|_| ()).map_err(|err| err.kind());
    let root = fs.root();
    let renamed = fs
        .rename(
            root,
            hadris_fs::Name::new("d0"),
            root,
            hadris_fs::Name::new("outer"),
            hadris_fs::RenameMode::Replace,
        )
        .map_err(|err| err.kind());
    (parent.unwrap_err(), renamed.unwrap_err())
}

#[test]
fn directory_loops_end_tree_searches_as_corrupt() {
    let mut fs = common::small(4 << 20, 4096);
    let root = fs.root();
    let d0 = common::mkdir(&mut fs, root, "d0");
    common::mkdir(&mut fs, d0, "a");
    common::mkdir(&mut fs, d0, "b");
    let outer = common::mkdir(&mut fs, root, "outer");
    common::mkdir(&mut fs, outer, "z");
    let image = common::image(fs);
    let geo = Geometry::of(&image);
    let d0 = geo.set(&image, geo.root, "d0");
    let first = le32(&image, d0[1] + 20);

    let mut looped = image.clone();
    for name in ["a", "b"] {
        let set = geo.set(&looped, first, name);
        alias(&geo, &mut looped, &set, &d0);
    }
    assert_eq!(
        search_errors(&looped),
        (ErrorKind::Corrupt, ErrorKind::Corrupt)
    );
    let (_, found) = common::check_dev(&mut common::device(looped, 512), 4096);
    assert!(
        found.iter().any(|f| f.detail == Detail::CrossLink),
        "{found:?}"
    );
}

#[test]
fn cross_linked_directories_end_tree_searches_as_corrupt() {
    const LEVELS: usize = 16;
    let mut fs = common::small(4 << 20, 4096);
    let root = fs.root();
    for level in 0..LEVELS {
        let dir = common::mkdir(&mut fs, root, &format!("d{level}"));
        common::mkdir(&mut fs, dir, "a");
        common::mkdir(&mut fs, dir, "b");
    }
    let outer = common::mkdir(&mut fs, root, "outer");
    common::mkdir(&mut fs, outer, "z");
    let mut image = common::image(fs);
    let geo = Geometry::of(&image);
    assert!((geo.count as usize) < 1 << LEVELS);
    for level in 0..LEVELS - 1 {
        let dir = geo.set(&image, geo.root, &format!("d{level}"));
        let next = geo.set(&image, geo.root, &format!("d{}", level + 1));
        let first = le32(&image, dir[1] + 20);
        for name in ["a", "b"] {
            let set = geo.set(&image, first, name);
            alias(&geo, &mut image, &set, &next);
        }
    }
    assert_eq!(
        search_errors(&image),
        (ErrorKind::Corrupt, ErrorKind::Corrupt)
    );
    let (_, found) = common::check_dev(&mut common::device(image, 512), 4096);
    assert!(
        found.iter().any(|f| f.detail == Detail::CrossLink),
        "{found:?}"
    );
}

/// Regression for the exfat_read fuzz oracle (SAFE-04): `lookup` returns a
/// match before it reads later clusters, while a listed entry it cannot
/// match scans on into the broken rest of the directory and fails with
/// `Corrupt`, not `NotFound`.
#[test]
fn unmatchable_entry_before_a_broken_chain_is_corrupt() {
    let mut fs = common::small(1 << 20, 4096);
    let root = fs.root();
    for name in ["empty", "intact"]
        .into_iter()
        .map(str::to_owned)
        .chain((0..50).map(|i| format!("f{i:02}")))
    {
        let node = common::write(&mut fs, root, &name, b"x");
        fs.forget(node, 1);
    }
    fs.sync().unwrap();
    let mut image = common::image(fs);
    let geo = Geometry::of(&image);
    let chain = geo.chain(&image, geo.root);
    assert!(chain.len() >= 2, "the root must span two clusters");
    let set = geo.set(&image, geo.root, "empty");
    assert!(set.iter().all(|&at| at < geo.at(chain[0]) + geo.cluster));
    image[set[1] + 4] ^= 1;
    geo.reseal(&mut image, &set);
    geo.set_fat(&mut image, chain[0], 0);

    let (_, found) = common::check_dev(&mut common::device(image.clone(), 512), 4096);
    assert!(
        found.iter().any(|f| f.detail == Detail::NameHash),
        "{found:?}"
    );
    let mut fs =
        ExFatFs::mount(common::device(image, 512), MountOptions::new().read_only()).unwrap();
    let root = fs.root();
    let mut cursor = DirCursor::START;
    let mut listed = Vec::new();
    let end = loop {
        match fs.readdir(root, cursor) {
            Ok(Some(entry)) => {
                cursor = entry.next_cursor();
                listed.push(entry.name().to_str().unwrap().to_owned());
            }
            Ok(None) => break Ok(()),
            Err(err) => break Err(err.kind()),
        }
    };
    assert_eq!(end, Err(ErrorKind::Corrupt));
    assert!(listed.iter().any(|name| name == "empty"), "{listed:?}");
    let intact = fs.lookup(root, Name::new("intact")).unwrap();
    fs.forget(intact, 1);
    assert_eq!(
        fs.lookup(root, Name::new("empty"))
            .map_err(|err| err.kind()),
        Err(ErrorKind::Corrupt)
    );
}
