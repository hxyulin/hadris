//! Shared filesystem vocabulary and the filesystem trait for the Hadris
//! crates.
//!
//! The crate root defines the mode-independent types every Hadris filesystem
//! speaks: node identity, file types, byte names, timestamps and clocks,
//! metadata and attribute changes, capabilities, errors, directory entries
//! and cursors, open and mount options, path policies, FAT code pages, the
//! mixed-endian [`Guid`] of GPT and exFAT, and what checkers
//! report ([`Finding`], [`Severity`], [`CheckReport`]). None of them does
//! I/O.
//!
//! The mode modules (`sync`, `async_`) hold what does: the `FileSystem`
//! trait every format implements, on node ids and `&mut self`; `Volume`,
//! which shares a filesystem between threads and tasks with paths and
//! `File` and `ReadDir` handles named after `std::fs`; `copy_tree`, which
//! writes a [`Tree`] into any filesystem; and `read_tree`, which reads a
//! mounted volume into one.
//!
//! [`Tree`], [`Node`] and [`Content`] (`alloc`) are the input of every
//! image writer, and [`Report`] is what every writer, planner and
//! `copy_tree` returns. [`host`] (`std`) has the host's mount and build
//! defaults and, with `sync`, moves trees between host directories and
//! writers.
//!
//! [`Error<E>`] is the error of every filesystem operation, re-exported from
//! `hadris-io` with [`ErrorKind`], [`Location`], [`DetailCode`] and
//! [`Errno`], so block devices return the same type. `E` is the device's own
//! error, so it survives without allocation. [`PathError`] (`alloc`) erases
//! it and adds the path that failed, for writers and code that mixes
//! devices. A driver that takes its device
//! by value fails to mount or format with [`MountError`], which gives the
//! device back.
//!
//! # Features
//!
//! | Feature | Default | Purpose |
//! |---|---:|---|
//! | `alloc` | via `std` | [`OwnedName`], [`PathError`], [`Tree`], [`Report`], sync `copy_tree`, `ContentReader` in each mode, and async `Volume`, `copy_tree` and `read_tree` with pointer-sized atomics |
//! | `std` | Yes | Implies `alloc`; adds [`SystemClock`], [`Guid::random`], [`host`], the sync `Volume` with its `std::io` handles and `read_tree`, and conversions to `std::io::Error` |
//! | `sync` | Yes | The blocking API in `sync` |
//! | `async` | No | The asynchronous API in `async_` |
//! | `unstable-contract` | No | The driver contract kit, `contract::check` in each mode, and `ContractViolation` |
//!
//! No feature changes what an item does.
//!
//! `unstable-contract` is a test kit for driver authors and is outside the
//! 3.x semver promise: its rules and items may change in any release. Enable
//! it only in dev-dependencies.

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![allow(async_fn_in_trait)]

#[cfg(any(feature = "alloc", test))]
extern crate alloc;
#[cfg(any(feature = "std", test))]
extern crate std;

mod caps;
mod check;
mod code_page;
#[cfg(feature = "unstable-contract")]
mod contract;
mod dir;
mod error;
mod extent;
mod forward;
mod guid;
#[cfg(feature = "std")]
pub mod host;
mod meta;
mod mount;
mod name;
mod node;
mod ops;
#[cfg(feature = "alloc")]
mod report;
mod time;
#[cfg(feature = "alloc")]
mod tree;
mod walk;

pub use caps::{Capabilities, CaseRule, Charset, Field, FsStats, Stored};
pub use check::{CheckReport, Finding, Severity};
pub use code_page::{Ascii, CodePage, Cp437};
#[cfg(feature = "unstable-contract")]
#[doc(hidden)]
pub use contract::ContractViolation;
pub use dir::{DirCursor, DirEntry};
#[cfg(feature = "alloc")]
pub use error::PathError;
pub use error::{Detail, DetailCode, Errno, Error, ErrorKind, FsResult, Location, MountError};
pub use extent::Extent;
pub use guid::{Guid, GuidParseError};
pub use hadris_io::SeekFrom;
pub use meta::{Attributes, Metadata, Owner, Permissions, SetAttr};
pub use mount::{Durability, MountOptions};
#[cfg(feature = "alloc")]
pub use name::OwnedName;
pub use name::{Name, NameBuf, NameError};
pub use node::{FileType, NodeId};
#[cfg(feature = "alloc")]
pub use ops::ReadTreeOptions;
pub use ops::{DeviceNumber, OpenMode, OpenOptions, OpenOptionsError, RenameMode, Resolve};
#[cfg(feature = "alloc")]
pub use report::{Report, Warning, WarningKind};
#[cfg(feature = "std")]
pub use time::SystemClock;
pub use time::{CivilDate, CivilTime, Clock, DateTime, DateTimeError, NoClock};
#[cfg(feature = "alloc")]
pub use tree::{Content, Node, Tree, TreeEntry};
pub use walk::{WalkEntry, WalkFrame};

#[cfg(any(feature = "sync", feature = "async"))]
trait FileSystemPointer: core::ops::DerefMut {}
#[cfg(any(feature = "sync", feature = "async"))]
impl<F: ?Sized> FileSystemPointer for &mut F {}
#[cfg(all(feature = "alloc", any(feature = "sync", feature = "async")))]
impl<F: ?Sized> FileSystemPointer for alloc::boxed::Box<F> {}

/// The blocking API: the `FileSystem` trait, and with `std` the `Volume`
/// with its `File` and `ReadDir` handles.
#[cfg(feature = "sync")]
pub mod sync;

/// The asynchronous API, generated from the same source as `sync`.
///
/// The traits add no `Send` bound, so devices and filesystems that are not
/// `Send` work on single-threaded executors, and the futures of a concrete
/// filesystem over a `Send` device are `Send` for multi-threaded ones.
/// Generic code that spawns work bounds on `SendFileSystem` and shares it
/// through `SendVolume`. Implementations are written with `async fn`. The
/// `Volume` needs `alloc`.
#[cfg(feature = "async")]
#[path = "async.rs"]
pub mod async_;

/// Compiles the README's Rust examples as doctests.
#[cfg(all(doctest, feature = "std", feature = "sync"))]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
