use anyhow::Result;
use hadris_fs::sync::FileSystem;
use hadris_fs::{FileType, NodeId};
use hadris_iso::Namespace;
use hadris_iso_raw::{PathTableHeader, VolumeDescriptor};

use super::super::args::VerifyArgs;

use super::{View, list_dir, view};
use crate::common::Negative;
use crate::vfs::{WalkEvent, lossy_entries, walk_listed};

struct Issues {
    errors: Vec<String>,
    warnings: Vec<String>,
}

/// What the descriptor scan found.
struct Descriptors {
    found_terminator: bool,
    boot_catalog: bool,
    path_table: Option<(u32, u32)>,
}

fn check_volume_descriptors(iso: &mut View<'_>, verbose: bool, issues: &mut Issues) -> Descriptors {
    let mut found = Descriptors {
        found_terminator: false,
        boot_catalog: false,
        path_table: None,
    };
    let mut index = 0;
    loop {
        let descriptor = match iso.descriptor(index) {
            Ok(Some(descriptor)) => descriptor,
            Ok(None) => break,
            Err(error) => {
                issues
                    .errors
                    .push(format!("Error reading volume descriptor {index}: {error}"));
                break;
            }
        };
        index += 1;
        match descriptor {
            VolumeDescriptor::Primary(pvd) => {
                found.path_table = Some((pvd.type_l_path_table.get(), pvd.path_table_size.get()));
                if verbose {
                    println!("  Found Primary Volume Descriptor");
                }
            }
            VolumeDescriptor::Terminator(_) => {
                found.found_terminator = true;
                if verbose {
                    println!("  Found Volume Descriptor Set Terminator");
                }
            }
            VolumeDescriptor::BootRecord(boot) => {
                found.boot_catalog |= boot.is_el_torito();
                if verbose {
                    println!(
                        "  Found Boot Record (catalog sector: {})",
                        boot.catalog_ptr.get()
                    );
                }
            }
            VolumeDescriptor::Supplementary(_) => {
                if verbose {
                    println!("  Found Supplementary Volume Descriptor");
                }
            }
            other => {
                if verbose {
                    println!(
                        "  Found Unknown Volume Descriptor (type {:?})",
                        other.header().kind()
                    );
                }
            }
        }
    }

    if !found.found_terminator {
        issues
            .errors
            .push("Missing Volume Descriptor Set Terminator".into());
    }
    found
}

/// Compares the declared volume size with the bytes available: the file,
/// or the partition or offset window when `windowed`, which may be larger
/// than the volume it holds.
fn check_volume_size(
    declared_size: u64,
    file_size: u64,
    windowed: bool,
    verbose: bool,
    issues: &mut Issues,
) {
    let source = if windowed { "volume window" } else { "file" };

    if verbose {
        println!("  Volume size: {declared_size} bytes (declared), {file_size} bytes ({source})");
    }

    if declared_size > file_size {
        issues.errors.push(format!(
            "Volume declares {declared_size} bytes but {source} is only {file_size} bytes (truncated image)"
        ));
    } else if !windowed && file_size > declared_size + 32 * 1024 {
        issues.warnings.push(format!(
            "File size ({}) exceeds declared volume size ({}) by {} bytes (common with hybrid boot images)",
            file_size,
            declared_size,
            file_size - declared_size
        ));
    }
}

