io_transform! {
use super::Container;
use super::super::storage::BlockDevice;
use alloc::{
    collections::BTreeSet,
    vec,
    vec::Vec,
};
use crate::types::checksum::verify_object;
use crate::types::{
    CheckpointMapping, ContainerSuperblock, FileExtentRecord, FileSystemKey, InodeRecord, ObjectMapBlock,
    ObjectMapValue, OwnedEntry, VirtualObjectMap, VolumeSuperblock,
};
use crate::types::{le_u32, le_u64};
use crate::write::{
    self, Allocation, AllocationChunk, BLOCK, CibBlock, MAX_FILE_SIZE, Pool, Records,
    TreeObjects, WriteOperation, WriteState, merge_extent_refs, object, omap, omap_entry,
    record_writer, seal, unsupported, w32, w64,
};
use hadris_fs::{Error, ErrorKind, FsResult};
use hadris_storage::BlockIndex;

const WRITE_RUN: usize = 32;
const VOLUME_FEATURE_HARDLINK_MAP: u64 = 0x2;
/// Offsets of the internal pool's and the main device's free queues in the
/// space manager.
const POOL_QUEUE: usize = 200;
const MAIN_QUEUE: usize = 240;

struct StagedFile {
    allocated: u64,
    freed: Vec<write::BlockRange>,
}

fn write_error<E>(e: crate::ApfsError) -> Error<E> {
    match e {
        crate::ApfsError::InvalidValue("APFS write space exhausted") => {
            Error::new(ErrorKind::NoSpace, "APFS write space exhausted")
        }
        other => other.into(),
    }
}

fn extent_entries(extents: &[FileExtentRecord]) -> Vec<OwnedEntry> {
    let mut runs: Vec<_> = extents
        .iter()
        .map(|e| (e.physical_block, e.length / BLOCK as u64, e.id))
        .collect();
    runs.sort_unstable();
    merge_extent_refs(runs)
}

fn check_ring_geometry<E>(count: u32, start: u32, len: u32, next: u32) -> FsResult<(), E> {
    if count < 4 || start >= count || len == 0 || len > count || next >= count {
        return Err(unsupported("APFS checkpoint ring geometry for writes"));
    }
    Ok(())
}

fn free_ring_run<E>(count: u32, start: u32, len: u32, next: u32, want: u32) -> FsResult<u32, E> {
    check_ring_geometry(count, start, len, next)?;
    if want > count - len {
        return Err(unsupported("APFS checkpoint ring geometry for writes"));
    }
    for step in 0..count {
        let candidate = (u64::from(next) + u64::from(step)) % u64::from(count);
        let c = candidate as u32;
        let busy = |idx: u32| {
            (u64::from(idx) + u64::from(count) - u64::from(start)) % u64::from(count)
                < u64::from(len)
        };
        if (0..want).all(|at| !busy((c + at) % count)) {
            return Ok(c);
        }
    }
    Err(unsupported("APFS checkpoint ring has too few inactive slots"))
}

fn zero(data: &[u8]) -> bool {
    data.iter().all(|b| *b == 0)
}

fn extent_block_at(extents: &[FileExtentRecord], logical: u64) -> Option<u64> {
    let idx = extents.partition_point(|e| e.logical_address + e.length <= logical);
    extents.get(idx).and_then(|e| {
        if logical >= e.logical_address && logical < e.logical_address + e.length {
            Some(e.physical_block + (logical - e.logical_address) / BLOCK as u64)
        } else {
            None
        }
    })
}

impl<D: BlockDevice> Container<D> {
    pub(crate) async fn validate_write(
        &mut self,
        checkpoint: &ContainerSuperblock,
        volume: &VolumeSuperblock,
    ) -> FsResult<(), D::Error> {
        let state = self.load_write(checkpoint, volume).await?;
        self.write_state = Some(state);
        Ok(())
    }

    pub(crate) fn cached_write_inode(&self, id: u64) -> Option<FsResult<InodeRecord, D::Error>> {
        if self.write_in_flight {
            return None;
        }
        let state = self.write_state.as_ref()?;
        Some(match state.records.inode::<D::Error>(id) {
            Ok(inode) => Ok(inode),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                Err(ErrorKind::InvalidHandle.into())
            }
            Err(error) => Err(error),
        })
    }

    pub(crate) fn cached_write_extents(&self, id: u64) -> Option<Vec<FileExtentRecord>> {
        if self.write_in_flight {
            return None;
        }
        let state = self.write_state.as_ref()?;
        let first = state.extents.partition_point(|e| e.id < id);
        let end = first + state.extents[first..].partition_point(|e| e.id == id);
        Some(state.extents[first..end].to_vec())
    }

    pub(crate) async fn flush_write(&mut self) -> FsResult<(), D::Error> {
        if self.write_in_flight {
            return Err(Error::new(
                ErrorKind::ReadOnly,
                "APFS writer requires reopening after interrupted transaction",
            ));
        }
        self.device.flush().await
    }

    async fn checked_object(
        &mut self,
        block: u64,
        oid: u64,
        kind: u32,
        xid: u64,
        live: &mut BTreeSet<u64>,
    ) -> FsResult<Vec<u8>, D::Error> {
        if !live.insert(block) {
            return Err(Error::new(ErrorKind::Corrupt, "APFS metadata block alias"));
        }
        let b = self.read_apfs_block_vec(block).await?;
        verify_object(&b)?;
        let h = crate::types::ObjectHeader::parse(&b)?;
        if h.identifier != oid || h.object_type != kind || h.transaction_identifier > xid {
            return Err(unsupported(
                "APFS write object storage type or transaction",
            ));
        }
        Ok(b)
    }

    async fn write_tree(
        &mut self,
        root: u64,
        subtype: u32,
        objects: TreeObjects<'_>,
        xid: u64,
        live: &mut BTreeSet<u64>,
        blocks: &mut Vec<u64>,
    ) -> FsResult<Vec<OwnedEntry>, D::Error> {
        let storage = objects.storage();
        let root_block = objects.resolve(root)?;
        let root_data = self
            .checked_object(
                root_block,
                root,
                storage | 2,
                xid,
                live,
            )
            .await?;
        blocks.push(root_block);
        let node = crate::types::OwnedBTreeNode::parse(root_data)?;
        let info = node.tree_info()?;
        // Beyond the storage, flags can give an insertion order or unaligned records.
        if info.fixed.flags & !0x42 != objects.tree_flags()
            || info.fixed.node_size != BLOCK as u32
            || node.node()?.object.subtype != subtype
        {
            return Err(unsupported("APFS write B-tree flags or subtype"));
        }
        let header = node.node()?;
        let record = match subtype {
            9 => write::btree::FREE_QUEUE_RECORD,
            11 => (16, 16),
            _ => (0, 0),
        };
        let fixed = record != (0, 0);
        if header.flags & !7 != 0
            || (header.flags & 4 != 0) != fixed
            || (header.flags & 2 != 0) != (header.level == 0)
            || (info.fixed.key_size as usize, info.fixed.value_size as usize) != record
        {
            return Err(unsupported("APFS write B-tree node layout"));
        }
        let mut stack = vec![node];
        let mut entries = Vec::new();
        while let Some(node) = stack.pop() {
            let records = node.owned_entries(Some(info))?;
            if node.is_leaf()? {
                entries.extend(records);
                continue;
            }
            if records.is_empty() {
                return Err(ErrorKind::Corrupt.into());
            }
            for e in records.into_iter().rev() {
                if e.value.len() != 8 {
                    return Err(unsupported("APFS hashed B-tree child"));
                }
                let oid = le_u64(&e.value, 0)?;
                let block = objects.resolve(oid)?;
                let b = self
                    .checked_object(
                        block,
                        oid,
                        storage | 3,
                        xid,
                        live,
                    )
                    .await?;
                blocks.push(block);
                let child = crate::types::OwnedBTreeNode::parse(b)?;
                let header = child.node()?;
                if header.object.subtype != subtype
                    || node.node()?.level.checked_sub(1) != Some(header.level)
                    || header.flags & !6 != 0
                    || (header.flags & 4 != 0) != fixed
                    || (header.flags & 2 != 0) != (header.level == 0)
                {
                    return Err(ErrorKind::Corrupt.into());
                }
                stack.push(child);
            }
        }
        Ok(entries)
    }

    async fn write_map(
        &mut self,
        block: u64,
        xid: u64,
        live: &mut BTreeSet<u64>,
        blocks: &mut Vec<u64>,
    ) -> FsResult<(ObjectMapBlock, Vec<OwnedEntry>), D::Error> {
        let b = self
            .checked_object(block, block, 0x4000_000b, xid, live)
            .await?;
        blocks.push(block);
        let map = ObjectMapBlock::parse(&b)?;
        if map.flags & !1 != 0
            || map.snapshot_count != 0
            || map.tree_type != 0x4000_0002
            || map.snapshot_tree_oid != 0
            || map.most_recent_snapshot_identifier != 0
            || map.pending_revert_minimum_identifier != 0
            || map.pending_revert_maximum_identifier != 0
        {
            return Err(unsupported("APFS write object map snapshots or flags"));
        }
        let entries = self
            .write_tree(map.tree_oid, 11, TreeObjects::Physical, xid, live, blocks)
            .await?;
        let mut previous = None;
        for e in &entries {
            let k = (le_u64(&e.key, 0)?, le_u64(&e.key, 8)?);
            let v = ObjectMapValue::parse(&e.value)?;
            if e.key.len() != 16
                || e.value.len() != 16
                || v.flags != 0
                || v.size != BLOCK as u32
                || k.1 > xid
                || previous.is_some_and(|p| p >= k)
            {
                return Err(unsupported("APFS write object map records"));
            }
            previous = Some(k);
        }
        Ok((map, entries))
    }

    /// Reads the free queue described at `at` in the space manager: the runs
    /// of blocks that recent checkpoints still used.
    async fn free_queue(
        &mut self,
        sm: &[u8],
        at: usize,
        mappings: &[CheckpointMapping],
        xid: u64,
        live: &mut BTreeSet<u64>,
        blocks: &mut Vec<u64>,
    ) -> FsResult<Vec<write::BlockRange>, D::Error> {
        let queued = le_u64(sm, at)?;
        let root = le_u64(sm, at + 8)?;
        let mut runs = Vec::new();
        let mut total = 0u64;
        if root != 0 {
            for e in self
                .write_tree(root, 9, TreeObjects::Ephemeral(mappings), xid, live, blocks)
                .await?
            {
                let count = if e.value.is_empty() { 1 } else { le_u64(&e.value, 0)? };
                if count == 0 || le_u64(&e.key, 0)? > xid {
                    return Err(ErrorKind::Corrupt.into());
                }
                total = total.checked_add(count).ok_or(crate::ApfsError::AddressOverflow)?;
                runs.push((le_u64(&e.key, 8)?, count));
            }
        }
        if total != queued {
            return Err(Error::new(ErrorKind::Corrupt, "APFS free queue block count"));
        }
        Ok(runs)
    }

    async fn load_write(
        &mut self,
        nx: &ContainerSuperblock,
        volume: &VolumeSuperblock,
    ) -> FsResult<WriteState, D::Error> {
        if self.write_in_flight {
            return Err(Error::new(
                ErrorKind::ReadOnly,
                "APFS writer requires reopening after interrupted transaction",
            ));
        }
        if !self.device.writable() {
            return Err(ErrorKind::ReadOnly.into());
        }
        if self.device.physical_block_size().get() > BLOCK as u32
            || BLOCK as u32 % self.device.physical_block_size().get() != 0
            || self.device.disk_offset() % u64::from(self.device.physical_block_size().get()) != 0
        {
            return Err(unsupported("APFS write physical block alignment"));
        }
        if self.latest_superblock().await? != *nx {
            return Err(Error::new(
                ErrorKind::Busy,
                "APFS checkpoint changed since mount",
            ));
        }
        if nx.object.object_type != 0x8000_0001
            || nx.object.identifier != 1
            || nx.object.transaction_identifier == 0
            || nx.next_transaction_identifier <= nx.object.transaction_identifier
        {
            return Err(unsupported(
                "APFS write container object or transaction identifiers",
            ));
        }
        if nx.block_size != BLOCK as u32
            || nx.compatible_features != 0
            || nx.readonly_compatible_features != 0
            || nx.incompatible_features != 2
            || nx.volumes().count() != 1
            || nx.volumes().next() != Some(volume.object.identifier)
            || nx.keylocker_blocks != 0
            || nx.flags & !4 != 0
        {
            return Err(unsupported(
                "APFS write container features or multiple volumes",
            ));
        }
        if volume.flags != 1
            || volume.readonly_compatible_features != 0
            || volume.incompatible_features & !8 != 0
            || volume.number_snapshots != 0
            || volume.fext_tree_oid != 0
        {
            return Err(unsupported(
                "APFS write encrypted, sealed, snapshot or case-insensitive volume",
            ));
        }
        if volume.optional_features & !VOLUME_FEATURE_HARDLINK_MAP != 0 {
            return Err(unsupported("APFS write volume optional features"));
        }
        let dc = nx.checkpoint_descriptor_area_block_count;
        let db = nx.checkpoint_data_area_block_count;
        let base = nx.checkpoint_descriptor_area_block;
        let data = nx.checkpoint_data_area_block;
        if dc & (1 << 31) != 0
            || db & (1 << 31) != 0
            || base == 0
            || data == 0
            || base
                .checked_add(u64::from(dc))
                .is_none_or(|e| e > nx.block_count)
            || data
                .checked_add(u64::from(db))
                .is_none_or(|e| e > nx.block_count)
            || (base < data + u64::from(db) && data < base + u64::from(dc))
        {
            return Err(unsupported("APFS write checkpoint areas"));
        }
        let desc_start = nx.checkpoint_descriptor_area_start_index;
        let desc_len = nx.checkpoint_descriptor_area_length;
        if desc_len == 0 || desc_len > dc || desc_start >= dc {
            return Err(unsupported("APFS write checkpoint ring geometry"));
        }
        let mut raw = None;
        for step in 0..desc_len {
            let idx = ((u64::from(desc_start) + u64::from(step)) % u64::from(dc)) as u32;
            let b = self.read_apfs_block_vec(base + u64::from(idx)).await?;
            if verify_object(&b).is_ok() && ContainerSuperblock::parse(&b).is_ok_and(|s| s == *nx)
            {
                raw = Some(b);
                break;
            }
        }
        let raw = raw.ok_or_else(|| {
            Error::new(
                ErrorKind::Corrupt,
                "APFS checkpoint superblock not in active descriptor interval",
            )
        })?;
        if !zero(&raw[1232..1264]) || !zero(&raw[1264 + 8..1296]) || !zero(&raw[1344..1384]) {
            return Err(unsupported("APFS write container extension objects"));
        }
        let desc_next = le_u32(&raw, 128)?;
        free_ring_run::<D::Error>(dc, desc_start, desc_len, desc_next, 2)?;
        let data_start = le_u32(&raw, 144)?;
        let data_len = le_u32(&raw, 148)?;
        let data_next = le_u32(&raw, 132)?;
        check_ring_geometry(db, data_start, data_len, data_next)?;
        let maps = self.checkpoint_map_blocks(nx).await?;
        if maps.is_empty()
            || maps.iter().enumerate().any(|(index, map)| {
                map.object.object_type != 0x4000_000c
                    || map.object.transaction_identifier != nx.object.transaction_identifier
                    || map.flags != u32::from(index + 1 == maps.len())
            })
        {
            return Err(unsupported("APFS write checkpoint map chain"));
        }
        let mappings: Vec<_> = maps.into_iter().flat_map(|map| map.mappings).collect();
        if mappings.iter().any(|m| {
                m.size != BLOCK as u32
                    || m.filesystem_identifier != 0
                    || m.address < data
                    || m.address >= data + u64::from(db)
                    || (m.address - data + u64::from(db) - u64::from(data_start))
                        % u64::from(db)
                        >= u64::from(data_len)
            })
        {
            return Err(unsupported("APFS write ephemeral checkpoint objects"));
        }
        let sm_mapping = mappings
            .iter()
            .find(|m| m.container_identifier == nx.space_manager_oid && m.object_type == 0x8000_0005)
            .ok_or_else(|| unsupported("APFS write spaceman checkpoint mapping"))?;
        let reap_mapping = mappings
            .iter()
            .find(|m| m.container_identifier == nx.reaper_oid && m.object_type == 0x8000_0011)
            .ok_or_else(|| unsupported("APFS write reaper checkpoint mapping"))?;
        let mut live = BTreeSet::new();
        let mut pool_live = BTreeSet::new();
        let mut sm = self
            .checked_object(
                sm_mapping.address,
                nx.space_manager_oid,
                0x8000_0005,
                nx.object.transaction_identifier,
                &mut live,
            )
            .await?;
        let reaper = self
            .checked_object(
                reap_mapping.address,
                nx.reaper_oid,
                0x8000_0011,
                nx.object.transaction_identifier,
                &mut live,
            )
            .await?;
        if !zero(&sm[96..128])
            || !zero(&sm[132..144])
            || le_u32(&sm, 144)? & !1 != 0
            || !zero(&sm[184..200])
            || !zero(&sm[226..240])
            || !zero(&sm[266..320])
            || !zero(&sm[344..2520])
            || le_u32(&sm, 336)? != 1
            || le_u32(&sm, 340)? != 2520
            || le_u32(&sm, 32)? != BLOCK as u32
            || le_u32(&sm, 36)? != BLOCK as u32 * 8
            || le_u32(&sm, 40)? != (BLOCK as u32 - 40) / 32
            || le_u32(&sm, 44)? != (BLOCK as u32 - 40) / 8
        {
            return Err(unsupported(
                "APFS write spaceman tier 2 queue, reserves or allocation zones",
            ));
        }
        let mut queue_blocks = Vec::new();
        let pool_queued = self
            .free_queue(
                &sm,
                POOL_QUEUE,
                &mappings,
                nx.object.transaction_identifier,
                &mut live,
                &mut queue_blocks,
            )
            .await?;
        let main_queued = self
            .free_queue(
                &sm,
                MAIN_QUEUE,
                &mappings,
                nx.object.transaction_identifier,
                &mut live,
                &mut queue_blocks,
            )
            .await?;
        if mappings.len() != 2 + queue_blocks.len() {
            return Err(unsupported("APFS write ephemeral checkpoint objects"));
        }
        if !zero(&reaper[48..64])
            || !zero(&reaper[68..108])
            || !zero(&reaper[112..])
            || le_u64(&reaper, 40)?.checked_add(1) != Some(le_u64(&reaper, 32)?)
            || le_u32(&reaper, 64)? & !1 != 0
        {
            return Err(unsupported("APFS write pending reaper work"));
        }
        let summary = crate::types::SpaceManagerSummary::parse(&sm)?;
        if summary.main_device.block_count != nx.block_count
            || summary.main_device.chunk_info_address_block_count != 0
            || summary.main_device.address_offset < 2520
        {
            return Err(unsupported("APFS write spaceman device layout"));
        }
        let mut pool = Pool::parse(&sm, nx.block_count)?;
        for index in 0..pool.bitmaps.len() {
            let block = pool.bitmap_block(index);
            pool.bitmaps[index].bytes = self.read_apfs_block_vec(block).await?;
        }
        let mut cibs = Vec::new();
        let mut chunks = Vec::new();
        let mut start = 0u64;
        let mut free = 0u64;
        for address in summary.main_device_chunk_info_block_addresses(&sm)? {
            let b = self
                .checked_object(
                    address,
                    address,
                    0x4000_0007,
                    nx.object.transaction_identifier,
                    &mut pool_live,
                )
                .await?;
            let cib_index = cibs.len();
            if le_u32(&b, 32)? != cib_index as u32 {
                return Err(ErrorKind::Corrupt.into());
            }
            let first_chunk = chunks.len();
            for ci in crate::types::parse_chunk_info_block(&b)? {
                if ci.address != start
                    || ci.block_count == 0
                    || ci.block_count > BLOCK as u32 * 8
                    || ci
                        .address
                        .checked_add(u64::from(ci.block_count))
                        .is_none_or(|end| end > nx.block_count)
                {
                    return Err(ErrorKind::Corrupt.into());
                }
                let bitmap = if ci.bitmap_address == 0 {
                    if ci.free_count != ci.block_count {
                        return Err(ErrorKind::Corrupt.into());
                    }
                    vec![0; BLOCK]
                } else {
                    if !pool_live.insert(ci.bitmap_address) {
                        return Err(ErrorKind::Corrupt.into());
                    }
                    self.read_apfs_block_vec(ci.bitmap_address).await?
                };
                let actual = (0..ci.block_count as usize)
                    .filter(|bit| bitmap[bit / 8] & (1 << (bit % 8)) == 0)
                    .count() as u32;
                if actual != ci.free_count {
                    return Err(Error::new(
                        ErrorKind::Corrupt,
                        "APFS allocation bitmap free count",
                    ));
                }
                start += u64::from(ci.block_count);
                free += u64::from(ci.free_count);
                chunks.push(AllocationChunk {
                    start: ci.address,
                    count: ci.block_count,
                    free_count: ci.free_count,
                    bitmap,
                    bitmap_block: ci.bitmap_address,
                    cib_index,
                });
            }
            cibs.push(CibBlock {
                block: address,
                bytes: b,
                first_chunk,
            });
        }
        if start != nx.block_count
            || free != summary.main_device.free_count
            || le_u64(&sm, 56)? != chunks.len() as u64
        {
            return Err(ErrorKind::Corrupt.into());
        }
        let mut allocation = Allocation {
            chunks,
            free,
            next_oid: nx.next_object_identifier,
            avoid: [nx.space_manager_oid, nx.reaper_oid],
            cursor: 0,
            dirty_chunks: BTreeSet::new(),
        };
        // The queues keep the blocks of older checkpoints. The next transaction
        // only relies on the current one, so it can release them all.
        for (start, count) in pool_queued {
            for block in start..start.saturating_add(count) {
                if !pool.allocated(block) {
                    return Err(Error::new(ErrorKind::Corrupt, "APFS queued block marked free"));
                }
                pool.free(block);
            }
        }
        for (start, count) in main_queued {
            for block in start..start.saturating_add(count) {
                if !allocation.allocated(block) {
                    return Err(Error::new(ErrorKind::Corrupt, "APFS queued block marked free"));
                }
                allocation.free_block(block);
            }
        }
        let mut free_queues = Vec::new();
        for at in [POOL_QUEUE, MAIN_QUEUE] {
            w64(&mut sm, at, 0);
            w64(&mut sm, at + 16, 0);
            let root = le_u64(&sm, at + 8)?;
            if root != 0 {
                let empty = write::btree::empty_free_queue(root, nx.object.transaction_identifier)?;
                free_queues.push((root, empty));
            }
        }
        free_ring_run::<D::Error>(
            db,
            data_start,
            data_len,
            data_next,
            2 + free_queues.len() as u32,
        )?;
        if !pool.holds_exactly(&pool_live) {
            return Err(Error::new(
                ErrorKind::Corrupt,
                "APFS internal pool bitmap does not match its blocks",
            ));
        }
        let mut container_meta_blocks = Vec::new();
        let (_, container_entries) = self
            .write_map(
                nx.object_map_oid,
                nx.object.transaction_identifier,
                &mut live,
                &mut container_meta_blocks,
            )
            .await?;
        let mut value = None;
        for e in &container_entries {
            if le_u64(&e.key, 0)? != volume.object.identifier {
                return Err(unsupported("APFS write container virtual objects"));
            }
            value = Some(ObjectMapValue::parse(&e.value)?);
        }
        let v = value.ok_or(crate::ApfsError::InvalidValue("APFS write volume mapping"))?;
        let vb = self
            .checked_object(
                v.address,
                volume.object.identifier,
                13,
                nx.object.transaction_identifier,
                &mut live,
            )
            .await?;
        if VolumeSuperblock::parse(&vb)? != *volume {
            return Err(ErrorKind::Busy.into());
        }
        if !zero(&vb[72..88])
            || !(zero(&vb[96..116])
                || (le_u32(&vb, 96)? == 5
                    && le_u32(&vb, 100)? == 0
                    && le_u32(&vb, 104)? == 6))
            || !zero(&vb[160..176])
            || le_u64(&vb, 208)? != 0
            || !zero(&vb[964..984])
            || !zero(&vb[1000..1040])
            || !zero(&vb[1048..1056])
            || !zero(&vb[1072..1104])
            || !zero(&vb[1108..1120])
            || !zero(&vb[1136..])
            || le_u32(&vb, 116)? != 2
            || le_u32(&vb, 120)? != 0x4000_0002
            || le_u32(&vb, 124)? != 0x4000_0002
        {
            return Err(unsupported(
                "APFS write volume extensions, roles or reserves",
            ));
        }
        container_meta_blocks.push(v.address);
        let mut volume_meta_blocks = Vec::new();
        let (_, ventries) = self
            .write_map(
                volume.object_map_oid,
                volume.object.transaction_identifier,
                &mut live,
                &mut volume_meta_blocks,
            )
            .await?;
        let values: Vec<_> = ventries
            .iter()
            .map(|e| {
                Ok((
                    crate::types::ObjectMapKey {
                        oid: le_u64(&e.key, 0)?,
                        xid: le_u64(&e.key, 8)?,
                    },
                    ObjectMapValue::parse(&e.value)?,
                ))
            })
            .collect::<crate::Result<_>>()?;
        let virtual_map = VirtualObjectMap::new(&values, volume.object.transaction_identifier);
        if nx.next_object_identifier
            <= values
                .iter()
                .map(|(k, _)| k.oid)
                .max()
                .unwrap_or(0)
        {
            return Err(ErrorKind::Corrupt.into());
        }
        let entries = self
            .write_tree(
                volume.root_tree_oid,
                14,
                TreeObjects::Virtual(&virtual_map),
                volume.object.transaction_identifier,
                &mut live,
                &mut volume_meta_blocks,
            )
            .await?;
        let records = Records {
            entries,
            next_id: le_u64(&vb, 176)?,
            hashed: volume.directory_key_layout()
                == crate::types::filesystem::DirectoryKeyLayout::Hashed,
        };
        let extents = records.validate::<D::Error>(volume, nx.block_count)?;
        let references = self
            .write_tree(
                volume.extent_reference_tree_oid,
                15,
                TreeObjects::Physical,
                volume.object.transaction_identifier,
                &mut live,
                &mut volume_meta_blocks,
            )
            .await?;
        let mut runs = Vec::with_capacity(references.len());
        for e in &references {
            let run = (
                le_u64(&e.key, 0)? & 0x0fff_ffff_ffff_ffff,
                le_u64(&e.value, 0)? & 0x0fff_ffff_ffff_ffff,
                le_u64(&e.value, 8)?,
            );
            if *e != write::extent_ref(run.0, run.1, run.2) {
                return Err(unsupported("APFS write extent references or clones"));
            }
            runs.push(run);
        }
        if merge_extent_refs(runs) != extent_entries(&extents) {
            return Err(unsupported("APFS write extent references or clones"));
        }
        let mut snap_blocks = Vec::new();
        if !self
            .write_tree(
                volume.snapshot_metadata_tree_oid,
                16,
                TreeObjects::Physical,
                volume.object.transaction_identifier,
                &mut live,
                &mut snap_blocks,
            )
            .await?
            .is_empty()
        {
            return Err(unsupported("APFS write snapshot metadata"));
        }
        let reserved = [
            0..1,
            base..base + u64::from(dc),
            data..data + u64::from(db),
            pool.slots(),
            pool.blocks(),
        ];
        let is_reserved = |block: u64| reserved.iter().any(|range| range.contains(&block));
        for (index, range) in reserved.iter().enumerate() {
            if reserved[..index]
                .iter()
                .any(|other| range.start < other.end && other.start < range.end)
            {
                return Err(Error::new(
                    ErrorKind::Corrupt,
                    "APFS reserved areas overlap",
                ));
            }
        }
        for mapping in &mappings {
            live.remove(&mapping.address);
        }
        if live.iter().copied().any(is_reserved) {
            return Err(Error::new(
                ErrorKind::Corrupt,
                "APFS metadata overlaps a reserved area",
            ));
        }
        if reserved
            .iter()
            .cloned()
            .flatten()
            .chain(live.iter().copied())
            .any(|block| !allocation.allocated(block))
        {
            return Err(Error::new(
                ErrorKind::Corrupt,
                "APFS live metadata marked free",
            ));
        }
        for e in &extents {
            let end = e.physical_block + e.length / BLOCK as u64;
            if (e.physical_block..end)
                .any(|block| !allocation.allocated(block) || live.contains(&block) || is_reserved(block))
            {
                return Err(Error::new(
                    ErrorKind::Corrupt,
                    "APFS file extent allocation overlaps metadata",
                ));
            }
        }
        let (mut files, mut directories, mut symlinks) = (0u64, 0u64, 0u64);
        for e in &records.entries {
            if FileSystemKey::parse(&e.key)?.record_type == 3 {
                let inode = InodeRecord::parse(&e.key, &e.value)?;
                match inode.mode & 0o170000 {
                    0o100000 => files += 1,
                    0o040000 if inode.id > 3 => directories += 1,
                    0o120000 => symlinks += 1,
                    _ => {}
                }
            }
        }
        // Ensure the selected checkpoint is durable before a future transaction can
        // allocate and overwrite blocks that this checkpoint's bitmap freed.
        self.device.flush().await?;
        Ok(WriteState {
            nx: raw,
            volume: vb,
            sm,
            reaper,
            free_queues,
            allocation,
            pool,
            records,
            cibs,
            extents,
            volume_meta_blocks,
            container_meta_blocks,
            files,
            directories,
            symlinks,
            desc_start,
            desc_len,
            desc_next,
            data_start,
            data_len,
            data_next,
        })
    }

    async fn stage_file(
        &mut self,
        state: &mut WriteState,
        node: u64,
        new_len: u64,
        now: u64,
        write: Option<(u64, &[u8])>,
        writes: &mut Vec<(u64, Vec<u8>)>,
    ) -> FsResult<StagedFile, D::Error> {
        let inode = state.records.inode::<D::Error>(node)?;
        if inode.mode & 0o170000 != 0o100000 {
            return Err(if inode.mode & 0o170000 == 0o040000 {
                ErrorKind::IsADirectory
            } else {
                ErrorKind::Unsupported
            }
            .into());
        }
        if new_len > MAX_FILE_SIZE {
            return Err(ErrorKind::FileTooLarge.into());
        }
        let old_len = inode.data_stream_size.unwrap_or(0);
        let new_blocks = new_len.div_ceil(BLOCK as u64);
        let limit = new_blocks * BLOCK as u64;
        let first = state.extents.partition_point(|e| e.id < node);
        let end = first + state.extents[first..].partition_point(|e| e.id == node);
        let old = &state.extents[first..end];

        let mut dirty_logical = BTreeSet::new();
        if new_len < old_len && new_len % BLOCK as u64 != 0 {
            let tail = (new_len / BLOCK as u64) * BLOCK as u64;
            if extent_block_at(old, tail).is_some() {
                dirty_logical.insert(tail);
            }
        }
        if new_len > old_len && old_len % BLOCK as u64 != 0 {
            let old_tail = (old_len / BLOCK as u64) * BLOCK as u64;
            if extent_block_at(old, old_tail).is_some() {
                dirty_logical.insert(old_tail);
            }
        }
        if let Some((offset, data)) = write
            && !data.is_empty()
        {
            let first_blk = offset / BLOCK as u64;
            let last_blk = (offset + data.len() as u64 - 1) / BLOCK as u64;
            for blk in first_blk..=last_blk {
                dirty_logical.insert(blk * BLOCK as u64);
            }
        }

        let mut freed = Vec::new();
        let mut next = Vec::new();
        for e in old {
            let e_end = e.logical_address + e.length;
            if e.logical_address >= limit {
                freed.push((e.physical_block, e.length / BLOCK as u64));
                continue;
            }
            let live_end = e_end.min(limit);
            if e_end > limit {
                let drop_blocks = (e_end - limit) / BLOCK as u64;
                let drop_phys = e.physical_block + (limit - e.logical_address) / BLOCK as u64;
                freed.push((drop_phys, drop_blocks));
            }
            let mut cur = e.logical_address;
            for &d in dirty_logical.range(e.logical_address..live_end) {
                if d > cur {
                    next.push(FileExtentRecord {
                        id: node,
                        logical_address: cur,
                        length: d - cur,
                        flags: 0,
                        physical_block: e.physical_block + (cur - e.logical_address) / BLOCK as u64,
                        cryptography_id: 0,
                    });
                }
                freed.push((e.physical_block + (d - e.logical_address) / BLOCK as u64, 1));
                cur = d + BLOCK as u64;
            }
            if cur < live_end {
                next.push(FileExtentRecord {
                    id: node,
                    logical_address: cur,
                    length: live_end - cur,
                    flags: 0,
                    physical_block: e.physical_block + (cur - e.logical_address) / BLOCK as u64,
                    cryptography_id: 0,
                });
            }
        }

        let mut allocated = 0u64;
        for &logical in &dirty_logical {
            let source_block = extent_block_at(old, logical);
            let physical = state.allocation.allocate().map_err(write_error)?;
            allocated += 1;
            let full_overwrite = write.is_some_and(|(off, data)| {
                off <= logical && off.saturating_add(data.len() as u64) >= logical + BLOCK as u64
            });
            let block_buf = if full_overwrite {
                let (off, data) = write.expect("checked full_overwrite");
                let slice_start = (logical - off) as usize;
                let mut b = data[slice_start..slice_start + BLOCK].to_vec();
                if new_len < logical + BLOCK as u64 {
                    b[(new_len - logical) as usize..].fill(0);
                }
                b
            } else {
                let mut b = if let Some(src) = source_block {
                    self.read_apfs_block_vec(src).await?
                } else {
                    vec![0; BLOCK]
                };
                if old_len < logical + BLOCK as u64 {
                    b[old_len.saturating_sub(logical) as usize..].fill(0);
                }
                if let Some((off, data)) = write {
                    let start = off.max(logical);
                    let end = (off + data.len() as u64).min(logical + BLOCK as u64);
                    if start < end {
                        b[(start - logical) as usize..(end - logical) as usize]
                            .copy_from_slice(&data[(start - off) as usize..(end - off) as usize]);
                    }
                }
                if new_len < logical + BLOCK as u64 {
                    b[(new_len - logical) as usize..].fill(0);
                }
                b
            };
            writes.push((physical, block_buf));
            next.push(FileExtentRecord {
                id: node,
                logical_address: logical,
                length: BLOCK as u64,
                flags: 0,
                physical_block: physical,
                cryptography_id: 0,
            });
        }

        next.sort_unstable_by_key(|e| e.logical_address);
        let mut merged: Vec<FileExtentRecord> = Vec::with_capacity(next.len());
        for e in next {
            if let Some(last) = merged.last_mut()
                && last.logical_address + last.length == e.logical_address
                && last.physical_block + last.length / BLOCK as u64 == e.physical_block
            {
                last.length += e.length;
            } else {
                merged.push(e);
            }
        }
        let written = write.map_or(0, |(_, data)| data.len() as u64);
        state
            .records
            .replace_extents::<D::Error>(node, new_len, written, &merged)?;
        state.records.touch_inode::<D::Error>(node, now)?;
        state.extents.splice(first..end, merged);
        Ok(StagedFile { allocated, freed })
    }

    pub(crate) async fn mutate(
        &mut self,
        checkpoint: &mut ContainerSuperblock,
        volume: &mut VolumeSuperblock,
        now: u64,
        operation: WriteOperation<'_>,
    ) -> FsResult<Option<u64>, D::Error> {
        if self.write_in_flight {
            return Err(Error::new(
                ErrorKind::ReadOnly,
                "APFS writer requires reopening after interrupted transaction",
            ));
        }
        let mut state = match self.write_state.take() {
            Some(state) => state,
            None => self.load_write(checkpoint, volume).await?,
        };
        let mut writes = Vec::new();
        let (created, data_added, freed_data) = match operation {
            WriteOperation::Write { node, offset, data } => {
                if data.is_empty() {
                    self.write_state = Some(state);
                    return Ok(None);
                }
                let old = state
                    .records
                    .inode::<D::Error>(node)?
                    .data_stream_size
                    .unwrap_or(0);
                let end = offset
                    .checked_add(data.len() as u64)
                    .ok_or_else(|| Error::from(ErrorKind::FileTooLarge))?;
                let staged = self
                    .stage_file(&mut state, node, old.max(end), now, Some((offset, data)), &mut writes)
                    .await?;
                (None, staged.allocated, staged.freed)
            }
            WriteOperation::Truncate { node, len } => {
                let old = state.records.inode::<D::Error>(node)?;
                if old.mode & 0o170000 != 0o100000 {
                    return Err(if old.mode & 0o170000 == 0o040000 {
                        ErrorKind::IsADirectory
                    } else {
                        ErrorKind::Unsupported
                    }
                    .into());
                }
                let old_len = old.data_stream_size.unwrap_or(0);
                if old_len == len && old.modification_time_ns == now && old.change_time_ns == now {
                    self.write_state = Some(state);
                    return Ok(None);
                }
                let staged = self
                    .stage_file(&mut state, node, len, now, None, &mut writes)
                    .await?;
                (None, staged.allocated, staged.freed)
            }
            other => {
                let outcome = state.records.metadata::<D::Error>(volume, now, other)?;
                if let Some(rem_id) = outcome.removed {
                    let r_start = state.extents.partition_point(|e| e.id < rem_id);
                    let r_end = r_start
                        + state.extents[r_start..].partition_point(|e| e.id == rem_id);
                    state.extents.drain(r_start..r_end);
                }
                state.files = state
                    .files
                    .checked_add_signed(outcome.delta_files)
                    .ok_or(crate::ApfsError::AddressOverflow)?;
                state.directories = state
                    .directories
                    .checked_add_signed(outcome.delta_dirs)
                    .ok_or(crate::ApfsError::AddressOverflow)?;
                state.symlinks = state
                    .symlinks
                    .checked_add_signed(outcome.delta_symlinks)
                    .ok_or(crate::ApfsError::AddressOverflow)?;
                (outcome.created, 0, outcome.freed_data)
            }
        };

        let xid = checkpoint.next_transaction_identifier.max(
            checkpoint
                .object
                .transaction_identifier
                .checked_add(1)
                .ok_or(crate::ApfsError::AddressOverflow)?,
        );
        let next_xid = xid
            .checked_add(1)
            .ok_or(crate::ApfsError::AddressOverflow)?;

        let fst = write::btree::build(
            &state.records.entries,
            xid,
            14,
            false,
            None,
            &mut || state.allocation.node(false),
        )
        .map_err(write_error)?;
        let root_oid = fst.root_oid;
        let refs = extent_entries(&state.extents);
        let ext = write::btree::build(&refs, xid, 15, true, None, &mut || {
            state.allocation.node(true)
        })
        .map_err(write_error)?;
        let vmap: Vec<_> = fst
            .mappings
            .into_iter()
            .map(|(oid, block)| omap_entry(oid, block, xid))
            .collect();
        let vm_tree = write::btree::build(&vmap, xid, 11, true, Some((16, 16)), &mut || {
            state.allocation.node(true)
        })
        .map_err(write_error)?;
        let vm = state.allocation.allocate().map_err(write_error)?;
        let vb = state.allocation.allocate().map_err(write_error)?;

        let mut new_volume_meta = Vec::with_capacity(
            fst.nodes.len() + ext.nodes.len() + vm_tree.nodes.len() + 1,
        );
        new_volume_meta.push(vm);
        new_volume_meta.extend(fst.nodes.iter().map(|(b, _)| *b));
        new_volume_meta.extend(ext.nodes.iter().map(|(b, _)| *b));
        new_volume_meta.extend(vm_tree.nodes.iter().map(|(b, _)| *b));

        writes.extend(fst.nodes);
        writes.extend(ext.nodes);
        writes.extend(vm_tree.nodes);
        writes.push((vm, omap(vm, vm_tree.root_block, xid, 0)));

        let data_freed: u64 = freed_data.iter().map(|(_, count)| *count).sum();
        let volume_added = data_added
            .checked_add(new_volume_meta.len() as u64)
            .ok_or(crate::ApfsError::AddressOverflow)?;
        let volume_freed = data_freed
            .checked_add(state.volume_meta_blocks.len() as u64)
            .ok_or(crate::ApfsError::AddressOverflow)?;
        let allocated = le_u64(&state.volume, 88)?
            .checked_add(volume_added)
            .ok_or(crate::ApfsError::AddressOverflow)?
            .saturating_sub(volume_freed);
        let total_alloced = le_u64(&state.volume, 224)?
            .checked_add(volume_added)
            .ok_or(crate::ApfsError::AddressOverflow)?;
        let total_freed = le_u64(&state.volume, 232)?
            .checked_add(volume_freed)
            .ok_or(crate::ApfsError::AddressOverflow)?;

        w64(&mut state.volume, 16, xid);
        w64(&mut state.volume, 88, allocated);
        w64(&mut state.volume, 128, vm);
        w64(&mut state.volume, 136, root_oid);
        w64(&mut state.volume, 144, ext.root_block);
        w64(&mut state.volume, 176, state.records.next_id);
        w64(&mut state.volume, 184, state.files);
        w64(&mut state.volume, 192, state.directories);
        w64(&mut state.volume, 200, state.symlinks);
        w64(&mut state.volume, 224, total_alloced);
        w64(&mut state.volume, 232, total_freed);
        w64(&mut state.volume, 256, now);
        record_writer(&mut state.volume, now, xid);
        seal(&mut state.volume);
        let new_volume = VolumeSuperblock::parse(&state.volume)?;
        writes.push((vb, state.volume.clone()));

        let cm_tree = write::btree::build(
            &[omap_entry(volume.object.identifier, vb, xid)],
            xid,
            11,
            true,
            Some((16, 16)),
            &mut || state.allocation.node(true),
        )
        .map_err(write_error)?;
        let cm = state.allocation.allocate().map_err(write_error)?;
        let mut new_container_meta = Vec::with_capacity(cm_tree.nodes.len() + 2);
        new_container_meta.push(vb);
        new_container_meta.push(cm);
        new_container_meta.extend(cm_tree.nodes.iter().map(|(b, _)| *b));
        writes.extend(cm_tree.nodes);
        writes.push((cm, omap(cm, cm_tree.root_block, xid, 1)));

        let mut to_free = freed_data;
        for &b in &state.volume_meta_blocks {
            to_free.push((b, 1));
        }
        for &b in &state.container_meta_blocks {
            to_free.push((b, 1));
        }

        for (start, count) in to_free {
            state.allocation.free_range(start, count);
        }

        // Bitmaps and chunk-info blocks live in the internal pool, so moving
        // them does not change the bitmaps being written.
        let dirty_chunks = core::mem::take(&mut state.allocation.dirty_chunks);
        let dirty_cibs: BTreeSet<usize> = dirty_chunks
            .iter()
            .map(|&chunk| state.allocation.chunks[chunk].cib_index)
            .collect();
        let mut old_pool_blocks = Vec::with_capacity(dirty_chunks.len() + dirty_cibs.len());
        for &index in &dirty_chunks {
            let block = state.pool.allocate().map_err(write_error)?;
            let chunk = &mut state.allocation.chunks[index];
            old_pool_blocks.push(chunk.bitmap_block);
            chunk.bitmap_block = block;
            writes.push((block, chunk.bitmap.clone()));
            let cib = &mut state.cibs[chunk.cib_index];
            let at = 40 + (index - cib.first_chunk) * 32;
            w64(&mut cib.bytes, at, xid);
            w32(&mut cib.bytes, at + 20, chunk.free_count);
            w64(&mut cib.bytes, at + 24, block);
        }
        let cib_addresses = le_u32(&state.sm, 80)? as usize;
        for &index in &dirty_cibs {
            let block = state.pool.allocate().map_err(write_error)?;
            let cib = &mut state.cibs[index];
            old_pool_blocks.push(cib.block);
            cib.block = block;
            w64(&mut cib.bytes, 8, block);
            w64(&mut cib.bytes, 16, xid);
            seal(&mut cib.bytes);
            writes.push((block, cib.bytes.clone()));
            w64(&mut state.sm, cib_addresses + index * 8, block);
        }
        for block in old_pool_blocks {
            if block != 0 {
                state.pool.free(block);
            }
        }
        state.pool.rotate(&mut state.sm, xid, &mut writes);

        w64(&mut state.sm, 16, xid);
        w64(&mut state.sm, 72, state.allocation.free);
        seal(&mut state.sm);
        w64(&mut state.reaper, 16, xid);
        seal(&mut state.reaper);
        for (_, block) in &mut state.free_queues {
            w64(block, 16, xid);
            seal(block);
        }

        let dc = checkpoint.checkpoint_descriptor_area_block_count;
        let db = checkpoint.checkpoint_data_area_block_count;
        let desc_index =
            free_ring_run::<D::Error>(dc, state.desc_start, state.desc_len, state.desc_next, 2)?;
        let mut ephemerals = vec![
            (0x8000_0005, 0, checkpoint.space_manager_oid, &state.sm),
            (0x8000_0011, 0, checkpoint.reaper_oid, &state.reaper),
        ];
        for (oid, block) in &state.free_queues {
            ephemerals.push((0x8000_0002, 9, *oid, block));
        }
        let ephemeral_count = ephemerals.len() as u32;
        let data_index = free_ring_run::<D::Error>(
            db,
            state.data_start,
            state.data_len,
            state.data_next,
            ephemeral_count,
        )?;
        let desc = checkpoint.checkpoint_descriptor_area_block + u64::from(desc_index);
        let nx_block =
            checkpoint.checkpoint_descriptor_area_block + u64::from((desc_index + 1) % dc);

        let mut map = object(desc, xid, 0x4000_000c, 0);
        w32(&mut map, 32, 1);
        w32(&mut map, 36, ephemeral_count);
        for (idx, (kind, subtype, oid, bytes)) in (0u32..).zip(ephemerals) {
            let block =
                checkpoint.checkpoint_data_area_block + u64::from((data_index + idx) % db);
            let at = 40 + idx as usize * 40;
            w32(&mut map, at, kind);
            w32(&mut map, at + 4, subtype);
            w32(&mut map, at + 8, BLOCK as u32);
            w64(&mut map, at + 24, oid);
            w64(&mut map, at + 32, block);
            writes.push((block, bytes.clone()));
        }
        seal(&mut map);

        let next_desc_next = (desc_index + 2) % dc;
        let next_data_next = (data_index + ephemeral_count) % db;
        w64(&mut state.nx, 16, xid);
        w64(&mut state.nx, 88, state.allocation.next_oid);
        w64(&mut state.nx, 96, next_xid);
        w32(&mut state.nx, 128, next_desc_next);
        w32(&mut state.nx, 132, next_data_next);
        w32(&mut state.nx, 136, desc_index);
        w32(&mut state.nx, 140, 2);
        w32(&mut state.nx, 144, data_index);
        w32(&mut state.nx, 148, ephemeral_count);
        w64(&mut state.nx, 160, cm);
        seal(&mut state.nx);
        let new_checkpoint = ContainerSuperblock::parse(&state.nx)?;

        // Only inactive ring slots and bitmap-free blocks are touched before publication.
        self.write_in_flight = true;
        writes.sort_unstable_by_key(|(block, _)| *block);
        let mut run_start = 0u64;
        let mut run_buf: Vec<u8> = Vec::new();
        for (block, bytes) in writes {
            if bytes.len() != BLOCK {
                return Err(ErrorKind::InvalidInput.into());
            }
            let contiguous = !run_buf.is_empty()
                && block == run_start + (run_buf.len() / BLOCK) as u64
                && run_buf.len() / BLOCK < WRITE_RUN;
            if !contiguous {
                if !run_buf.is_empty() {
                    self.write_apfs_run(run_start, &run_buf).await?;
                    run_buf.clear();
                }
                run_start = block;
            }
            run_buf.extend_from_slice(&bytes);
        }
        if !run_buf.is_empty() {
            self.write_apfs_run(run_start, &run_buf).await?;
        }
        self.write_apfs_run(desc, &map).await?;
        self.device.flush().await?;
        self.write_apfs_run(nx_block, &state.nx).await?;
        self.device.flush().await?;

        state.volume_meta_blocks = new_volume_meta;
        state.container_meta_blocks = new_container_meta;
        state.desc_start = desc_index;
        state.desc_len = 2;
        state.desc_next = next_desc_next;
        state.data_start = data_index;
        state.data_len = ephemeral_count;
        state.data_next = next_data_next;

        *checkpoint = new_checkpoint;
        *volume = new_volume;
        self.info.superblock = checkpoint.clone();
        self.zero_error = None;
        self.trees = None;
        self.write_state = Some(state);
        self.write_in_flight = false;
        Ok(created)
    }

    async fn write_apfs_run(&mut self, block: u64, bytes: &[u8]) -> FsResult<(), D::Error> {
        if bytes.is_empty() || bytes.len() % BLOCK != 0 {
            return Err(ErrorKind::InvalidInput.into());
        }
        let count = (bytes.len() / BLOCK) as u64;
        if block
            .checked_add(count)
            .is_none_or(|end| end > self.info.superblock.block_count)
        {
            return Err(ErrorKind::InvalidInput.into());
        }
        let factor = u64::from(self.info.superblock.block_size / self.device_block_size);
        let sector = block
            .checked_mul(factor)
            .ok_or(crate::ApfsError::AddressOverflow)?;
        self.device
            .write_blocks(BlockIndex::new(sector), bytes)
            .await
    }
}
}
