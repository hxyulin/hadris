#![cfg(target_os = "macos")]
//! Reads APFS images that macOS builds and fills with `hdiutil`: nested and
//! large directories, files with holes, compressed files, symlinks, hard
//! links, and case-insensitive and case-sensitive names.

use std::cell::Cell;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, PoisonError};

use hadris_apfs::sync::Container;
use hadris_apfs::types::VolumeSuperblock;
use hadris_apfs::types::filesystem::DT_LNK;
use hadris_storage::sync::StreamDevice;
use hadris_storage::{BlockCount, BlockGeometry, BlockSize};

const MANY: usize = 1500;
const MIB: u64 = 1 << 20;

fn hdiutil(args: &[&str]) {
    let status = Command::new("hdiutil").args(args).status().unwrap();
    assert!(status.success(), "hdiutil {args:?} failed");
}

/// A temporary APFS image, deleted on drop.
struct Image {
    cleanup: Option<PathBuf>,
    path: PathBuf,
}

impl Drop for Image {
    fn drop(&mut self) {
        if let Some(dir) = &self.cleanup {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

fn detach(mount: &Path) -> Result<(), String> {
    for _ in 0..5 {
        let detached = Command::new("hdiutil")
            .args(["detach", "-quiet"])
            .arg(mount)
            .status()
            .is_ok_and(|status| status.success());
        if detached {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    let location = mount.display();
    let output = Command::new("hdiutil")
        .args(["detach", "-force"])
        .arg(mount)
        .output()
        .map_err(|error| format!("could not detach APFS fixture at {location}: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "could not detach APFS fixture at {location}: {}",
        String::from_utf8_lossy(&output.stderr)
    ))
}

fn build(name: &str, fs_type: &str, populate: impl FnOnce(&Path, &Path)) -> Image {
    let dir = std::env::temp_dir().join(format!("hadris-apfs-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let mount = dir.join("mnt");
    let scratch = dir.join("scratch");
    fs::create_dir_all(&mount).unwrap();
    fs::create_dir_all(&scratch).unwrap();
    let mut image = Image {
        path: dir.join("image.dmg"),
        cleanup: Some(dir),
    };
    let path = image.path.to_str().unwrap();
    {
        // Concurrent disk image operations can stall the macOS formatter.
        static DISK_IMAGES: Mutex<()> = Mutex::new(());
        let _disk_images = DISK_IMAGES.lock().unwrap_or_else(PoisonError::into_inner);
        hdiutil(&[
            "create", "-quiet", "-fs", fs_type, "-layout", "NONE", "-volname", name, "-size",
            "32m", path,
        ]);
        hdiutil(&[
            "attach",
            "-quiet",
            "-nobrowse",
            "-mountpoint",
            mount.to_str().unwrap(),
            path,
        ]);
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| populate(&mount, &scratch)));
        if let Err(error) = detach(&mount) {
            image.cleanup = None;
            if result.is_ok() {
                panic!("{error}");
            }
            eprintln!("{error}");
        }
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }
    let check = Command::new("/sbin/fsck_apfs")
        .arg("-n")
        .arg(&image.path)
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "fsck_apfs failed: {}{}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );
    image
}

type ReadDevice<T> = StreamDevice<hadris_storage::ReadOnly<hadris_io::StdIo<T>>>;

fn open(image: &Image) -> (Container<ReadDevice<File>>, VolumeSuperblock) {
    let file = File::open(&image.path).unwrap();
    let len = file.metadata().unwrap().len();
    open_stream(file, len)
}

fn open_stream<T: Read + Seek>(
    stream: T,
    len: u64,
) -> (Container<ReadDevice<T>>, VolumeSuperblock) {
    let blocks = len / 512;
    let geometry = BlockGeometry::new(BlockSize::new(512).unwrap(), BlockCount::new(blocks));
    let mut container = Container::open(StreamDevice::with_block_count(
        hadris_storage::ReadOnly::new(hadris_io::StdIo::new(stream)),
        geometry.logical_block_size(),
        geometry.block_count().get(),
    ))
    .unwrap();
    let latest = container.latest_superblock().unwrap();
    let mut volumes = container.volume_superblocks(&latest).unwrap();
    assert_eq!(volumes.len(), 1);
    (container, volumes.remove(0))
}

struct CountReads<'a> {
    file: File,
    reads: &'a Cell<usize>,
}

impl Read for CountReads<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.reads.set(self.reads.get() + 1);
        self.file.read(buf)
    }
}

impl Seek for CountReads<'_> {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        self.file.seek(position)
    }
}

