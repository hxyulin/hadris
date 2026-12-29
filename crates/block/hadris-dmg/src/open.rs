use crate::{Dmg, MAX_PLIST, SECTOR, Trailer, map};
use hadris_io::{Error, ErrorKind};
use hadris_storage::BlockIndex;

io_transform! {
/// Opens a single-segment UDIF image on a byte-addressed device.
/// Reads the trailer and XML block maps. Compressed data is decoded on demand.
///
/// # Errors
///
/// Returns `InvalidInput` unless the source uses one-byte blocks, `LimitExceeded`
/// for oversized metadata or chunks, or an I/O, format or unsupported codec error.
pub async fn open<D: BlockDevice>(mut source: D) -> Result<Dmg<D>, Error<D::Error>> {
    if source.block_size().get() != 1 {
        return Err(Error::new(ErrorKind::InvalidInput, "DMG source requires one-byte blocks"));
    }
    let len = source.block_count();
    let offset = len.checked_sub(SECTOR).ok_or(ErrorKind::NotRecognized)?;
    let mut bytes = [0; 512];
    source.read_blocks(BlockIndex::new(offset), &mut bytes).await?;
    let trailer = Trailer::parse(&bytes, len)?;
    if trailer.plist_len > MAX_PLIST {
        return Err(ErrorKind::LimitExceeded.into());
    }
    let mut plist = alloc::vec![0; trailer.plist_len as usize];
    source.read_blocks(BlockIndex::new(trailer.plist_offset), &mut plist).await?;
    let chunks = map::parse(&plist, trailer)?;
    Ok(Dmg::new(source, trailer, chunks))
}
}
