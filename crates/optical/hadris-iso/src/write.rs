use alloc::vec;
use core::convert::Infallible;

use hadris_fs::{Content, ErrorKind, PathError, Report, Tree};

use super::fs::ContentReader;
use super::storage::{BlockDevice, write_sectors, zero_sectors};
use crate::error::{Detail, Error};
use crate::options::{BootInfo, IsoOptions};
use crate::plan::{InfoTable, Plan, PreparedIso, Region};
use hadris_iso_raw::{self as raw, SECTOR_SIZE};

/// Bytes read from a content per request.
const CHUNK: usize = 64 * 1024;

io_transform! {

/// Writes `tree` as an ISO 9660 image on `out`, as `opts` says, from block
/// 0, and returns the report [`plan`](crate::plan) returns.
///
/// Blocks are written once each, in ascending order, then the device is
/// flushed. Its block size must divide 2048 ([`Detail::OutputBlockSize`]).
///
/// # Errors
///
/// Fails before writing anything as [`plan`](crate::plan) does, with
/// [`ErrorKind::NoSpace`] when the device cannot hold [`Report::size`]
/// (a device that grows on write, such as a host file, needs no sizing),
/// and with [`ErrorKind::Unsupported`] naming the file whose content this
/// mode cannot read. An error from a file's content carries the file's path
/// ([`PathError::path`]). Once writing starts, content, device, or flush errors
/// can leave a partially written image. An owned output device is dropped on
/// return; pass `&mut device` to retain it after success or failure.
#[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::iso", level = "trace", skip_all))]
pub async fn write<D: BlockDevice>(out: D, tree: &Tree, opts: &IsoOptions) -> Result<Report, PathError> {
    check_block_size(&out)?;
    write_prepared(out, PreparedIso::new(tree, opts)?).await
}

/// Writes a prepared ISO layout without repeating its planning pass.
///
/// The layout borrows the tree used to prepare it. Blocks are written in
/// ascending order and the device is flushed, as with [`write()`]. Pass
/// `&mut device` to retain the device after success or failure.
///
/// # Errors
///
/// Rejects an incompatible block size, insufficient device capacity or
/// content unreadable in this mode before writing. Content, device and
/// flush failures after writing starts can leave a partial image.
pub async fn write_prepared<D: BlockDevice>(mut out: D, prepared: PreparedIso<'_>) -> Result<Report, PathError> {
    check_block_size(&out)?;
    let PreparedIso { tree, plan } = prepared;
    check_output(&out, &plan)?;
    check_contents(tree, &plan, None)?;
    emit(&mut out, tree, &plan).await?;
    Ok(plan.report)
}

/// Checks that `out` can hold the planned image.
pub(crate) fn check_output<D: BlockDevice>(out: &D, plan: &Plan) -> Result<(), PathError> {
    let per_sector = (SECTOR_SIZE / out.block_size().get() as usize) as u64;
    if (plan.total_blocks - plan.output_start).saturating_mul(per_sector) > out.max_block_count() {
        return Err(PathError::new(ErrorKind::NoSpace, "the output device is smaller than the image"));
    }
    Ok(())
}

/// The content the plan writes at `path`, which must still have `len`
/// bytes.
fn planned_content<'t>(tree: &'t Tree, path: &[u8], len: u64) -> Result<&'t Content, PathError> {
    tree.get(path)
        .and_then(|node| node.content())
        .filter(|content| content.len() == len)
        .ok_or_else(|| PathError::from(Detail::Content.corrupt::<Infallible>()).with_path(path))
}

