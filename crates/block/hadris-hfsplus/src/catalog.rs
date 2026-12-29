use alloc::{collections::BTreeMap, string::String, vec::Vec};
use hadris_fs::{
    DateTime,
    ErrorKind::{self, Corrupt, InvalidHandle, Unsupported},
    FileType, Metadata, Name, NodeId, Owner, Permissions,
};
use icu_casemap::CaseMapperBorrowed;
use icu_normalizer::DecomposingNormalizerBorrowed;

use crate::{u16be, u32be};

pub(crate) const ROOT: NodeId = NodeId::new(2).unwrap();
pub(crate) type Overflow = BTreeMap<(u32, u8, u32), [u8; 64]>;

#[derive(Debug, Default)]
pub(crate) struct Fork {
    pub len: u64,
    pub spans: Vec<Span>,
}

#[derive(Debug)]
pub(crate) struct Span {
    pub disk: u64,
    pub start: u64,
    pub end: u64,
}

#[derive(Clone, Copy)]
pub(crate) struct Geometry {
    pub size: u32,
    pub blocks: u32,
    pub journaled: bool,
}

impl Geometry {
    pub fn fork(
        self,
        id: u32,
        kind: u8,
        bytes: &[u8],
        overflow: &Overflow,
    ) -> Result<Fork, ErrorKind> {
        let len = u64::from_be_bytes(bytes[..8].try_into().map_err(|_| Corrupt)?);
        let blocks = u32be(bytes, 12);
        let size = u64::from(self.size);
        if blocks > self.blocks || len > u64::from(blocks) * size {
            return Err(Corrupt);
        }
        let mut spans = Vec::new();
        let mut used = 0u32;
        let mut descriptors = &bytes[16..80];
        loop {
            let before = used;
            for extent in descriptors.as_chunks::<8>().0 {
                let start = u32be(extent, 0);
                let count = u32be(extent, 4);
                if count == 0 {
                    break;
                }
                used = used.checked_add(count).ok_or(Corrupt)?;
                if used > blocks || start.checked_add(count).is_none_or(|end| end > self.blocks) {
                    return Err(Corrupt);
                }
                spans.push(Span {
                    disk: u64::from(start) * size,
                    start: u64::from(used - count) * size,
                    end: u64::from(used) * size,
                });
            }
            if used == blocks {
                break;
            }
            if used == before {
                return Err(Corrupt);
            }
            descriptors = overflow.get(&(id, kind, used)).ok_or(Corrupt)?;
        }
        Ok(Fork { len, spans })
    }
}

pub(crate) fn overflow_record(map: &mut Overflow, record: &[u8]) -> Result<(), ErrorKind> {
    if record.len() != 76 || u16be(record, 0) != 10 {
        return Err(Corrupt);
    }
    if matches!(record[2], 0 | 0xff) {
        let key = (u32be(record, 4), record[2], u32be(record, 8));
        if map
            .insert(key, record[12..].try_into().map_err(|_| Corrupt)?)
            .is_some()
        {
            return Err(Corrupt);
        }
    }
    Ok(())
}

fn decode_name(bytes: &[u8]) -> Result<String, ErrorKind> {
    let (units, rest) = bytes.as_chunks::<2>();
    if !rest.is_empty() || units.len() > 255 {
        return Err(Corrupt);
    }
    char::decode_utf16(units.iter().copied().map(u16::from_be_bytes))
        .map(|ch| match ch {
            Ok('/') => Ok(':'),
            Ok(c) => Ok(c),
            Err(_) => Err(Corrupt),
        })
        .collect()
}

fn comparison(name: &str, sensitive: bool) -> String {
    let chars = DecomposingNormalizerBorrowed::new_nfd().normalize_iter(name.chars());
    if sensitive {
        chars.collect()
    } else {
        let map = CaseMapperBorrowed::new();
        chars.map(|c| map.simple_fold(c)).collect()
    }
}

#[derive(Debug)]
pub(crate) struct Node {
    pub parent: NodeId,
    pub meta: Metadata,
    pub data: Fork,
    pub resource: Fork,
    pub compressed: bool,
    pub compression: Option<Compression>,
}

#[derive(Debug)]
pub(crate) struct Compression {
    pub method: u32,
    pub offset: u64,
    pub len: usize,
}

impl Compression {
    pub fn encoding(&self) -> Result<(hadris_decmpfs::Codec, hadris_decmpfs::Layout), ErrorKind> {
        hadris_decmpfs::encoding(self.method, cfg!(feature = "std")).ok_or(Unsupported)
    }
}

