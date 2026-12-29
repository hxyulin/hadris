#![cfg(any(feature = "sync", feature = "async"))]

mod common;

#[cfg(all(feature = "sync", any(feature = "bzip2", feature = "xz")))]
use base64::{Engine, engine::general_purpose::STANDARD};
use hadris_io::ErrorKind;
use hadris_storage::{BlockIndex, BlockSize, MemDevice};
use miniz_oxide::deflate::compress_to_vec_zlib;

fn fixture(edit: impl FnOnce(&mut [u8])) -> Vec<u8> {
    with_codec(5, &compress_to_vec_zlib(&[3; 1024], 6), edit)
}

fn with_codec(id: u32, compressed: &[u8], edit: impl FnOnce(&mut [u8])) -> Vec<u8> {
    let mut payload = vec![1; 512];
    payload.extend_from_slice(compressed);
    common::wrap(
        &payload,
        4,
        &[
            (1u32, 0u64, 1u64, 0u64, 512u64),
            (2, 1, 1, 512, 0),
            (0x8000_0000 | id, 2, 2, 512, compressed.len() as u64),
            (u32::MAX, 4, 0, 512 + compressed.len() as u64, 0),
        ],
        edit,
    )
}

fn source(bytes: &[u8]) -> MemDevice<&[u8]> {
    MemDevice::new(bytes, BlockSize::new(1).unwrap())
}

fn check_bytes(bytes: &[u8]) {
    assert_eq!(bytes[..512], [1; 512]);
    assert_eq!(bytes[512..1024], [0; 512]);
    assert_eq!(bytes[1024..], [3; 1024]);
}

#[cfg(feature = "sync")]
mod sync {
    use super::*;
    use hadris_dmg::sync::open;
    use hadris_storage::sync::BlockDevice;

    fn check_codec(id: u32, name: &str, compressed: &[u8]) {
        let file = with_codec(id, compressed, |_| {});
        let mut disk = open(source(&file)).unwrap();
        assert_eq!(disk.compression_methods().collect::<Vec<_>>(), [name]);
        let mut buf = [0xff; 2048];
        disk.read_blocks(BlockIndex::new(0), &mut buf).unwrap();
        check_bytes(&buf);
        let truncated = with_codec(id, &compressed[..compressed.len() - 1], |_| {});
        let mut disk = open(source(&truncated)).unwrap();
        assert_eq!(
            disk.read_blocks(BlockIndex::new(2), &mut buf[..512])
                .unwrap_err()
                .kind(),
            ErrorKind::Corrupt
        );
    }

    #[test]
    fn adc_literals_and_overlapping_matches() {
        let mut encoded = vec![0x80, 3, 0x3c, 0];
        for _ in 0..15 {
            encoded.extend([0x7f, 0, 0]);
        }
        check_codec(4, "ADC", &encoded);
        for invalid in [&[0, 0][..], &[0x81, 3], &[0x40, 1], &[0x80, 3, 0x40, 0, 1]] {
            let file = with_codec(4, invalid, |_| {});
            let mut disk = open(source(&file)).unwrap();
            assert_eq!(
                disk.read_blocks(BlockIndex::new(2), &mut [0; 512])
                    .unwrap_err()
                    .kind(),
                ErrorKind::Corrupt
            );
        }
    }

    #[cfg(feature = "bzip2")]
    #[test]
    fn bzip2_chunk() {
        let encoded = STANDARD
            .decode("QlpoOTFBWSZTWeRz1pwAAARAAMgAAAggADDMBVNqYig8XckU4UJDkc9acA==")
            .unwrap();
        check_codec(6, "bzip2", &encoded);
    }

    #[cfg(feature = "lzfse")]
    #[test]
    fn lzfse_chunk() {
        let mut encoded = Vec::new();
        lzfse_rust::encode_bytes(&[3; 1024], &mut encoded).unwrap();
        check_codec(7, "LZFSE", &encoded);
    }

