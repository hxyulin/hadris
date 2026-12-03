use crate::types::filesystem::{
    DirectoryEntryRecord, FS_TYPE_DIRECTORY_RECORD, FS_TYPE_FILE_EXTENT, FS_TYPE_INODE,
};
use crate::types::{FileExtentRecord, FileSystemKey, InodeRecord, OwnedEntry, VolumeSuperblock};
use alloc::{
    collections::{BTreeMap, BTreeSet},
    vec,
    vec::Vec,
};
use core::cmp::Ordering;
use hadris_fs::{Error, ErrorKind, FsResult, SetAttr};

pub(crate) mod btree;
pub(crate) mod mkfs;
pub(crate) mod tree;
pub(crate) const BLOCK: usize = 4096;
pub(crate) type BlockRange = (u64, u64);

pub(crate) enum WriteOperation<'a> {
    Write {
        node: u64,
        offset: u64,
        data: &'a [u8],
    },
    Truncate {
        node: u64,
        len: u64,
    },
    Create {
        parent: u64,
        name: &'a [u8],
        directory: bool,
        attrs: &'a SetAttr,
    },
    Remove {
        parent: u64,
        name: &'a [u8],
        directory: bool,
    },
    Rename {
        from_parent: u64,
        from: &'a [u8],
        to_parent: u64,
        to: &'a [u8],
        replace: bool,
    },
    SetAttr {
        node: u64,
        attrs: &'a SetAttr,
    },
}

pub(crate) fn w16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}
pub(crate) fn w32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}
pub(crate) fn w64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}
pub(crate) fn seal(b: &mut [u8]) {
    let sum = crate::types::checksum::fletcher64(b).expect("whole APFS object block");
    w64(b, 0, sum);
}
pub(crate) fn object(oid: u64, xid: u64, kind: u32, subtype: u32) -> Vec<u8> {
    let mut b = vec![0; BLOCK];
    w64(&mut b, 8, oid);
    w64(&mut b, 16, xid);
    w32(&mut b, 24, kind);
    w32(&mut b, 28, subtype);
    b
}
pub(crate) fn key(id: u64, kind: u8) -> Vec<u8> {
    (id | (u64::from(kind) << 60)).to_le_bytes().to_vec()
}
pub(crate) fn entry(key: Vec<u8>, value: Vec<u8>) -> OwnedEntry {
    OwnedEntry { key, value }
}
pub(crate) fn omap_entry(oid: u64, block: u64, xid: u64) -> OwnedEntry {
    let mut k = oid.to_le_bytes().to_vec();
    k.extend_from_slice(&xid.to_le_bytes());
    let mut v = vec![0; 16];
    w32(&mut v, 4, BLOCK as u32);
    w64(&mut v, 8, block);
    entry(k, v)
}
pub(crate) fn extent_ref(block: u64, count: u64, owner: u64) -> OwnedEntry {
    let mut v = vec![0; 20];
    w64(&mut v, 0, count | (1 << 60));
    w64(&mut v, 8, owner);
    w32(&mut v, 16, 1);
    entry(key(block, 2), v)
}
pub(crate) fn omap(block: u64, root: u64, xid: u64, flags: u32) -> Vec<u8> {
    let mut b = object(block, xid, 0x4000_000b, 0);
    w32(&mut b, 32, flags);
    w32(&mut b, 40, 0x4000_0002);
    w32(&mut b, 44, 0x4000_0002);
    w64(&mut b, 48, root);
    seal(&mut b);
    b
}
fn raw64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().expect("validated key"))
}

pub(crate) fn fs_cmp(a: &[u8], b: &[u8], hashed: bool) -> Ordering {
    let ha = raw64(a, 0);
    let hb = raw64(b, 0);
    (ha & 0x0fff_ffff_ffff_ffff)
        .cmp(&(hb & 0x0fff_ffff_ffff_ffff))
        .then((ha >> 60).cmp(&(hb >> 60)))
        .then_with(|| match ha >> 60 {
            8 => raw64(a, 8).cmp(&raw64(b, 8)),
            9 if hashed => {
                let h = |k: &[u8]| {
                    u32::from_le_bytes(k[8..12].try_into().expect("validated directory key")) >> 10
                };
                h(a).cmp(&h(b)).then_with(|| a[12..].cmp(&b[12..]))
            }
            9 | 4 => a[10..].cmp(&b[10..]),
            _ => Ordering::Equal,
        })
}

