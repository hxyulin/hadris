//! # Hadris UDF
//!
//! Universal Disk Format (ECMA-167 and the OSTA UDF specification) volumes:
//! an allocation-free reader and a writer that builds volumes from a shared
//! input tree.
//!
//! ## Reading
//!
//! `UdfFs` opens a volume on a `hadris_storage` block device, in each mode
//! (`sync::UdfFs`, `async_::UdfFs`). It implements
//! the `hadris_fs` `FileSystem` trait read-only, so `Volume` and its
//! handles work on it. Node ids are ICB
//! locations and need no node table. Reading needs no allocator.
//!
//! ```rust
//! # #[cfg(all(feature = "sync", feature = "std", feature = "write"))]
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! use std::io::Read;
//!
//! use hadris_fs::sync::Volume;
//! use hadris_fs::{Content, MountOptions, Node, OpenOptions, Tree};
//! use hadris_storage::{BlockSize, MemDevice};
//! use hadris_udf::{UdfId, UdfOptions, plan};
//! use hadris_udf::sync::{UdfFs, write};
//!
//! let mut tree = Tree::new();
//! tree.insert("docs/readme.txt", Node::file(Content::bytes("hello")))?;
//! let options = UdfOptions::new().with_id(UdfId::Volume, "DOCS");
//! let size = plan(&tree, &options)?.size();
//! let mut dev = MemDevice::new(vec![0u8; size as usize], BlockSize::new(2048).unwrap());
//! write(&mut dev, &tree, &options)?;
//!
//! let udf = UdfFs::mount(dev, MountOptions::new())?;
//! assert_eq!(udf.info().id(UdfId::Volume), "DOCS");
//! let vol = Volume::new(udf);
//! let mut text = String::new();
//! vol.open("/docs/readme.txt", OpenOptions::new().read())?.read_to_string(&mut text)?;
//! assert_eq!(text, "hello");
//! # Ok(())
//! # }
//! # #[cfg(not(all(feature = "sync", feature = "std", feature = "write")))]
//! # fn main() {}
//! ```
//!
//! The reader handles UDF volumes with type 1 partitions:
//! logical blocks of 512 to 4096 bytes, the prevailing descriptors of the
//! main or reserve sequence, file entries and extended file entries,
//! short, long, extended and embedded allocation descriptors with
//! continuation extents, symbolic links and hard links. With `alloc`, it
//! also reads virtual, sparable and metadata partitions, including metadata
//! mirrors.
//! The on-disk layouts are in the `hadris-udf-raw` crate, which versions
//! apart from this one.
//!
//! ## Writing
//!
//! `write` (in each mode, with the `write` feature) lays out a `hadris_fs::Tree` as a
//! UDF volume on a block device, as [`UdfOptions`] says, and returns a
//! `hadris_fs::Report` of its size, where each file went, and what it could
//! not store. [`plan`] returns the same report without I/O, so the device
//! can be sized first. The output is reproducible: the writer reads no
//! clock, and dates the volume with [`UdfOptions::with_time`], 1980-01-01
//! by default.
//!
//! `write_bridge` (with the `bridge` feature) writes an ISO 9660 and UDF
//! bridge image, as DVD-Video uses: both file systems point at the same
//! file data. It takes the `hadris_iso::IsoOptions` of the ISO 9660 half,
//! and `plan_bridge` returns its report without I/O.
//!
//! Reading fails with [`hadris_fs::Error`]; [`Detail::of`] names the
//! structure or option at fault, and a device without a UDF recognition
//! sequence fails with
//! [`ErrorKind::NotRecognized`](hadris_fs::ErrorKind::NotRecognized).
//! Writing fails with [`hadris_fs::PathError`], which carries the path of
//! the file whose content failed; [`Detail::from_code`] reads its detail.
//!
//! ## Features
//!
//! | Feature | Default | Description |
//! |---|---|---|
//! | `std` | Yes | Implies `alloc`; `std::io::Error` conversions and host files as tree content |
//! | `alloc` | via `std` | Heap allocation; implied by `write` |
//! | `write` | Yes | Implies `alloc`; the writer, [`plan`] and [`UdfOptions`] |
//! | `bridge` | No | Implies `write`; `write_bridge` and `plan_bridge`, through `hadris-iso` |
//! | `sync` | Yes | The blocking API in `sync` |
//! | `async` | No | The common asynchronous API in `async_`; futures are Send for Send devices and operation state |
//! | `tracing` | No | Operation spans through the `tracing` crate, also without `std` |
//!
//! No feature changes what an item does.

