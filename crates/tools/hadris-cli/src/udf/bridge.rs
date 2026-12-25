//! `hadris udf bridge` and `hadris udf compare`: ISO 9660 and UDF bridge
//! images.

use std::collections::BTreeMap;
use std::hash::Hasher;
use std::path::Path;

use anyhow::{Context, Result};
use hadris_fs::sync::FileSystem;
use hadris_fs::{DirCursor, FileType, MountError, MountOptions, NodeId, OpenMode, Resolve};
use hadris_iso::Namespace;
use hadris_iso::sync::IsoFs;
use hadris_storage::host::FileDevice;
use hadris_udf::sync::UdfFs;
use hadris_udf::{UdfId, UdfOptions};

use super::args::BridgeArgs;
use crate::common::{Ancestors, Negative, build_time, print_warnings, read_source};
use crate::vfs::{read_open_file, with_node};

/// Writes a bridge image of the host directory `args.source`: ISO 9660
/// with the `iso create` options, and UDF over the same file data.
pub fn create(args: BridgeArgs) -> Result<()> {
    let tree = read_source(&args.source)?;
    let time = build_time()?;
    let iso = crate::iso::iso_options(&args.iso, time);
    let udf = UdfOptions::default()
        .with_id(UdfId::Volume, &args.iso.volume_name)
        .with_revision(args.revision.0)
        .with_time(time);

    if args.dry_run {
        let report = hadris_udf::plan_bridge(&tree, &iso, &udf)?;
        println!(
            "Estimated size: {} bytes ({} sectors)",
            report.size(),
            report.size() / 2048
        );
        return Ok(());
    }

    let report = args.target.write_image(0, |dev| {
        Ok(hadris_udf::sync::write_bridge(dev, &tree, &iso, &udf)?)
    })?;
    print_warnings(&report, args.verbose);
    println!("Created: {}", args.target.output.display());
    Ok(())
}

/// The data compared for each entry in the two namespaces.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Node {
    Directory,
    File(u64, u64),
    Symlink(Vec<u8>),
}

/// Compares the ISO 9660 and UDF trees of the bridge image at `path`.
pub fn compare(path: &Path) -> Result<()> {
    let mut iso = FileDevice::open(path)?;
    let mut view = IsoFs::mount(&mut iso, MountOptions::new())
        .map_err(MountError::into_error)
        .context("ISO namespace is not readable")?;
    let mut udf = UdfFs::mount(FileDevice::open(path)?, MountOptions::new())
        .map_err(MountError::into_error)
        .context("UDF namespace is not readable")?;

    let namespace = view.namespace();
    let mut iso_nodes = collect(&mut view)?;
    let udf_nodes = collect(&mut udf)?;
    if namespace == Namespace::RockRidge {
        for name in relocation_dirs(&mut iso, &iso_nodes, &udf_nodes)? {
            iso_nodes.remove(&name);
        }
    }

    let count = if namespace == Namespace::Primary {
        println!("  ISO tree has only ISO 9660 identifiers; comparing contents, not names");
        let mut iso_contents: Vec<_> = iso_nodes.into_values().collect();
        let mut udf_contents: Vec<_> = udf_nodes.into_values().collect();
        iso_contents.sort();
        udf_contents.sort();
        if iso_contents != udf_contents {
            return Err(Negative("ISO and UDF namespaces differ".into()).into());
        }
        iso_contents.len()
    } else {
        if iso_nodes != udf_nodes {
            let only_udf = udf_nodes.keys().filter(|key| !iso_nodes.contains_key(*key));
            for key in iso_nodes.keys().chain(only_udf) {
                if iso_nodes.get(key) != udf_nodes.get(key) {
                    eprintln!("  mismatch: {key}");
                }
            }
            return Err(Negative("ISO and UDF namespaces differ".into()).into());
        }
        iso_nodes.len()
    };
    println!("Verified: {} ({count} shared entries)", path.display());
    Ok(())
}

/// Root directories of the Rock Ridge tree that hold relocated deep
/// directories: absent from UDF, empty in the Rock Ridge view because their
/// children are shown in their real place, and not empty in the primary tree.
fn relocation_dirs(
    iso: &mut FileDevice,
    iso_nodes: &BTreeMap<String, Node>,
    udf_nodes: &BTreeMap<String, Node>,
) -> Result<Vec<String>> {
    let candidates: Vec<&String> = iso_nodes
        .iter()
        .filter(|(path, node)| {
            **node == Node::Directory
                && !path.contains('/')
                && !udf_nodes.contains_key(*path)
                && !iso_nodes.keys().any(|other| {
                    other
                        .strip_prefix(path.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
                })
        })
        .map(|(path, _)| path)
        .collect();
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let mut primary = IsoFs::mount_namespace(iso, MountOptions::new(), Namespace::Primary)
        .map_err(|err| err.into_parts().0)?;
    let mut found = Vec::new();
    for path in candidates {
        let dir = primary.resolve(format!("/{path}").as_bytes(), Resolve::Lexical)?;
        if with_node(&mut primary, dir, |fs, dir| {
            fs.readdir(dir, DirCursor::START)
        })?
        .is_some()
        {
            found.push(path.clone());
        }
    }
    Ok(found)
}

fn collect(fs: &mut impl FileSystem) -> Result<BTreeMap<String, Node>> {
    let root = fs.root();
    let mut nodes = BTreeMap::new();
    collect_dir(fs, root, "", &mut Ancestors::new(root), &mut nodes)?;
    Ok(nodes)
}

fn collect_dir<F: FileSystem>(
    fs: &mut F,
    dir: NodeId,
    prefix: &str,
    ancestors: &mut Ancestors,
    nodes: &mut BTreeMap<String, Node>,
) -> Result<()> {
    let mut cursor = DirCursor::START;
    while let Some(entry) = fs.readdir(dir, cursor)? {
        cursor = entry.next_cursor();
        let path = join(prefix, &String::from_utf8_lossy(entry.name().as_bytes()));
        let node = fs.lookup(dir, entry.name())?;
        with_node(fs, node, |fs, node| match entry.file_type() {
            FileType::Dir => {
                nodes.insert(path.clone(), Node::Directory);
                ancestors.enter(node, &format!("/{path}")).and_then(|()| {
                    let collected = collect_dir(fs, node, &path, ancestors, nodes);
                    ancestors.leave();
                    collected
                })
            }
            FileType::File => hash_file(fs, node).map(|(len, hash)| {
                nodes.insert(path, Node::File(len, hash));
            }),
            FileType::Symlink => {
                // Match the UDF reader's maximum decoded link length.
                let mut target = vec![0; 4096];
                let target = fs.readlink(node, &mut target)?;
                nodes.insert(path, Node::Symlink(target.to_vec()));
                Ok(())
            }
            _ => Ok(()),
        })?;
    }
    Ok(())
}

/// The length and hash of the contents of the pinned file `node`.
fn hash_file<F: FileSystem>(fs: &mut F, node: NodeId) -> Result<(u64, u64)> {
    fs.open(node, OpenMode::Read)?;
    let mut hasher = std::hash::DefaultHasher::new();
    let len = read_open_file(fs, node, &mut vec![0; 64 * 1024], |chunk| {
        if let Some(bytes) = chunk {
            hasher.write(bytes);
        }
        Ok(())
    })?;
    Ok((len, hasher.finish()))
}

fn join(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}/{name}")
    }
}
