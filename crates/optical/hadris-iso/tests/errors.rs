//! The writer refuses options that do not fit the tree before writing, and
//! the reader refuses malformed images without panicking.

mod common;

use common::{IsoExtras, Paths};
use common::{image, sample};
use hadris_fs::MountOptions;
use hadris_fs::sync::FileSystem;
use hadris_fs::{Content, Node, Tree, WarningKind};
use hadris_fs::{ErrorKind, NodeId};
use hadris_iso::sync::IsoFs;
use hadris_iso::{
    AppendedPartition, BootEntry, BootInfo, Detail, ElTorito, Emulation, Hybrid, IsoId, IsoOptions,
    NameCase, Namespace, Relocation,
};
use hadris_storage::MemDevice;

fn refused(tree: &Tree, options: &IsoOptions) -> (ErrorKind, Option<Detail>) {
    let err = hadris_iso::plan(tree, options).unwrap_err();
    let mut dev = MemDevice::new(vec![0u8; 1 << 20], common::SECTOR);
    let write = hadris_iso::sync::write(&mut dev, tree, options).unwrap_err();
    assert_eq!(
        (
            write.kind(),
            write.detail().and_then(hadris_iso::Detail::from_code)
        ),
        (
            err.kind(),
            err.detail().and_then(hadris_iso::Detail::from_code)
        )
    );
    assert!(
        dev.get_ref().iter().all(|&b| b == 0),
        "a refused write writes nothing"
    );
    (
        err.kind(),
        err.detail().and_then(hadris_iso::Detail::from_code),
    )
}

#[test]
fn bad_options_are_refused_before_writing() {
    let tree = sample(false, false);
    let missing = IsoOptions::default()
        .with_el_torito(ElTorito::new().with_entry(BootEntry::bios("nope.img")));
    assert_eq!(
        refused(&tree, &missing),
        (ErrorKind::InvalidInput, Some(Detail::BootImage))
    );
    let small = {
        let mut tree = sample(false, false);
        tree.insert("tiny.img", Node::file(Content::bytes([1u8; 16])))
            .unwrap();
        tree
    };
    let info = IsoOptions::default().with_el_torito(
        ElTorito::new().with_entry(BootEntry::bios("tiny.img").with_boot_info(BootInfo::Grub2)),
    );
    assert_eq!(
        refused(&small, &info),
        (ErrorKind::InvalidInput, Some(Detail::BootInfoTable))
    );
    let clash = IsoOptions::default().with_el_torito(
        ElTorito::new()
            .with_entry(BootEntry::bios("boot/boot.img"))
            .with_catalog_path("readme.txt"),
    );
    assert_eq!(
        refused(&tree, &clash),
        (ErrorKind::InvalidInput, Some(Detail::CatalogPath))
    );
    let long = IsoOptions::default().with_id(IsoId::Volume, &"X".repeat(33));
    assert_eq!(
        refused(&tree, &long),
        (ErrorKind::InvalidInput, Some(Detail::Identifier))
    );
    let empty = IsoOptions::default()
        .with_hybrid(Hybrid::gpt().with_appended(AppendedPartition::esp(Content::empty())));
    assert_eq!(
        refused(&tree, &empty),
        (ErrorKind::InvalidInput, Some(Detail::HybridBoot))
    );
    let esp = || AppendedPartition::esp(Content::bytes(vec![0xEF; 4096]));
    let mbr = IsoOptions::default().with_hybrid(Hybrid::mbr().with_appended(esp()));
    assert_eq!(
        refused(&tree, &mbr),
        (ErrorKind::InvalidInput, Some(Detail::HybridBoot))
    );
    let unknown = IsoOptions::default()
        .with_el_torito(ElTorito::new().with_entry(BootEntry::uefi_appended(1)))
        .with_hybrid(Hybrid::gpt().with_appended(esp()));
    assert_eq!(
        refused(&tree, &unknown),
        (ErrorKind::InvalidInput, Some(Detail::BootImage))
    );
    let catalog = IsoOptions::default().with_el_torito(ElTorito::new());
    assert_eq!(
        refused(&tree, &catalog),
        (ErrorKind::InvalidInput, Some(Detail::BootImage))
    );

    let deep = sample(true, true);
    let reject = IsoOptions::default()
        .with_rock_ridge()
        .with_relocation(Relocation::Refuse);
    assert_eq!(
        refused(&deep, &reject),
        (ErrorKind::InvalidInput, Some(Detail::Relocation))
    );
    let mut taken = sample(true, true);
    taken
        .insert("rr_moved", Node::file(Content::empty()))
        .unwrap();
    let relocate = IsoOptions::default().with_rock_ridge();
    assert_eq!(
        refused(&taken, &relocate),
        (ErrorKind::InvalidInput, Some(Detail::Relocation))
    );
    let named = IsoOptions::default()
        .with_rock_ridge()
        .with_relocation(Relocation::DotRrMoved);
    let mut iso = image(&taken, &named);
    let mut view =
        IsoFs::mount_namespace(&mut iso, MountOptions::new(), Namespace::RockRidge).unwrap();
    assert_eq!(
        view.read_to_vec("/a/b/c/d/e/f/g/h/i/deep.txt").unwrap(),
        b"deep"
    );
}

