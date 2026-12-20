#![no_std]
#![allow(async_fn_in_trait)]
#![deny(missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![allow(clippy::duplicate_mod)]

//! An experimental APFS container reader and filesystem driver.
//!
//! The API is outside the Hadris 3.x stability promise and may change in a
//! minor release. See the README for the supported formats and limits.
//!
//! On-disk structures live in [`types`]. The readers in the `sync` and
//! `async` modules walk them over a `hadris-storage` block device.
//!
//! With `alloc`, each mode also exposes `ApfsFs`, a read-only
//! shared filesystem driver. Mounting without a selector requires
//! exactly one volume; [`VolumeSelector`] identifies an explicit volume by
//! UUID, object identifier, container slot or exact name. A node's records are
//! read when an operation first needs them and kept for the nodes in use, so
//! mounting does not read the whole filesystem tree; `MountOptions::with_node_limit`
//! caps how many nodes are held. Inode identifiers remain stable across
//! lookups, directory cursors are reusable, and data reads use bounded block
//! scratch space for sparse and arbitrarily large files. Generic `Volume`
//! handles follow symbolic links and expose hard-linked inodes consistently.
//! Native container inspection remains available independently of mounting.
//! The `compression` feature enables stored and zlib `decmpfs` files.
//! The `lzfse` feature adds LZVN and LZFSE decoding.
//! `ApfsFs::mount_snapshot` selects a data-bearing, unencrypted snapshot by
//! name or transaction identifier.
//! With `encryption`, password mounts unlock software-encrypted single-key
//! volumes. `ApfsFs::mount_with_password` and `mount_volume_with_password` borrow
//! credentials independently of volume selection. Native encrypted reads require
//! an explicit volume through `read_volume_extents_at` or
//! `read_volume_btree_node_with_flags`. Keybags and password-derivation work are
//! bounded; wrong credentials report [`Detail::Credentials`] and preserve the
//! device. Retained keys are redacted and wiped on drop.
//!
//! Native I/O and driver errors are [`hadris_fs::Error`] values retaining the
//! backend error. [`Detail::of`] identifies APFS-specific failures. Pure
//! on-disk parsers return [`ApfsError`]. Mount failures return the original
//! device in [`hadris_fs::MountError`].
//!
//! `std` implies `alloc`. `sync` enables blocking APIs, and `async` enables
//! unified asynchronous APIs with local or Send devices. Without `alloc`, the
//! native container header and block reader remains usable. `encryption`
//! implies `alloc` and adds optional crypto dependencies.
//! With `write`, `ApfsFs::mount_writable` and `mount_volume_writable` explicitly
//! enable experimental mutations of a restricted single-volume, unencrypted
//! layout. Ordinary mounts remain read-only. Mutations use copy-on-write
//! metadata and ordered checkpoint publication, reclaiming superseded blocks
//! once the new checkpoint is committed. Unsupported layouts are rejected before writes.
//!
//! `sync::format` and `async_::format` also need `write`: they create a new
//! container with one volume on a writable device, empty or filled from an
//! `ApfsNode` tree, which `ApfsFs::mount_writable` can then change. The README
//! describes the layout and its limits.
//!
//! ```rust,no_run
//! use std::fs::File;
//!
//! use hadris_apfs::sync::Container;
//! use hadris_storage::sync::StreamDevice;
//! use hadris_storage::{BlockCount, BlockGeometry, BlockSize};
//!
//! let file = File::open("container.img")?;
//! let sectors = file.metadata()?.len() / 512;
//! let geometry = BlockGeometry::new(BlockSize::new(512).unwrap(), BlockCount::new(sectors));
//! let mut container = Container::open(StreamDevice::with_block_count(
//!     hadris_storage::ReadOnly::new(hadris_io::StdIo::new(file)),
//!     geometry.logical_block_size(), geometry.block_count().get(),
//! ))?;
//! let latest = container.latest_superblock()?;
//! for volume in container.volume_superblocks(&latest)? {
//!     if let Some(entry) = container.resolve_path(&volume, "/notes.txt")? {
//!         let data = container.read_file(&volume, entry.file_id, 1 << 20)?;
//!         println!("{}: {} bytes", volume.name()?, data.len());
//!     }
//! }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

#[cfg(feature = "alloc")]
extern crate alloc;
#[cfg(feature = "std")]
extern crate std;

#[cfg(all(feature = "encryption", any(feature = "sync", feature = "async")))]
mod crypto;
#[cfg(all(feature = "alloc", any(feature = "sync", feature = "async")))]
mod decmpfs;

#[cfg(all(feature = "write", any(feature = "sync", feature = "async")))]
mod write;

/// Error types returned by APFS readers and writers.
pub mod error;
pub mod types;

#[cfg(feature = "async")]
#[path = "async/mod.rs"]
pub mod async_;
pub mod read;
#[cfg(feature = "sync")]
pub mod sync;

#[cfg(all(test, feature = "std", feature = "sync"))]
mod snapshot_qualification;

pub use error::{ApfsError, Detail, Result};
#[cfg(all(feature = "write", any(feature = "sync", feature = "async")))]
pub use write::mkfs::{ApfsOptions, Formatted};
#[cfg(all(feature = "write", any(feature = "sync", feature = "async")))]
pub use write::tree::{ApfsNode, FileSource};

/// Selects the volume to mount within an APFS container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum VolumeSelector<'a> {
    /// The volume's container slot index (`fs_index`).
    Index(u32),
    /// The volume superblock's stable object identifier.
    ObjectId(u64),
    /// The volume UUID as sixteen bytes.
    Uuid([u8; 16]),
    /// The exact UTF-8 volume name. Duplicate names are ambiguous.
    Name(&'a str),
}

/// Selects a saved snapshot of an APFS volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SnapshotSelector<'a> {
    /// The exact snapshot name.
    Name(&'a str),
    /// The snapshot's transaction identifier.
    Xid(u64),
}

/// Compiles the README's Rust examples as doctests.
#[cfg(all(doctest, feature = "std", feature = "sync"))]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