    #[cfg(feature = "xz")]
    #[test]
    fn xz_chunk() {
        let encoded = STANDARD.decode("/Td6WFoAAAD/EtlBAgAhARYAAAB0L+Wj4AP/AAtdAAHv+7/+o7De4HIAAAAAAR+ACAAAAO78h0WoAAr8AgAAAAAAWVo=").unwrap();
        check_codec(8, "XZ/LZMA2", &encoded);
    }

    #[test]
    fn random_reads_cross_raw_zero_and_zlib_runs() {
        let bytes = fixture(|_| {});
        let mut disk = open(source(&bytes)).unwrap();
        assert!(!disk.writable());
        assert_eq!(disk.block_count(), 4);
        assert_eq!(disk.block_size().get(), 512);
        let mut buf = [0xff; 2048];
        disk.read_blocks(BlockIndex::new(3), &mut buf[..512])
            .unwrap();
        assert_eq!(buf[..512], [3; 512]);
        disk.read_blocks(BlockIndex::new(0), &mut buf).unwrap();
        check_bytes(&buf);
        disk.read_blocks(BlockIndex::new(4), &mut []).unwrap();
        for (index, len) in [(0, 1), (4, 512), (5, 0), (u64::MAX, 512)] {
            let err = disk
                .read_blocks(BlockIndex::new(index), &mut buf[..len])
                .unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidInput);
        }
        assert_eq!(
            disk.write_blocks(BlockIndex::new(0), &buf)
                .unwrap_err()
                .kind(),
            ErrorKind::ReadOnly
        );
    }

    #[test]
    fn unnumbered_single_segment_from_srcfolder() {
        let mut file = fixture(|_| {});
        let start = file.len() - 512 + 56;
        file[start..start + 8].fill(0);
        assert_eq!(open(source(&file)).unwrap().sector_count(), 4);
        file[start + 7] = 1;
        assert_eq!(
            open(source(&file)).unwrap_err().kind(),
            ErrorKind::Unsupported
        );
    }

    #[test]
    fn rejects_invalid_trailers_and_plists() {
        assert_eq!(
            open(source(&[0; 511])).unwrap_err().kind(),
            ErrorKind::NotRecognized
        );
        for (offset, kind) in [
            (0, ErrorKind::NotRecognized),
            (63, ErrorKind::Unsupported),
            (216, ErrorKind::Corrupt),
            (224, ErrorKind::Corrupt),
            (492, ErrorKind::Corrupt),
        ] {
            let mut file = fixture(|_| {});
            let i = file.len() - 512 + offset;
            file[i] = 0xff;
            assert_eq!(open(source(&file)).unwrap_err().kind(), kind);
        }
        let mut file = fixture(|_| {});
        let xml = file.windows(6).position(|w| w == b"<plist").unwrap();
        file[xml] = 0xff;
        assert_eq!(open(source(&file)).unwrap_err().kind(), ErrorKind::Corrupt);
    }

    #[test]
    fn rejects_bad_map_lengths_ranges_and_codecs() {
        for i in [0, 16, 24, 200, 212, 220, 228, 236, 252, 292, 308, 324] {
            let bytes = fixture(|map| map[i] ^= 0xff);
            assert_eq!(
                open(source(&bytes)).unwrap_err().kind(),
                ErrorKind::Corrupt,
                "byte {i}"
            );
        }
        for (id, enabled) in [
            (6, cfg!(feature = "bzip2")),
            (7, cfg!(feature = "lzfse")),
            (8, cfg!(feature = "xz")),
            (9, false),
        ] {
            if !enabled {
                let bytes = with_codec(id, &[0], |_| {});
                assert_eq!(
                    open(source(&bytes)).unwrap_err().kind(),
                    ErrorKind::Unsupported
                );
            }
        }
    }

    #[test]
    fn refuses_partial_coverage_and_oversized_inflation() {
        let mut file = fixture(|_| {});
        let n = file.len();
        file[n - 20..n - 12].copy_from_slice(&5u64.to_be_bytes());
        assert_eq!(open(source(&file)).unwrap_err().kind(), ErrorKind::Corrupt);

        let mut file = fixture(|map| {
            map[16..24].copy_from_slice(&32771u64.to_be_bytes());
            map[300..308].copy_from_slice(&32769u64.to_be_bytes());
        });
        let n = file.len();
        file[n - 20..n - 12].copy_from_slice(&32771u64.to_be_bytes());
        assert_eq!(
            open(source(&file)).unwrap_err().kind(),
            ErrorKind::LimitExceeded
        );
    }

    #[test]
    fn corrupt_zlib_is_reported_only_on_access() {
        let mut file = fixture(|_| {});
        file[17 + 512] ^= 1;
        let mut disk = open(source(&file)).unwrap();
        let mut buf = [0; 512];
        disk.read_blocks(BlockIndex::new(0), &mut buf).unwrap();
        for _ in 0..2 {
            let err = disk.read_blocks(BlockIndex::new(2), &mut buf).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::Corrupt);
        }
    }
}