#[test]
fn boot_options_are_checked_against_the_images() {
    let tree = sample(false, false);
    let el_torito =
        || ElTorito::new().with_entry(BootEntry::bios("boot/boot.img").with_load_size(4));
    let bootstrap = IsoOptions::default()
        .with_el_torito(el_torito())
        .with_hybrid(Hybrid::mbr().with_bootstrap(&[0x90u8; 447]));
    assert_eq!(
        refused(&tree, &bootstrap),
        (ErrorKind::LimitExceeded, Some(Detail::HybridBoot))
    );
    let fits = IsoOptions::default()
        .with_el_torito(el_torito())
        .with_hybrid(Hybrid::mbr().with_bootstrap(&[0x90u8; 446]));
    let mut iso = image(&tree, &fits);
    let mut mbr = [0u8; 512];
    IsoFs::mount(&mut iso, MountOptions::new())
        .unwrap()
        .read_raw(0, &mut mbr)
        .unwrap();
    assert!(mbr[..432].iter().all(|&byte| byte == 0x90));
    assert!(mbr[440..446].iter().all(|&byte| byte == 0x90));
    let boot = hadris_iso::plan(&tree, &fits)
        .unwrap()
        .extents("boot/boot.img")
        .unwrap()[0]
        .offset()
        / 512;
    assert_eq!(
        u64::from_le_bytes(mbr[432..440].try_into().unwrap()),
        boot,
        "isohybrid boot code finds the El Torito image here, as xorriso -isohybrid-mbr writes it"
    );
    let gpt = IsoOptions::default()
        .with_el_torito(el_torito())
        .with_hybrid(Hybrid::gpt().with_bootstrap(&[0x90u8; 432]));
    assert_eq!(
        refused(&tree, &gpt),
        (ErrorKind::InvalidInput, Some(Detail::HybridBoot))
    );

    let zero = IsoOptions::default().with_el_torito(
        ElTorito::new().with_entry(BootEntry::bios("boot/boot.img").with_load_size(0)),
    );
    assert_eq!(
        refused(&tree, &zero),
        (ErrorKind::InvalidInput, Some(Detail::BootImage))
    );
    let floppy = IsoOptions::default().with_el_torito(
        ElTorito::new()
            .with_entry(BootEntry::bios("boot/boot.img").with_emulation(Emulation::Floppy144)),
    );
    assert_eq!(
        refused(&tree, &floppy),
        (ErrorKind::InvalidInput, Some(Detail::BootImage))
    );
    for entry in [
        BootEntry::bios("docs/empty.txt"),
        BootEntry::bios("docs/empty.txt").with_load_size(4),
        BootEntry::uefi("docs/empty.txt"),
    ] {
        let empty = IsoOptions::default().with_el_torito(ElTorito::new().with_entry(entry));
        assert_eq!(
            refused(&tree, &empty),
            (ErrorKind::InvalidInput, Some(Detail::BootImage))
        );
    }
    let mut disk = sample(false, false);
    disk.insert(
        "floppy.img",
        Node::file(Content::bytes(vec![0u8; 1_474_560])),
    )
    .unwrap();
    let floppy = IsoOptions::default().with_el_torito(
        ElTorito::new()
            .with_entry(BootEntry::bios("floppy.img").with_emulation(Emulation::Floppy144)),
    );
    assert!(hadris_iso::plan(&disk, &floppy).is_ok());

    let past = IsoOptions::default().with_el_torito(
        ElTorito::new().with_entry(BootEntry::bios("boot/boot.img").with_load_size(9)),
    );
    let report = hadris_iso::plan(&tree, &past).unwrap();
    assert!(
        report
            .warnings()
            .iter()
            .any(|w| w.path() == Some(&b"boot/boot.img"[..]) && w.kind() == WarningKind::Boot),
        "{:?}",
        report.warnings()
    );
    let exact = IsoOptions::default().with_el_torito(el_torito());
    assert!(
        hadris_iso::plan(&tree, &exact)
            .unwrap()
            .warnings()
            .iter()
            .all(|w| w.path() != Some(&b"boot/boot.img"[..]))
    );

    let two_efi = IsoOptions::default()
        .with_el_torito(
            el_torito()
                .with_entry(BootEntry::uefi("boot/efi.img"))
                .with_entry(BootEntry::uefi("boot/boot.img")),
        )
        .with_hybrid(Hybrid::gpt());
    let report = hadris_iso::plan(&tree, &two_efi).unwrap();
    assert!(
        report
            .warnings()
            .iter()
            .any(|w| w.path() == Some(&b"boot/efi.img"[..]) && w.kind() == WarningKind::Boot),
        "{:?}",
        report.warnings()
    );
    let named = IsoOptions::default()
        .with_el_torito(
            el_torito()
                .with_entry(BootEntry::uefi("boot/efi.img"))
                .with_entry(BootEntry::uefi("boot/boot.img")),
        )
        .with_hybrid(
            Hybrid::gpt().with_appended(AppendedPartition::esp(Content::bytes(vec![0xEF; 4096]))),
        );
    assert!(
        hadris_iso::plan(&tree, &named)
            .unwrap()
            .warnings()
            .iter()
            .all(|w| w.kind() != WarningKind::Boot)
    );
}