fn read(
    container: &mut Container<ReadDevice<File>>,
    volume: &VolumeSuperblock,
    path: &str,
) -> Vec<u8> {
    let entry = container
        .resolve_path(volume, path)
        .unwrap()
        .unwrap_or_else(|| panic!("{path} not found"));
    container
        .read_file(volume, entry.file_id, usize::MAX)
        .unwrap()
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 7 % 251) as u8).collect()
}

fn sparse_contents() -> Vec<u8> {
    let mut data = vec![0_u8; (MIB + 64 * 1024) as usize];
    data[..4096].fill(b'A');
    data[MIB as usize..MIB as usize + 4096].fill(b'B');
    data
}

#[test]
fn reads_a_case_insensitive_volume_written_by_macos() {
    let image = build("HADRIS", "APFS", |root, scratch| {
        fs::write(root.join("hello.txt"), b"hello apfs\n").unwrap();
        fs::create_dir_all(root.join("deep/a/b/c")).unwrap();
        fs::write(root.join("deep/a/b/c/d.txt"), b"deep\n").unwrap();
        fs::write(root.join("big.bin"), pattern(300_000)).unwrap();
        fs::create_dir(root.join("many")).unwrap();
        for i in 0..MANY {
            fs::write(root.join(format!("many/f{i}.txt")), format!("file {i}\n")).unwrap();
        }

        let mut sparse = File::create(root.join("sparse.bin")).unwrap();
        sparse.write_all(&[b'A'; 4096]).unwrap();
        sparse.seek(SeekFrom::Start(MIB)).unwrap();
        sparse.write_all(&[b'B'; 4096]).unwrap();
        sparse.set_len(MIB + 64 * 1024).unwrap();
        drop(sparse);

        std::os::unix::fs::symlink("hello.txt", root.join("link")).unwrap();
        fs::write(root.join("first"), b"linked\n").unwrap();
        fs::hard_link(root.join("first"), root.join("second")).unwrap();

        let plain = scratch.join("plain.txt");
        fs::write(&plain, b"compress me please ".repeat(10_000)).unwrap();
        let status = Command::new("ditto")
            .arg("--hfsCompression")
            .arg(&plain)
            .arg(root.join("compressed.txt"))
            .status()
            .unwrap();
        assert!(status.success());
    });
    let (mut container, volume) = open(&image);
    assert!(volume.is_case_insensitive());
    assert_eq!(volume.name().unwrap(), "HADRIS");

    assert_eq!(read(&mut container, &volume, "/hello.txt"), b"hello apfs\n");
    assert_eq!(read(&mut container, &volume, "/HELLO.TXT"), b"hello apfs\n");
    assert_eq!(
        read(&mut container, &volume, "/Deep/A/b/C/d.txt"),
        b"deep\n"
    );
    assert_eq!(read(&mut container, &volume, "/big.bin"), pattern(300_000));

    let many = container.resolve_path(&volume, "/many").unwrap().unwrap();
    assert_eq!(
        container
            .directory_owned_entries(&volume, many.file_id)
            .unwrap()
            .len(),
        MANY
    );
    for i in [0, MANY / 2, MANY - 1] {
        assert_eq!(
            read(&mut container, &volume, &format!("/many/f{i}.txt")),
            format!("file {i}\n").as_bytes()
        );
    }

    let sparse = container
        .resolve_path(&volume, "/sparse.bin")
        .unwrap()
        .unwrap();
    let inode = container
        .inode_record(&volume, sparse.file_id)
        .unwrap()
        .unwrap();
    let extents = container.file_extents(&volume, inode.private_id).unwrap();
    assert!(
        extents.iter().any(|extent| extent.physical_block == 0),
        "macOS should store the holes as sparse extents: {extents:?}"
    );
    assert_eq!(
        read(&mut container, &volume, "/sparse.bin"),
        sparse_contents()
    );
    assert_eq!(
        container.file_size(&volume, sparse.file_id).unwrap(),
        MIB + 64 * 1024
    );

    let link = container.resolve_path(&volume, "/link").unwrap().unwrap();
    assert_eq!(link.file_type(), DT_LNK);
    assert_eq!(
        container
            .symlink_target(&volume, link.file_id)
            .unwrap()
            .as_deref(),
        Some("hello.txt")
    );

    let first = container.resolve_path(&volume, "/first").unwrap().unwrap();
    let second = container.resolve_path(&volume, "/second").unwrap().unwrap();
    assert_eq!(first.file_id, second.file_id);
    assert_eq!(read(&mut container, &volume, "/second"), b"linked\n");

    let compressed = container
        .resolve_path(&volume, "/compressed.txt")
        .unwrap()
        .unwrap();
    let inode = container
        .inode_record(&volume, compressed.file_id)
        .unwrap()
        .unwrap();
    assert!(
        inode.is_compressed(),
        "ditto should have compressed the file"
    );
    #[cfg(not(feature = "compression"))]
    assert_eq!(
        container
            .read_file(&volume, compressed.file_id, usize::MAX)
            .unwrap_err()
            .kind(),
        hadris_io::ErrorKind::Unsupported
    );
    #[cfg(feature = "lzfse")]
    assert_eq!(
        container
            .read_file(&volume, compressed.file_id, usize::MAX)
            .unwrap(),
        b"compress me please ".repeat(10_000)
    );

    use hadris_fs::{MountOptions, Name, Resolve};
    let mut driver =
        hadris_apfs::sync::ApfsFs::mount(container.into_inner(), MountOptions::new()).unwrap();
    let root = driver.root();
    let first = driver.lookup(root, Name::new("first")).unwrap();
    let second = driver.lookup(root, Name::new("second")).unwrap();
    assert_eq!(first, second);
    assert_eq!(driver.stat(first).unwrap().nlink(), 2);
    let compressed = driver.lookup(root, Name::new("compressed.txt")).unwrap();
    #[cfg(not(feature = "compression"))]
    assert_eq!(
        driver.read(compressed, 0, &mut [0; 8]).unwrap_err().kind(),
        hadris_io::ErrorKind::Unsupported
    );
    #[cfg(feature = "lzfse")]
    {
        let mut out = [0; 8];
        assert_eq!(driver.read(compressed, 0, &mut out).unwrap(), 8);
        assert_eq!(&out, b"compress");
    }
    #[cfg(all(feature = "compression", not(feature = "lzfse")))]
    assert_eq!(driver.stat(compressed).unwrap().len(), 190_000);
    let vol = hadris_fs::sync::Volume::with_resolve(driver, Resolve::Follow);
    let mut sparse = vol
        .open("/sparse.bin", hadris_fs::OpenOptions::new().read())
        .unwrap();
    let mut contents = vec![0; sparse_contents().len()];
    assert_eq!(sparse.read(&mut contents).unwrap(), contents.len());
    assert_eq!(contents, sparse_contents());
    sparse.close().unwrap();
    assert_eq!(vol.read_link("/link").unwrap(), b"hello.txt");
    let mut linked = vol
        .open("/link", hadris_fs::OpenOptions::new().read())
        .unwrap();
    let mut contents = [0; 32];
    let n = linked.read(&mut contents).unwrap();
    assert_eq!(&contents[..n], b"hello apfs\n");
    linked.close().unwrap();
}

