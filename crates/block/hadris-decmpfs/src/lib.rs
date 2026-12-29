//! Shared block decoders for the HFS+ and APFS readers.
#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]

#[cfg(feature = "lzfse")]
extern crate std;

/// Maximum uncompressed size of a resource fork chunk.
pub const CHUNK_SIZE: usize = 65536;

/// Malformed or inconsistent compressed data.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct Invalid;

/// Looks up a method, enabling Apple codecs only if the caller requested them.
pub fn encoding(method: u32, apple: bool) -> Option<(Codec, Layout)> {
    match method {
        1 => Some((Codec::Stored, Layout::Attribute)),
        3 => Some((Codec::Zlib, Layout::Attribute)),
        4 => Some((Codec::Zlib, Layout::ZlibFork)),
        7 if apple && cfg!(feature = "lzfse") => Some((Codec::Lzvn, Layout::Attribute)),
        8 if apple && cfg!(feature = "lzfse") => Some((Codec::Lzvn, Layout::OffsetFork)),
        9 => Some((Codec::Marked, Layout::Attribute)),
        10 => Some((Codec::Marked, Layout::OffsetFork)),
        11 if apple && cfg!(feature = "lzfse") => Some((Codec::Lzfse, Layout::Attribute)),
        12 if apple && cfg!(feature = "lzfse") => Some((Codec::Lzfse, Layout::OffsetFork)),
        _ => None,
    }
}

/// Location and indexing of compressed data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Layout {
    /// Inline content following the attribute header.
    Attribute,
    /// A resource fork with relative chunk offsets and lengths.
    ZlibFork,
    /// A resource fork with absolute chunk offsets.
    OffsetFork,
}

/// Decoder selected by the compression method.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum Codec {
    /// Verbatim bytes.
    Stored,
    /// Verbatim bytes prefixed with 0xCC.
    Marked,
    /// A zlib block or its uncompressed fallback.
    Zlib,
    /// A raw LZVN block or its uncompressed fallback.
    Lzvn,
    /// An LZFSE stream or its uncompressed fallback.
    Lzfse,
}

impl Codec {
    /// Decodes exactly one block into a fixed-size destination.
    ///
    /// # Errors
    ///
    /// Returns `Invalid` for malformed streams or an incorrect decoded length.
    pub fn decode(self, input: &[u8], output: &mut [u8]) -> Result<(), Invalid> {
        let stored = match (self, input.split_first()) {
            (Self::Stored, _) => Some(input),
            (Self::Marked, Some((0xCC, data)))
            | (Self::Lzvn, Some((0x06, data)))
            | (Self::Lzfse, Some((0xFF, data))) => Some(data),
            (Self::Zlib, Some((marker, data))) if marker & 0x0F == 0x0F => Some(data),
            _ => None,
        };
        if let Some(stored) = stored {
            if stored.len() != output.len() {
                return Err(Invalid);
            }
            output.copy_from_slice(stored);
            return Ok(());
        }
        match self {
            Self::Zlib => {
                let bytes =
                    miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(input, output.len())
                        .map_err(|_| Invalid)?;
                if bytes.len() != output.len() {
                    return Err(Invalid);
                }
                output.copy_from_slice(&bytes);
                Ok(())
            }
            #[cfg(feature = "lzfse")]
            Self::Lzvn | Self::Lzfse => self.decode_apple(input, output),
            _ => Err(Invalid),
        }
    }

    #[cfg(feature = "lzfse")]
    fn decode_apple(self, mut input: &[u8], output: &mut [u8]) -> Result<(), Invalid> {
        use std::io::Read;

        let mut decoder = lzfse_rust::LzfseRingDecoder::default();
        let output_len = output.len();
        let mut sink = output;
        let consumed = if matches!(self, Self::Lzvn) {
            let mut header = *b"bvxn\0\0\0\0\0\0\0\0";
            header[4..8].copy_from_slice(&(output_len as u32).to_le_bytes());
            header[8..12].copy_from_slice(&(input.len() as u32).to_le_bytes());
            let mut framed = (&header[..]).chain(input).chain(&b"bvx$"[..]);
            let (read, _) = decoder
                .decode(&mut framed, &mut sink)
                .map_err(|_| Invalid)?;
            read == (input.len() + 16) as u64
        } else {
            let len = input.len() as u64;
            let (read, _) = decoder.decode(&mut input, &mut sink).map_err(|_| Invalid)?;
            read == len
        };
        if !consumed || !sink.is_empty() {
            return Err(Invalid);
        }
        Ok(())
    }
}