#[test]
fn grub2_bootstrap_patch_is_independent_of_boot_info() {
    let tree = sample(false, false);
    let hybrid = || Hybrid::mbr().with_grub2_bootstrap(&[0x90u8; 446]);
    let opts = IsoOptions::new()
        .with_hybrid(hybrid())
        .with_el_torito(ElTorito::new().with_entry(BootEntry::bios("boot/boot.img")));
    let bytes = image(&tree, &opts).into_inner();
    let offset = hadris_iso::plan(&tree, &opts)
        .unwrap()
        .extents("boot/boot.img")
        .unwrap()[0]
        .offset();
    assert_eq!(
        u64::from_le_bytes(bytes[432..440].try_into().unwrap()),
        offset / 512 + 4
    );
    assert!(bytes[..432].iter().all(|&byte| byte == 0x90));
    assert!(bytes[440..446].iter().all(|&byte| byte == 0x90));
    assert_eq!(
        &bytes[offset as usize + 2548..offset as usize + 2556],
        &[0x90; 8]
    );

    for invalid_opts in [
        IsoOptions::new().with_hybrid(hybrid()),
        IsoOptions::new()
            .with_hybrid(hybrid())
            .with_el_torito(ElTorito::new().with_entry(BootEntry::uefi("boot/efi.img"))),
    ] {
        assert_eq!(
            refused(&tree, &invalid_opts),
            (ErrorKind::InvalidInput, Some(Detail::HybridBoot))
        );
    }
}

#[test]
fn output_blocks_must_divide_2048() {
    let tree = sample(false, false);
    let dev = MemDevice::new(
        vec![0u8; 1 << 20],
        hadris_storage::BlockSize::new(4096).unwrap(),
    );
    let err = hadris_iso::sync::write(dev, &tree, &IsoOptions::default()).unwrap_err();
    assert_eq!(
        (
            err.kind(),
            err.detail().and_then(hadris_iso::Detail::from_code)
        ),
        (ErrorKind::Unsupported, Some(Detail::OutputBlockSize))
    );
}

