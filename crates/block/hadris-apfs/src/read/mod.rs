//! Shared APFS read helpers.

mod geometry;

use hadris_storage::BlockSize;

pub use geometry::{BlockCount, BlockGeometry, BlockRange};

use crate::types::container::ContainerSuperblock;

/// An opened APFS container's static metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ContainerInfo {
    /// Block-zero container superblock.
    pub superblock: ContainerSuperblock,
}

impl ContainerInfo {
    /// Returns the APFS block geometry described by the container superblock.
    ///
    /// # Errors
    ///
    /// Returns [`ApfsError::InvalidValue`](crate::ApfsError::InvalidValue)
    /// if the superblock records a zero block size.
    pub fn geometry(&self) -> crate::Result<BlockGeometry> {
        let block_size = BlockSize::new(self.superblock.block_size)
            .ok_or(crate::ApfsError::InvalidValue("container block size"))?;
        Ok(BlockGeometry::new(
            block_size,
            BlockCount::new(self.superblock.block_count),
        ))
    }
}