fn name<E>(bytes: &[u8]) -> FsResult<&str, E> {
    let text = core::str::from_utf8(bytes).map_err(|_| ErrorKind::InvalidInput)?;
    if text.is_empty() || text == "." || text == ".." || text.contains(['\0', '/']) {
        return Err(ErrorKind::InvalidInput.into());
    }
    if text.len() > 255 {
        return Err(ErrorKind::NameTooLong.into());
    }
    Ok(text)
}
fn name_hash(text: &str) -> u32 {
    static NAME_CRC: crc::Crc<u32> = crc::Crc::<u32>::new(&crc::CRC_32_ISCSI);
    let normal = icu_normalizer::DecomposingNormalizerBorrowed::new_nfd().normalize(text);
    let mut digest = NAME_CRC.digest();
    for c in normal.chars() {
        digest.update(&u32::from(c).to_le_bytes());
    }
    !digest.finalize() & 0x3f_ffff
}
pub(crate) fn drec_key(parent: u64, text: &str, hashed: bool) -> Vec<u8> {
    let mut k = key(parent, 9);
    if hashed {
        k.extend_from_slice(&((name_hash(text) << 10) | (text.len() as u32 + 1)).to_le_bytes());
    } else {
        k.extend_from_slice(&(text.len() as u16 + 1).to_le_bytes());
    }
    k.extend_from_slice(text.as_bytes());
    k.push(0);
    k
}
pub(crate) fn timestamp<E>(t: hadris_fs::DateTime) -> FsResult<u64, E> {
    u64::try_from(t.unix_seconds())
        .ok()
        .and_then(|v| v.checked_mul(1_000_000_000))
        .and_then(|v| v.checked_add(u64::from(t.nanoseconds())))
        .ok_or_else(|| ErrorKind::LimitExceeded.into())
}
fn attrs<E>(v: &mut [u8], a: &SetAttr) -> FsResult<(), E> {
    if a.attributes().is_some_and(|v| !v.is_empty()) {
        return Err(ErrorKind::Unsupported.into());
    }
    if let Some(p) = a.permissions() {
        let ty = u16::from_le_bytes([v[80], v[81]]) & 0o170000;
        w16(v, 80, ty | p.bits() as u16);
    }
    if let Some(o) = a.owner() {
        w32(v, 72, o.uid());
        w32(v, 76, o.gid());
    }
    if let Some(t) = a.created() {
        w64(v, 16, timestamp::<E>(t)?);
    }
    if let Some(t) = a.modified() {
        w64(v, 24, timestamp::<E>(t)?);
    }
    if let Some(t) = a.accessed() {
        w64(v, 40, timestamp::<E>(t)?);
    }
    Ok(())
}

fn key_id_type(k: &[u8]) -> (u64, u8) {
    let h = raw64(k, 0);
    (h & 0x0fff_ffff_ffff_ffff, (h >> 60) as u8)
}

struct RemovedEntry {
    id: u64,
    freed: Vec<BlockRange>,
    delta_files: i64,
    delta_dirs: i64,
    delta_symlinks: i64,
}

#[derive(Debug)]
pub(crate) struct MetadataOutcome {
    pub created: Option<u64>,
    pub removed: Option<u64>,
    pub freed_data: Vec<(u64, u64)>,
    pub delta_files: i64,
    pub delta_dirs: i64,
    pub delta_symlinks: i64,
}

