use core::num::NonZeroU32;

/// Size of one logical block in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BlockSize(NonZeroU32);

impl BlockSize {
    /// Creates a block size, or `None` unless `bytes` is a power of two.
    pub const fn new(bytes: u32) -> Option<Self> {
        match NonZeroU32::new(bytes) {
            Some(bytes) if bytes.is_power_of_two() => Some(Self(bytes)),
            _ => None,
        }
    }

    /// Returns the size in bytes.
    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

/// Zero-based logical block index.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BlockIndex(u64);

impl BlockIndex {
    /// The block at `index`.
    pub const fn new(index: u64) -> Self {
        Self(index)
    }

    /// Returns the index.
    pub const fn get(self) -> u64 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_sizes_that_are_not_powers_of_two() {
        assert_eq!(BlockSize::new(0), None);
        assert_eq!(BlockSize::new(1000), None);
        assert_eq!(BlockSize::new(u32::MAX), None);
        assert_eq!(BlockSize::new(1).map(BlockSize::get), Some(1));
        assert_eq!(BlockSize::new(1 << 31).map(BlockSize::get), Some(1 << 31));
    }
}
