#![cfg(any(feature = "sync", feature = "async"))]

mod common;

use hadris_fs::{MountOptions, Name};
use hadris_storage::{BlockSize, MemDevice};

fn device(bytes: &[u8]) -> MemDevice<&[u8]> {
    MemDevice::new(bytes, BlockSize::new(512).unwrap())
}

#[cfg(feature = "sync")]
mod sync {
    use super::*;
    use hadris_fs::{
        ErrorKind, OpenMode, Resolve,
        sync::{FileSystem, contract},
    };
    use hadris_hfsplus::sync::HfsPlusFs;

    #[test]
    fn maximum_utf8_label() {
        let label = "界".repeat(255);
        let bytes = common::labeled(&label);
        let mut fs = HfsPlusFs::mount(device(&bytes), MountOptions::new()).unwrap();
        assert_eq!(fs.label(&mut [0; 765]).unwrap(), Some(label.as_str()));
        assert_eq!(
            fs.label(&mut [0; 764]).unwrap_err().kind(),
            ErrorKind::LimitExceeded
        );
    }

    #[test]
    fn fragmented_file_and_links() {
        let bytes = common::image();
        let mut fs = HfsPlusFs::mount(device(&bytes), MountOptions::new()).unwrap();
        contract::check_read_only(&mut fs).unwrap();
        assert_eq!(fs.label(&mut [0; 32]).unwrap(), Some("Sample"));
        let node = fs
            .resolve("/docs/CAFÉ.txt".as_bytes(), Resolve::Lexical)
            .unwrap();
        assert_eq!(fs.stat(node).unwrap().len(), 4100);
        assert_eq!(
            fs.open(node, OpenMode::Write).unwrap_err().kind(),
            ErrorKind::ReadOnly
        );
        fs.open(node, OpenMode::Read).unwrap();
        let mut buf = [0; 10];
        assert_eq!(fs.read(node, 509, &mut buf).unwrap(), 10);
        assert_eq!(&buf, b"aaabbbbbbb");
        assert_eq!(fs.read(node, 4093, &mut buf).unwrap(), 7);
        assert_eq!(&buf[..7], b"hhhtail");
        assert_eq!(fs.read(node, u64::MAX, &mut buf).unwrap(), 0);
        fs.close(node).unwrap();
        let link = fs.lookup(fs.root(), Name::new("alias")).unwrap();
        assert_eq!(fs.readlink(link, &mut buf).unwrap(), b"Docs");
        assert_eq!(fs.unmount().unwrap().into_inner(), bytes);
    }

    #[test]
    fn hfsx_respects_catalog_case_mode() {
        let mut bytes = common::image();
        bytes[1024..1028].copy_from_slice(b"HX\0\x05");
        bytes[4096 + 51] = 0xbc;
        let mut fs = HfsPlusFs::mount(device(&bytes), MountOptions::new()).unwrap();
        assert!(fs.is_hfsx());
        fs.lookup(fs.root(), Name::new("Docs")).unwrap();
        assert_eq!(
            fs.lookup(fs.root(), Name::new("docs")).unwrap_err().kind(),
            ErrorKind::NotFound
        );
    }

    #[test]
    fn malformed_names_geometry_extents_and_leaf_chains() {
        for (pos, bad) in [
            (8192 + 14 + 8, &[0xd8, 0][..]),
            (8192 + 14 + 8, &[0, 0]),
            (1024 + 44, &[0xff]),
            (1024 + 272 + 16, &[0xff]),
            (2560 + 14 + 12, &[0xff]),
            (8192, &[0, 0, 0, 1]),
            (12288 - 4, &[0xff, 0xfe]),
            (4096 + 32, &[0, 3]),
        ] {
            let mut bytes = common::image();
            bytes[pos..pos + bad.len()].copy_from_slice(bad);
            let err = HfsPlusFs::mount(device(&bytes), MountOptions::new()).unwrap_err();
            let (error, dev) = err.into_parts();
            assert_eq!(error.kind(), ErrorKind::Corrupt, "at {pos}");
            assert_eq!(dev.into_inner(), bytes);
        }
    }
}

#[cfg(feature = "async")]
#[test]
fn async_file_read_is_send() {
    use core::{
        pin::pin,
        task::{Context, Poll, Waker},
    };
    use hadris_hfsplus::async_::HfsPlusFs;
    fn run(future: impl Future<Output = ()> + Send) {
        let mut cx = Context::from_waker(Waker::noop());
        assert_eq!(pin!(future).poll(&mut cx), Poll::Ready(()));
    }
    run(async {
        let bytes = common::image();
        let mut fs = HfsPlusFs::mount(device(&bytes), MountOptions::new())
            .await
            .unwrap();
        let docs = fs.lookup(fs.root(), Name::new("Docs")).await.unwrap();
        let file = fs.lookup(docs, Name::new("Café.txt")).await.unwrap();
        let mut buf = [0; 4];
        fs.read(file, 4096, &mut buf).await.unwrap();
        assert_eq!(&buf, b"tail");
        let image = common::compressed(1, 5, b"hello", b"raw");
        let mut fs = HfsPlusFs::mount(device(&image), MountOptions::new())
            .await
            .unwrap();
        let file = fs.lookup(fs.root(), Name::new("file")).await.unwrap();
        assert_eq!(fs.read(file, 1, &mut buf).await.unwrap(), 4);
        assert_eq!(&buf, b"ello");
        assert_eq!(fs.read_resource_fork(file, 0, &mut buf).await.unwrap(), 3);
        assert_eq!(&buf[..3], b"raw");
    });
}