/// Checks that this mode can read the planned content. When `source_len` is
/// given, stored extents are validated against the size of their source device;
/// without a source device, stored content is rejected.
pub(crate) fn check_contents(tree: &Tree, plan: &Plan, source_len: Option<u64>) -> Result<(), PathError> {
    for region in &plan.regions {
        let (content, path) = match region {
            Region::File { path, len, .. } => (planned_content(tree, path, *len)?, Some(path)),
            Region::Content { content, .. } => (content, None),
            Region::Bytes { .. } => continue,
        };
        let checked = match (content.stored_extents(), source_len) {
            (Some(extents), Some(len)) => {
                if extents.iter().any(|extent| extent.offset().checked_add(extent.len()).is_none_or(|end| end > len)) {
                    Err(Detail::OutsideImage.corrupt::<Infallible>().into())
                } else {
                    Ok(())
                }
            }
            (Some(_), None) => Err(Detail::StoredContent.error::<Infallible>(ErrorKind::Unsupported).into()),
            _ => ContentReader::check(content),
        };
        checked.map_err(|err| match path { Some(path) => err.with_path(path), None => err })?;
    }
    Ok(())
}

pub(crate) fn check_block_size<D: BlockDevice>(out: &D) -> Result<(), Error<D::Error>> {
    let block = out.block_size().get() as usize;
    if block > SECTOR_SIZE || SECTOR_SIZE % block != 0 {
        return Err(Detail::OutputBlockSize.error(ErrorKind::Unsupported));
    }
    Ok(())
}

/// Writes the regions of `plan` in order, zero-filling the gaps when the
/// plan asks for it, and flushes.
pub(crate) async fn emit<D: BlockDevice>(out: &mut D, tree: &Tree, plan: &Plan) -> Result<(), PathError> {
    emit_from(out, tree, plan, None::<&mut D>).await
}

#[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::iso", level = "trace", skip_all))]
pub(crate) async fn emit_from<D: BlockDevice, S: BlockDevice>(
    out: &mut D,
    tree: &Tree,
    plan: &Plan,
    mut source: Option<&mut S>,
) -> Result<(), PathError> {
    let start = plan.output_start;
    let pvd_lba = u32::try_from(start + u64::from(raw::DESCRIPTOR_START))
        .map_err(|_| Detail::ImageTooLarge.invalid::<Infallible>())?;
    let mut next = if plan.fill_gaps { start } else { plan.regions.first().map_or(start, Region::block) };
    let mut buf = vec![0u8; CHUNK];
    for region in &plan.regions {
        if region.block() < next || region.block() < start {
            return Err(Detail::Session.corrupt::<Infallible>().into());
        }
        if plan.fill_gaps {
            zero_sectors::<SECTOR_SIZE, _>(out, next - start, region.block() - start, &mut buf).await?;
        }
        match region {
            Region::Bytes { block, data } => {
                let mut padded;
                let data = if data.len() % SECTOR_SIZE == 0 {
                    &data[..]
                } else {
                    padded = data.clone();
                    padded.resize(data.len().div_ceil(SECTOR_SIZE) * SECTOR_SIZE, 0);
                    &padded[..]
                };
                write_sectors::<SECTOR_SIZE, _>(out, *block - start, data).await?;
            }
            Region::File { block, path, len, info } => {
                let content = planned_content(tree, path, *len)?;
                file(out, content, *block - start, pvd_lba, *info, &mut buf, source.as_deref_mut()).await.map_err(|err| err.with_path(path))?;
            }
            Region::Content { block, content, info } => {
                file(out, content, *block - start, pvd_lba, *info, &mut buf, source.as_deref_mut()).await?;
            }
        }
        next = region.block() + region.blocks();
    }
    if plan.fill_gaps {
        zero_sectors::<SECTOR_SIZE, _>(out, next - start, plan.total_blocks - start, &mut buf).await?;
    }
    out.flush().await?;
    Ok(())
}