#[test]
fn case_sensitive_volume_needs_the_exact_name() {
    let image = build("CASED", "Case-sensitive APFS", |root, _| {
        fs::write(root.join("Name.txt"), b"upper\n").unwrap();
        fs::write(root.join("name.txt"), b"lower\n").unwrap();
    });
    let (mut container, volume) = open(&image);
    assert!(!volume.is_case_insensitive());
    assert_eq!(read(&mut container, &volume, "/Name.txt"), b"upper\n");
    assert_eq!(read(&mut container, &volume, "/name.txt"), b"lower\n");
    assert!(
        container
            .resolve_path(&volume, "/NAME.TXT")
            .unwrap()
            .is_none()
    );
}

#[test]
fn keyed_lookup_reads_fewer_blocks_than_a_directory_scan() {
    let image = build("KEYED", "APFS", |root, _| {
        for index in 0..MANY {
            fs::File::create(root.join(format!("f{index:04}.txt"))).unwrap();
        }
    });
    let reads = Cell::new(0);
    let file = File::open(&image.path).unwrap();
    let len = file.metadata().unwrap().len();
    let (mut container, volume) = open_stream(
        CountReads {
            file,
            reads: &reads,
        },
        len,
    );
    let parent = hadris_apfs::types::filesystem::INODE_ROOT_DIRECTORY;
    let name = "F0749.TXT";
    container
        .filesystem_records(
            &volume,
            parent,
            hadris_apfs::types::filesystem::FS_TYPE_INODE,
        )
        .unwrap();
    reads.set(0);
    let scan = container
        .directory_owned_entry(&volume, parent, name)
        .unwrap()
        .unwrap();
    let scan_reads = reads.replace(0);
    let keyed = container
        .directory_owned_entry_by_key(&volume, parent, name)
        .unwrap()
        .unwrap();
    let keyed_reads = reads.get();
    assert_eq!(keyed, scan);
    assert!(
        keyed_reads * 2 < scan_reads,
        "keyed lookup read {keyed_reads} blocks, scan read {scan_reads}"
    );
}