#[cfg(feature = "async")]
mod asynchronous {
    use super::*;
    use core::{
        convert::Infallible,
        pin::pin,
        task::{Context, Poll, Waker},
    };
    use hadris_io::{Error, ErrorType};
    use hadris_storage::async_::BlockDevice;

    struct Delayed<'a> {
        inner: MemDevice<&'a [u8]>,
        reads: usize,
        cancelled: usize,
    }

    impl ErrorType for Delayed<'_> {
        type Error = Infallible;
    }

    impl BlockDevice for Delayed<'_> {
        type State = bool;
        fn block_size(&self) -> BlockSize {
            self.inner.block_size()
        }
        fn block_count(&self) -> u64 {
            self.inner.block_count()
        }
        fn poll_read_blocks(
            &mut self,
            state: &mut bool,
            cx: &mut Context<'_>,
            index: BlockIndex,
            buf: &mut [u8],
        ) -> Poll<Result<(), Error<Infallible>>> {
            let split = buf.len() / 2;
            if !*state {
                let first = self
                    .inner
                    .poll_read_blocks(&mut (), cx, index, &mut buf[..split]);
                assert!(matches!(first, Poll::Ready(Ok(()))));
                *state = true;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            self.reads += 1;
            self.inner.poll_read_blocks(
                &mut (),
                cx,
                BlockIndex::new(index.get() + split as u64),
                &mut buf[split..],
            )
        }

        fn cancel(&mut self, state: &mut bool) {
            assert!(*state);
            self.cancelled += 1;
        }
    }

    fn complete<T>(future: impl Future<Output = T> + Send) -> T {
        let mut future = pin!(future);
        let mut cx = Context::from_waker(Waker::noop());
        for _ in 0..8 {
            if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
                return output;
            }
        }
        panic!("read did not complete");
    }

    #[test]
    fn interleaved_compressed_reads_keep_their_own_progress() {
        let mut payload = compress_to_vec_zlib(&[1; 512], 6);
        let split = payload.len() as u64;
        payload.extend(compress_to_vec_zlib(&[2; 512], 6));
        let end = payload.len() as u64;
        let file = common::wrap(
            &payload,
            2,
            &[
                (0x8000_0005, 0, 1, 0, split),
                (0x8000_0005, 1, 1, split, end - split),
                (u32::MAX, 2, 0, end, 0),
            ],
            |_| {},
        );
        for other in [1, 0] {
            let mut disk = complete(hadris_dmg::async_::open(Delayed {
                inner: source(&file),
                reads: 0,
                cancelled: 0,
            }))
            .unwrap();
            let mut state = Default::default();
            let mut cx = Context::from_waker(Waker::noop());
            let first = BlockIndex::new(0);
            let mut a = [0; 512];
            let mut b = [0; 512];
            assert!(
                disk.poll_read_blocks(&mut state, &mut cx, first, &mut a)
                    .is_pending()
            );
            complete(disk.read_blocks(BlockIndex::new(other), &mut b)).unwrap();
            assert_eq!(b, [other as u8 + 1; 512]);
            assert!(matches!(
                disk.poll_read_blocks(&mut state, &mut cx, first, &mut a),
                Poll::Ready(Ok(()))
            ));
            assert_eq!(a, [1; 512]);
            assert_eq!(disk.into_inner().reads, 4);
        }
    }

    #[test]
    fn pending_reads_resume_cancel_and_reuse_inflated_data() {
        let file = fixture(|_| {});
        let delayed = Delayed {
            inner: source(&file),
            reads: 0,
            cancelled: 0,
        };
        let mut disk = complete(hadris_dmg::async_::open(delayed)).unwrap();
        let mut buf = [0xff; 2048];
        let first = BlockIndex::new(0);
        {
            let mut op = pin!(disk.read_blocks(first, &mut buf));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(op.as_mut().poll(&mut cx).is_pending());
            assert!(op.as_mut().poll(&mut cx).is_pending());
        }
        complete(disk.read_blocks(first, &mut buf)).unwrap();
        check_bytes(&buf);
        complete(disk.read_blocks(BlockIndex::new(3), &mut buf[..512])).unwrap();
        assert_eq!(buf[..512], [3; 512]);
        assert_eq!(
            complete(disk.write_blocks(first, &buf)).unwrap_err().kind(),
            ErrorKind::ReadOnly
        );
        let source = disk.into_inner();
        assert_eq!(source.cancelled, 1);
        assert_eq!(source.reads, 5);
    }
}