#[derive(Debug)]
pub(crate) struct Records {
    pub entries: Vec<OwnedEntry>,
    pub next_id: u64,
    pub hashed: bool,
}
impl Records {
    pub fn validate<E>(
        &self,
        volume: &VolumeSuperblock,
        blocks: u64,
    ) -> FsResult<Vec<FileExtentRecord>, E> {
        let mut inodes = BTreeMap::new();
        let mut dirs = Vec::new();
        let mut extents = Vec::new();
        let mut streams = BTreeSet::new();
        let mut names: BTreeMap<(u64, u32), Vec<&str>> = BTreeMap::new();
        let mut children: BTreeMap<u64, usize> = BTreeMap::new();
        let mut plain_names = BTreeSet::new();
        let mut xattrs = BTreeSet::new();
        for e in &self.entries {
            let k = FileSystemKey::parse(&e.key)?;
            match k.record_type {
                FS_TYPE_INODE => {
                    let i = InodeRecord::parse(&e.key, &e.value)?;
                    if i.uncompressed_size != 0 {
                        return Err(unsupported("APFS write compressed size"));
                    }
                    if e.key.len() != 8
                        || i.private_id != i.id
                        || (i.mode & 0o170000 == 0o100000 && i.is_compressed())
                        || !matches!(i.mode & 0o170000, 0o040000 | 0o100000 | 0o120000)
                        || (i.mode & 0o170000 != 0o040000 && i.link_or_child_count != 1)
                        || raw64(&e.value, 48) & !u64::from(i.id == 3) != 0
                    {
                        return Err(unsupported(
                            "APFS write inode flags, clones, links or file type",
                        ));
                    }
                    validate_xfields(&e.value)?;
                    if inodes.insert(i.id, i).is_some() {
                        return Err(ErrorKind::Corrupt.into());
                    }
                }
                4 => {
                    let x = crate::types::XattrRecord::parse(&e.key, &e.value)?;
                    if x.name != crate::types::filesystem::SYMLINK_XATTR_NAME
                        || x.flags != crate::types::filesystem::XATTR_DATA_EMBEDDED
                    {
                        return Err(unsupported("APFS write extended attributes"));
                    }
                    if !xattrs.insert(k.id) {
                        return Err(ErrorKind::Corrupt.into());
                    }
                }
                6 => {
                    if e.key.len() != 8
                        || e.value.len() != 4
                        || crate::types::le_u32(&e.value, 0)? != 1
                        || !streams.insert(k.id)
                    {
                        return Err(unsupported("APFS shared data streams"));
                    }
                }
                FS_TYPE_FILE_EXTENT => {
                    let x = FileExtentRecord::parse(&e.key, &e.value)?;
                    if e.key.len() != 16
                        || e.value.len() != 24
                        || x.flags != 0
                        || x.cryptography_id != 0
                        || x.length == 0
                        || x.length % BLOCK as u64 != 0
                        || x.logical_address % BLOCK as u64 != 0
                        || x.physical_block == 0
                        || x.physical_block
                            .checked_add(x.length / BLOCK as u64)
                            .is_none_or(|end| end > blocks)
                    {
                        return Err(unsupported("APFS write encrypted or malformed extents"));
                    }
                    extents.push(x);
                }
                FS_TYPE_DIRECTORY_RECORD => {
                    let d = DirectoryEntryRecord::parse(
                        &e.key,
                        &e.value,
                        volume.directory_key_layout(),
                    )?;
                    if d.flags & !0xf != 0 {
                        return Err(unsupported("APFS directory record flags"));
                    }
                    let text = name::<E>(d.name)?;
                    let prefix = if self.hashed { 12 } else { 10 };
                    let hash = if self.hashed { name_hash(text) } else { 0 };
                    if e.key.len() != prefix + text.len() + 1
                        || e.key.last() != Some(&0)
                        || (self.hashed
                            && crate::types::le_u32(&e.key, 8)?
                                != ((hash << 10) | (text.len() as u32 + 1)))
                    {
                        return Err(ErrorKind::Corrupt.into());
                    }
                    if self.hashed {
                        let collision = names.entry((d.parent_id, hash)).or_default();
                        if collision
                            .iter()
                            .any(|other| volume.name_comparison().matches(other, text))
                        {
                            return Err(ErrorKind::Corrupt.into());
                        }
                        collision.push(text);
                    } else if !plain_names.insert((d.parent_id, text)) {
                        return Err(ErrorKind::Corrupt.into());
                    }
                    *children.entry(d.parent_id).or_default() += 1;
                    if e.value.len() != 18 {
                        return Err(unsupported("APFS directory extended fields"));
                    }
                    dirs.push((d.parent_id, d.file_id, d.flags));
                }
                _ => return Err(unsupported("APFS filesystem record type for writes")),
            }
        }
        if self.next_id >= 1 << 60
            || inodes
                .get(&2)
                .is_none_or(|i| i.mode & 0o170000 != 0o040000 || i.parent_id != 1)
            || inodes
                .get(&3)
                .is_some_and(|i| i.mode & 0o170000 != 0o040000 || i.parent_id != 1)
            || xattrs
                .iter()
                .any(|id| inodes.get(id).is_none_or(|i| i.mode & 0o170000 != 0o120000))
            || inodes
                .values()
                .any(|i| i.mode & 0o170000 == 0o120000 && !xattrs.contains(&i.id))
        {
            return Err(ErrorKind::Corrupt.into());
        }
        for pair in self.entries.windows(2) {
            if fs_cmp(&pair[0].key, &pair[1].key, self.hashed) != Ordering::Less {
                return Err(ErrorKind::Corrupt.into());
            }
        }
        let mut linked = BTreeSet::new();
        for &(parent, id, flags) in &dirs {
            let child = inodes
                .get(&id)
                .ok_or_else(|| Error::from(ErrorKind::Corrupt))?;
            if !linked.insert(id)
                || child.parent_id != parent
                || (parent == 1 && !matches!(id, 2 | 3))
                || (parent != 1
                    && inodes
                        .get(&parent)
                        .is_none_or(|i| i.mode & 0o170000 != 0o040000))
                || flags & 0xf
                    != match child.mode & 0o170000 {
                        0o040000 => 4,
                        0o100000 => 8,
                        _ => 10,
                    }
            {
                return Err(unsupported("APFS hard links or inconsistent directories"));
            }
        }
        let mut physical = Vec::new();
        for i in inodes.values() {
            if !linked.contains(&i.id) || i.id >= self.next_id {
                return Err(ErrorKind::Corrupt.into());
            }
            let mut ancestors = BTreeSet::new();
            let mut parent = i.parent_id;
            while parent != 1 {
                if !ancestors.insert(parent) {
                    return Err(ErrorKind::Corrupt.into());
                }
                parent = inodes
                    .get(&parent)
                    .ok_or_else(|| Error::from(ErrorKind::Corrupt))?
                    .parent_id;
            }
            if i.mode & 0o170000 == 0o040000 {
                if usize::try_from(i.link_or_child_count).ok()
                    != Some(children.get(&i.id).copied().unwrap_or(0))
                {
                    return Err(ErrorKind::Corrupt.into());
                }
            }
            let first = extents.partition_point(|e| e.id < i.id);
            let end = extents.partition_point(|e| e.id <= i.id);
            let owned = &extents[first..end];
            let size = i.data_stream_size.unwrap_or(0);
            let rounded = size
                .checked_add(BLOCK as u64 - 1)
                .map(|s| s / BLOCK as u64 * BLOCK as u64)
                .ok_or(crate::ApfsError::AddressOverflow)?;
            if i.mode & 0o170000 == 0o100000 {
                let mut prev_end = 0u64;
                for x in owned {
                    if x.logical_address < prev_end {
                        return Err(ErrorKind::Corrupt.into());
                    }
                    prev_end = x
                        .logical_address
                        .checked_add(x.length)
                        .ok_or(crate::ApfsError::AddressOverflow)?;
                    physical.push((x.physical_block, x.physical_block + x.length / BLOCK as u64));
                }
                if prev_end > rounded || (size > 0) != streams.contains(&i.id) {
                    return Err(unsupported("APFS file stream layout"));
                }
            } else if !owned.is_empty() || streams.contains(&i.id) {
                return Err(unsupported("APFS nonregular file streams"));
            }
        }
        if extents.iter().any(|x| !inodes.contains_key(&x.id))
            || streams.iter().any(|id| !inodes.contains_key(id))
        {
            return Err(ErrorKind::Corrupt.into());
        }
        physical.sort_unstable();
        if physical.windows(2).any(|p| p[0].1 > p[1].0) {
            return Err(unsupported("APFS cloned extents"));
        }
        Ok(extents)
    }
    fn range_for(&self, id: u64, record_type: u8) -> core::ops::Range<usize> {
        let start = self
            .entries
            .partition_point(|e| key_id_type(&e.key) < (id, record_type));
        let end = start
            + self.entries[start..].partition_point(|e| key_id_type(&e.key) == (id, record_type));
        start..end
    }
    fn object_range(&self, id: u64) -> core::ops::Range<usize> {
        let start = self
            .entries
            .partition_point(|e| (raw64(&e.key, 0) & 0x0fff_ffff_ffff_ffff) < id);
        let end = start
            + self.entries[start..]
                .partition_point(|e| (raw64(&e.key, 0) & 0x0fff_ffff_ffff_ffff) == id);
        start..end
    }
    fn insert_sorted(&mut self, item: OwnedEntry) {
        let hashed = self.hashed;
        let idx = self
            .entries
            .partition_point(|e| fs_cmp(&e.key, &item.key, hashed) == Ordering::Less);
        self.entries.insert(idx, item);
    }
    pub fn inode_index<E>(&self, id: u64) -> FsResult<usize, E> {
        let target = key(id, FS_TYPE_INODE);
        let hashed = self.hashed;
        self.entries
            .binary_search_by(|e| fs_cmp(&e.key, &target, hashed))
            .map_err(|_| ErrorKind::NotFound.into())
    }
    pub fn inode<E>(&self, id: u64) -> FsResult<InodeRecord, E> {
        let e = &self.entries[self.inode_index::<E>(id)?];
        Ok(InodeRecord::parse(&e.key, &e.value)?)
    }
    pub fn touch_inode<E>(&mut self, id: u64, now: u64) -> FsResult<(), E> {
        let idx = self.inode_index::<E>(id)?;
        w64(&mut self.entries[idx].value, 24, now);
        w64(&mut self.entries[idx].value, 32, now);
        Ok(())
    }
    fn directory<E>(&self, id: u64) -> FsResult<(), E> {
        if self.inode::<E>(id)?.mode & 0o170000 != 0o040000 {
            Err(ErrorKind::NotADirectory.into())
        } else {
            Ok(())
        }
    }
    fn directory_has_children(&self, id: u64) -> bool {
        let idx = self
            .entries
            .partition_point(|e| key_id_type(&e.key) < (id, FS_TYPE_DIRECTORY_RECORD));
        self.entries
            .get(idx)
            .is_some_and(|e| key_id_type(&e.key) == (id, FS_TYPE_DIRECTORY_RECORD))
    }
    fn find<E>(&self, v: &VolumeSuperblock, parent: u64, n: &[u8]) -> FsResult<Option<usize>, E> {
        let n = name::<E>(n)?;
        if self.hashed {
            let target_hash = name_hash(n);
            let start = self.entries.partition_point(|e| {
                let (id, ty) = key_id_type(&e.key);
                (id, ty) < (parent, FS_TYPE_DIRECTORY_RECORD)
                    || ((id, ty) == (parent, FS_TYPE_DIRECTORY_RECORD)
                        && (u32::from_le_bytes(
                            e.key[8..12].try_into().expect("validated directory key"),
                        ) >> 10)
                            < target_hash)
            });
            for (offset, e) in self.entries[start..].iter().enumerate() {
                let (id, ty) = key_id_type(&e.key);
                if (id, ty) != (parent, FS_TYPE_DIRECTORY_RECORD) {
                    break;
                }
                let h =
                    u32::from_le_bytes(e.key[8..12].try_into().expect("validated directory key"))
                        >> 10;
                if h != target_hash {
                    break;
                }
                let d = DirectoryEntryRecord::parse(&e.key, &e.value, v.directory_key_layout())?;
                if v.name_comparison().matches(d.name_str()?, n) {
                    return Ok(Some(start + offset));
                }
            }
            Ok(None)
        } else {
            let target = drec_key(parent, n, false);
            Ok(self
                .entries
                .binary_search_by(|e| fs_cmp(&e.key, &target, false))
                .ok())
        }
    }
    fn count<E>(&mut self, parent: u64, delta: i32, now: u64) -> FsResult<(), E> {
        let idx = self.inode_index::<E>(parent)?;
        let i = self.inode::<E>(parent)?;
        let n = i
            .link_or_child_count
            .checked_add(delta)
            .filter(|n| *n >= 0)
            .ok_or_else(|| Error::from(ErrorKind::LimitExceeded))?;
        w32(&mut self.entries[idx].value, 56, n as u32);
        w64(&mut self.entries[idx].value, 24, now);
        w64(&mut self.entries[idx].value, 32, now);
        Ok(())
    }
    fn remove_object_records<E>(&mut self, id: u64) -> FsResult<Vec<(u64, u64)>, E> {
        let range = self.object_range(id);
        let mut freed = Vec::new();
        for e in &self.entries[range.clone()] {
            if FileSystemKey::parse(&e.key)?.record_type == FS_TYPE_FILE_EXTENT {
                let x = FileExtentRecord::parse(&e.key, &e.value)?;
                freed.push((x.physical_block, x.length / BLOCK as u64));
            }
        }
        self.entries.drain(range);
        Ok(freed)
    }
    fn remove_at<E>(&mut self, idx: usize, directory: bool, now: u64) -> FsResult<RemovedEntry, E> {
        let id = raw64(&self.entries[idx].value, 0);
        let parent = FileSystemKey::parse(&self.entries[idx].key)?.id;
        let i = self.inode::<E>(id)?;
        let isdir = i.mode & 0o170000 == 0o040000;
        if id <= 3 {
            return Err(ErrorKind::Busy.into());
        }
        if isdir != directory {
            return Err(if isdir {
                ErrorKind::IsADirectory
            } else {
                ErrorKind::NotADirectory
            }
            .into());
        }
        if isdir && self.directory_has_children(id) {
            return Err(ErrorKind::DirectoryNotEmpty.into());
        }
        self.entries.remove(idx);
        let freed = self.remove_object_records::<E>(id)?;
        self.count::<E>(parent, -1, now)?;
        let (delta_files, delta_dirs, delta_symlinks) = match i.mode & 0o170000 {
            0o100000 => (-1, 0, 0),
            0o040000 => (0, -1, 0),
            0o120000 => (0, 0, -1),
            _ => (0, 0, 0),
        };
        Ok(RemovedEntry {
            id,
            freed,
            delta_files,
            delta_dirs,
            delta_symlinks,
        })
    }
    pub fn metadata<E>(
        &mut self,
        v: &VolumeSuperblock,
        now: u64,
        op: WriteOperation<'_>,
    ) -> FsResult<MetadataOutcome, E> {
        match op {
            WriteOperation::Create {
                parent,
                name: n,
                directory,
                attrs: a,
            } => {
                self.directory::<E>(parent)?;
                let n = name::<E>(n)?;
                if self.find::<E>(v, parent, n.as_bytes())?.is_some() {
                    return Err(ErrorKind::AlreadyExists.into());
                }
                let id = self.next_id;
                self.next_id = id
                    .checked_add(1)
                    .filter(|id| *id < 1 << 60)
                    .ok_or_else(|| Error::from(ErrorKind::LimitExceeded))?;
                let mut val = vec![0; 92];
                w64(&mut val, 0, parent);
                w64(&mut val, 8, id);
                w64(&mut val, 16, now);
                w64(&mut val, 24, now);
                w64(&mut val, 32, now);
                w64(&mut val, 40, now);
                w32(&mut val, 56, u32::from(!directory));
                w16(&mut val, 80, if directory { 0o040755 } else { 0o100644 });
                attrs::<E>(&mut val, a)?;
                let mut name_bytes = n.as_bytes().to_vec();
                name_bytes.push(0);
                set_xfield(&mut val, 4, 2, Some(name_bytes))?;
                self.insert_sorted(entry(key(id, FS_TYPE_INODE), val));
                let mut d = vec![0; 18];
                w64(&mut d, 0, id);
                w64(&mut d, 8, now);
                w16(&mut d, 16, if directory { 4 } else { 8 });
                self.insert_sorted(entry(drec_key(parent, n, self.hashed), d));
                self.count::<E>(parent, 1, now)?;
                Ok(MetadataOutcome {
                    created: Some(id),
                    removed: None,
                    freed_data: Vec::new(),
                    delta_files: i64::from(!directory),
                    delta_dirs: i64::from(directory),
                    delta_symlinks: 0,
                })
            }
            WriteOperation::Remove {
                parent,
                name: n,
                directory,
            } => {
                self.directory::<E>(parent)?;
                let idx = self
                    .find::<E>(v, parent, n)?
                    .ok_or_else(|| Error::from(ErrorKind::NotFound))?;
                let removed = self.remove_at::<E>(idx, directory, now)?;
                Ok(MetadataOutcome {
                    created: None,
                    removed: Some(removed.id),
                    freed_data: removed.freed,
                    delta_files: removed.delta_files,
                    delta_dirs: removed.delta_dirs,
                    delta_symlinks: removed.delta_symlinks,
                })
            }
            WriteOperation::Rename {
                from_parent,
                from,
                to_parent,
                to,
                replace,
            } => {
                self.directory::<E>(from_parent)?;
                self.directory::<E>(to_parent)?;
                let text = name::<E>(to)?;
                let src = self
                    .find::<E>(v, from_parent, from)?
                    .ok_or_else(|| Error::from(ErrorKind::NotFound))?;
                let id = raw64(&self.entries[src].value, 0);
                if id <= 3 {
                    return Err(ErrorKind::Busy.into());
                }
                let directory = self.inode::<E>(id)?.mode & 0o170000 == 0o040000;
                if directory {
                    let mut p = to_parent;
                    let mut seen = BTreeSet::new();
                    while p != 1 {
                        if p == id || !seen.insert(p) {
                            return Err(ErrorKind::InvalidInput.into());
                        }
                        p = self.inode::<E>(p)?.parent_id;
                    }
                }
                let mut removed = None;
                let mut freed_data = Vec::new();
                let (mut delta_files, mut delta_dirs, mut delta_symlinks) = (0, 0, 0);
                if let Some(dst) = self.find::<E>(v, to_parent, to)? {
                    if dst != src {
                        if !replace {
                            return Err(ErrorKind::AlreadyExists.into());
                        }
                        let removed_entry = self.remove_at::<E>(dst, directory, now)?;
                        removed = Some(removed_entry.id);
                        freed_data = removed_entry.freed;
                        delta_files = removed_entry.delta_files;
                        delta_dirs = removed_entry.delta_dirs;
                        delta_symlinks = removed_entry.delta_symlinks;
                    }
                }
                let src = self
                    .find::<E>(v, from_parent, from)?
                    .ok_or_else(|| Error::from(ErrorKind::NotFound))?;
                let mut drec = self.entries.remove(src);
                drec.key = drec_key(to_parent, text, self.hashed);
                w64(&mut drec.value, 8, now);
                self.insert_sorted(drec);
                let idx = self.inode_index::<E>(id)?;
                w64(&mut self.entries[idx].value, 0, to_parent);
                w64(&mut self.entries[idx].value, 32, now);
                set_xfield(
                    &mut self.entries[idx].value,
                    4,
                    2,
                    Some({
                        let mut b = text.as_bytes().to_vec();
                        b.push(0);
                        b
                    }),
                )?;
                if from_parent != to_parent {
                    self.count::<E>(from_parent, -1, now)?;
                    self.count::<E>(to_parent, 1, now)?;
                } else {
                    self.touch_inode::<E>(from_parent, now)?;
                }
                Ok(MetadataOutcome {
                    created: None,
                    removed,
                    freed_data,
                    delta_files,
                    delta_dirs,
                    delta_symlinks,
                })
            }
            WriteOperation::SetAttr { node, attrs: a } => {
                let idx = self.inode_index::<E>(node)?;
                attrs::<E>(&mut self.entries[idx].value, a)?;
                w64(&mut self.entries[idx].value, 32, now);
                Ok(MetadataOutcome {
                    created: None,
                    removed: None,
                    freed_data: Vec::new(),
                    delta_files: 0,
                    delta_dirs: 0,
                    delta_symlinks: 0,
                })
            }
            _ => Err(ErrorKind::InvalidInput.into()),
        }
    }
    pub fn replace_extents<E>(
        &mut self,
        id: u64,
        size: u64,
        extents: &[FileExtentRecord],
    ) -> FsResult<(), E> {
        let idx = self.inode_index::<E>(id)?;
        let allocated = extents
            .iter()
            .try_fold(0u64, |n, e| n.checked_add(e.length))
            .ok_or(crate::ApfsError::AddressOverflow)?;
        let mut stream = vec![0; 40];
        w64(&mut stream, 0, size);
        w64(&mut stream, 8, allocated);
        w64(&mut stream, 24, size);
        set_xfield(
            &mut self.entries[idx].value,
            8,
            0x20,
            if size > 0 { Some(stream) } else { None },
        )?;
        let r8 = self.range_for(id, FS_TYPE_FILE_EXTENT);
        self.entries.drain(r8);
        let r6 = self.range_for(id, 6);
        self.entries.drain(r6);
        if size > 0 {
            self.insert_sorted(entry(key(id, 6), 1u32.to_le_bytes().to_vec()));
        }
        let at = self
            .entries
            .partition_point(|e| key_id_type(&e.key) < (id, FS_TYPE_FILE_EXTENT));
        self.entries.splice(
            at..at,
            extents.iter().map(|e| {
                let mut k = key(id, FS_TYPE_FILE_EXTENT);
                k.extend_from_slice(&e.logical_address.to_le_bytes());
                let mut val = vec![0; 24];
                w64(&mut val, 0, e.length);
                w64(&mut val, 8, e.physical_block);
                entry(k, val)
            }),
        );
        Ok(())
    }
}
pub(crate) fn unsupported<E>(message: &'static str) -> Error<E> {
    Error::new(ErrorKind::Unsupported, message)
}
fn validate_xfields<E>(v: &[u8]) -> FsResult<(), E> {
    visit_xfields(v, |_, _, _| Ok(()))
}
fn visit_xfields<E>(
    v: &[u8],
    mut visit: impl FnMut(u8, u8, &[u8]) -> FsResult<(), E>,
) -> FsResult<(), E> {
    if v.len() == 92 {
        return Ok(());
    }
    let n = usize::from(u16::from_le_bytes(crate::types::take(v, 92)?));
    let used = usize::from(u16::from_le_bytes(crate::types::take(v, 94)?));
    let table = n.checked_mul(4).ok_or(crate::ApfsError::AddressOverflow)?;
    let data_total = v
        .len()
        .checked_sub(96 + table)
        .ok_or(crate::ApfsError::InputTooSmall)?;
    if n > 2 || used != data_total {
        return Err(unsupported("APFS inode extended-field layout"));
    }
    let mut at = 96 + n * 4;
    let mut seen = 0u16;
    for idx in 0..n {
        let h = v
            .get(96 + idx * 4..100 + idx * 4)
            .ok_or(crate::ApfsError::InputTooSmall)?;
        let len = usize::from(u16::from_le_bytes([h[2], h[3]]));
        if !matches!(h[0], 4 | 8)
            || seen & (1 << h[0]) != 0
            || (h[0] == 8 && (len != 40 || h[1] != 0x20))
            || (h[0] == 4 && h[1] != 2)
        {
            return Err(unsupported("APFS inode extended field"));
        }
        seen |= 1 << h[0];
        let end = at
            .checked_add(len)
            .ok_or(crate::ApfsError::AddressOverflow)?;
        let data = v.get(at..end).ok_or(crate::ApfsError::InputTooSmall)?;
        if h[0] == 8 && raw64(data, 16) != 0 {
            return Err(unsupported("APFS encrypted stream"));
        }
        if h[0] == 4 {
            let text = data
                .strip_suffix(&[0])
                .ok_or(crate::ApfsError::InvalidValue("APFS inode name terminator"))?;
            name::<E>(text)?;
        }
        visit(h[0], h[1], data)?;
        at = end
            .checked_add((8 - len % 8) % 8)
            .ok_or(crate::ApfsError::AddressOverflow)?;
    }
    if at != v.len() {
        return Err(ErrorKind::Corrupt.into());
    }
    Ok(())
}
fn xfields<E>(v: &[u8]) -> FsResult<Vec<(u8, u8, Vec<u8>)>, E> {
    let mut out = Vec::new();
    visit_xfields(v, |ty, flags, data| {
        out.push((ty, flags, data.to_vec()));
        Ok(())
    })?;
    Ok(out)
}
fn set_xfield<E>(v: &mut Vec<u8>, ty: u8, flags: u8, data: Option<Vec<u8>>) -> FsResult<(), E> {
    let mut fields = xfields::<E>(v)?;
    fields.retain(|f| f.0 != ty);
    if let Some(data) = data {
        fields.push((ty, flags, data));
    }
    fields.sort_by_key(|f| f.0);
    v.truncate(92);
    if fields.is_empty() {
        return Ok(());
    }
    let data_len: usize = fields.iter().map(|f| f.2.len().div_ceil(8) * 8).sum();
    if data_len > u16::MAX as usize {
        return Err(ErrorKind::LimitExceeded.into());
    }
    v.extend_from_slice(&(fields.len() as u16).to_le_bytes());
    v.extend_from_slice(&(data_len as u16).to_le_bytes());
    for (ty, flags, data) in &fields {
        v.push(*ty);
        v.push(*flags);
        v.extend_from_slice(&(data.len() as u16).to_le_bytes());
    }
    for (_, _, data) in fields {
        let n = data.len();
        v.extend_from_slice(&data);
        v.resize(v.len() + (8 - n % 8) % 8, 0);
    }
    Ok(())
}