#[test]
fn malformed_images_are_refused() {
    let tree = sample(false, false);
    let good = image(&tree, &IsoOptions::default()).into_inner();

    let mut bad = good.clone();
    bad[16 * 2048 + 1] = b'X';
    let err = IsoFs::mount(MemDevice::new(bad, common::SECTOR), MountOptions::new()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::NotRecognized);
    assert_eq!(Detail::of(err.error()), Some(Detail::DescriptorHeader));

    let mut bad = good.clone();
    bad[17 * 2048 + 1] = b'X';
    let err = IsoFs::mount(MemDevice::new(bad, common::SECTOR), MountOptions::new()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Corrupt);
    assert_eq!(Detail::of(err.error()), Some(Detail::DescriptorHeader));

    let mut bad = good.clone();
    bad[16 * 2048 + 128] = 0x05;
    assert_eq!(
        IsoFs::mount(MemDevice::new(bad, common::SECTOR), MountOptions::new())
            .unwrap_err()
            .kind(),
        ErrorKind::Corrupt
    );

    let mut iso = MemDevice::new(good.clone(), common::SECTOR);
    let mut view =
        IsoFs::mount_namespace(&mut iso, MountOptions::new(), Namespace::Primary).unwrap();
    let err = view.stat(NodeId::new(17 * 2048 + 3).unwrap()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidHandle);
    let err = view.stat(NodeId::new(1 << 40).unwrap()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidHandle);
    let readme = view.resolve_path("/README.TXT").unwrap();
    let record = view.record(readme);
    assert_eq!(record.name(), b"README.TXT;1");

    let offset = readme.get() as usize;
    let mut bad = good.clone();
    bad[offset + 2] ^= 0x40;
    let mut iso = MemDevice::new(bad, common::SECTOR);
    let mut view =
        IsoFs::mount_namespace(&mut iso, MountOptions::new(), Namespace::Primary).unwrap();
    assert_eq!(
        view.read_to_vec("/README.TXT").unwrap_err().kind(),
        ErrorKind::Corrupt
    );

    let terminator = (16..32)
        .map(|sector| sector * 2048)
        .find(|&offset| good[offset] == 255)
        .unwrap();
    let mut bad = good.clone();
    bad[terminator + 100] = 1;
    assert_eq!(
        IsoFs::mount(MemDevice::new(bad, common::SECTOR), MountOptions::new())
            .unwrap_err()
            .kind(),
        ErrorKind::Corrupt
    );

    let mut truncated = good;
    truncated.truncate(18 * 2048);
    assert!(
        IsoFs::mount(
            MemDevice::new(truncated, common::SECTOR),
            MountOptions::new()
        )
        .is_err()
    );
}

/// A directory record whose extent points at something that is not a
/// directory yields a listed id that reads as corrupt, not as an invalid
/// handle (inspect-2).
#[test]
fn damaged_records_behind_listed_ids_are_corrupt() {
    let tree = sample(false, false);
    let good = image(&tree, &IsoOptions::default()).into_inner();
    let mut iso = MemDevice::new(good.clone(), common::SECTOR);
    let mut view =
        IsoFs::mount_namespace(&mut iso, MountOptions::new(), Namespace::Primary).unwrap();
    let docs = view.resolve_path("/DOCS").unwrap();
    let big = view.resolve_path("/DOCS/BIG.BIN").unwrap();
    let data = view.record(big).header().extent.get();
    let root = view.root().get() as usize;
    let record = (root..root + 2048)
        .step_by(2)
        .find(|&at| {
            let len = good[at + 2..at + 6].try_into().unwrap();
            u64::from(u32::from_le_bytes(len)) * 2048 == docs.get() && good[at + 32] == 4
        })
        .unwrap();
    let point = |bytes: &mut Vec<u8>, block: u32| {
        bytes[record + 2..record + 6].copy_from_slice(&block.to_le_bytes());
        bytes[record + 6..record + 10].copy_from_slice(&block.to_be_bytes());
    };

    let mut bad = good.clone();
    point(&mut bad, data + 1);
    let mut iso = MemDevice::new(bad, common::SECTOR);
    let mut view =
        IsoFs::mount_namespace(&mut iso, MountOptions::new(), Namespace::Primary).unwrap();
    let listed = view
        .lookup(view.root(), hadris_fs::Name::new(b"DOCS"))
        .unwrap();
    assert_eq!(listed.get(), u64::from(data + 1) * 2048);
    assert_eq!(view.stat(listed).unwrap_err().kind(), ErrorKind::Corrupt);

    let mut bad = good;
    point(&mut bad, u32::MAX);
    let mut iso = MemDevice::new(bad, common::SECTOR);
    let mut view =
        IsoFs::mount_namespace(&mut iso, MountOptions::new(), Namespace::Primary).unwrap();
    let err = view
        .lookup(view.root(), hadris_fs::Name::new(b"DOCS"))
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Corrupt);
}

