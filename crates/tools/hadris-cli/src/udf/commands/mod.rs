//! Command implementations for `hadris udf`.

mod cat;
mod create;
mod extract;
mod info;
mod ls;
mod tree;
mod verify;

pub use cat::cat;
pub use create::create;
pub use extract::extract;
pub use info::info;
pub use ls::ls;
pub use tree::tree;
pub use verify::verify;

use std::io::Write;
use std::path::Path;

use anyhow::Result;
use hadris_fs::sync::FileSystem;
use hadris_fs::{MountOptions, NodeId, OpenMode, Resolve};
use hadris_udf::sync::UdfFs;

use crate::common::{Device, Locate};
use crate::vfs::{ListedEntry, lossy_entries, read_open_file, with_node};

pub(super) type Udf = UdfFs<Device>;

/// Opens the UDF volume `locate` selects in the image at `path`.
pub(super) fn open(path: &Path, locate: &Locate) -> Result<Udf> {
    Ok(UdfFs::mount(locate.open(path)?, MountOptions::new())?)
}

/// The entries of the directory at `path`, sorted as the volume lists them.
pub(super) fn entries(udf: &mut Udf, path: &str) -> Result<Vec<ListedEntry>> {
    let dir = udf.resolve(path.as_bytes(), Resolve::Lexical)?;
    with_node(udf, dir, lossy_entries)
}

/// Copies the file at `path` to `out` and returns its length.
pub(super) fn copy_file(udf: &mut Udf, path: &str, out: &mut impl Write) -> Result<u64> {
    let node = udf.resolve(path.as_bytes(), Resolve::Lexical)?;
    with_node(udf, node, |udf, node| copy_node(udf, node, out))
}

pub(super) fn copy_node(udf: &mut Udf, node: NodeId, out: &mut impl Write) -> Result<u64> {
    udf.open(node, OpenMode::Read)?;
    read_open_file(udf, node, &mut [0; 64 * 1024], |chunk| {
        if let Some(bytes) = chunk {
            out.write_all(bytes)?;
        }
        Ok(())
    })
}