fn check_boot_catalog(iso: &mut View<'_>, verbose: bool, issues: &mut Issues) {
    let errors_before = issues.errors.len();
    let mut buf = [0u8; 32 * 1024];
    let catalog = match iso.boot_catalog(&mut buf) {
        Ok(Some(catalog)) => catalog,
        Ok(None) => return,
        Err(error) => {
            issues
                .errors
                .push(format!("Failed to read boot catalog: {error}"));
            return;
        }
    };

    let validation: hadris_iso_raw::BootValidationEntry =
        bytemuck::pod_read_unaligned(&catalog.as_bytes()[..32]);
    if validation.header_id != 0x01 {
        issues.errors.push(format!(
            "Boot catalog validation entry has header_id {:#x} (expected 0x01)",
            validation.header_id
        ));
    }
    if validation.key != [0x55, 0xAA] {
        issues.errors.push(format!(
            "Boot catalog validation entry has key {:?} (expected [0x55, 0xAA])",
            validation.key
        ));
    }
    let stored = validation.checksum.get();
    let calculated = validation.expected_checksum();
    if stored != calculated {
        issues.errors.push(format!(
            "Boot catalog checksum mismatch: stored {stored:#06x}, calculated {calculated:#06x}"
        ));
    }

    let volume_blocks = iso.info().volume_space_size();
    for entry in catalog.entries() {
        if entry.is_bootable() && entry.load_block() >= volume_blocks {
            issues.errors.push(format!(
                "Boot entry image at block {} is outside the volume ({volume_blocks} blocks)",
                entry.load_block()
            ));
        }
    }

    if verbose && issues.errors.len() == errors_before {
        println!(
            "  Boot catalog validation passed ({} entries)",
            catalog.entries().count()
        );
    }
}

const MAX_PATH_TABLE_SIZE: u64 = 32 * 1024 * 1024;

fn check_path_table(
    iso: &mut View<'_>,
    (block, size): (u32, u32),
    volume_size: u64,
    file_size: u64,
    verbose: bool,
    issues: &mut Issues,
) {
    let Some(offset) = u64::from(block).checked_mul(u64::from(iso.info().block_size())) else {
        issues.errors.push(format!(
            "Path table location (LBA {block}) overflows byte offset"
        ));
        return;
    };
    let size_u64 = u64::from(size);
    let Some(end) = offset.checked_add(size_u64) else {
        issues.errors.push(format!(
            "Path table ({size} bytes at offset {offset}) overflows byte offset"
        ));
        return;
    };
    if end > file_size {
        issues.errors.push(format!(
            "Path table ({size} bytes at offset {offset}) exceeds image size ({file_size} bytes)"
        ));
        return;
    }
    if end > volume_size {
        issues.errors.push(format!(
            "Path table ({size} bytes at offset {offset}) exceeds declared volume size ({volume_size} bytes)"
        ));
        return;
    }
    if size_u64 > MAX_PATH_TABLE_SIZE {
        issues.errors.push(format!(
            "Path table size ({size} bytes) exceeds maximum supported size ({MAX_PATH_TABLE_SIZE} bytes)"
        ));
        return;
    }
    let Ok(len) = usize::try_from(size_u64) else {
        issues.errors.push(format!(
            "Path table size ({size} bytes) does not fit in addressable memory"
        ));
        return;
    };
    let mut table = Vec::new();
    if table.try_reserve_exact(len).is_err() {
        issues.errors.push(format!(
            "Failed to allocate {len} bytes for path table verification"
        ));
        return;
    }
    table.resize(len, 0);
    if let Err(error) = iso.read_raw(offset, &mut table) {
        issues
            .errors
            .push(format!("Failed to read path table: {error}"));
        return;
    }

    let header_len = size_of::<PathTableHeader>();
    let mut records = Vec::new();
    let mut pos = 0;
    while pos + header_len <= table.len() {
        let header: PathTableHeader = bytemuck::pod_read_unaligned(&table[pos..pos + header_len]);
        if header.len == 0 {
            break;
        }
        records.push((header.extent_le(), usize::from(header.parent_le())));
        pos += header.record_len();
    }
    if pos > table.len() {
        issues
            .errors
            .push("Path table record runs past the table's end".into());
    }

    let total = records.len();
    if verbose {
        println!("  Path table entries: {total}");
    }
    if total == 0 {
        issues
            .errors
            .push("Path table is empty (no root entry)".into());
        return;
    }
    if records[0].1 != 1 {
        issues.errors.push(format!(
            "Root path table entry has parent_index {} (expected 1)",
            records[0].1
        ));
    }

    let volume_blocks = iso.info().volume_space_size();
    for (i, &(extent, parent)) in records.iter().enumerate() {
        let idx = i + 1;
        if parent < 1 || parent > total {
            issues.errors.push(format!(
                "Path table entry {idx} has invalid parent_index {parent} (valid range: 1..{total})"
            ));
        } else if parent > idx {
            issues.warnings.push(format!(
                "Path table entry {idx} names parent {parent}, which comes after it"
            ));
        }
        if extent >= volume_blocks {
            issues.errors.push(format!(
                "Path table entry {idx} (LBA {extent}) is outside the volume ({volume_blocks} blocks)"
            ));
        }
    }
}