#[test]
fn missing_namespaces_are_reported() {
    let tree = sample(false, false);
    let mut iso = image(&tree, &IsoOptions::default());
    let err = IsoFs::mount_namespace(&mut iso, MountOptions::new(), Namespace::Joliet).unwrap_err();
    let err = err.error();
    assert_eq!(
        (
            err.kind(),
            err.detail().and_then(hadris_iso::Detail::from_code)
        ),
        (ErrorKind::NotFound, Some(Detail::NoNamespace))
    );
    assert!(
        IsoFs::mount(&mut iso, MountOptions::new())
            .unwrap()
            .catalog()
            .unwrap()
            .is_none()
    );
    let err = IsoFs::mount_namespace(iso, MountOptions::new(), Namespace::RockRidge).unwrap_err();
    assert_eq!(err.error().kind(), ErrorKind::NotFound);
}

#[test]
fn directories_past_the_end_of_a_truncated_image_are_corrupt() {
    let tree = sample(false, false);
    let good = image(&tree, &IsoOptions::default()).into_inner();
    let mut iso = MemDevice::new(good.clone(), common::SECTOR);
    let docs = IsoFs::mount_namespace(&mut iso, MountOptions::new(), Namespace::Primary)
        .unwrap()
        .resolve_path("/DOCS")
        .unwrap();

    let mut truncated = good;
    truncated.truncate(docs.get() as usize);
    let mut iso = MemDevice::new(truncated, common::SECTOR);
    let mut view =
        IsoFs::mount_namespace(&mut iso, MountOptions::new(), Namespace::Primary).unwrap();
    let root = view.root();
    let listed = view.lookup(root, hadris_fs::Name::new(b"DOCS")).unwrap();
    assert_eq!(listed, docs);
    assert_eq!(view.stat(listed).unwrap_err().kind(), ErrorKind::Corrupt);
    assert_eq!(
        view.stat(NodeId::new(1 << 40).unwrap()).unwrap_err().kind(),
        ErrorKind::InvalidHandle
    );
}

/// A directory record that points back at an ancestor's extent makes the
/// tree walks fail as corrupt instead of descending forever.
#[test]
fn directory_cycles_are_corrupt() {
    let mut tree = Tree::new();
    tree.insert("a/b/f.txt", Node::file(Content::bytes("f")))
        .unwrap();
    let good = image(&tree, &IsoOptions::default()).into_inner();
    let mut iso = MemDevice::new(good.clone(), common::SECTOR);
    let mut view =
        IsoFs::mount_namespace(&mut iso, MountOptions::new(), Namespace::Primary).unwrap();
    let root = view.root().get() as u32 / 2048;
    let a = view.resolve_path("/A").unwrap().get() as usize;
    let record = (a..a + 2048)
        .find(|&at| good[at] >= 34 && good[at + 32] == 1 && good[at + 33] == b'B')
        .unwrap();
    for target in [a as u32 / 2048, root] {
        let mut bad = good.clone();
        bad[record + 2..record + 6].copy_from_slice(&target.to_le_bytes());
        bad[record + 6..record + 10].copy_from_slice(&target.to_be_bytes());
        let iso = MemDevice::new(bad, common::SECTOR);
        let vol = hadris_fs::sync::Volume::new(
            IsoFs::mount_namespace(iso, MountOptions::new(), Namespace::Primary).unwrap(),
        );
        let err = hadris_fs::sync::read_tree(&vol, "/").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Corrupt);
    }
}

/// libarchive takes the first root directory named `rr_moved` or
/// `.rr_moved` for the relocation directory, so a tree directory with the
/// other name that sorts ahead of the real one is refused.
#[test]
fn relocation_names_libarchive_would_mistake_are_refused() {
    let tree = |user: &str| {
        let mut tree = sample(true, false);
        tree.insert(
            format!("{user}/user.txt"),
            Node::file(Content::bytes("user")),
        )
        .unwrap();
        tree
    };
    let options = |case: NameCase, container: Relocation| {
        IsoOptions::default()
            .with_name_case(case)
            .with_rock_ridge()
            .with_relocation(container)
    };
    for (case, container, user) in [
        (NameCase::Preserve, Relocation::RrMoved, ".rr_moved"),
        (NameCase::Upper, Relocation::DotRrMoved, "rr_moved"),
    ] {
        assert_eq!(
            refused(&tree(user), &options(case, container)),
            (ErrorKind::InvalidInput, Some(Detail::Relocation)),
            "{case:?} {container:?} {user}"
        );
        let shallow = {
            let mut tree = sample(false, false);
            tree.insert(
                format!("{user}/user.txt"),
                Node::file(Content::bytes("user")),
            )
            .unwrap();
            tree
        };
        image(&shallow, &options(case, container));
    }
    for (case, container, user) in [
        (NameCase::Upper, Relocation::RrMoved, ".rr_moved"),
        (NameCase::Preserve, Relocation::DotRrMoved, "rr_moved"),
    ] {
        let mut iso = image(&tree(user), &options(case, container));
        let mut view =
            IsoFs::mount_namespace(&mut iso, MountOptions::new(), Namespace::RockRidge).unwrap();
        assert_eq!(
            view.read_to_vec("/a/b/c/d/e/f/g/h/i/deep.txt").unwrap(),
            b"deep"
        );
    }
}