#[derive(Debug)]
pub(crate) struct AllocationChunk {
    pub start: u64,
    pub count: u32,
    pub free_count: u32,
    pub bitmap: Vec<u8>,
    pub bitmap_block: u64,
    pub cib_index: usize,
}
#[derive(Debug)]
pub(crate) struct CibBlock {
    pub block: u64,
    pub bytes: Vec<u8>,
    pub first_chunk: usize,
    pub chunk_count: usize,
}
#[derive(Debug)]
pub(crate) struct Allocation {
    pub chunks: Vec<AllocationChunk>,
    pub free: u64,
    pub next_oid: u64,
    pub avoid: [u64; 2],
    pub cursor: u64,
    pub dirty_chunks: BTreeSet<usize>,
}
impl Allocation {
    pub fn chunk_for(&self, block: u64) -> Option<usize> {
        let idx = self
            .chunks
            .partition_point(|c| c.start + u64::from(c.count) <= block);
        self.chunks
            .get(idx)
            .filter(|c| block >= c.start && block - c.start < u64::from(c.count))
            .map(|_| idx)
    }
    pub fn mark_dirty_range(&self, start: u64, count: u64, dirty: &mut BTreeSet<usize>) {
        if count == 0 {
            return;
        }
        let end = start.saturating_add(count);
        let mut at = start;
        while at < end {
            let Some(idx) = self.chunk_for(at) else {
                break;
            };
            dirty.insert(idx);
            let c = &self.chunks[idx];
            at = c.start + u64::from(c.count);
        }
    }
    pub fn allocated(&self, block: u64) -> bool {
        self.chunk_for(block).is_some_and(|idx| {
            let c = &self.chunks[idx];
            let bit = (block - c.start) as usize;
            c.bitmap[bit / 8] & (1 << (bit % 8)) != 0
        })
    }
    fn allocate_range(&mut self, from: u64, to: u64) -> Option<u64> {
        let start_chunk = self
            .chunks
            .partition_point(|c| c.start + u64::from(c.count) <= from);
        for (rel, c) in self.chunks[start_chunk..].iter_mut().enumerate() {
            let chunk_idx = start_chunk + rel;
            if c.start >= to {
                break;
            }
            if c.free_count == 0 {
                continue;
            }
            let first = from.saturating_sub(c.start) as usize;
            for (byte_idx, byte) in c.bitmap.iter_mut().enumerate().skip(first / 8) {
                if *byte == u8::MAX {
                    continue;
                }
                let mut candidates = !*byte;
                if byte_idx == first / 8 {
                    candidates &= u8::MAX << (first % 8);
                }
                while candidates != 0 {
                    let bit = candidates.trailing_zeros() as usize;
                    candidates &= !(1 << bit);
                    let idx = byte_idx * 8 + bit;
                    if idx >= c.count as usize {
                        break;
                    }
                    let block = c.start + idx as u64;
                    if block >= to {
                        return None;
                    }
                    if self.avoid.contains(&block) {
                        continue;
                    }
                    *byte |= 1 << bit;
                    c.free_count -= 1;
                    self.free -= 1;
                    self.dirty_chunks.insert(chunk_idx);
                    self.cursor = block + 1;
                    return Some(block);
                }
            }
        }
        None
    }
    pub fn allocate(&mut self) -> crate::Result<u64> {
        if self.free == 0 {
            return Err(crate::ApfsError::InvalidValue("APFS write space exhausted"));
        }
        let old_cursor = self.cursor;
        if let Some(block) = self.allocate_range(old_cursor, u64::MAX) {
            return Ok(block);
        }
        if old_cursor > 0 {
            if let Some(block) = self.allocate_range(0, old_cursor) {
                return Ok(block);
            }
        }
        Err(crate::ApfsError::InvalidValue("APFS write space exhausted"))
    }
    pub fn free_block(&mut self, block: u64) {
        if let Some(chunk_idx) = self.chunk_for(block) {
            let c = &mut self.chunks[chunk_idx];
            let bit = (block - c.start) as usize;
            let mask = 1 << (bit % 8);
            if c.bitmap[bit / 8] & mask != 0 {
                c.bitmap[bit / 8] &= !mask;
                c.free_count += 1;
                self.free += 1;
                self.dirty_chunks.insert(chunk_idx);
            }
        }
    }
    pub fn free_range(&mut self, start: u64, count: u64) {
        for block in start..start.saturating_add(count) {
            self.free_block(block);
        }
    }
    pub fn node(&mut self, physical: bool) -> crate::Result<(u64, u64)> {
        let block = self.allocate()?;
        let oid = if physical {
            block
        } else {
            let oid = self.next_oid;
            self.next_oid = oid
                .checked_add(1)
                .ok_or(crate::ApfsError::AddressOverflow)?;
            oid
        };
        Ok((oid, block))
    }
}

