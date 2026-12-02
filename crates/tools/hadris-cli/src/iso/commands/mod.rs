//! Command implementations for `hadris iso`.

mod cat;
mod create;
mod extract;
mod info;
mod ls;
mod mkisofs;
mod tree;
mod verify;

pub use cat::cat;
pub use create::{create, iso_options};
pub use extract::extract;
pub use info::info;
pub use ls::ls;
pub use mkisofs::mkisofs;
pub use tree::tree;
pub use verify::verify;

use anyhow::{Context, Result};
use hadris_fs::sync::FileSystem;
use hadris_fs::{NodeId, Report, Resolve, Tree};
use hadris_iso::sync::{IsoFs, write};
use hadris_iso::{BootEntry, BootInfo, ElTorito, IsoOptions, Namespace};
use hadris_storage::sync::BlockDevice;

use crate::common::{Device, Target, print_warnings};
use crate::vfs::{ListedEntry, lossy_entries, with_node};

type View<'a> = IsoFs<&'a mut Device>;

/// The image on `dev`, read through the tree `namespace` names.
fn view<D: BlockDevice>(dev: D, namespace: Namespace) -> Result<IsoFs<D>> {
    IsoFs::mount_namespace(dev, hadris_fs::MountOptions::new(), namespace)
        .map_err(|err| err.into_parts().0.into())
}

/// The most capable tree of the image (Rock Ridge, then Joliet, then the
/// enhanced tree, then the primary tree) when `path` is in it, and otherwise
/// the primary tree, whose lookups ignore ASCII case, so ISO 9660 paths such
/// as `/README.TXT` work too.
fn view_for(iso: Device, path: &str) -> Result<IsoFs<Device>> {
    let mut preferred_view = view(iso, Namespace::Preferred)?;
    if let Ok(node) = preferred_view.resolve(path.as_bytes(), Resolve::Lexical) {
        preferred_view.forget(node, 1);
        Ok(preferred_view)
    } else {
        view(preferred_view.into_inner(), Namespace::Primary)
    }
}

/// The entries of the directory at `path`, in directory order.
fn list_dir(view: &mut impl FileSystem, path: &str) -> Result<Vec<ListedEntry>> {
    let dir = view
        .resolve(path.as_bytes(), Resolve::Lexical)
        .with_context(|| format!("Directory not found: {path}"))?;
    with_node(view, dir, lossy_entries)
}

/// The first logical block of a node's data.
fn first_block(view: &mut IsoFs<Device>, node: NodeId) -> Result<u64> {
    let mut out = [hadris_fs::Extent::new(0, 0); 1];
    view.extents(node, 0, &mut out)?;
    Ok(out[0].offset() / u64::from(view.info().block_size()))
}

/// Writes `tree` to `output`, padded to at least 32 blocks. The file appears
/// only once the image is complete.
fn write_image(
    target: &Target,
    tree: &Tree,
    options: &IsoOptions,
    verbose: bool,
) -> Result<Report> {
    target.write_image(32 * 2048, |dev| {
        let report = write(dev, tree, options)?;
        print_warnings(&report, verbose);
        Ok(report)
    })
}

fn with_extensions(mut options: IsoOptions, joliet: bool, rock_ridge: bool) -> IsoOptions {
    if joliet {
        options = options.with_joliet();
    }
    if rock_ridge {
        options = options.with_rock_ridge();
    }
    options
}

fn with_boot(
    options: IsoOptions,
    bios: Option<&str>,
    efi: Option<&str>,
    load_size: Option<u16>,
    info_table: bool,
) -> IsoOptions {
    if bios.is_none() && efi.is_none() {
        return options;
    }
    let mut catalog = ElTorito::new().with_catalog_path("boot.catalog");
    if let Some(path) = bios {
        let mut entry = BootEntry::bios(&path.replace('\\', "/"));
        if let Some(size) = load_size {
            entry = entry.with_load_size(size);
        }
        if info_table {
            entry = entry.with_boot_info(BootInfo::Table);
        }
        catalog = catalog.with_entry(entry);
    }
    if let Some(path) = efi {
        catalog = catalog.with_entry(BootEntry::uefi(&path.replace('\\', "/")));
    }
    options.with_el_torito(catalog)
}
