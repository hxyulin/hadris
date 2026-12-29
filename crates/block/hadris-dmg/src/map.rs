use alloc::vec::Vec;
use base64::{Engine, engine::general_purpose::STANDARD};
use hadris_io::ErrorKind::{self, Corrupt, LimitExceeded, Unsupported};
use roxmltree::{Document, Node, ParsingOptions};

use crate::{SECTOR, Trailer, be32, be64, codec::Codec};

const MAX_CHUNK: u64 = 16 << 20;
const HEADER: usize = 204;
const RUN: usize = 40;
const END: u32 = u32::MAX;
const COMMENT: u32 = 0x7fff_fffe;

#[derive(Debug, Clone, Copy)]
pub(crate) enum Source {
    Zero,
    Skip,
    Raw(u64),
    Compressed {
        codec: Codec,
        offset: u64,
        len: usize,
    },
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Chunk {
    pub first: u64,
    pub end: u64,
    pub source: Source,
}

fn value<'a, 'input>(
    dict: Node<'a, 'input>,
    key: &str,
    tag: &str,
) -> Result<Node<'a, 'input>, ErrorKind> {
    if !dict.has_tag_name("dict") {
        return Err(Corrupt);
    }
    let mut children = dict.children().filter(Node::is_element);
    let mut found = None;
    while let Some(name) = children.next() {
        let item = children.next().ok_or(Corrupt)?;
        if !name.has_tag_name("key") {
            return Err(Corrupt);
        }
        if name.text() == Some(key) {
            if found.is_some() || !item.has_tag_name(tag) {
                return Err(Corrupt);
            }
            found = Some(item);
        }
    }
    found.ok_or(Corrupt)
}

#[derive(Debug)]
pub(crate) struct BlockMap {
    pub chunks: Vec<Chunk>,
    pub checks: Vec<(u64, u64, crate::Checksum)>,
}

pub(crate) fn parse(plist: &[u8], trailer: Trailer) -> Result<BlockMap, ErrorKind> {
    let text = core::str::from_utf8(plist).map_err(|_| Corrupt)?;
    if text.contains("<!ENTITY") {
        return Err(Unsupported);
    }
    let doc = Document::parse_with_options(
        text,
        ParsingOptions {
            allow_dtd: true,
            nodes_limit: 65_536,
            ..Default::default()
        },
    )
    .map_err(|_| Corrupt)?;
    let root = doc.root_element();
    if !root.has_tag_name("plist") {
        return Err(Corrupt);
    }
    let fork = value(
        root.first_element_child().ok_or(Corrupt)?,
        "resource-fork",
        "dict",
    )?;
    let maps = value(fork, "blkx", "array")?;
    let mut chunks = Vec::new();
    let mut checks = Vec::new();
    for dict in maps.children().filter(Node::is_element) {
        let data = value(dict, "Data", "data")?;
        let encoded: Vec<_> = data
            .text()
            .ok_or(Corrupt)?
            .bytes()
            .filter(|b| !b.is_ascii_whitespace())
            .collect();
        let bytes = STANDARD.decode(encoded).map_err(|_| Corrupt)?;
        append_map(&bytes, trailer, &mut chunks)?;
        checks.push((
            be64(&bytes, 8),
            be64(&bytes, 16),
            crate::Checksum::parse(&bytes, 64),
        ));
    }
    chunks.sort_unstable_by_key(|chunk| chunk.first);
    let mut next = 0;
    for chunk in &chunks {
        if chunk.first != next {
            return Err(Corrupt);
        }
        next = chunk.end;
    }
    if next != trailer.sectors {
        return Err(Corrupt);
    }
    Ok(BlockMap { chunks, checks })
}

fn append_map(data: &[u8], trailer: Trailer, chunks: &mut Vec<Chunk>) -> Result<(), ErrorKind> {
    if data.len() < HEADER + RUN || &data[..4] != b"mish" {
        return Err(Corrupt);
    }
    if be32(data, 4) != 1 {
        return Err(Unsupported);
    }
    let first = be64(data, 8);
    let count = be64(data, 16);
    let base = be64(data, 24);
    let (runs, remainder) = data[HEADER..].as_chunks::<RUN>();
    let (terminator, entries) = runs.split_last().ok_or(Corrupt)?;
    if first
        .checked_add(count)
        .is_none_or(|end| end > trailer.sectors)
        || !remainder.is_empty()
        || runs.len() != be32(data, 200) as usize
        || be32(terminator, 0) != END
    {
        return Err(Corrupt);
    }
    let mut next = 0;
    for run in entries {
        let kind = be32(run, 0);
        if kind == COMMENT {
            continue;
        }
        let start = be64(run, 8);
        let sectors = be64(run, 16);
        let pos = base.checked_add(be64(run, 24)).ok_or(Corrupt)?;
        let len = be64(run, 32);
        if start != next
            || sectors == 0
            || pos
                .checked_add(len)
                .is_none_or(|end| end > trailer.data_len)
        {
            return Err(Corrupt);
        }
        next = start
            .checked_add(sectors)
            .filter(|&end| end <= count)
            .ok_or(Corrupt)?;
        let offset = trailer.data_offset + pos;
        let source = match kind {
            0 if len == 0 => Source::Zero,
            2 if len == 0 => Source::Skip,
            1 if len == sectors * SECTOR => Source::Raw(offset),
            0..=2 | END => return Err(Corrupt),
            _ => {
                let codec = Codec::from_kind(kind)?;
                if len == 0 {
                    return Err(Corrupt);
                }
                if len > MAX_CHUNK || sectors * SECTOR > MAX_CHUNK {
                    return Err(LimitExceeded);
                }
                Source::Compressed {
                    codec,
                    offset,
                    len: len as usize,
                }
            }
        };
        chunks.push(Chunk {
            first: first + start,
            end: first + next,
            source,
        });
    }
    if next != count {
        return Err(Corrupt);
    }
    Ok(())
}
