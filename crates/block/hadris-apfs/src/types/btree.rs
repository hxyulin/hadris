//! Minimal APFS B-tree node parsing.

use crate::types::object::{ObjectHeader, ObjectType};
use crate::types::{le_u32, le_u64};

/// Tree flag: a key can be stored without its value.
#[cfg(feature = "alloc")]
pub(crate) const BTREE_ALLOW_GHOSTS: u32 = 0x4;
/// Value offset of an entry stored without its value.
#[cfg(feature = "alloc")]
const NO_VALUE: usize = u16::MAX as usize;

/// Parsed B-tree fixed info (`btree_info_fixed_t`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct BTreeInfoFixed {
    /// B-tree flags.
    pub flags: u32,
    /// Node size in bytes.
    pub node_size: u32,
    /// Fixed key size, or zero for variable keys.
    pub key_size: u32,
    /// Fixed value size, or zero for variable values.
    pub value_size: u32,
}

/// Parsed B-tree info trailer (`btree_info_t`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct BTreeInfo {
    /// Static tree information.
    pub fixed: BTreeInfoFixed,
    /// Longest key ever stored.
    pub longest_key: u32,
    /// Longest value ever stored.
    pub longest_value: u32,
    /// Number of keys in the tree.
    pub key_count: u64,
    /// Number of nodes in the tree.
    pub node_count: u64,
}

impl BTreeInfo {
    /// Size of `btree_info_t`.
    pub const SIZE: usize = 40;

    /// Parses B-tree info from bytes.
    ///
    /// # Errors
    ///
    /// Returns [`crate::ApfsError::InputTooSmall`] if the B-tree info trailer is
    /// truncated.
    pub fn parse(data: &[u8]) -> crate::Result<Self> {
        Ok(Self {
            fixed: BTreeInfoFixed {
                flags: le_u32(data, 0)?,
                node_size: le_u32(data, 4)?,
                key_size: le_u32(data, 8)?,
                value_size: le_u32(data, 12)?,
            },
            longest_key: le_u32(data, 16)?,
            longest_value: le_u32(data, 20)?,
            key_count: le_u64(data, 24)?,
            node_count: le_u64(data, 32)?,
        })
    }
}

/// Parsed fixed-size B-tree entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct FixedEntry<'a> {
    /// Key bytes.
    pub key: &'a [u8],
    /// Value bytes.
    pub value: &'a [u8],
}

/// Owned B-tree key/value entry independent of the backing block lifetime.
#[cfg(feature = "alloc")]
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct OwnedEntry {
    /// Key bytes.
    pub key: alloc::vec::Vec<u8>,
    /// Value bytes.
    pub value: alloc::vec::Vec<u8>,
}

/// Owned B-tree node block.
#[cfg(feature = "alloc")]
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct OwnedBTreeNode {
    data: alloc::vec::Vec<u8>,
    headerless: bool,
}

#[cfg(feature = "alloc")]
impl OwnedBTreeNode {
    /// Creates an owned node from a full APFS block and validates it parses as a B-tree node.
    ///
    /// # Errors
    ///
    /// Returns an error if the block has the wrong object type or a truncated B-tree
    /// header. The input buffer is dropped on failure.
    pub fn parse(data: alloc::vec::Vec<u8>) -> crate::Result<Self> {
        BTreeNode::parse(&data)?;
        Ok(Self {
            data,
            headerless: false,
        })
    }

    /// Creates an owned node whose object header is absent (`OMAP_VAL_NOHEADER`).
    /// The first 32 bytes are not interpreted and no object type is required.
    ///
    /// # Errors
    ///
    /// Returns [`crate::ApfsError::InputTooSmall`] if the headerless node is
    /// truncated. The input buffer is dropped on failure.
    pub fn parse_headerless(data: alloc::vec::Vec<u8>) -> crate::Result<Self> {
        BTreeNode::parse_headerless(&data)?;
        Ok(Self {
            data,
            headerless: true,
        })
    }