#[derive(Debug)]
pub(crate) struct WriteState {
    pub nx: Vec<u8>,
    pub volume: Vec<u8>,
    pub sm: Vec<u8>,
    pub reaper: Vec<u8>,
    pub allocation: Allocation,
    pub records: Records,
    pub cibs: Vec<CibBlock>,
    pub extents: Vec<FileExtentRecord>,
    pub volume_meta_blocks: Vec<u64>,
    pub container_meta_blocks: Vec<u64>,
    pub files: u64,
    pub directories: u64,
    pub symlinks: u64,
    pub desc_start: u32,
    pub desc_len: u32,
    pub desc_next: u32,
    pub data_start: u32,
    pub data_len: u32,
    pub data_next: u32,
}

#[cfg(test)]
mod tests {
    use super::{extent_ref, name_hash, set_xfield, validate_xfields, w16};
    use alloc::vec;
    use hadris_fs::ErrorKind;

    #[test]
    fn name_hash_matches_unicode_nfd_and_ascii_crc32c() {
        assert_eq!(name_hash("caf\u{e9}"), name_hash("cafe\u{301}"));
        static NAME_CRC: crc::Crc<u32> = crc::Crc::<u32>::new(&crc::CRC_32_ISCSI);
        let mut digest = NAME_CRC.digest();
        for byte in b"notes.txt" {
            digest.update(&u32::from(*byte).to_le_bytes());
        }
        assert_eq!(name_hash("notes.txt"), !digest.finalize() & 0x3f_ffff);
    }

