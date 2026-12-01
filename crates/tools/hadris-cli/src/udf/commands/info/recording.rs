use std::io;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(super) use linux::inspect;

const CD_R: u16 = 0x0009;
const BD_R_SEQUENTIAL: u16 = 0x0041;
const MMC_BLOCK_SIZE: u64 = 2048;
const GET_STREAMING_WRITABLE: [u8; 10] = [0x46, 2, 0, 0x21, 0, 0, 0, 0, 36, 0];
const GET_PSEUDO_OVERWRITE: [u8; 10] = [0x46, 2, 0, 0x38, 0, 0, 0, 0, 36, 0];
const READ_DISC_INFO: [u8; 10] = [0x51, 0, 0, 0, 0, 0, 0, 0, 36, 0];
const READ_FIRST_TRACK: [u8; 10] = [0x52, 1, 0, 0, 0, 1, 0, 0, 36, 0];

type ReadCommand<'a> = dyn FnMut([u8; 10], &mut [u8]) -> io::Result<Option<usize>> + 'a;

fn read_space(
    read: &mut ReadCommand<'_>,
    partition_start: u32,
    block_size: u32,
) -> io::Result<Option<u64>> {
    let mut buffer = [0; 36];
    let Some((profile, streaming_writable)) = feature(read, GET_STREAMING_WRITABLE, &mut buffer)?
    else {
        return Ok(None);
    };
    if !matches!(profile, CD_R | BD_R_SEQUENTIAL) || streaming_writable.is_none() {
        return Ok(None);
    }
    if profile == BD_R_SEQUENTIAL {
        match feature(read, GET_PSEUDO_OVERWRITE, &mut buffer)? {
            Some((BD_R_SEQUENTIAL, None | Some(false))) => {}
            _ => return Ok(None),
        }
    }

    let Some(disc) = reply(read, READ_DISC_INFO, &mut buffer, 12, "disc information")? else {
        return Ok(None);
    };
    let finalized = match disc[2] {
        0x05 if streaming_writable == Some(true) => false,
        0x0e => true,
        _ => return Ok(None),
    };
    if disc[3..7] != [1, 1, 1, 1] || disc[9..12] != [0, 0, 0] {
        return Ok(None);
    }

    let Some(track) = reply(read, READ_FIRST_TRACK, &mut buffer, 28, "track information")? else {
        return Ok(None);
    };
    if track[2..4] != [1, 1]
        || track[5] & 0x20 != 0
        || track[6] & 0x4f != 1
        || track.get(32).copied().unwrap_or(0) != 0
        || track.get(33).copied().unwrap_or(0) != 0
    {
        return Ok(None);
    }

    let start = u64::from(be_u32(&track[8..12]));
    let end = start + u64::from(be_u32(&track[24..28]));
    let next_valid = track[7] & 1 != 0;
    let recorded_end = if finalized {
        end
    } else {
        u64::from(be_u32(&track[12..16]))
    };
    let block_size = u64::from(block_size);
    let partition_start = u64::from(partition_start) * block_size;
    if next_valid == finalized
        || recorded_end > end
        || !(start * MMC_BLOCK_SIZE..recorded_end * MMC_BLOCK_SIZE).contains(&partition_start)
    {
        return Ok(None);
    }
    if finalized {
        return Ok(Some(0));
    }
    let free = u64::from(be_u32(&track[16..20]));
    if free > end - recorded_end
        || (recorded_end * MMC_BLOCK_SIZE).checked_rem(block_size) != Some(0)
    {
        return Ok(None);
    }
    Ok(Some(free * MMC_BLOCK_SIZE / block_size))
}

fn feature(
    read: &mut ReadCommand<'_>,
    command: [u8; 10],
    buffer: &mut [u8; 36],
) -> io::Result<Option<(u16, Option<bool>)>> {
    let Some(len) = read(command, buffer)? else {
        return Ok(None);
    };
    let data = buffer
        .get(..len)
        .filter(|data| data.len() >= 8)
        .ok_or_else(|| invalid("configuration"))?;
    let declared = be_u32(&data[..4]).saturating_add(4);
    let profile = u16::from_be_bytes([data[6], data[7]]);
    if declared == 8 {
        return Ok(Some((profile, None)));
    }
    if declared < 12 || data.len() < 12 || data[8..10] != command[2..4] {
        return Err(invalid("configuration feature"));
    }
    Ok(Some((profile, Some(data[10] & 1 != 0))))
}

fn reply<'a>(
    read: &mut ReadCommand<'_>,
    command: [u8; 10],
    buffer: &'a mut [u8; 36],
    minimum: usize,
    name: &'static str,
) -> io::Result<Option<&'a [u8]>> {
    let Some(len) = read(command, buffer)? else {
        return Ok(None);
    };
    let data = buffer
        .get(..len)
        .filter(|data| data.len() >= minimum)
        .ok_or_else(|| invalid(name))?;
    let declared = usize::from(u16::from_be_bytes([data[0], data[1]])) + 2;
    if declared < minimum {
        return Err(invalid(name));
    }
    Ok(Some(&data[..data.len().min(declared)]))
}