#[derive(Debug)]
pub(crate) struct Entry {
    pub id: NodeId,
    pub name: String,
    link: Option<u32>,
}

#[derive(Default, Debug)]
pub(crate) struct Catalog {
    nodes: BTreeMap<NodeId, Node>,
    children: BTreeMap<NodeId, Vec<Entry>>,
    private: Option<NodeId>,
    pub attributes: Fork,
    pub sensitive: bool,
    pub label: String,
}

fn timestamp(data: &[u8], at: usize) -> Result<DateTime, ErrorKind> {
    DateTime::from_unix_seconds(i64::from(u32be(data, at)) - 2_082_844_800).map_err(|_| Corrupt)
}

impl Catalog {
    pub fn insert(
        &mut self,
        record: &[u8],
        geo: Geometry,
        overflow: &Overflow,
    ) -> Result<(), ErrorKind> {
        if record.len() < 10 {
            return Err(Corrupt);
        }
        let end = 8 + usize::from(u16be(record, 6)) * 2;
        if end != usize::from(u16be(record, 0)) + 2 || end + 2 > record.len() {
            return Err(Corrupt);
        }
        let data = &record[end..];
        let folder = match u16be(data, 0) {
            1 if data.len() >= 88 => true,
            2 if data.len() >= 248 => false,
            3 | 4 if end == 8 => return Ok(()),
            _ => return Err(Corrupt),
        };
        let name = decode_name(&record[8..end])?;
        let parent = NodeId::new(u64::from(u32be(record, 2))).ok_or(Corrupt)?;
        let cnid = u32be(data, 8);
        let id = NodeId::new(u64::from(cnid)).ok_or(Corrupt)?;
        let mode = u16be(data, 42);
        let kind = if folder {
            FileType::Dir
        } else {
            match mode & 0o170000 {
                0 | 0o100000 => FileType::File,
                0o120000 => FileType::Symlink,
                0o010000 => FileType::Fifo,
                0o020000 => FileType::CharDevice,
                0o060000 => FileType::BlockDevice,
                0o140000 => FileType::Socket,
                _ => return Err(Unsupported),
            }
        };
        let mut meta = Metadata::new(kind, Permissions::new(u32::from(mode & 0o7777)))
            .with_owner(Owner::new(u32be(data, 32), u32be(data, 36)))
            .with_created(timestamp(data, 12)?)
            .with_modified(timestamp(data, 16)?)
            .with_changed(timestamp(data, 20)?)
            .with_accessed(timestamp(data, 24)?);
        let fork = if folder {
            Fork::default()
        } else {
            let fork = geo.fork(cnid, 0, &data[88..168], overflow)?;
            meta = meta
                .with_len(fork.len)
                .with_allocated(u64::from(u32be(data, 100)) * u64::from(geo.size));
            fork
        };
        let node = Node {
            parent,
            meta,
            data: fork,
            resource: if folder {
                Fork::default()
            } else {
                geo.fork(cnid, 0xff, &data[168..248], overflow)?
            },
            compressed: kind.is_file() && data[41] & 0x20 != 0,
            compression: None,
        };
        if self.nodes.insert(id, node).is_some() {
            return Err(Corrupt);
        }
        if id == ROOT {
            if !folder || parent.get() != 1 || name.is_empty() || name.contains('\0') {
                return Err(Corrupt);
            }
            self.label = name;
            return Ok(());
        }
        if parent == ROOT {
            match name.as_str() {
                "\0\0\0\0HFS+ Private Data" if folder => {
                    self.private = Some(id);
                    return Ok(());
                }
                ".HFS+ Private Directory Data\r" if folder => return Ok(()),
                ".journal" | ".journal_info_block" if !folder && geo.journaled => return Ok(()),
                _ => {}
            }
        }
        Name::new(&name).check().map_err(|_| Corrupt)?;
        let link = (!folder && &data[48..56] == b"hlnkhfs+").then(|| u32be(data, 44));
        self.children
            .entry(parent)
            .or_default()
            .push(Entry { id, name, link });
        Ok(())
    }

    pub fn needs_attributes(&self) -> bool {
        self.nodes.values().any(|node| node.compressed)
    }