    /// Borrows the parsed B-tree node header and backing bytes.
    ///
    /// # Errors
    ///
    /// Propagates B-tree header parsing errors. Nodes created by the validating
    /// constructors retain unchanged bytes, so they remain parseable.
    pub fn node(&self) -> crate::Result<BTreeNode<'_>> {
        if self.headerless {
            BTreeNode::parse_headerless(&self.data)
        } else {
            BTreeNode::parse(&self.data)
        }
    }

    /// Returns the backing APFS block bytes.
    pub fn block(&self) -> &[u8] {
        &self.data
    }

    /// Returns whether this node is a root node.
    ///
    /// # Errors
    ///
    /// Propagates B-tree header parsing errors from [`Self::node`].
    pub fn is_root(&self) -> crate::Result<bool> {
        Ok(self.node()?.is_root())
    }

    /// Returns whether this node is a leaf node.
    ///
    /// # Errors
    ///
    /// Propagates B-tree header parsing errors from [`Self::node`].
    pub fn is_leaf(&self) -> crate::Result<bool> {
        Ok(self.node()?.is_leaf())
    }

    /// Parses the root-node B-tree info trailer.
    ///
    /// # Errors
    ///
    /// Returns an error if the node is not a root or the B-tree info trailer is
    /// truncated. Header parsing errors propagate.
    pub fn tree_info(&self) -> crate::Result<BTreeInfo> {
        self.node()?.tree_info()
    }

    /// Returns owned entries from this node.
    ///
    /// # Errors
    ///
    /// Returns an error for missing fixed-size root information, invalid key or value
    /// sizes, truncated tables or records, or overflowing offsets. Node-header
    /// parsing errors propagate.
    pub fn owned_entries(
        &self,
        root_info: Option<BTreeInfo>,
    ) -> crate::Result<alloc::vec::Vec<OwnedEntry>> {
        let node = self.node()?;
        let entries = if node.has_fixed_kv() {
            let info = match root_info {
                Some(info) => info,
                None => node.tree_info()?,
            };
            node.fixed_entries(info)?
        } else {
            node.variable_entries()?
        };
        let mut owned = alloc::vec::Vec::new();
        owned
            .try_reserve_exact(entries.len())
            .map_err(|_| crate::ApfsError::InvalidValue("B-tree entry allocation"))?;
        for entry in entries {
            let mut key = alloc::vec::Vec::new();
            key.try_reserve_exact(entry.key.len())
                .map_err(|_| crate::ApfsError::InvalidValue("B-tree key allocation"))?;
            key.extend_from_slice(entry.key);
            let mut value = alloc::vec::Vec::new();
            value
                .try_reserve_exact(entry.value.len())
                .map_err(|_| crate::ApfsError::InvalidValue("B-tree value allocation"))?;
            value.extend_from_slice(entry.value);
            owned.push(OwnedEntry { key, value });
        }
        Ok(owned)
    }
}

/// Parsed B-tree node header plus backing bytes.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct BTreeNode<'a> {
    /// Common object header.
    pub object: ObjectHeader,
    /// Node flags.
    pub flags: u16,
    /// Child levels below this node.
    pub level: u16,
    /// Number of keys.
    pub key_count: u32,
    /// Node payload bytes after the fixed header.
    pub data: &'a [u8],
    /// Table-of-contents offset within [`Self::data`].
    pub table_offset: u16,
    /// Table-of-contents length in bytes.
    pub table_length: u16,
}

impl<'a> BTreeNode<'a> {
    /// Parses a B-tree node from a full APFS block.
    ///
    /// # Errors
    ///
    /// Returns an error if the block has the wrong object type or a truncated B-tree
    /// header.
    pub fn parse(block: &'a [u8]) -> crate::Result<Self> {
        Self::parse_with(block, true)
    }

    /// Parses a B-tree node stored without an object header
    /// (`OMAP_VAL_NOHEADER`), as used by sealed volumes.
    ///
    /// # Errors
    ///
    /// Returns [`crate::ApfsError::InputTooSmall`] if the headerless B-tree header is
    /// truncated.
    pub fn parse_headerless(block: &'a [u8]) -> crate::Result<Self> {
        Self::parse_with(block, false)
    }

    fn parse_with(block: &'a [u8], require_header: bool) -> crate::Result<Self> {
        let object = ObjectHeader::parse(block)?;
        let kind = object.kind();
        if require_header
            && kind != ObjectType::BTreeRoot as u16
            && kind != ObjectType::BTreeNode as u16
        {
            return Err(crate::ApfsError::InvalidValue("B-tree node object type"));
        }
        Ok(Self {
            object,
            flags: u16::from_le_bytes(crate::types::take(block, 32)?),
            level: u16::from_le_bytes(crate::types::take(block, 34)?),
            key_count: le_u32(block, 36)?,
            table_offset: u16::from_le_bytes(crate::types::take(block, 40)?),
            table_length: u16::from_le_bytes(crate::types::take(block, 42)?),
            data: block.get(56..).ok_or(crate::ApfsError::InputTooSmall)?,
        })
    }

