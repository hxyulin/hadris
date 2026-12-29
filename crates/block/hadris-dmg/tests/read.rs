#![cfg(any(feature = "sync", feature = "async"))]

use base64::{Engine, engine::general_purpose::STANDARD};
use hadris_io::ErrorKind;
use hadris_storage::{BlockIndex, BlockSize, MemDevice};
use miniz_oxide::deflate::compress_to_vec_zlib;

fn fixture(edit: impl FnOnce(&mut [u8])) -> Vec<u8> {
    let mut file = vec![0xa5; 17];
    file.extend([1; 512]);
    let compressed = compress_to_vec_zlib(&[3; 1024], 6);
    file.extend(&compressed);
    let mut map = Vec::from(*b"mish");
    map.extend(1u32.to_be_bytes());
    map.extend(0u64.to_be_bytes());
    map.extend(4u64.to_be_bytes());
    map.extend(10u64.to_be_bytes());
    map.resize(200, 0);
    map.extend(4u32.to_be_bytes());
    for (kind, start, count, pos, len) in [
        (1u32, 0u64, 1u64, 0u64, 512u64),
        (2, 1, 1, 512, 0),
        (0x8000_0005, 2, 2, 512, compressed.len() as u64),
        (u32::MAX, 4, 0, 512 + compressed.len() as u64, 0),
    ] {
        map.extend(kind.to_be_bytes());
        map.extend(0u32.to_be_bytes());
        for n in [start, count, pos, len] {
            map.extend(n.to_be_bytes());
        }
    }
    edit(&mut map);
    let data = STANDARD.encode(map);
    let xml = format!(
        r#"<plist version="1.0"><dict><key>resource-fork</key><dict>
        <key>blkx</key><array><dict><key>Data</key><data>
        {data}
        </data></dict></array></dict></dict></plist>"#
    );
    let mut trailer = [0; 512];
    trailer[..4].copy_from_slice(b"koly");
    for (i, n) in [(4, 4u32), (8, 512), (56, 1), (60, 1)] {
        trailer[i..i + 4].copy_from_slice(&n.to_be_bytes());
    }
    for (i, n) in [
        (24, 7u64),
        (32, file.len() as u64 - 7),
        (216, file.len() as u64),
        (224, xml.len() as u64),
        (492, 4),
    ] {
        trailer[i..i + 8].copy_from_slice(&n.to_be_bytes());
    }
    file.extend(xml.bytes());
    file.extend(trailer);
    file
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
        let bytes = fixture(|map| map[287] = 6);
        assert_eq!(
            open(source(&bytes)).unwrap_err().kind(),
            ErrorKind::Unsupported
        );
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
            if !*state {
                *state = true;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            self.reads += 1;
            self.inner.poll_read_blocks(&mut (), cx, index, buf)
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