    pub fn attribute(&mut self, record: &[u8], at: u64) -> Result<(), ErrorKind> {
        if record.len() < 14 {
            return Err(Corrupt);
        }
        let end = 2 + usize::from(u16be(record, 0));
        if end != 14 + 2 * usize::from(u16be(record, 12)) || end + 4 > record.len() {
            return Err(Corrupt);
        }
        let Some(id) = NodeId::new(u64::from(u32be(record, 4))) else {
            return Ok(());
        };
        let Some(node) = self.nodes.get_mut(&id).filter(|n| n.compressed) else {
            return Ok(());
        };
        if !record[14..end]
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_be_bytes)
            .eq("com.apple.decmpfs".encode_utf16())
        {
            return Ok(());
        }
        let value = &record[end..];
        if u32be(value, 0) != 0x10 {
            return Ok(());
        }
        if value.len() < 32 || u32be(record, 8) != 0 || node.compression.is_some() {
            return Err(Corrupt);
        }
        let n = u32be(value, 12) as usize;
        if n < 16 || n > value.len() - 16 || &value[16..20] != b"fpmc" {
            return Err(Corrupt);
        }
        let method = u32::from_le_bytes(value[20..24].try_into().map_err(|_| Corrupt)?);
        let size = u64::from_le_bytes(value[24..32].try_into().map_err(|_| Corrupt)?);
        node.meta = node.meta.with_len(size);
        node.compression = Some(Compression {
            method,
            offset: at + end as u64 + 32,
            len: n - 16,
        });
        Ok(())
    }

    pub fn finish(&mut self) -> Result<(), ErrorKind> {
        if !self.nodes.contains_key(&ROOT) {
            return Err(Corrupt);
        }
        let mut inodes = BTreeMap::new();
        if let Some(dir) = self.private {
            for entry in self.children.remove(&dir).unwrap_or_default() {
                if let Some(number) = entry
                    .name
                    .strip_prefix("iNode")
                    .and_then(|n| n.parse::<u32>().ok())
                {
                    if entry.link.is_some() || inodes.insert(number, entry.id).is_some() {
                        return Err(Corrupt);
                    }
                }
            }
        }
        let mut links = BTreeMap::new();
        for (&parent, entries) in &mut self.children {
            if !self
                .nodes
                .get(&parent)
                .is_some_and(|n| n.meta.file_type().is_dir())
            {
                return Err(Corrupt);
            }
            entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
            if entries.windows(2).any(|pair| pair[0].name == pair[1].name) {
                return Err(Corrupt);
            }
            for entry in entries {
                if let Some(number) = entry.link {
                    entry.id = *inodes.get(&number).ok_or(Corrupt)?;
                    *links.entry(entry.id).or_insert(0u64) += 1;
                }
            }
        }
        for (id, count) in links {
            let node = self.nodes.get_mut(&id).ok_or(Corrupt)?;
            if node.meta.file_type().is_dir() {
                return Err(Corrupt);
            }
            node.meta = node.meta.with_nlink(count);
        }
        Ok(())
    }

    pub fn node(&self, id: NodeId) -> Result<&Node, ErrorKind> {
        self.nodes.get(&id).ok_or(InvalidHandle)
    }

    pub fn directory(&self, id: NodeId) -> Result<&[Entry], ErrorKind> {
        if !self.node(id)?.meta.file_type().is_dir() {
            return Err(ErrorKind::NotADirectory);
        }
        Ok(self.children.get(&id).map_or(&[], Vec::as_slice))
    }

    pub fn lookup(&self, dir: NodeId, name: &Name) -> Result<NodeId, ErrorKind> {
        name.check().map_err(ErrorKind::from)?;
        let name = name.to_str().map_err(|_| ErrorKind::InvalidInput)?;
        let entries = self.directory(dir)?;
        if let Ok(index) = entries.binary_search_by(|entry| entry.name.as_str().cmp(name)) {
            return Ok(entries[index].id);
        }
        if name.len() > 3 * 255 {
            return Err(ErrorKind::NameTooLong);
        }
        let wanted = comparison(name, self.sensitive);
        let mut candidates = entries
            .iter()
            .filter(|e| comparison(&e.name, self.sensitive) == wanted);
        let found = candidates.next().ok_or(ErrorKind::NotFound)?;
        if candidates.next().is_some() {
            return Err(Unsupported);
        }
        Ok(found.id)
    }

    pub fn data(&self, id: NodeId, link: bool) -> Result<&Node, ErrorKind> {
        let node = self.node(id)?;
        match node.meta.file_type() {
            FileType::Symlink if link => {}
            _ if link => return Err(ErrorKind::InvalidInput),
            FileType::Dir => return Err(ErrorKind::IsADirectory),
            FileType::Symlink => return Err(ErrorKind::Symlink),
            FileType::File => {}
            _ => return Err(Unsupported),
        }
        if node.compressed {
            node.compression.as_ref().ok_or(Unsupported)?.encoding()?;
        }
        Ok(node)
    }
}