/// Validated chunk table bounds within a resource fork.
#[derive(Clone, Copy, Debug)]
pub struct Table {
    chunks: u64,
    table: u64,
    base: u64,
    first: u64,
    end: u64,
}

/// Locates the resource containing the zlib chunk table.
///
/// # Errors
///
/// Rejects ranges outside the resource fork.
pub fn zlib_resource(header: [u8; 16], size: u64) -> Result<core::ops::Range<u64>, Invalid> {
    let offset = u64::from(u32::from_be_bytes(
        header[..4].try_into().map_err(|_| Invalid)?,
    ));
    let length = u64::from(u32::from_be_bytes(
        header[8..12].try_into().map_err(|_| Invalid)?,
    ));
    if offset < 16 || length < 8 || offset + length > size {
        return Err(Invalid);
    }
    Ok(offset..offset + length)
}

impl Table {
    /// Parses a table of absolute little-endian chunk offsets.
    ///
    /// # Errors
    ///
    /// Rejects tables outside the fork or overlapping their payload.
    pub fn offsets(first: [u8; 4], chunks: u64, size: u64) -> Result<Self, Invalid> {
        let first = u64::from(u32::from_le_bytes(first));
        if first < chunks.saturating_add(1).saturating_mul(4) || first > size {
            return Err(Invalid);
        }
        Ok(Self {
            chunks,
            table: 0,
            base: 0,
            first,
            end: size,
        })
    }

    /// Parses the zlib table in a resource returned by `zlib_resource`.
    ///
    /// # Errors
    ///
    /// Rejects inconsistent sizes and chunk counts.
    pub fn zlib(
        resource: core::ops::Range<u64>,
        head: [u8; 8],
        chunks: u64,
    ) -> Result<Self, Invalid> {
        let base = resource.start.checked_add(4).ok_or(Invalid)?;
        let length = u64::from(u32::from_be_bytes(
            head[..4].try_into().map_err(|_| Invalid)?,
        ));
        let end = base.checked_add(length).ok_or(Invalid)?;
        let count = u64::from(u32::from_le_bytes(
            head[4..].try_into().map_err(|_| Invalid)?,
        ));
        if end > resource.end || count != chunks || 4 + count * 8 > length {
            return Err(Invalid);
        }
        let table = base + 4;
        Ok(Self {
            chunks,
            table,
            base,
            first: table + chunks * 8,
            end,
        })
    }

    /// Returns the byte offset of the eight-byte pair describing a chunk.
    ///
    /// # Errors
    ///
    /// Rejects offsets outside the table.
    pub fn entry(self, index: u64) -> Result<u64, Invalid> {
        if index >= self.chunks {
            return Err(Invalid);
        }
        let step = if self.base == 0 { 4 } else { 8 };
        Ok(self.table + index * step)
    }

    /// Returns the encoded byte range of one chunk.
    ///
    /// # Errors
    ///
    /// Rejects empty, oversized and out-of-bounds chunks.
    pub fn range(self, pair: [u8; 8]) -> Result<core::ops::Range<u64>, Invalid> {
        let a = u64::from(u32::from_le_bytes(
            pair[..4].try_into().map_err(|_| Invalid)?,
        ));
        let b = u64::from(u32::from_le_bytes(
            pair[4..].try_into().map_err(|_| Invalid)?,
        ));
        let from = self.base.checked_add(a).ok_or(Invalid)?;
        let to = if self.base == 0 {
            b
        } else {
            from.checked_add(b).ok_or(Invalid)?
        };
        if from < self.first || to > self.end || to <= from || to - from > CHUNK_SIZE as u64 + 1 {
            return Err(Invalid);
        }
        Ok(from..to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offsets_allow_padding_after_the_last_entry() {
        let table = Table::offsets(16u32.to_le_bytes(), 1, 24).unwrap();
        assert_eq!(table.entry(0).unwrap(), 0);
        assert!(table.entry(1).is_err());
        assert_eq!(table.range([16, 0, 0, 0, 24, 0, 0, 0]).unwrap(), 16..24);
    }
}

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