/// Every entry below the root with its path, depth first.
fn walk(view: &mut View<'_>, issues: &mut Issues) -> Result<Vec<(String, NodeId, FileType)>> {
    let mut out = Vec::new();
    let root = view.root();
    walk_listed(
        view,
        root,
        |view, dir, _| lossy_entries(view, dir),
        |_, path, event| {
            match event {
                WalkEvent::Entry { entry, .. } => {
                    out.push((path.to_owned(), entry.node, entry.meta.file_type()))
                }
                WalkEvent::ListError(error) => issues
                    .errors
                    .push(format!("Error reading directory {path}: {error}")),
                WalkEvent::AncestorError(error) => issues.errors.push(error.to_string()),
            }
            Ok(())
        },
    )?;
    Ok(out)
}

fn check_root_directory(view: &mut View<'_>, verbose: bool, issues: &mut Issues) {
    match list_dir(view, "/") {
        Ok(entries) => {
            if verbose {
                let dirs = entries
                    .iter()
                    .filter(|entry| entry.meta.file_type().is_dir())
                    .count();
                println!("  Files in root: {}", entries.len() - dirs);
                println!("  Directories in root: {dirs}");
            }
        }
        Err(error) => issues
            .errors
            .push(format!("Error reading root directory: {error:#}")),
    }
}

fn check_extent_bounds(
    view: &mut View<'_>,
    entries: &[(String, NodeId, FileType)],
    volume_size: u64,
    file_size: u64,
    verbose: bool,
    issues: &mut Issues,
) {
    if verbose {
        println!("  Checking extent bounds...");
    }
    for (path, node, _) in entries {
        let mut extents = [hadris_fs::Extent::new(0, 0); 64];
        let n = match view.extents(*node, 0, &mut extents) {
            Ok(n) => n,
            Err(error) => {
                issues
                    .errors
                    .push(format!("Failed to read the extents of '{path}': {error}"));
                continue;
            }
        };
        for extent in extents[..n].iter().filter(|extent| !extent.is_empty()) {
            let end = extent.end();
            if end > volume_size {
                issues.errors.push(format!(
                    "Entry '{path}' extent end ({end}) exceeds volume size ({volume_size})"
                ));
            }
            if end > file_size {
                issues.errors.push(format!(
                    "Entry '{path}' extent end ({end}) exceeds file size ({file_size})"
                ));
            }
        }
    }
}

/// Reports entries whose Rock Ridge fields cannot be read and, when
/// `strict`, fields that contradict the image.
fn check_rrip_fields(
    view: &mut View<'_>,
    entries: &[(String, NodeId, FileType)],
    volume_blocks: u32,
    strict: bool,
    verbose: bool,
    issues: &mut Issues,
) {
    if verbose {
        println!("  Checking RRIP field correctness...");
    }
    for (path, node, kind) in entries {
        let info = match view.rock_ridge(*node) {
            Ok(Some(info)) => info,
            Ok(None) => continue,
            Err(error) => {
                issues.errors.push(format!(
                    "Failed to read Rock Ridge entries of '{path}': {error}"
                ));
                continue;
            }
        };
        if !strict {
            continue;
        }
        let is_dir = match record(view, *node) {
            Some(record) => record.header().is_directory(),
            None => kind.is_dir(),
        };
        if let Some(mode) = info.mode() {
            let file_type = mode & 0o170000;
            if is_dir && file_type != 0o040000 && file_type != 0 {
                issues.warnings.push(format!(
                    "PX mode type {file_type:#o} doesn't match directory flag for '{path}'"
                ));
            } else if !is_dir && file_type == 0o040000 {
                issues.warnings.push(format!(
                    "PX mode indicates directory but entry '{path}' is not flagged as directory"
                ));
            }
        }
        for (field, link) in [("CL", info.child_link()), ("PL", info.parent_link())] {
            if let Some(block) = link.filter(|&block| block >= volume_blocks) {
                issues.errors.push(format!(
                    "{field} location {block} of '{path}' exceeds volume size ({volume_blocks} sectors)"
                ));
            }
        }
    }
}

