//! Read-only HFS+ and HFSX volumes. Mount a volume or partition with
//! `sync::HfsPlusFs::mount` or `async_::HfsPlusFs::mount` and use the
//! corresponding `hadris_fs` filesystem trait. Both modes require an allocator.
//! The catalog is indexed at mount. File contents are read on demand.

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]

extern crate alloc;

use hadris_fs::ErrorKind;

#[cfg(any(feature = "sync", feature = "async"))]
mod catalog;

fn u16be(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}

fn u32be(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().expect("four-byte field"))
}

/// Checks the primary volume header at byte 1024 against the volume length.
/// Returns whether this is an HFSX volume. The catalog is not read.
///
/// # Errors
///
/// Returns `NotRecognized` for other signatures, `Unsupported` for an unknown
/// version and `Corrupt` for impossible allocation geometry.
pub fn check_header(header: &[u8; 512], bytes: u64) -> Result<bool, ErrorKind> {
    let hfsx = match &header[..2] {
        b"H+" => false,
        b"HX" => true,
        _ => return Err(ErrorKind::NotRecognized),
    };
    if u16be(header, 2) != if hfsx { 5 } else { 4 } {
        return Err(ErrorKind::Unsupported);
    }
    let size = u32be(header, 40);
    let blocks = u32be(header, 44);
    let len = u64::from(size) * u64::from(blocks);
    if size < 512
        || !size.is_power_of_two()
        || !(2048..=bytes).contains(&len)
        || u32be(header, 48) > blocks
    {
        return Err(ErrorKind::Corrupt);
    }
    Ok(hfsx)
}

/// Blocking filesystem access.
#[cfg(feature = "sync")]
#[cfg_attr(docsrs, doc(cfg(feature = "sync")))]
pub mod sync {
    use hadris_fs::sync::FileSystem;
    use hadris_storage::sync::{BlockDevice, read_bytes};

    macro_rules! io_transform {
        ($($item:tt)*) => { hadris_macros::strip_async! { $($item)* } };
    }
    include!("driver.rs");
}

/// Asynchronous filesystem access for local and Send devices.
#[cfg(feature = "async")]
#[cfg_attr(docsrs, doc(cfg(feature = "async")))]
pub mod async_ {
    use hadris_fs::async_::FileSystem;
    use hadris_storage::async_::{BlockDevice, read_bytes};

    macro_rules! io_transform {
        ($($item:tt)*) => { $($item)* };
    }
    include!("driver.rs");

    hadris_fs::__forward_filesystem! {
        send HfsPlusFs<D: hadris_storage::async_::SendBlockDevice> as hadris_fs::async_::SendFileSystem { read }
    }
    hadris_fs::__forward_filesystem! {
        shims HfsPlusFs<D: BlockDevice> { read resolve write }
    }
}

#[cfg(all(doctest, feature = "std", feature = "sync"))]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