    /// Returns whether this node is a root node.
    pub const fn is_root(&self) -> bool {
        self.flags & 1 != 0
    }
    /// Returns whether this node is a leaf node.
    pub const fn is_leaf(&self) -> bool {
        self.flags & 2 != 0
    }
    /// Returns whether this node uses fixed-size keys and values.
    pub const fn has_fixed_kv(&self) -> bool {
        self.flags & 4 != 0
    }

    /// Parses the root-node B-tree info trailer.
    ///
    /// # Errors
    ///
    /// Returns [`crate::ApfsError::InvalidValue`] for a non-root node, or
    /// [`crate::ApfsError::InputTooSmall`] for a truncated info trailer.
    pub fn tree_info(&self) -> crate::Result<BTreeInfo> {
        if !self.is_root() {
            return Err(crate::ApfsError::InvalidValue("B-tree info on non-root"));
        }
        let start = self
            .data
            .len()
            .checked_sub(BTreeInfo::SIZE)
            .ok_or(crate::ApfsError::InputTooSmall)?;
        BTreeInfo::parse(&self.data[start..])
    }

    /// Iterates fixed-size entries using the supplied root tree info.
    ///
    /// In a tree that allows ghosts, a leaf entry stored without a value has an
    /// empty one.
    ///
    /// # Errors
    ///
    /// Returns an error if the node or supplied info does not describe fixed-size
    /// entries, a table or record is truncated, or an offset overflows.
    #[cfg(feature = "alloc")]
    pub fn fixed_entries(&self, info: BTreeInfo) -> crate::Result<alloc::vec::Vec<FixedEntry<'a>>> {
        if !self.has_fixed_kv() || info.fixed.key_size == 0 || info.fixed.value_size == 0 {
            return Err(crate::ApfsError::InvalidValue(
                "variable-size B-tree entries",
            ));
        }
        // Index values are 8-byte child object identifiers.
        let value_size = if self.is_leaf() {
            info.fixed.value_size as usize
        } else {
            8
        };
        let ghosts = self.is_leaf() && info.fixed.flags & BTREE_ALLOW_GHOSTS != 0;
        self.entries(Some((info.fixed.key_size as usize, value_size)), ghosts)
    }

    /// Iterates variable-size entries from this node.
    ///
    /// # Errors
    ///
    /// Returns an error if the table or a key/value record lies outside the node, or
    /// an offset overflows.
    #[cfg(feature = "alloc")]
    pub fn variable_entries(&self) -> crate::Result<alloc::vec::Vec<FixedEntry<'a>>> {
        self.entries(None, false)
    }

    #[cfg(feature = "alloc")]
    fn entries(
        &self,
        fixed: Option<(usize, usize)>,
        ghosts: bool,
    ) -> crate::Result<alloc::vec::Vec<FixedEntry<'a>>> {
        use crate::ApfsError::{AddressOverflow, InputTooSmall, InvalidValue};

        let toc_start = usize::from(self.table_offset);
        let toc_end = toc_start
            .checked_add(usize::from(self.table_length))
            .ok_or(AddressOverflow)?;
        let trailer = if self.is_root() { BTreeInfo::SIZE } else { 0 };
        let payload_end = self.data.len().checked_sub(trailer).ok_or(InputTooSmall)?;
        if toc_end > payload_end {
            return Err(InputTooSmall);
        }
        let width = if fixed.is_some() { 4 } else { 8 };
        let count = self.key_count as usize;
        let toc = self.data.get(toc_start..toc_end).ok_or(InputTooSmall)?;
        if count > toc.len() / width {
            return Err(InputTooSmall);
        }
        let available_payload = payload_end - toc_end;
        let mut entries = alloc::vec::Vec::new();
        entries
            .try_reserve_exact(count)
            .map_err(|_| InvalidValue("B-tree entry allocation"))?;
        let mut ranges = alloc::vec::Vec::new();
        ranges
            .try_reserve_exact(count.saturating_mul(2))
            .map_err(|_| InvalidValue("B-tree range allocation"))?;
        let mut total_bytes = 0usize;
        for entry in toc.chunks_exact(width).take(count) {
            let field = |at| {
                crate::types::take(entry, at)
                    .map(u16::from_le_bytes)
                    .map(usize::from)
            };
            let key_off = field(0)?;
            let (key_len, value_off, value_len) = match fixed {
                Some((key, value)) => (key, field(2)?, value),
                None => (field(2)?, field(4)?, field(6)?),
            };
            let key_start = toc_end.checked_add(key_off).ok_or(AddressOverflow)?;
            let key_end = key_start.checked_add(key_len).ok_or(AddressOverflow)?;
            if key_end > payload_end {
                return Err(InputTooSmall);
            }
            let key = self.data.get(key_start..key_end).ok_or(InputTooSmall)?;
            total_bytes = total_bytes.checked_add(key_len).ok_or(AddressOverflow)?;
            if total_bytes > available_payload {
                return Err(InvalidValue("B-tree entries exceed node payload"));
            }
            if key_len > 0 {
                ranges.push((key_start, key_end));
            }
            if ghosts && value_off == NO_VALUE {
                entries.push(FixedEntry { key, value: &[] });
                continue;
            }
            let value_start = payload_end.checked_sub(value_off).ok_or(InputTooSmall)?;
            let value_end = value_start.checked_add(value_len).ok_or(AddressOverflow)?;
            if value_start < toc_end || value_end > payload_end {
                return Err(InputTooSmall);
            }
            let value = self.data.get(value_start..value_end).ok_or(InputTooSmall)?;
            total_bytes = total_bytes.checked_add(value_len).ok_or(AddressOverflow)?;
            if total_bytes > available_payload {
                return Err(InvalidValue("B-tree entries exceed node payload"));
            }
            if value_len > 0 {
                ranges.push((value_start, value_end));
            }
            entries.push(FixedEntry { key, value });
        }
        ranges.sort_unstable();
        for pair in ranges.windows(2) {
            if pair[0].1 > pair[1].0 {
                return Err(InvalidValue("overlapping B-tree entry ranges"));
            }
        }
        Ok(entries)
    }
}