#[cfg(feature = "sync")]
#[test]
fn compression_and_raw_resource_forks() {
    use hadris_fs::{ErrorKind, OpenMode, sync::FileSystem};
    use hadris_hfsplus::sync::HfsPlusFs;
    use miniz_oxide::deflate::compress_to_vec_zlib;
    let raw = b"hello";
    let inline = compress_to_vec_zlib(raw, 6);
    let mut cases = vec![(1, raw.to_vec()), (3, inline), (9, b"\xcchello".to_vec())];
    if cfg!(feature = "std") {
        let mut encoded = vec![];
        lzfse_rust::encode_bytes(raw, &mut encoded).unwrap();
        cases.push((11, encoded));
        cases.push((
            7,
            vec![0xe5, b'h', b'e', b'l', b'l', b'o', 6, 0, 0, 0, 0, 0, 0, 0],
        ));
    }
    for (method, bytes) in cases {
        let image = common::compressed(method, 5, &bytes, b"resource");
        let mut fs = HfsPlusFs::mount(device(&image), MountOptions::new()).unwrap();
        let file = fs.lookup(fs.root(), Name::new("file")).unwrap();
        assert_eq!(fs.stat(file).unwrap().len(), 5);
        assert_eq!(fs.stat(file).unwrap().allocated(), 512);
        let mut out = [0; 8];
        assert_eq!(fs.read(file, 1, &mut out).unwrap(), 4);
        assert_eq!(&out[..4], b"ello");
        assert_eq!(fs.resource_fork_len(file).unwrap(), 8);
        assert_eq!(fs.read_resource_fork(file, 2, &mut out).unwrap(), 6);
        assert_eq!(&out[..6], b"source");
    }
    let image = common::compressed(99, 123, &[], b"raw");
    let mut fs = HfsPlusFs::mount(device(&image), MountOptions::new()).unwrap();
    let file = fs.lookup(fs.root(), Name::new("file")).unwrap();
    assert_eq!(
        fs.open(file, OpenMode::Read).unwrap_err().kind(),
        ErrorKind::Unsupported
    );
    assert_eq!(
        fs.open(file, OpenMode::Write).unwrap_err().kind(),
        ErrorKind::ReadOnly
    );
    let mut buf = [0; 3];
    assert_eq!(
        fs.read(file, 0, &mut buf).unwrap_err().kind(),
        ErrorKind::Unsupported
    );
    assert_eq!(fs.read_resource_fork(file, 0, &mut buf).unwrap(), 3);
    assert_eq!(&buf, b"raw");
    assert_eq!(fs.read_resource_fork(file, 3, &mut buf).unwrap(), 0);

    let block = compress_to_vec_zlib(&[7; 65536], 6);
    let mut fork = vec![0; 256];
    fork[..4].copy_from_slice(&256u32.to_be_bytes());
    let size = 20 + block.len() as u32 + 5;
    fork[8..12].copy_from_slice(&(4 + size).to_be_bytes());
    fork.extend(size.to_be_bytes());
    for n in [2, 20, block.len() as u32, size - 5, 5] {
        fork.extend(n.to_le_bytes());
    }
    fork.extend(block);
    fork.extend(b"\xfftail");
    let mut offsets = vec![];
    for n in [8u32, 14] {
        offsets.extend(n.to_le_bytes());
    }
    offsets.extend(b"\xcchello");
    for (method, size, resource, start, want) in [
        (4, 65540, fork, 65535, b"\x07tail"),
        (10, 5, offsets, 0, b"hello"),
    ] {
        let image = common::compressed(method, size, &[], &resource);
        let mut fs = HfsPlusFs::mount(device(&image), MountOptions::new()).unwrap();
        let file = fs.lookup(fs.root(), Name::new("file")).unwrap();
        let mut out = [0; 8];
        assert_eq!(fs.read(file, start, &mut out).unwrap(), 5);
        assert_eq!(&out[..5], want);
        let broken = common::compressed(method, size, &[], &resource[..resource.len() - 1]);
        let mut fs = HfsPlusFs::mount(device(&broken), MountOptions::new()).unwrap();
        assert_eq!(
            fs.read(file, start, &mut out).unwrap_err().kind(),
            ErrorKind::Corrupt
        );
    }
}