#[test]
fn a_device_too_small_for_the_image_is_refused_before_writing() {
    let tree = sample(false, false);
    let size = hadris_iso::plan(&tree, &IsoOptions::default())
        .unwrap()
        .size();
    let mut dev = MemDevice::new(vec![0u8; size as usize - 2048], common::SECTOR);
    let err = hadris_iso::sync::write(&mut dev, &tree, &IsoOptions::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::NoSpace);
    assert!(dev.get_ref().iter().all(|&b| b == 0));
}

#[test]
fn a_malformed_root_rock_ridge_area_leaves_the_other_trees_mountable() {
    let tree = sample(false, false);
    let options = IsoOptions::default().with_rock_ridge().with_joliet();
    let mut bytes = image(&tree, &options).into_inner();
    let pvd = 16 * 2048;
    let root = u32::from_le_bytes(bytes[pvd + 158..pvd + 162].try_into().unwrap()) as usize;
    let dot = root * 2048;
    assert_eq!(&bytes[dot + 34..dot + 40], b"SP\x07\x01\xbe\xef");
    bytes[dot + 41 + 2] = 0xFF;
    let dev = || MemDevice::new(bytes.clone(), common::SECTOR);

    let mut iso = IsoFs::mount(dev(), MountOptions::new()).unwrap();
    assert_eq!(iso.namespace(), Namespace::Joliet);
    assert_eq!(
        iso.mount_warning(),
        Some(hadris_iso::MountWarning::MalformedRockRidge)
    );
    assert_eq!(iso.read_to_vec("/readme.txt").unwrap(), b"hello world\n");
    let mut primary =
        IsoFs::mount_namespace(dev(), MountOptions::new(), Namespace::Primary).unwrap();
    assert_eq!(primary.mount_warning(), None);
    assert_eq!(
        primary.read_to_vec("/README.TXT").unwrap(),
        b"hello world\n"
    );
    let Err(err) = IsoFs::mount_namespace(dev(), MountOptions::new(), Namespace::RockRidge) else {
        panic!("a malformed Rock Ridge tree mounted");
    };
    assert_eq!(err.kind(), ErrorKind::Corrupt);
}

#[test]
fn an_image_without_rock_ridge_mounts_without_a_warning() {
    let dev = image(&sample(false, false), &IsoOptions::default());
    let iso = IsoFs::mount(dev, MountOptions::new()).unwrap();
    assert_eq!(iso.mount_warning(), None);
}

#[test]
fn directories_are_limited_only_by_the_parents_the_path_table_can_name() {
    let mut tree = Tree::new();
    for index in 0..66_000 {
        tree.insert(format!("d{index:05}").as_str(), Node::dir())
            .unwrap();
    }
    let options = IsoOptions::default();
    let mut fs = IsoFs::mount(image(&tree, &options), MountOptions::new()).unwrap();
    let last = fs.resolve_path("/D65999").unwrap();
    assert_eq!(fs.parent(last).unwrap(), fs.root());

    tree.insert("d65999/child", Node::dir()).unwrap();
    assert_eq!(
        refused(&tree, &options),
        (ErrorKind::InvalidInput, Some(Detail::DirectoryCount))
    );
}

#[test]
fn joliet_warnings_tell_repeated_names_from_case() {
    let long = "x".repeat(80);
    let mut tree = Tree::new();
    for name in [
        format!("{long}1"),
        format!("{long}2"),
        "a".into(),
        "A".into(),
    ] {
        tree.insert(&name, Node::file(Content::empty())).unwrap();
    }
    let report = hadris_iso::plan(&tree, &IsoOptions::default().with_joliet()).unwrap();
    let found = |text: &str| -> Vec<String> {
        report
            .warnings()
            .iter()
            .filter(|warning| warning.to_string().contains(text))
            .map(|warning| String::from_utf8(warning.path().unwrap().to_vec()).unwrap())
            .collect()
    };
    assert_eq!(found("repeats a sibling"), [format!("{long}2")]);
    assert_eq!(found("only in case").len(), 1);
}