#[test]
fn mounted_lookup_checks_names_with_equal_native_apfs_hashes() {
    use hadris_apfs::types::filesystem::{
        DirectoryEntryRecord, DirectoryKeyLayout, FS_TYPE_DIRECTORY_RECORD, INODE_ROOT_DIRECTORY,
    };
    use hadris_fs::{MountOptions, Name};

    const FIRST: &str = "7b5875500091e64a.txt";
    const SECOND: &str = "63f49de0685f047f.txt";
    for (label, format) in [("HASHTIE", "APFS"), ("HASHTIEX", "Case-sensitive APFS")] {
        let image = build(label, format, |root, _| {
            fs::write(root.join(FIRST), b"first").unwrap();
            fs::write(root.join(SECOND), b"second").unwrap();
            fs::write(root.join("caf\u{e9}.txt"), b"unicode").unwrap();
        });
        let (mut container, volume) = open(&image);
        let layout = volume.directory_key_layout();
        assert_eq!(layout, DirectoryKeyLayout::Hashed);
        let records = container
            .filesystem_records(&volume, INODE_ROOT_DIRECTORY, FS_TYPE_DIRECTORY_RECORD)
            .unwrap();
        let hashes: Vec<_> = records
            .iter()
            .filter_map(|entry| {
                let record = DirectoryEntryRecord::parse(&entry.key, &entry.value, layout).ok()?;
                [FIRST.as_bytes(), SECOND.as_bytes()]
                    .contains(&record.name)
                    .then(|| u32::from_le_bytes(entry.key[8..12].try_into().unwrap()) >> 10)
            })
            .collect();
        assert_eq!(hashes, [0x0c103e; 2], "{format}");

        let mut keyed = |name: &str| {
            container
                .directory_owned_entry_by_key(&volume, INODE_ROOT_DIRECTORY, name)
                .unwrap()
        };
        let first = keyed(FIRST).unwrap();
        let second = keyed(SECOND).unwrap();
        assert_ne!(first.file_id, second.file_id);
        assert_eq!(first.name, FIRST);
        assert_eq!(second.name, SECOND);
        let folded = FIRST.to_ascii_uppercase();
        assert_eq!(
            keyed(&folded),
            volume.is_case_insensitive().then_some(first)
        );
        assert!(keyed("cafe\u{301}.txt").is_some());
        assert!(keyed("missing.txt").is_none());

        let mut driver =
            hadris_apfs::sync::ApfsFs::mount(container.into_inner(), MountOptions::new()).unwrap();
        let root = driver.root();
        let first = driver.lookup(root, Name::new(FIRST)).unwrap();
        let second = driver.lookup(root, Name::new(SECOND)).unwrap();
        assert_ne!(first, second);
        assert_eq!(driver.stat(first).unwrap().len(), 5);
        assert_eq!(driver.stat(second).unwrap().len(), 6);
        let folded = FIRST.to_ascii_uppercase();
        if volume.is_case_insensitive() {
            assert_eq!(driver.lookup(root, Name::new(&folded)).unwrap(), first);
        } else {
            assert_eq!(
                driver.lookup(root, Name::new(&folded)).unwrap_err().kind(),
                hadris_io::ErrorKind::NotFound
            );
        }
    }
}