    #[test]
    fn extent_ref_uses_apfs_type_extent() {
        let e = extent_ref(61, 3, 16);
        let header = u64::from_le_bytes(e.key[..8].try_into().unwrap());
        assert_eq!(header & 0x0fff_ffff_ffff_ffff, 61);
        assert_eq!(header >> 60, 2);
    }

    #[test]
    fn xf_used_data_uses_padded_payload_size() {
        // Real macOS APFS and linux-apfs `apfsck` (`inode.c`) interpret `xf_used_data`
        // as the padded payload size after the `xf_num_exts * 4` descriptor table,
        // differing from the ambiguous wording in Apple's APFS Reference PDF.
        let mut inode = vec![0u8; 92];
        set_xfield::<()>(&mut inode, 8, 0x20, Some(vec![0u8; 40])).unwrap();
        let num_exts = u16::from_le_bytes([inode[92], inode[93]]);
        let used_data = u16::from_le_bytes([inode[94], inode[95]]);
        assert_eq!(num_exts, 1);
        assert_eq!(used_data, 40);
        assert_eq!(inode.len(), 92 + 4 + 4 + 40);
        validate_xfields::<()>(&inode).unwrap();

        // Setting `xf_used_data` to include the 4-byte descriptor (44) must be rejected.
        w16(&mut inode, 94, 44);
        assert_eq!(
            validate_xfields::<()>(&inode).unwrap_err().kind(),
            ErrorKind::Unsupported
        );
    }
}
