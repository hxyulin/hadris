//! Read-only Apple UDIF disk images.
//!
//! Open a device with one-byte blocks through `sync::open` or `async_::open`.
//! The resulting device exposes 512-byte sectors, including any partition map.
//! Both modes need an allocator and work without `std`.
//! ADC and zlib are always available with either mode. Default features
//! also enable `bzip2`, `xz` (LZMA2) and `lzfse`. Only `lzfse` requires `std`.
//!
//! ```no_run
//! # #[cfg(all(feature = "std", feature = "sync"))]
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! use hadris_storage::{BlockIndex, BlockSize, host::FileDevice, sync::BlockDevice};
//!
//! let file = FileDevice::open_with_block_size("disk.dmg", BlockSize::new(1).unwrap())?;
//! let mut disk = hadris_dmg::sync::open(file)?;
//! let mut sector = [0; 512];
//! disk.read_blocks(BlockIndex::new(0), &mut sector)?;
//! # Ok(())
//! # }
//! # #[cfg(not(all(feature = "std", feature = "sync")))]
//! # fn main() {}
//! ```

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]

extern crate alloc;

use hadris_io::ErrorKind;

#[cfg(any(feature = "sync", feature = "async"))]
mod codec;
#[cfg(any(feature = "sync", feature = "async"))]
mod device;
#[cfg(any(feature = "sync", feature = "async"))]
mod map;
#[cfg(any(feature = "sync", feature = "async"))]
pub use device::Dmg;

const SECTOR: u64 = 512;
#[cfg(any(feature = "sync", feature = "async"))]
const MAX_PLIST: u64 = 16 << 20;

fn be32(data: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(
        data[offset..offset + 4]
            .try_into()
            .expect("fixed-size field"),
    )
}

fn be64(data: &[u8], offset: usize) -> u64 {
    u64::from_be_bytes(
        data[offset..offset + 8]
            .try_into()
            .expect("fixed-size field"),
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Checksum {
    None,
    Crc32(u32),
    Unknown,
}

impl Checksum {
    fn parse(bytes: &[u8], at: usize) -> Self {
        match (be32(bytes, at), be32(bytes, at + 4)) {
            (0, 0) => Self::None,
            (2, 32) => Self::Crc32(be32(bytes, at + 8)),
            _ => Self::Unknown,
        }
    }
}

/// Geometry and metadata offsets of a single-segment UDIF v4 disk image.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Trailer {
    data_crc: Checksum,
    master_crc: Checksum,
    sectors: u64,
    data_offset: u64,
    data_len: u64,
    plist_offset: u64,
    plist_len: u64,
}

impl Trailer {
    /// Checks the final 512 bytes of a file of length `file_len` in bytes.
    /// The block maps and data checksums are not inspected.
    ///
    /// # Errors
    ///
    /// Returns `NotRecognized` for a missing signature, `Unsupported` for other
    /// versions, segments or legacy resource forks, and `Corrupt` for bad ranges.
    pub fn parse(bytes: &[u8; 512], file_len: u64) -> Result<Self, ErrorKind> {
        if &bytes[..4] != b"koly" {
            return Err(ErrorKind::NotRecognized);
        }
        if be32(bytes, 4) != 4
            || !matches!((be32(bytes, 56), be32(bytes, 60)), (0, 0) | (1, 1))
            || be64(bytes, 16) != 0
            || be64(bytes, 48) != 0
        {
            return Err(ErrorKind::Unsupported);
        }
        let trailer = Self {
            data_crc: Checksum::parse(bytes, 80),
            master_crc: Checksum::parse(bytes, 352),
            sectors: be64(bytes, 492),
            data_offset: be64(bytes, 24),
            data_len: be64(bytes, 32),
            plist_offset: be64(bytes, 216),
            plist_len: be64(bytes, 224),
        };
        let end = file_len.checked_sub(SECTOR).ok_or(ErrorKind::Corrupt)?;
        if be32(bytes, 8) != 512
            || trailer.sectors == 0
            || trailer.sectors > u64::MAX / SECTOR
            || trailer.plist_len == 0
            || trailer
                .data_offset
                .checked_add(trailer.data_len)
                .is_none_or(|n| n > trailer.plist_offset)
            || trailer
                .plist_offset
                .checked_add(trailer.plist_len)
                .is_none_or(|n| n > end)
        {
            return Err(ErrorKind::Corrupt);
        }
        Ok(trailer)
    }

    /// Number of logical 512-byte sectors in the decoded disk.
    pub const fn sector_count(self) -> u64 {
        self.sectors
    }
}

#[cfg(feature = "sync")]
#[cfg_attr(docsrs, doc(cfg(feature = "sync")))]
pub mod sync {
    //! Blocking disk image access.
    use hadris_storage::sync::BlockDevice;
    macro_rules! io_transform {
        ($($item:tt)*) => { hadris_macros::strip_async! { $($item)* } };
    }
    include!("open.rs");
}

#[cfg(feature = "async")]
#[cfg_attr(docsrs, doc(cfg(feature = "async")))]
pub mod async_ {
    //! Asynchronous disk image access.
    pub use crate::device::ReadState;
    use hadris_storage::async_::BlockDevice;
    macro_rules! io_transform {
        ($($item:tt)*) => { $($item)* };
    }
    include!("open.rs");
}

#[cfg(all(doctest, feature = "std", feature = "sync"))]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
