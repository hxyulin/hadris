use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileTypeExt;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use hadris_fs::MountOptions;
use hadris_storage::host::FileDevice;
use hadris_udf::PartitionKind;

use crate::common::Locate;
use crate::dmg::Image;
use crate::udf::commands::Udf;

use super::read_space;

pub(in super::super) fn inspect(path: &Path) -> Result<(Udf, Option<u64>)> {
    let file = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    let media = if file.metadata()?.file_type().is_block_device() {
        media_timestamp(&file).context("cannot check optical media identity")?
    } else {
        None
    };
    let device = Locate::default().select(Image::from_device(FileDevice::new(file)?)?)?;
    let readable_bytes = device.len();
    let udf = Udf::mount(device, MountOptions::new()).with_context(|| {
        format!("cannot mount UDF using the device extent of {readable_bytes} bytes")
    })?;
    let Some(media) = media else {
        return Ok((udf, None));
    };
    let Image::Plain(device) = udf.device().get_ref() else {
        return Ok((udf, None));
    };
    let file = device.get_ref();
    let mut backing = udf
        .info()
        .partitions()
        .iter()
        .filter(|part| part.kind() != PartitionKind::Virtual);
    let blocks = match (backing.next(), backing.next()) {
        (Some(part), None) if part.kind() == PartitionKind::Physical && !part.is_empty() => {
            read_space(
                &mut |cmd, buf| run(file, cmd, buf),
                part.start(),
                udf.info().block_size(),
            )
            .context("cannot query optical recording space")?
        }
        _ => None,
    };
    ensure!(
        media_timestamp(file)? == Some(media),
        "optical media changed; remount before querying recording space"
    );
    Ok((udf, blocks))
}

#[repr(C)]
#[derive(Default)]
struct MediaChange {
    last_media_change: i64,
    media_flags: u64,
}

fn media_timestamp(file: &File) -> io::Result<Option<i64>> {
    let mut change = MediaChange::default();
    // SAFETY: CDROM_TIMED_MEDIA_CHANGE reads and writes one MediaChange on the open fd.
    let status = unsafe { libc::ioctl(file.as_raw_fd(), 0x5396, &mut change) };
    if status < 0 {
        return unsupported(io::Error::last_os_error());
    }
    Ok(Some(change.last_media_change))
}

#[repr(C)]
#[derive(Default)]
struct SgIo {
    interface_id: libc::c_int,
    direction: libc::c_int,
    command_len: u8,
    sense_capacity: u8,
    iovec_count: u16,
    data_len: libc::c_uint,
    data: *mut libc::c_void,
    command: *mut u8,
    sense: *mut u8,
    timeout_ms: libc::c_uint,
    flags: libc::c_uint,
    pack_id: libc::c_int,
    user: *mut libc::c_void,
    status: u8,
    masked_status: u8,
    message_status: u8,
    sense_len: u8,
    host_status: u16,
    driver_status: u16,
    residual: libc::c_int,
    duration_ms: libc::c_uint,
    info: libc::c_uint,
}

fn run(file: &File, mut command: [u8; 10], data: &mut [u8]) -> io::Result<Option<usize>> {
    let mut sense = [0; 32];
    let mut request = SgIo {
        interface_id: i32::from(b'S'),
        direction: -3, // SG_DXFER_FROM_DEV
        command_len: command.len() as u8,
        sense_capacity: sense.len() as u8,
        data_len: data.len() as u32,
        data: data.as_mut_ptr().cast(),
        command: command.as_mut_ptr(),
        sense: sense.as_mut_ptr(),
        timeout_ms: 10_000,
        ..SgIo::default()
    };
    // SAFETY: SG_IO takes an sg_io_hdr, uses the three live buffers only during the call,
    // and is given their lengths with scatter/gather and direct I/O disabled.
    if unsafe { libc::ioctl(file.as_raw_fd(), 0x2285, &mut request) } < 0 {
        return unsupported(io::Error::last_os_error());
    }
    if request.status != 0
        || request.host_status != 0
        || request.driver_status != 0
        || request.info & 1 != 0
    {
        let sense = sense
            .get(..usize::from(request.sense_len))
            .unwrap_or_default();
        if request.status == 2 && request.host_status == 0 {
            match sense_code(sense) {
                Some((5, 0x20, 0)) => return Ok(None),
                Some((6, 0x28, _)) => {
                    return Err(io::Error::other(
                        "optical media changed; remount before querying recording space",
                    ));
                }
                _ => {}
            }
        }
        return Err(io::Error::other(format!(
            "MMC command 0x{:02x} failed (SCSI status {}, host {}, driver {}, sense {:?})",
            command[0],
            request.status,
            request.host_status,
            request.driver_status,
            sense_code(sense)
        )));
    }
    usize::try_from(request.residual)
        .ok()
        .and_then(|residual| data.len().checked_sub(residual))
        .map(Some)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid SG_IO transfer length"))
}

fn sense_code(sense: &[u8]) -> Option<(u8, u8, u8)> {
    match sense {
        [response, _, key, _, _, _, _, _, _, _, _, _, asc, ascq, ..]
            if matches!(response & 0x7f, 0x70 | 0x71) =>
        {
            Some((key & 0xf, *asc, *ascq))
        }
        [response, key, asc, ascq, ..] if matches!(response & 0x7f, 0x72 | 0x73) => {
            Some((key & 0xf, *asc, *ascq))
        }
        _ => None,
    }
}

fn unsupported<T>(error: io::Error) -> io::Result<Option<T>> {
    match error.raw_os_error() {
        Some(libc::ENOTTY | libc::EOPNOTSUPP | libc::ENOSYS) => Ok(None),
        _ => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    #[test]
    fn sg_io_header_matches_linux_abi() {
        assert_eq!(size_of::<MediaChange>(), 16);
        assert_eq!(offset_of!(SgIo, data), 16);
        let is_64_bit = cfg!(target_pointer_width = "64");
        assert_eq!(offset_of!(SgIo, status), if is_64_bit { 64 } else { 44 });
        assert_eq!(size_of::<SgIo>(), if is_64_bit { 88 } else { 64 });
    }

    #[test]
    fn recognizes_fixed_and_descriptor_media_change_sense() {
        let mut fixed = [0; 18];
        fixed[0] = 0xf0;
        fixed[2] = 6;
        fixed[12] = 0x28;
        assert_eq!(sense_code(&fixed), Some((6, 0x28, 0)));
        assert_eq!(sense_code(&[0x72, 6, 0x28, 0]), Some((6, 0x28, 0)));
        assert_eq!(sense_code(&fixed[..12]), None);
    }
}