enum SourceReader<'a, S> {
    Content(ContentReader<'a>),
    Stored { source: &'a mut S, content: &'a Content },
    /// Stored content without a separate source: extents on the output.
    Output(&'a Content),
}

impl<'a, S: BlockDevice> SourceReader<'a, S> {
    async fn open(content: &'a Content, source: Option<&'a mut S>) -> Result<Self, PathError> {
        if content.stored_extents().is_some() {
            return Ok(match source {
                Some(source) => Self::Stored { source, content },
                None => Self::Output(content),
            });
        }
        Ok(Self::Content(ContentReader::open(content).await?))
    }

    async fn read_exact_at<D: BlockDevice>(&mut self, out: &mut D, offset: u64, buf: &mut [u8]) -> Result<(), PathError> {
        match self {
            Self::Content(reader) => reader.read_exact_at(offset, buf).await,
            Self::Stored { source, content } => read_stored(*source, content, offset, buf).await,
            Self::Output(content) => read_stored(out, content, offset, buf).await,
        }
    }
}

async fn read_stored<D: BlockDevice>(dev: &mut D, content: &Content, mut offset: u64, mut buf: &mut [u8]) -> Result<(), PathError> {
    let len = dev.block_count().saturating_mul(u64::from(dev.block_size().get()));
    for extent in content.stored_extents().unwrap_or(&[]) {
        if offset >= extent.len() {
            offset -= extent.len();
            continue;
        }
        let take = (extent.len() - offset).min(buf.len() as u64) as usize;
        let start = extent.offset().checked_add(offset)
            .ok_or_else(|| PathError::from(Detail::OutsideImage.corrupt::<Infallible>()))?;
        super::image::read_bytes(dev, len, start, &mut buf[..take]).await?;
        buf = &mut buf[take..];
        if buf.is_empty() {
            return Ok(());
        }
        offset = 0;
    }
    if buf.is_empty() {
        Ok(())
    } else {
        Err(Detail::Content.corrupt::<Infallible>().into())
    }
}

/// Where `xorriso --grub2-boot-info` patches a GRUB 2 boot image.
pub(crate) const GRUB2_BOOT_INFO: u64 = 2548;

/// Copies the part of `bytes`, which belong at byte `at` of a file, that
/// falls into `chunk`, the file's bytes from `offset`.
fn patch(chunk: &mut [u8], offset: u64, at: u64, bytes: &[u8]) {
    let end = offset + chunk.len() as u64;
    let (start, stop) = (at.max(offset), (at + bytes.len() as u64).min(end));
    if start < stop {
        chunk[(start - offset) as usize..(stop - offset) as usize]
            .copy_from_slice(&bytes[(start - at) as usize..(stop - at) as usize]);
    }
}

/// The sum of the image's 32-bit words from byte 64, as a boot information
/// table records it, counting the `grub2` patch. A last partial word counts
/// zero-padded, as mkisofs and xorriso count it.
async fn checksum<D: BlockDevice, S: BlockDevice>(out: &mut D, reader: &mut SourceReader<'_, S>, len: u64, grub2: Option<&[u8; 8]>, buf: &mut [u8]) -> Result<u32, PathError> {
    let mut sum = 0u32;
    let mut offset = 64;
    let chunk = buf.len() / 4 * 4;
    while offset < len {
        let take = (len - offset).min(chunk as u64) as usize;
        reader.read_exact_at(out, offset, &mut buf[..take]).await?;
        if let Some(grub2) = grub2 {
            patch(&mut buf[..take], offset, GRUB2_BOOT_INFO, grub2);
        }
        sum = raw::BootInfoTable::word_sum(sum, &buf[..take]);
        offset += take as u64;
    }
    Ok(sum)
}

#[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::iso", level = "trace", skip_all, fields(block = block, bytes = buf.len())))]
async fn file<D: BlockDevice, S: BlockDevice>(
    out: &mut D,
    content: &Content,
    block: u64,
    pvd_lba: u32,
    info: Option<InfoTable>,
    buf: &mut [u8],
    source: Option<&mut S>,
) -> Result<(), PathError> {
    let mut reader = SourceReader::open(content, source).await?;
    let len = content.len();
    let table = match info {
        Some(info) => {
            let grub2 = (info.kind == BootInfo::Grub2).then(|| (u64::from(info.block) * 4 + 5).to_le_bytes());
            let sum = checksum(out, &mut reader, len, grub2.as_ref(), buf).await?;
            let table = raw::Grub2BootInfoTable {
                pvd_lba: raw::U32Le::new(pvd_lba),
                file_lba: raw::U32Le::new(info.block),
                file_len: raw::U32Le::new(info.len),
                checksum: raw::U32Le::new(sum),
                reserved: [0; 40],
            };
            let mut bytes = [0u8; 56];
            bytes.copy_from_slice(bytemuck::bytes_of(&table));
            Some((bytes, grub2))
        }
        None => None,
    };
    for offset in (0..len).step_by(buf.len()) {
        let take = (len - offset).min(buf.len() as u64) as usize;
        reader.read_exact_at(out, offset, &mut buf[..take]).await?;
        if let Some((bytes, grub2)) = &table {
            patch(&mut buf[..take], offset, 8, bytes);
            if let Some(grub2) = grub2 {
                patch(&mut buf[..take], offset, GRUB2_BOOT_INFO, grub2);
            }
        }
        let padded = take.div_ceil(SECTOR_SIZE) * SECTOR_SIZE;
        buf[take..padded].fill(0);
        write_sectors::<SECTOR_SIZE, _>(out, block + offset / SECTOR_SIZE as u64, &buf[..padded]).await?;
    }
    Ok(())
}

}