#![no_std]
#![deny(missing_docs)]
#![allow(async_fn_in_trait)]
// Sync and async APIs intentionally compile the same source modules twice.
#![allow(clippy::duplicate_mod)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![cfg_attr(
    not(all(feature = "write", any(feature = "sync", feature = "async"))),
    allow(dead_code)
)]

#[cfg(feature = "alloc")]
extern crate alloc;

#[cfg(any(feature = "std", test))]
extern crate std;

#[cfg(feature = "bridge")]
mod bridge;
mod error;
mod name;
#[cfg(feature = "write")]
mod options;
#[cfg(feature = "write")]
mod plan;
mod revision;
mod time;
mod volume;

#[cfg(feature = "sync")]
#[cfg_attr(docsrs, doc(cfg(feature = "sync")))]
#[path = ""]
pub mod sync {
    //! The blocking API.

    macro_rules! io_transform {
        ($($item:tt)*) => { hadris_macros::strip_async!{ $($item)* } };
    }

    #[cfg(feature = "write")]
    use hadris_fs::sync as fs;
    #[cfg(feature = "bridge")]
    use hadris_iso::sync as iso;
    use hadris_storage::sync as storage;

    use hadris_fs::sync::FileSystem;

    #[path = "read.rs"]
    mod read;
    pub use read::UdfFs;
    #[cfg(feature = "write")]
    #[path = "write.rs"]
    mod write;
    #[cfg(feature = "write")]
    #[cfg_attr(docsrs, doc(cfg(feature = "write")))]
    pub use write::write;
    #[cfg(feature = "bridge")]
    #[cfg_attr(docsrs, doc(cfg(feature = "bridge")))]
    pub use write::write_bridge;
}

/// The common asynchronous API with Send guarantees derived from the device and operation state.
#[cfg(feature = "async")]
#[cfg_attr(docsrs, doc(cfg(feature = "async")))]
#[path = "async.rs"]
pub mod async_;

#[cfg(feature = "bridge")]
#[cfg_attr(docsrs, doc(cfg(feature = "bridge")))]
pub use bridge::plan_bridge;
pub use error::Detail;
#[cfg(feature = "write")]
#[cfg_attr(docsrs, doc(cfg(feature = "write")))]
pub use options::UdfOptions;
#[cfg(feature = "write")]
#[cfg_attr(docsrs, doc(cfg(feature = "write")))]
pub use plan::plan;
pub use revision::UdfRevision;
pub use volume::{EntityId, PartitionInfo, PartitionKind, UdfId, VolumeInfo};

#[cfg(test)]
extern crate self as hadris_udf;

#[cfg(all(test, feature = "std", feature = "sync", feature = "write"))]
mod tests {
    use hadris_fs::{Content, ErrorKind, MountOptions, Node, Tree};
    use hadris_storage::{BlockSize, MemDevice};

    use hadris_udf_raw::Tag;

    #[test]
    fn map_tables_past_any_block_are_corrupt() {
        let mut tree = Tree::new();
        tree.insert("a", Node::file(Content::bytes("a"))).unwrap();
        let options = crate::UdfOptions::default();
        let size = crate::plan(&tree, &options).unwrap().size() as usize;
        let sector = BlockSize::new(2048).unwrap();
        let mut dev = MemDevice::new(alloc::vec![0u8; size], sector);
        crate::sync::write(&mut dev, &tree, &options).unwrap();
        let mut bytes = dev.into_inner();
        for lvd in [260, 276] {
            let block = &mut bytes[lvd * 2048..(lvd + 1) * 2048];
            let tag = Tag::read(block).unwrap();
            block[264..268].copy_from_slice(&u32::MAX.to_le_bytes());
            Tag::seal(
                block,
                tag.identifier.get(),
                tag.version.get(),
                tag.location.get(),
                usize::from(tag.crc_length.get()),
            );
        }
        let err = crate::sync::UdfFs::mount(MemDevice::new(bytes, sector), MountOptions::new())
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Corrupt);
    }
}

/// Compiles the README's Rust examples as doctests.
#[cfg(all(doctest, feature = "std", feature = "sync", feature = "write"))]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