/// Verify ISO image integrity
pub fn verify(args: VerifyArgs) -> Result<()> {
    let mut dev = args.locate.open(&args.input)?;
    let file_size = dev.len();
    let mut iso = view(&mut dev, Namespace::Preferred)?;

    if args.verbose {
        println!("Verifying: {}", args.input.display());
    }

    let mut issues = Issues {
        errors: Vec::new(),
        warnings: Vec::new(),
    };
    let descriptors = check_volume_descriptors(&mut iso, args.verbose, &mut issues);
    let windowed = args.locate.partition.is_some() || args.locate.offset.is_some();
    let volume_blocks = iso.info().volume_space_size();
    let volume_size = u64::from(volume_blocks) * u64::from(iso.info().block_size());
    check_volume_size(volume_size, file_size, windowed, args.verbose, &mut issues);
    if descriptors.boot_catalog {
        check_boot_catalog(&mut iso, args.verbose, &mut issues);
    }
    if args.strict
        && let Some(table) = descriptors.path_table
    {
        check_path_table(
            &mut iso,
            table,
            volume_size,
            file_size,
            args.verbose,
            &mut issues,
        );
    }

    let has_rrip = iso.namespaces().contains(Namespace::RockRidge);
    {
        let mut view = view(&mut dev, Namespace::Primary)?;
        check_root_directory(&mut view, args.verbose, &mut issues);
        if args.strict {
            let entries = walk(&mut view, &mut issues)?;
            check_extent_bounds(
                &mut view,
                &entries,
                volume_size,
                file_size,
                args.verbose,
                &mut issues,
            );
        }
    }
    if has_rrip {
        let mut view = view(&mut dev, Namespace::RockRidge)?;
        let entries = walk(&mut view, &mut issues)?;
        check_rrip_fields(
            &mut view,
            &entries,
            volume_blocks,
            args.strict,
            args.verbose,
            &mut issues,
        );
    } else if args.verbose {
        println!("  No Rock Ridge detected, skipping RRIP checks");
    }

    println!();
    if issues.errors.is_empty() && issues.warnings.is_empty() {
        println!("Verification passed: No issues found");
    }
    for (heading, prefix, messages) in [
        ("Errors", "ERROR", &issues.errors),
        ("Warnings", "WARNING", &issues.warnings),
    ] {
        if !messages.is_empty() {
            println!("{heading} ({}):", messages.len());
            for message in messages {
                println!("  {prefix}: {message}");
            }
        }
    }
    if issues.errors.is_empty() {
        Ok(())
    } else {
        Err(Negative(format!("{} error(s) found", issues.errors.len())).into())
    }
}

/// The directory record a node id names, read through `records`.
fn record(view: &mut View<'_>, node: NodeId) -> Option<hadris_iso_raw::DirectoryRecord> {
    let mut out = [hadris_fs::Extent::new(0, 0); 1];
    view.records(node, &mut out).ok()?;
    let mut bytes = vec![0u8; out[0].len() as usize];
    view.read_raw(out[0].offset(), &mut bytes).ok()?;
    hadris_iso_raw::DirectoryRecord::parse(&bytes)
        .ok()
        .flatten()
}