#[cfg(all(test, feature = "alloc"))]
mod tests {
    use super::*;

    fn node(flags: u16, key_count: u32, table_length: u16, len: usize) -> alloc::vec::Vec<u8> {
        let mut block = alloc::vec![0_u8; len];
        block[24..26].copy_from_slice(&(ObjectType::BTreeNode as u16).to_le_bytes());
        block[32..34].copy_from_slice(&flags.to_le_bytes());
        block[36..40].copy_from_slice(&key_count.to_le_bytes());
        block[42..44].copy_from_slice(&table_length.to_le_bytes());
        block
    }

    #[test]
    fn oversized_key_count_is_rejected() {
        let block = node(0, u32::MAX, 8, 4096);
        let parsed = BTreeNode::parse(&block).unwrap();
        assert_eq!(
            parsed.variable_entries().unwrap_err(),
            crate::ApfsError::InputTooSmall
        );
        let info = BTreeInfo {
            fixed: BTreeInfoFixed {
                flags: 0,
                node_size: 4096,
                key_size: 16,
                value_size: 16,
            },
            longest_key: 16,
            longest_value: 16,
            key_count: 0,
            node_count: 1,
        };
        let block = node(4, u32::MAX, 8, 4096);
        let parsed = BTreeNode::parse(&block).unwrap();
        assert_eq!(
            parsed.fixed_entries(info).unwrap_err(),
            crate::ApfsError::InputTooSmall
        );
    }

    #[test]
    fn a_ghost_entry_has_no_value() {
        let mut block = node(6, 1, 4, 4096);
        block[56..60].copy_from_slice(&[0, 0, 0xff, 0xff]);
        block[60..76].copy_from_slice(&[1; 16]);
        let parsed = BTreeNode::parse(&block).unwrap();
        let mut info = BTreeInfo {
            fixed: BTreeInfoFixed {
                flags: BTREE_ALLOW_GHOSTS,
                node_size: 4096,
                key_size: 16,
                value_size: 8,
            },
            longest_key: 16,
            longest_value: 8,
            key_count: 1,
            node_count: 2,
        };
        let entries = parsed.fixed_entries(info).unwrap();
        assert_eq!(entries[0].key, [1; 16]);
        assert!(entries[0].value.is_empty());
        info.fixed.flags = 0;
        assert_eq!(
            parsed.fixed_entries(info).unwrap_err(),
            crate::ApfsError::InputTooSmall
        );
    }