fn be_u32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn invalid(name: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("invalid MMC {name} response"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(profile: u16, feature: u8, current: bool) -> [u8; 16] {
        let mut data = [0; 16];
        data[3] = 12;
        data[6..8].copy_from_slice(&profile.to_be_bytes());
        data[9..12].copy_from_slice(&[feature, u8::from(current), 4]);
        data
    }

    fn disc(finalized: bool) -> [u8; 34] {
        let mut data = [0; 34];
        data[1] = 32;
        data[2] = if finalized { 0x0e } else { 0x05 };
        data[3..7].fill(1);
        data
    }

    fn track(finalized: bool, next: u32, free: u32) -> [u8; 36] {
        let mut data = [0; 36];
        data[1] = 34;
        data[2..4].fill(1);
        data[6] = 1;
        data[7] = u8::from(!finalized);
        data[12..16].copy_from_slice(&next.to_be_bytes());
        data[16..20].copy_from_slice(&free.to_be_bytes());
        data[24..28].copy_from_slice(&2048u32.to_be_bytes());
        data
    }

    fn responses(
        steps: &[([u8; 10], &[u8])],
        partition_start: u32,
        block_size: u32,
    ) -> io::Result<Option<u64>> {
        let mut steps = steps.iter();
        let result = read_space(
            &mut |cmd, buf| {
                let (expected, data) = steps.next().expect("unexpected MMC command");
                assert_eq!(&cmd, expected);
                buf[..data.len()].copy_from_slice(data);
                Ok(Some(data.len()))
            },
            partition_start,
            block_size,
        );
        assert!(steps.next().is_none(), "unused MMC response");
        result
    }

    #[test]
    fn appendable_cd_and_finalized_bd_report_distinct_counts() {
        assert_eq!(
            responses(
                &[
                    (GET_STREAMING_WRITABLE, &config(CD_R, 0x21, true)),
                    (READ_DISC_INFO, &disc(false)),
                    (READ_FIRST_TRACK, &track(false, 1024, 999)),
                ],
                257,
                4096
            )
            .unwrap(),
            Some(499)
        );
        assert_eq!(
            responses(
                &[
                    (
                        GET_STREAMING_WRITABLE,
                        &config(BD_R_SEQUENTIAL, 0x21, false)
                    ),
                    (GET_PSEUDO_OVERWRITE, &config(BD_R_SEQUENTIAL, 0x38, false)),
                    (READ_DISC_INFO, &disc(true)),
                    (READ_FIRST_TRACK, &track(true, 0, 0)),
                ],
                257,
                2048
            )
            .unwrap(),
            Some(0)
        );
    }

    #[test]
    fn ambiguous_and_invalid_track_geometry_stays_unknown() {
        let mut bad = track(false, 1024, 10);
        bad[5] = 0x20;
        for (reply, partition, block_size) in [
            (track(true, 0, 0), 257, 2048),
            (track(false, 1024, 1025), 257, 2048),
            (track(false, 1024, 10), 1024, 2048),
            (track(false, 1025, 10), 257, 4096),
            (bad, 257, 2048),
        ] {
            assert_eq!(
                responses(
                    &[
                        (GET_STREAMING_WRITABLE, &config(CD_R, 0x21, true)),
                        (READ_DISC_INFO, &disc(false)),
                        (READ_FIRST_TRACK, &reply),
                    ],
                    partition,
                    block_size
                )
                .unwrap(),
                None
            );
        }

        let mut multiple = disc(false);
        multiple[6] = 2;
        assert_eq!(
            responses(
                &[
                    (GET_STREAMING_WRITABLE, &config(CD_R, 0x21, true)),
                    (READ_DISC_INFO, &multiple),
                ],
                257,
                2048
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn incompatible_media_and_absent_write_capability_stay_unknown() {
        assert_eq!(
            responses(
                &[
                    (GET_STREAMING_WRITABLE, &config(BD_R_SEQUENTIAL, 0x21, true)),
                    (GET_PSEUDO_OVERWRITE, &config(BD_R_SEQUENTIAL, 0x38, true)),
                ],
                257,
                2048
            )
            .unwrap(),
            None
        );

        let mut read_only = config(CD_R, 0x21, false);
        read_only[3] = 4;
        assert_eq!(
            responses(&[(GET_STREAMING_WRITABLE, &read_only[..8]),], 257, 2048).unwrap(),
            None
        );
    }

    #[test]
    fn truncated_or_failed_commands_preserve_errors() {
        let mut short = track(false, 1024, 999);
        short[1] = 4;
        for reply in [&short[..], &track(false, 1024, 999)[..27]] {
            assert_eq!(
                responses(
                    &[
                        (GET_STREAMING_WRITABLE, &config(CD_R, 0x21, true)),
                        (READ_DISC_INFO, &disc(false)),
                        (READ_FIRST_TRACK, reply),
                    ],
                    257,
                    2048
                )
                .unwrap_err()
                .kind(),
                io::ErrorKind::InvalidData
            );
        }
        assert_eq!(
            read_space(
                &mut |_, _| Err(io::ErrorKind::PermissionDenied.into()),
                257,
                2048
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}
