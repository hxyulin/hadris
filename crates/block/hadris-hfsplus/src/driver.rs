use crate::{
    catalog::{Catalog, Fork, Geometry, Overflow, ROOT, overflow_record},
    check_header, u16be, u32be,
};
use alloc::vec;
use hadris_fs::{
    Capabilities, CaseRule, Charset, DirCursor, DirEntry,
    ErrorKind::{self, Corrupt, LimitExceeded},
    Field, FsResult, FsStats, Metadata, MountError, MountOptions, Name, NodeId, OpenMode, Stored,
};

/// An indexed, read-only HFS+ or HFSX volume.
#[derive(Debug)]
pub struct HfsPlusFs<D> {
    dev: D,
    catalog: Catalog,
    stats: FsStats,
    hfsx: bool,
}

io_transform! {
async fn read_fork<D: BlockDevice>(
    dev: &mut D,
    fork: &Fork,
    mut offset: u64,
    mut out: &mut [u8],
) -> FsResult<(), D::Error> {
    if offset
        .checked_add(out.len() as u64)
        .is_none_or(|end| end > fork.len)
    {
        return Err(Corrupt.into());
    }
    let first = fork.spans.partition_point(|span| span.end <= offset);
    for span in &fork.spans[first..] {
        if out.is_empty() {
            break;
        }
        let count = (span.end - offset).min(out.len() as u64) as usize;
        let (head, tail) = out.split_at_mut(count);
        read_bytes(dev, span.disk + (offset - span.start), head).await?;
        out = tail;
        offset += count as u64;
    }
    if !out.is_empty() {
        return Err(Corrupt.into());
    }
    Ok(())
}

async fn scan<D: BlockDevice>(
    dev: &mut D,
    fork: &Fork,
    catalog: bool,
    mut visit: impl FnMut(&[u8]) -> Result<(), ErrorKind>,
) -> FsResult<u8, D::Error> {
    let mut header = [0; 52];
    read_fork(dev, fork, 0, &mut header).await?;
    let size = usize::from(u16be(&header, 32));
    let nodes = u32be(&header, 36);
    let mut records = u32be(&header, 20);
    let mut next = u32be(&header, 24);
    let last = u32be(&header, 28);
    let compare = header[51];
    let min = if catalog { 4096 } else { 512 };
    if header[8] != 1
        || !size.is_power_of_two()
        || !(min..=32768).contains(&size)
        || nodes == 0
        || u64::from(nodes) * size as u64 > fork.len
    {
        return Err(Corrupt.into());
    }
    if records > 262_144 {
        return Err(LimitExceeded.into());
    }
    let mut buf = vec![0; size];
    let mut previous = 0;
    while next != 0 {
        if next >= nodes || records == 0 {
            return Err(Corrupt.into());
        }
        read_fork(dev, fork, u64::from(next) * size as u64, &mut buf).await?;
        let count = usize::from(u16be(&buf, 10));
        if buf[8] != 0xff
            || buf[9] != 1
            || u32be(&buf, 4) != previous
            || count == 0
            || (count + 1) * 2 > size - 14
        {
            return Err(Corrupt.into());
        }
        records = records.checked_sub(count as u32).ok_or(Corrupt)?;
        let limit = size - (count + 1) * 2;
        let mut start = usize::from(u16be(&buf, size - 2));
        if start != 14 {
            return Err(Corrupt.into());
        }
        for i in 0..count {
            let end = usize::from(u16be(&buf, size - 4 - i * 2));
            if end <= start || end > limit || end % 2 != 0 {
                return Err(Corrupt.into());
            }
            visit(&buf[start..end])?;
            start = end;
        }
        previous = next;
        next = u32be(&buf, 0);
    }
    if previous != last || records != 0 {
        return Err(Corrupt.into());
    }
    Ok(compare)
}

async fn load<D: BlockDevice>(dev: &mut D) -> FsResult<(Catalog, FsStats, bool), D::Error> {
    let bytes = dev
        .block_count()
        .saturating_mul(u64::from(dev.block_size().get()));
    if bytes < 1536 {
        return Err(ErrorKind::NotRecognized.into());
    }
    let mut header = [0; 512];
    read_bytes(dev, 1024, &mut header).await?;
    let hfsx = check_header(&header, bytes)?;
    let geo = Geometry {
        size: u32be(&header, 40),
        blocks: u32be(&header, 44),
        journaled: u32be(&header, 4) & (1 << 13) != 0,
    };
    let stats = FsStats::new(
        u64::from(geo.blocks),
        u64::from(u32be(&header, 48)),
        geo.size,
    )
    .with_file_count(u64::from(u32be(&header, 32)) + u64::from(u32be(&header, 36)));
    let mut overflow = Overflow::new();
    let extents = geo.fork(3, &header[192..272], &overflow)?;
    if extents.len != 0 {
        scan(dev, &extents, false, |r| overflow_record(&mut overflow, r)).await?;
    }
    let fork = geo.fork(4, &header[272..352], &overflow)?;
    let mut catalog = Catalog::default();
    let compare = scan(dev, &fork, true, |record| {
        catalog.insert(record, geo, &overflow)
    })
    .await?;
    if hfsx {
        catalog.sensitive = match compare {
            0xbc => true,
            0xcf => false,
            _ => return Err(ErrorKind::Unsupported.into()),
        };
    }
    catalog.finish()?;
    Ok((catalog, stats, hfsx))
}

impl<D: BlockDevice> HfsPlusFs<D> {
    /// Reads the catalog and extent maps. All mounts are read-only.
    ///
    /// # Errors
    ///
    /// Returns the original device with the format, resource limit or I/O error.
    pub async fn mount(
        mut dev: D,
        _options: MountOptions,
    ) -> Result<Self, MountError<D, D::Error>> {
        match load(&mut dev).await {
            Ok((catalog, stats, hfsx)) => Ok(Self {
                dev,
                catalog,
                stats,
                hfsx,
            }),
            Err(err) => Err(MountError::new(err, dev)),
        }
    }

    /// Whether the volume uses HFSX. Its catalog determines case sensitivity.
    pub fn is_hfsx(&self) -> bool {
        self.hfsx
    }

    /// Returns the original block device.
    pub fn into_inner(self) -> D {
        self.dev
    }

    /// Releases the mounted volume.
    ///
    /// # Errors
    ///
    /// Read-only unmount always succeeds.
    pub async fn unmount(self) -> Result<D, MountError<D, D::Error>> {
        Ok(self.dev)
    }
}

impl<D: BlockDevice> FileSystem for HfsPlusFs<D> {
    type DeviceError = D::Error;

    fn capabilities(&self) -> Capabilities {
        let case = if self.catalog.sensitive {
            CaseRule::Sensitive
        } else {
            CaseRule::InsensitivePreserving
        };
        let mut caps = Capabilities::new(case, Charset::Unicode, 3 * 255)
            .with_symlinks()
            .with_hard_links()
            .with_timestamp_resolution_ns(1_000_000_000);
        for field in [
            Field::Created,
            Field::Modified,
            Field::Accessed,
            Field::Changed,
            Field::Permissions,
            Field::Owner,
        ] {
            caps = caps.with_stored(field, Stored::Yes);
        }
        caps
    }

    fn root(&self) -> NodeId {
        ROOT
    }
    async fn statfs(&mut self) -> FsResult<FsStats, D::Error> {
        Ok(self.stats)
    }
    async fn label<'b>(&mut self, buf: &'b mut [u8]) -> FsResult<Option<&'b str>, D::Error> {
        let label = &self.catalog.label;
        let out = buf.get_mut(..label.len()).ok_or(LimitExceeded)?;
        out.copy_from_slice(label.as_bytes());
        Ok(Some(core::str::from_utf8(out).map_err(|_| Corrupt)?))
    }
    async fn lookup(&mut self, dir: NodeId, name: &Name) -> FsResult<NodeId, D::Error> {
        Ok(self.catalog.lookup(dir, name)?)
    }
    fn forget(&mut self, _: NodeId, _: u64) {}
    async fn parent(&mut self, dir: NodeId) -> FsResult<NodeId, D::Error> {
        self.catalog.directory(dir)?;
        if dir == ROOT {
            return Ok(ROOT);
        }
        let parent = self.catalog.node(dir)?.parent;
        self.catalog.directory(parent)?;
        Ok(parent)
    }
    async fn stat(&mut self, node: NodeId) -> FsResult<Metadata, D::Error> {
        let n = self.catalog.node(node)?;
        if n.compressed {
            return Err(ErrorKind::Unsupported.into());
        }
        Ok(n.meta)
    }
    async fn readdir(
        &mut self,
        dir: NodeId,
        from: DirCursor,
    ) -> FsResult<Option<DirEntry>, D::Error> {
        let index = usize::try_from(from.into_raw()).map_err(|_| ErrorKind::InvalidInput)?;
        let Some(entry) = self.catalog.directory(dir)?.get(index) else {
            return Ok(None);
        };
        let node = self.catalog.node(entry.id)?;
        let item = DirEntry::new(
            Name::new(&entry.name),
            entry.id,
            node.meta,
            DirCursor::from_raw(index as u64 + 1),
        )
        .map_err(|_| Corrupt)?;
        Ok(Some(if node.compressed {
            item
        } else {
            item.with_complete_metadata()
        }))
    }
    async fn readlink<'b>(
        &mut self,
        node: NodeId,
        buf: &'b mut [u8],
    ) -> FsResult<&'b [u8], D::Error> {
        let fork = self.catalog.data(node, true)?;
        let len = usize::try_from(fork.len).map_err(|_| LimitExceeded)?;
        let out = buf.get_mut(..len).ok_or(LimitExceeded)?;
        read_fork(&mut self.dev, fork, 0, out).await?;
        if out.is_empty() || out.contains(&0) {
            return Err(Corrupt.into());
        }
        Ok(out)
    }
    async fn open(&mut self, node: NodeId, mode: OpenMode) -> FsResult<(), D::Error> {
        self.catalog.data(node, false)?;
        match mode {
            OpenMode::Read => Ok(()),
            OpenMode::Write => Err(ErrorKind::ReadOnly.into()),
            _ => Err(ErrorKind::Unsupported.into()),
        }
    }
    async fn close(&mut self, _: NodeId) -> FsResult<(), D::Error> {
        Ok(())
    }
    async fn read(
        &mut self,
        node: NodeId,
        offset: u64,
        buf: &mut [u8],
    ) -> FsResult<usize, D::Error> {
        let fork = self.catalog.data(node, false)?;
        let len = fork.len.saturating_sub(offset).min(buf.len() as u64) as usize;
        if len != 0 {
            read_fork(&mut self.dev, fork, offset, &mut buf[..len]).await?;
        }
        Ok(len)
    }
}
}
