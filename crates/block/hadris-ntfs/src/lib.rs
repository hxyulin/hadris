//! # Hadris NTFS
//!
//! A read-only NTFS reader that needs no allocator.
//!
//! `NtfsFs` opens a volume on a `hadris_storage` block device, in each mode
//! (`sync::NtfsFs`, `async_::NtfsFs`). It implements the `hadris_fs`
//! `FileSystem` trait read-only, so `Volume` and its handles work on it.
//! Node ids are file references and need no node table.
//!
//! ```rust,no_run
//! # #[cfg(all(feature = "sync", feature = "std"))]
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! use std::io::Read;
//!
//! use hadris_fs::{MountOptions, OpenOptions};
//! use hadris_fs::sync::Volume;
//! use hadris_ntfs::sync::NtfsFs;
//!
//! let image = hadris_storage::host::FileDevice::open("disk.img")?;
//! let vol = Volume::new(NtfsFs::mount(image, MountOptions::new())?);
//! for entry in vol.read_dir("/")? {
//!     let entry = entry?;
//!     println!("{:?}", entry.name());
//! }
//! let mut readme = Vec::new();
//! vol.open("/docs/readme.txt", OpenOptions::new().read())?.read_to_end(&mut readme)?;
//! # Ok(())
//! # }
//! # #[cfg(not(all(feature = "sync", feature = "std")))]
//! # fn main() {}
//! ```
//!
//! Beyond the trait, `NtfsFs` reads named data streams
//! (`streams`, `read_stream_at`).
//!
//! ## Supported scope
//!
//! The reader checks the boot sector and update sequence arrays, reads
//! resident, non-resident, sparse and partly initialized streams, follows
//! `$ATTRIBUTE_LIST` entries into extension records (also for `$MFT`, up to
//! 32 extents), walks directory indexes through their allocation bitmaps,
//! compares Win32 names through the volume's `$UpCase` table and POSIX
//! names exactly, and checks the sequence numbers of file references. MFT
//! and index records of up to 4096 bytes and device blocks of up to 4096
//! bytes are supported. Listings leave out DOS aliases and the metadata
//! files, which a lookup by name still finds.
//!
//! It can recover MFT record zero from `$MFTMirr` and reports the dirty flag
//! and hibernation status through `NtfsFs::info`.
//!
//! Symbolic links and junctions expose their Windows targets through
//! `NtfsFs::read_windows_link` and volume-relative targets through `readlink`.
//! Reads decode LZNT1-compressed streams. Encrypted streams fail with
//! [`ErrorKind::Unsupported`](hadris_fs::ErrorKind::Unsupported). The reader
//! does not read security descriptors. Directory lookups descend linked
//! file-name indexes by key.
//! NTFS is a preview in Hadris 3.0: the `FileSystem` implementation
//! follows the frozen trait, the native methods may still change. The
//! on-disk layouts are in [`raw`].
//!
//! Errors are [`hadris_fs::Error`]; [`Detail::of`] names the structure at
//! fault. A device without an NTFS boot sector fails with
//! [`ErrorKind::NotRecognized`](hadris_fs::ErrorKind::NotRecognized).
//!
//! ## Features
//!
//! | Feature | Default | Description |
//! |---|---|---|
//! | `std` | Yes | Implies `alloc`; forwards `std` to `hadris-fs` and `hadris-storage` |
//! | `alloc` | via `std` | Forwards `alloc` to `hadris-fs` and `hadris-storage` |
//! | `sync` | Yes | The blocking API in `sync` |
//! | `async` | No | The unified asynchronous API in `async_` |
//! | `tracing` | No | Operation spans through the `tracing` crate, also without `std` |
//!
//! No feature changes what an item does.

#![no_std]
#![deny(missing_docs)]
#![allow(async_fn_in_trait)]
// Sync and async APIs intentionally compile the same source modules twice.
#![allow(clippy::duplicate_mod)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![cfg_attr(not(any(feature = "sync", feature = "async")), allow(dead_code))]

#[cfg(feature = "alloc")]
extern crate alloc;

#[cfg(any(feature = "std", test))]
extern crate std;

mod error;
mod info;
mod lznt1;
mod record;
mod volume;

pub mod raw;

#[cfg(feature = "sync")]
#[cfg_attr(docsrs, doc(cfg(feature = "sync")))]
#[path = ""]
pub mod sync {
    //! The blocking API.

    macro_rules! io_transform {
        ($($item:tt)*) => { hadris_macros::strip_async!{ $($item)* } };
    }

    macro_rules! send_filesystem {
        ($($item:tt)*) => {};
    }
    macro_rules! async_only {
        ($($item:tt)*) => {};
    }
    use hadris_fs::sync::FileSystem;
    use hadris_storage::sync as storage;

    #[path = "fs.rs"]
    mod fs;
    pub use fs::NtfsFs;
}

/// Unified asynchronous readers for local and multi-threaded executors.
/// Send capability follows the device and its operation state.
#[cfg(feature = "async")]
#[cfg_attr(docsrs, doc(cfg(feature = "async")))]
#[path = "async.rs"]
pub mod async_;

pub use error::Detail;
pub use info::VolumeInfo;

/// Compiles the README's Rust examples as doctests.
#[cfg(all(doctest, feature = "std", feature = "sync"))]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
