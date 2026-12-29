use crate::{ApfsError, Result};

pub(crate) const ATTRIBUTE: &str = "com.apple.decmpfs";
pub(crate) const HEADER_SIZE: usize = 16;
#[cfg(any(feature = "compression", feature = "write"))]
pub(crate) const RESOURCE_FORK: &str = "com.apple.ResourceFork";

#[derive(Debug, Clone, Copy)]
pub(crate) struct Header {
    pub(crate) size: u64,
    #[cfg(feature = "compression")]
    method: u32,
}

impl Header {
    pub(crate) fn parse(bytes: &[u8; HEADER_SIZE]) -> Result<Self> {
        if &bytes[..4] != b"fpmc" {
            return Err(invalid());
        }
        Ok(Self {
            size: u64::from_le_bytes(crate::types::take(bytes, 8)?),
            #[cfg(feature = "compression")]
            method: crate::types::le_u32(bytes, 4)?,
        })
    }

    #[cfg(feature = "compression")]
    pub(crate) fn encoding(self) -> Result<(Codec, Layout)> {
        hadris_decmpfs::encoding(self.method, cfg!(feature = "lzfse"))
            .ok_or(ApfsError::Unsupported("decmpfs compression method"))
    }
}

pub(crate) const fn invalid() -> ApfsError {
    ApfsError::InvalidValue("decmpfs data")
}

#[cfg(feature = "compression")]
pub(crate) use hadris_decmpfs::{CHUNK_SIZE, Codec, Layout};