#[test]
fn path_components_follow_native_directory_rules() {
    let image = build("PATHS", "APFS", |root, _| {
        fs::write(root.join("file"), b"contents").unwrap();
        fs::create_dir(root.join("dir")).unwrap();
        assert!(fs::metadata(root.join("file/")).is_err());
        assert!(fs::metadata(root.join("file/.")).is_err());
        assert_eq!(fs::read(root.join("dir/../file")).unwrap(), b"contents");
    });
    let (mut container, volume) = open(&image);
    for path in ["/file/", "/file/.", "/file/../file"] {
        assert!(
            container.resolve_path(&volume, path).unwrap().is_none(),
            "{path}"
        );
    }
    for path in ["/./file", "/dir/../file", "/../../file"] {
        assert_eq!(read(&mut container, &volume, path), b"contents");
    }
    assert!(container.resolve_path(&volume, "/dir/").unwrap().is_some());
    for path in ["", "/", "/.", "/dir/..", "/dir/../.", "/../../"] {
        let root = container.resolve_path(&volume, path).unwrap().unwrap();
        assert_eq!(
            root.file_id,
            hadris_apfs::types::filesystem::INODE_ROOT_DIRECTORY
        );
        assert_eq!(root.parent_id, root.file_id);
        assert_eq!(root.file_type(), hadris_apfs::types::filesystem::DT_DIR);
        assert_eq!(root.name, "/");
    }
}

#[cfg(feature = "lzfse")]
#[test]
fn reads_macos_compression_with_an_incompressible_middle_chunk() {
    const CHUNK: usize = 65536;
    let mut contents = vec![b'a'; CHUNK * 3];
    let mut random = 1u32;
    for byte in &mut contents[CHUNK..2 * CHUNK] {
        random ^= random << 13;
        random ^= random >> 17;
        random ^= random << 5;
        *byte = random as u8;
    }
    let image = build("MIXED", "APFS", |root, scratch| {
        let plain = scratch.join("plain.bin");
        fs::write(&plain, &contents).unwrap();
        let status = Command::new("ditto")
            .arg("--hfsCompression")
            .arg(&plain)
            .arg(root.join("mixed.bin"))
            .status()
            .unwrap();
        assert!(status.success());
    });
    let (mut container, volume) = open(&image);
    let entry = container
        .resolve_path(&volume, "/mixed.bin")
        .unwrap()
        .unwrap();
    assert!(
        container
            .inode_record(&volume, entry.file_id)
            .unwrap()
            .unwrap()
            .is_compressed()
    );
    assert_eq!(read(&mut container, &volume, "/mixed.bin"), contents);

    let mut fs =
        hadris_apfs::sync::ApfsFs::mount(container.into_inner(), hadris_fs::MountOptions::new())
            .unwrap();
    let file = fs
        .lookup(fs.root(), hadris_fs::Name::new("mixed.bin"))
        .unwrap();
    let mut fork = vec![0; contents.len()];
    let len = fs
        .read_xattr(file, "com.apple.ResourceFork", 0, &mut fork)
        .unwrap();
    assert!(
        fork[..len]
            .windows(CHUNK)
            .any(|chunk| chunk == &contents[CHUNK..2 * CHUNK]),
        "the resource fork should store the incompressible chunk verbatim"
    );
}
