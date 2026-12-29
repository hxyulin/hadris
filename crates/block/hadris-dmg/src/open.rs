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
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "DMG source requires one-byte blocks",
        ));
    }
    let len = source.block_count();
    let offset = len.checked_sub(SECTOR).ok_or(ErrorKind::NotRecognized)?;
    let mut bytes = [0; 512];
    source
        .read_blocks(BlockIndex::new(offset), &mut bytes)
        .await?;
    let trailer = Trailer::parse(&bytes, len)?;
    if trailer.plist_len > MAX_PLIST {
        return Err(ErrorKind::LimitExceeded.into());
    }
    let mut plist = alloc::vec![0; trailer.plist_len as usize];
    source
        .read_blocks(BlockIndex::new(trailer.plist_offset), &mut plist)
        .await?;
    let chunks = map::parse(&plist, trailer)?;
    Ok(Dmg::new(source, trailer, chunks))
}

/// Checks the recorded CRC-32 values for the stored data, decoded block maps
/// and master checksum. Clears the decoded cache before reading.
///
/// # Errors
///
/// Reports unsupported or missing checksum coverage, corrupt data, or device errors.
pub async fn verify<D: BlockDevice>(disk: &mut Dmg<D>) -> Result<(), Error<D::Error>> {
    use crate::Checksum;
    const CRC: crc::Crc<u32> = crc::Crc::<u32>::new(&crc::CRC_32_ISO_HDLC);
    let trailer = disk.trailer;
    let mut buf = alloc::vec![0; 128 * 1024];
    disk.cached = None;
    match trailer.data_crc {
        Checksum::Crc32(expected) => {
            let mut digest = CRC.digest();
            let mut pos = 0;
            while pos < trailer.data_len {
                let n = (trailer.data_len - pos).min(buf.len() as u64) as usize;
                disk.source
                    .read_blocks(BlockIndex::new(trailer.data_offset + pos), &mut buf[..n])
                    .await?;
                digest.update(&buf[..n]);
                pos += n as u64;
            }
            if digest.finalize() != expected {
                return Err(Error::new(
                    ErrorKind::Corrupt,
                    "DMG data fork CRC-32 mismatch",
                ));
            }
        }
        Checksum::None => {}
        Checksum::Unknown => return Err(ErrorKind::Unsupported.into()),
    }
    let mut master = CRC.digest();
    for index in 0..disk.checks.len() {
        let (first, count, checksum) = disk.checks[index];
        let expected = match checksum {
            Checksum::Crc32(value) => value,
            Checksum::None if trailer.data_crc != Checksum::None => continue,
            _ => {
                return Err(Error::new(
                    ErrorKind::Unsupported,
                    "DMG block map lacks a supported checksum",
                ));
            }
        };
        let mut digest = CRC.digest();
        let mut i = disk.chunks.partition_point(|c| c.end <= first);
        let mut pos = first;
        while pos < first + count {
            let chunk = disk.chunks[i];
            // UDIF zero-fill runs contribute bytes, ignored runs contribute none.
            if matches!(chunk.source, map::Source::Skip) {
                pos = chunk.end;
            }
            while pos < chunk.end {
                let n = (chunk.end - pos).min(buf.len() as u64 / SECTOR);
                let bytes = &mut buf[..n as usize * SECTOR as usize];
                disk.read_blocks(BlockIndex::new(pos), bytes).await?;
                digest.update(bytes);
                pos += n;
            }
            i += 1;
        }
        if digest.finalize() != expected {
            return Err(Error::new(
                ErrorKind::Corrupt,
                "DMG block map CRC-32 mismatch",
            ));
        }
        master.update(&expected.to_be_bytes());
    }
    match trailer.master_crc {
        Checksum::Crc32(expected) if master.finalize() != expected => {
            Err(Error::new(ErrorKind::Corrupt, "DMG master CRC-32 mismatch"))
        }
        Checksum::Unknown => Err(ErrorKind::Unsupported.into()),
        _ => Ok(()),
    }
}
}
