//! Format-neutral block-storage interfaces for Hadris.
//!
//! This crate describes storage in logical blocks with an explicit block size,
//! a power of two. It intentionally does not define filesystem concepts such as FAT
//! clusters or ISO logical sectors.
//!
//! Every device names its own error through [`hadris_io::ErrorType`], and
//! every block operation returns [`hadris_io::Error`] over it: a device
//! failure is [`Error::device`](hadris_io::Error::device), a device that
//! refuses writes answers [`ErrorKind::ReadOnly`](hadris_io::ErrorKind::ReadOnly),
//! and an adapter that refuses a request itself, such as one past the end of
//! a [`Partition`], answers an [`ErrorKind`](hadris_io::ErrorKind) with the
//! block it concerns. Adapters keep the error type of the device underneath.
//!
//! The `async` feature enables the common [`async_::BlockDevice`] contract
//! and the stronger [`async_::SendBlockDevice`] contract in one namespace.
//! Send capability derives automatically from the device and operation state.
//! Mode-independent devices such as [`MemDevice`], [`Partition`] and `Vec<u8>`
//! also support the synchronous contract.
//! With `std`, `host::FileDevice` is a host image file or disk device, with
//! the block-device contract of each enabled mode.

#![no_std]
#![allow(async_fn_in_trait)]
#![deny(missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]

#[cfg(feature = "alloc")]
extern crate alloc;
#[cfg(feature = "std")]
extern crate std;

#[cfg(any(feature = "async", all(feature = "sync", feature = "alloc")))]
mod block_poll;
#[cfg(any(feature = "sync", feature = "async"))]
#[macro_use]
mod byte_view;
#[cfg(feature = "alloc")]
mod cache;
mod device;
mod error;
mod geometry;
#[cfg(feature = "std")]
pub mod host;
#[cfg(all(feature = "alloc", any(feature = "sync", feature = "async")))]
mod poll_cache;
#[cfg(all(feature = "alloc", any(feature = "sync", feature = "async")))]
mod read_ahead;
mod scratch;

#[cfg(feature = "sync")]
/// Synchronous adapters.
///
/// ```rust
/// use hadris_io::ErrorKind;
/// use hadris_storage::{BlockIndex, BlockSize, MemDevice};
/// use hadris_storage::sync::BlockDevice;
///
/// let image = [7u8; 2048];
/// let mut device = MemDevice::new(&image[..], BlockSize::new(512).unwrap());
/// let mut block = [0u8; 512];
/// device.read_blocks(BlockIndex::new(3), &mut block).unwrap();
/// assert_eq!(block, [7; 512]);
/// let err = device.write_blocks(BlockIndex::new(0), &block).unwrap_err();
/// assert_eq!(err.kind(), ErrorKind::ReadOnly);
/// ```
pub mod sync;

#[cfg(any(feature = "sync", feature = "async"))]
#[doc(hidden)]
pub use byte_view::ByteCursor;
#[cfg(feature = "alloc")]
pub use cache::BlockCache;
pub use device::{MemBuffer, MemDevice, Partition, ReadOnly};
pub use error::StreamDeviceError;
pub use geometry::{BlockCount, BlockGeometry, BlockIndex, BlockRange, BlockSize};

/// Common async device operations and explicit Send guarantees.
#[cfg(feature = "async")]
pub mod async_;

/// Compiles the README's Rust examples as doctests.
#[cfg(all(doctest, feature = "std", feature = "sync"))]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
