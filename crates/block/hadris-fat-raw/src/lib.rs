//! # hadris-fat-raw
//!
//! The on-disk layer of FAT12, FAT16, FAT32 and exFAT, for drivers, tools
//! and firmware that the `hadris-fat` driver does not fit. `hadris-fat`
//! builds on it and re-exports only the items its own API uses:
//! [`FatKind`], [`Geometry`], [`RootLocation`], [`ChainError`], [`Detail`],
//! [`exfat::Geometry`], [`exfat::Detail`] and the `check` functions. Those
//! items are frozen for `hadris-fat` 3.x: releases of this crate add to
//! them but make no breaking change to them.
//!
//! Everything here works on bytes and plain values, does no I/O and needs
//! no allocator:
//!
//! - the layouts of the boot sector, BPB, FSInfo sector and directory
//!   entries, with their constants;
//! - [`parse_boot`], which checks a boot sector and returns its
//!   [`Geometry`];
//! - [`FatKind`], which encodes and decodes FAT entries and classifies
//!   chain links, and [`ChainGuard`], which finds loops in a chain;
//! - [`Slot`], [`ShortEntry`] and [`LongEntry`], which decode and encode
//!   directory slots, and [`lfn`], [`short_name`] and [`name`] for long
//!   names, 8.3 names and name comparison, with [`fold_ascii`] and
//!   [`fold_unicode`] as `fn(u16) -> u16` folds;
//! - [`date`] for FAT timestamps and [`layout`] for planning a volume and
//!   encoding its boot sector;
//! - [`Detail`] and [`exfat::Detail`], the codes that say what is wrong with a
//!   volume, in errors and in check findings;
//! - [`exfat`], the exFAT layouts and codecs.
//!
//! With the `sync` or `async` feature, `io` and `exfat::io`
//! add the FAT and exFAT device primitives the `hadris-fat` drivers are
//! built on, generic over a `hadris-storage` block device and still
//! allocation-free.
//!
//! The layouts mirror the specifications: they may gain items, and the
//! existing ones follow the specifications and stay exhaustive.
//!
//! ```rust
//! use hadris_fat_raw::{FatKind, Slot, lfn_checksum};
//!
//! let mut fat = [0u8; 8];
//! FatKind::Fat12.encode(3, 0xFFF, &mut fat[4..6]);
//! assert_eq!(FatKind::Fat12.decode(3, &fat[4..6]), 0xFFF);
//!
//! let mut raw = [0u8; 32];
//! raw[..11].copy_from_slice(b"README  TXT");
//! raw[11] = hadris_fat_raw::ATTR_ARCHIVE;
//! let Slot::Short(entry) = Slot::parse(&raw) else { unreachable!() };
//! assert_eq!(entry.lfn_checksum(), lfn_checksum(b"README  TXT"));
//! ```
//!
//! ## Feature flags
//!
//! | Feature | Default | Description |
//! |---------|---------|-------------|
//! | `sync` | No | The device primitives in `io::sync` |
//! | `async` | No | The unified device primitives in `io::async_`, with Send futures when the device and its state are Send |
//! | `defmt` | No | `defmt::Format` for [`FatKind`] |

#![no_std]
#![deny(missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![allow(clippy::duplicate_mod)]

#[cfg(test)]
extern crate std;

mod boot;
mod bpb;
mod chain;
#[cfg(any(feature = "sync", feature = "async"))]
mod check_report;
mod detail;
mod dirent;
mod entry;
mod slot;

#[cfg(kani)]
mod verification;

#[doc(hidden)]
pub mod bytes;
pub mod date;
pub mod exfat;
#[cfg(any(feature = "sync", feature = "async"))]
pub mod io;
pub mod layout;
pub mod lfn;
pub mod name;
pub mod short_name;

pub use boot::{
    BOOT_SECTOR_LEN, BOOT_SIGNATURE, BootError, FSINFO_LEAD_SIG, FSINFO_STRUC_SIG,
    FSINFO_TRAIL_SIG, Geometry, RootLocation, check_fs_info, parse_boot,
};
pub use bpb::{BpbExt32Flags, RawBpb, RawBpbExt16, RawBpbExt32, RawFsInfo};
pub use chain::ChainGuard;
pub use detail::Detail;
pub use dirent::{
    ATTR_ARCHIVE, ATTR_DIRECTORY, ATTR_HIDDEN, ATTR_LONG_NAME, ATTR_LONG_NAME_MASK, ATTR_READ_ONLY,
    ATTR_SYSTEM, ATTR_VOLUME_ID, ENTRY_END, ENTRY_FREE, ENTRY_KANJI_E5, ENTRY_SIZE, LFN_LAST_ENTRY,
    LFN_SEQUENCE_MASK, LFN_UNITS_PER_ENTRY, NT_LOWER_BASE, NT_LOWER_EXTENSION, RawDirEntry,
    RawLfnEntry,
};
pub use entry::{
    ChainError, FAT12_MAX_CLUSTERS, FAT16_MAX_CLUSTERS, FAT32_MAX_CLUSTERS, FIRST_DATA_CLUSTER,
    FatKind,
};
pub use lfn::checksum as lfn_checksum;
pub use name::{fold_ascii, fold_unicode};
pub use slot::{LongEntry, MAX_DIR_ENTRIES, ShortEntry, Slot};

/// Compiles the README's Rust examples as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