    #[test]
    fn non_root_fixed_node_uses_supplied_root_info() {
        let mut block = node(6, 1, 4, 4096);
        block[56..60].copy_from_slice(&[0, 0, 16, 0]);
        block[60..76].copy_from_slice(&[1; 16]);
        let end = block.len();
        block[end - 16..].copy_from_slice(&[2; 16]);
        let info = BTreeInfo {
            fixed: BTreeInfoFixed {
                flags: 0,
                node_size: 4096,
                key_size: 16,
                value_size: 16,
            },
            longest_key: 16,
            longest_value: 16,
            key_count: 1,
            node_count: 2,
        };
        let parsed = OwnedBTreeNode::parse(block).unwrap();
        assert!(parsed.tree_info().is_err());
        let entries = parsed.owned_entries(Some(info)).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].key, [1; 16]);
        assert_eq!(entries[0].value, [2; 16]);
        assert!(parsed.owned_entries(None).is_err());
    }

    #[test]
    fn repeated_and_overlapping_variable_entries_are_rejected() {
        let count = 2048u32;
        let toc_len = (count as usize * 8) as u16;
        let mut block = node(2, count, toc_len, 65536);
        let payload_len = (block.len() - 56 - toc_len as usize) as u16;
        for i in 0..count as usize {
            let at = 56 + i * 8;
            block[at..at + 2].copy_from_slice(&0u16.to_le_bytes());
            block[at + 2..at + 4].copy_from_slice(&payload_len.to_le_bytes());
            block[at + 4..at + 6].copy_from_slice(&payload_len.to_le_bytes());
            block[at + 6..at + 8].copy_from_slice(&payload_len.to_le_bytes());
        }
        let parsed = BTreeNode::parse(&block).unwrap();
        assert!(matches!(
            parsed.variable_entries().unwrap_err(),
            crate::ApfsError::InvalidValue(_)
        ));
        let owned = OwnedBTreeNode::parse(block).unwrap();
        assert!(matches!(
            owned.owned_entries(None).unwrap_err(),
            crate::ApfsError::InvalidValue(_)
        ));

        // Even two small entries whose aggregate size fits in the node must not overlap.
        let mut small = node(2, 2, 16, 4096);
        for i in 0..2 {
            let at = 56 + i * 8;
            small[at..at + 2].copy_from_slice(&0u16.to_le_bytes());
            small[at + 2..at + 4].copy_from_slice(&16u16.to_le_bytes());
            small[at + 4..at + 6].copy_from_slice(&((16 * (i + 1)) as u16).to_le_bytes());
            small[at + 6..at + 8].copy_from_slice(&16u16.to_le_bytes());
        }
        assert!(matches!(
            BTreeNode::parse(&small)
                .unwrap()
                .variable_entries()
                .unwrap_err(),
            crate::ApfsError::InvalidValue(_)
        ));
    }

    #[test]
    fn overlapping_fixed_entries_and_trailer_overruns_are_rejected() {
        let info = BTreeInfo {
            fixed: BTreeInfoFixed {
                flags: 0,
                node_size: 4096,
                key_size: 16,
                value_size: 16,
            },
            longest_key: 16,
            longest_value: 16,
            key_count: 2,
            node_count: 1,
        };
        let mut block = node(6, 2, 8, 4096);
        block[56..60].copy_from_slice(&[0, 0, 16, 0]);
        block[60..64].copy_from_slice(&[8, 0, 32, 0]);
        assert!(matches!(
            BTreeNode::parse(&block)
                .unwrap()
                .fixed_entries(info)
                .unwrap_err(),
            crate::ApfsError::InvalidValue(_)
        ));

        // Root node value overlapping the BTreeInfo trailer must be rejected.
        let mut root = node(3, 1, 8, 4096);
        root[56..58].copy_from_slice(&0u16.to_le_bytes());
        root[58..60].copy_from_slice(&8u16.to_le_bytes());
        root[60..62].copy_from_slice(&8u16.to_le_bytes());
        root[62..64].copy_from_slice(&24u16.to_le_bytes());
        assert_eq!(
            BTreeNode::parse(&root)
                .unwrap()
                .variable_entries()
                .unwrap_err(),
            crate::ApfsError::InputTooSmall
        );
    }
}