#[cfg(feature = "sync")]
#[test]
fn verifies_stored_decoded_and_master_crc() {
    use hadris_dmg::sync::{open, verify};
    let crc = crc::Crc::<u32>::new(&crc::CRC_32_ISO_HDLC);
    let mut plain = [0; 1024];
    plain[..512].fill(42);
    let decoded = crc.checksum(&plain);
    let mut bytes = common::wrap(
        &plain[..512],
        3,
        &[
            (1, 0, 1, 0, 512),
            (0, 1, 1, 512, 0),
            (2, 2, 1, 512, 0),
            (u32::MAX, 3, 0, 512, 0),
        ],
        |map| {
            map[67] = 2;
            map[71] = 32;
            map[72..76].copy_from_slice(&decoded.to_be_bytes());
        },
    );
    let start = bytes.len() - 512;
    let stored = crc.checksum(&bytes[7..17 + 512]);
    let master = crc.checksum(&decoded.to_be_bytes());
    for (at, value) in [(start + 80, stored), (start + 352, master)] {
        bytes[at + 3] = 2;
        bytes[at + 7] = 32;
        bytes[at + 8..at + 12].copy_from_slice(&value.to_be_bytes());
    }
    let check = |bytes: &[u8]| verify(&mut open(source(bytes)).unwrap());
    check(&bytes).unwrap();
    #[cfg(feature = "async")]
    {
        use core::{
            pin::pin,
            task::{Context, Poll, Waker},
        };
        let mut cx = Context::from_waker(Waker::noop());
        let mut disk = open(source(&bytes)).unwrap();
        let mut verify = pin!(hadris_dmg::async_::verify(&mut disk));
        assert!(matches!(verify.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
    }
    for at in [start + 88, start + 360, 17] {
        bytes[at] ^= 1;
        assert_eq!(check(&bytes).unwrap_err().kind(), ErrorKind::Corrupt);
        bytes[at] ^= 1;
    }
    bytes[start + 80..start + 92].fill(0);
    check(&bytes).unwrap();
    bytes[17] ^= 1;
    assert_eq!(check(&bytes).unwrap_err().kind(), ErrorKind::Corrupt);
    assert_eq!(
        check(&fixture(|_| {})).unwrap_err().kind(),
        ErrorKind::Unsupported
    );
}