#[cfg(test)]
mod tests {
    use hadris_fs::{Content, ErrorKind, Node, Tree};

    use super::check_contents;
    use crate::options::IsoOptions;
    use crate::plan::{self, Base, Region};

    fn planned(tree: &Tree) -> plan::Plan {
        let contents = plan::measure(tree, false).unwrap();
        plan::lay_out(
            tree,
            &IsoOptions::default().with_rock_ridge(),
            &contents,
            Base::image(),
        )
        .unwrap()
    }

    #[test]
    fn file_regions_carry_raw_tree_paths() {
        let mut tree = Tree::new();
        tree.insert(&b"d\xe9/\xff"[..], Node::file(Content::bytes("x")))
            .unwrap();
        let plan = planned(&tree);
        let paths: alloc::vec::Vec<_> = plan
            .regions
            .iter()
            .filter_map(|region| match region {
                Region::File { path, .. } => Some(path.as_slice()),
                _ => None,
            })
            .collect();
        assert_eq!(paths, [&b"/d\xe9/\xff"[..]]);
        check_contents(&tree, &plan, None).unwrap();
    }

    #[test]
    fn missing_or_changed_contents_fail_the_check() {
        let mut tree = Tree::new();
        tree.insert("a.txt", Node::file(Content::bytes("abc")))
            .unwrap();
        let mut plan = planned(&tree);
        for region in &mut plan.regions {
            if let Region::File { path, .. } = region {
                *path = b"/gone".to_vec();
            }
        }
        let err = check_contents(&tree, &plan, None).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Corrupt);
        assert_eq!(err.path(), Some(&b"/gone"[..]));

        let plan = planned(&tree);
        tree.replace("a.txt", Node::file(Content::bytes("abcd")))
            .unwrap();
        let err = check_contents(&tree, &plan, None).unwrap_err();
        assert_eq!(err.path(), Some(&b"/a.txt"[..]));
    }

    #[test]
    fn stored_content_without_source_fails_the_check() {
        use crate::error::Detail;
        use hadris_fs::Extent;

        let mut tree = Tree::new();
        tree.insert("a.txt", Node::file(Content::bytes("abc")))
            .unwrap();
        let plan = planned(&tree);
        tree.replace(
            "a.txt",
            Node::file(Content::stored([Extent::new(0, 3)]).unwrap()),
        )
        .unwrap();
        let err = check_contents(&tree, &plan, None).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Unsupported);
        assert_eq!(
            err.detail().and_then(Detail::from_code),
            Some(Detail::StoredContent)
        );
        assert_eq!(err.path(), Some(&b"/a.txt"[..]));
    }
}
