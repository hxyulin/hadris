use hadris_io::sync::{Read, Seek, Write};

macro_rules! io_transform {
    ($($item:tt)*) => { hadris_macros::strip_async! { $($item)* } };
}

#[allow(clippy::duplicate_mod)]
#[path = "api.rs"]
mod api;
pub use api::{BlockDevice, ByteView, StreamDevice, StreamWrite, SyncOnFlush, read_bytes};
#[cfg(feature = "alloc")]
#[path = "sync_cache.rs"]
mod cache;
#[cfg(feature = "alloc")]
pub use api::ReadAhead;
#[doc(hidden)]
pub use api::{write_sectors, zero_sectors};
#[cfg(feature = "alloc")]
pub use cache::Cache;

#[cfg(all(test, feature = "std"))]
mod device_tests {
    use hadris_io::sync::{Read as _, Seek as _, Write as _};
    use hadris_io::{Error, ErrorKind, ErrorType, Location, SeekFrom, StdIo};

    use crate::host::FileDevice;
    use crate::sync::{BlockDevice, ByteView, Cache, StreamDevice};
    use crate::{BlockIndex, BlockSize, MemDevice, Partition, ReadOnly};

    fn kind<T, E>(result: Result<T, Error<E>>) -> ErrorKind {
        match result {
            Ok(_) => panic!("expected an error"),
            Err(err) => err.kind(),
        }
    }

    const B4: BlockSize = match BlockSize::new(4) {
        Some(size) => size,
        None => panic!(),
    };

    fn counting(len: u8) -> std::vec::Vec<u8> {
        (0..len).collect()
    }

    #[test]
    fn mem_device_reads_writes_and_bounds() {
        let mut device = MemDevice::new(counting(18), B4);
        assert_eq!(device.block_count(), 4);

        let mut buf = [0_u8; 8];
        device.read_blocks(BlockIndex::new(1), &mut buf).unwrap();
        assert_eq!(buf, [4, 5, 6, 7, 8, 9, 10, 11]);

        device.write_blocks(BlockIndex::new(3), &[9; 4]).unwrap();
        assert_eq!(&device.get_ref()[12..18], &[9, 9, 9, 9, 16, 17]);

        let err = device
            .read_blocks(BlockIndex::new(3), &mut buf)
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert_eq!(err.location(), Some(Location::Block(3)));
        assert_eq!(
            kind(device.read_blocks(BlockIndex::new(0), &mut buf[..3])),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            kind(device.read_blocks(BlockIndex::new(u64::MAX), &mut buf)),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            kind(device.write_blocks(BlockIndex::new(4), &[0; 4])),
            ErrorKind::InvalidInput
        );
    }

    #[test]
    fn read_only_buffers_reject_writes() {
        let bytes = counting(8);
        let mut device = MemDevice::new(&bytes[..], B4);
        assert_eq!(
            kind(device.write_blocks(BlockIndex::new(0), &[0; 4])),
            ErrorKind::ReadOnly
        );
    }

    /// A device that implements no write method.
    struct Rom<'a>(&'a [u8]);

    impl ErrorType for Rom<'_> {
        type Error = core::convert::Infallible;
    }

    impl BlockDevice for Rom<'_> {
        fn block_size(&self) -> BlockSize {
            B4
        }

        fn block_count(&self) -> u64 {
            self.0.len() as u64 / 4
        }

        fn read_blocks(
            &mut self,
            first: BlockIndex,
            buf: &mut [u8],
        ) -> Result<(), Error<Self::Error>> {
            let at = first.get() as usize * 4;
            let bytes = self.0.get(at..at + buf.len());
            buf.copy_from_slice(bytes.ok_or(Error::new(ErrorKind::InvalidInput, "past the end"))?);
            Ok(())
        }
    }

    #[test]
    fn read_only_devices_need_no_write_method() {
        let bytes = counting(8);
        let mut rom = Rom(&bytes);
        assert!(!rom.writable());
        assert_eq!(rom.max_block_count(), 2);
        assert_eq!(rom.disk_offset(), 0);
        assert_eq!(
            kind(rom.write_blocks(BlockIndex::new(0), &[0; 4])),
            ErrorKind::ReadOnly
        );
        assert_eq!(rom.flush(), Ok(()));
    }

    #[test]
    fn read_only_view_refuses_writes_without_reaching_the_device() {
        let mut device = ReadOnly::new(MemDevice::new(counting(8), B4));
        assert!(!device.writable());
        assert_eq!((device.block_count(), device.max_block_count()), (2, 2));
        assert_eq!(
            kind(device.write_blocks(BlockIndex::new(0), &[9; 4])),
            ErrorKind::ReadOnly
        );
        device.flush().unwrap();
        let mut buf = [0_u8; 4];
        device.read_blocks(BlockIndex::new(0), &mut buf).unwrap();
        assert_eq!(buf, [0, 1, 2, 3]);
        assert_eq!(device.into_inner().into_inner(), counting(8));
    }

    #[test]
    fn partition_offsets_and_bounds() {
        let mut device = MemDevice::new(counting(16), B4);
        let mut partition = Partition::new(&mut device, 4, 8);
        assert_eq!(partition.block_count(), 2);
        assert_eq!(partition.disk_offset(), 4);
        assert!(partition.writable());
        let mut buf = [0_u8; 4];
        partition.read_blocks(BlockIndex::new(1), &mut buf).unwrap();
        assert_eq!(buf, [8, 9, 10, 11]);
        let err = partition
            .read_blocks(BlockIndex::new(2), &mut buf)
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert_eq!(err.location(), Some(Location::Block(2)));
        assert_eq!(
            kind(partition.write_blocks(BlockIndex::new(2), &buf)),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            kind(partition.read_blocks(BlockIndex::new(u64::MAX), &mut buf)),
            ErrorKind::InvalidInput
        );

        partition
            .write_blocks(BlockIndex::new(0), &[0xAA; 4])
            .unwrap();
        assert_eq!(&device.get_ref()[4..8], &[0xAA; 4]);

        let mut nested = Partition::new(Partition::new(&mut device, 4, 12), 4, 4);
        assert_eq!(nested.disk_offset(), 8);
        nested.read_blocks(BlockIndex::new(0), &mut buf).unwrap();
        assert_eq!(buf, [8, 9, 10, 11]);

        let mut past = Partition::new(&mut device, 12, 8);
        assert_eq!(
            kind(past.read_blocks(BlockIndex::new(1), &mut buf)),
            ErrorKind::InvalidInput
        );
        let mut unaligned = Partition::new(&mut device, 2, 8);
        assert_eq!(
            kind(unaligned.read_blocks(BlockIndex::new(0), &mut buf)),
            ErrorKind::InvalidInput
        );

        let bytes = counting(16);
        let read_only = Partition::new(MemDevice::new(&bytes[..], B4), 4, 8);
        assert!(!read_only.writable());
    }

    #[test]
    fn vec_grows_when_written_past_its_end() {
        let mut image = std::vec::Vec::new();
        assert_eq!(image.block_count(), 0);
        assert!(image.writable());
        assert!(image.max_block_count() > 0);
        image.write_blocks(BlockIndex::new(3), &[]).unwrap();
        assert!(image.is_empty());
        assert_eq!(
            kind(image.write_blocks(BlockIndex::new(u64::MAX), &[])),
            ErrorKind::InvalidInput
        );
        let mut block = [0_u8; 512];
        assert_eq!(
            kind(image.read_blocks(BlockIndex::new(0), &mut block)),
            ErrorKind::InvalidInput
        );
        image.write_blocks(BlockIndex::new(2), &[5; 512]).unwrap();
        assert_eq!(image.len(), 1536);
        assert_eq!(image.block_count(), 3);
        image.read_blocks(BlockIndex::new(0), &mut block).unwrap();
        assert_eq!(block, [0; 512]);
        image.write_blocks(BlockIndex::new(1), &[6; 512]).unwrap();
        assert_eq!(image.len(), 1536);
        image.read_blocks(BlockIndex::new(2), &mut block).unwrap();
        assert_eq!(block, [5; 512]);
        assert_eq!(
            kind(image.write_blocks(BlockIndex::new(0), &[0; 100])),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            kind(image.write_blocks(BlockIndex::new(u64::MAX / 512), &[0; 512])),
            ErrorKind::InvalidInput
        );
    }

    #[test]
    fn writable_follows_the_storage() {
        let bytes = counting(8);
        assert!(!MemDevice::new(&bytes[..], B4).writable());
        assert!(MemDevice::new(counting(8), B4).writable());
        assert!(Cache::new(MemDevice::new(counting(8), B4), 2).writable());
        let stream = ReadOnly::new(hadris_io::Cursor::new(&bytes));
        assert!(!StreamDevice::with_block_count(stream, B4, 2).writable());
        let stream = StdIo::new(std::io::Cursor::new(counting(8)));
        assert!(StreamDevice::with_block_count(stream, B4, 2).writable());
    }

    #[test]
    fn stream_device_over_std_and_read_only_streams() {
        let stream = StdIo::new(std::io::Cursor::new(counting(10)));
        let mut device = StreamDevice::new(stream, B4).unwrap();
        assert_eq!(device.block_count(), 2);
        device.write_blocks(BlockIndex::new(1), &[7; 4]).unwrap();
        let mut buf = [0_u8; 8];
        device.read_blocks(BlockIndex::new(0), &mut buf).unwrap();
        assert_eq!(buf, [0, 1, 2, 3, 7, 7, 7, 7]);
        assert_eq!(
            kind(device.write_blocks(BlockIndex::new(2), &[0; 4])),
            ErrorKind::InvalidInput
        );

        let bytes = counting(8);
        let stream = ReadOnly::new(hadris_io::Cursor::new(&bytes));
        let mut device = StreamDevice::new(stream, B4).unwrap();
        device
            .read_blocks(BlockIndex::new(1), &mut buf[..4])
            .unwrap();
        assert_eq!(&buf[..4], &[4, 5, 6, 7]);
        assert_eq!(
            kind(device.write_blocks(BlockIndex::new(0), &[0; 4])),
            ErrorKind::ReadOnly
        );
    }

    #[test]
    fn growable_stream_device_grows_when_written_past_its_end() {
        let stream = StdIo::new(std::io::Cursor::new(counting(10)));
        let mut device = StreamDevice::new_growable(stream, B4).unwrap();
        assert_eq!(device.block_count(), 2);
        assert!(device.max_block_count() > u64::from(u32::MAX));
        device.write_blocks(BlockIndex::new(3), &[]).unwrap();
        assert_eq!(device.block_count(), 2);
        assert_eq!(device.get_ref().get_ref().position(), 10);
        assert_eq!(device.get_ref().get_ref().get_ref().len(), 10);
        assert_eq!(
            kind(device.write_blocks(BlockIndex::new(u64::MAX), &[])),
            ErrorKind::InvalidInput
        );
        device.write_blocks(BlockIndex::new(3), &[7; 4]).unwrap();
        assert_eq!(device.block_count(), 4);
        let mut buf = [0_u8; 8];
        device.read_blocks(BlockIndex::new(2), &mut buf).unwrap();
        assert_eq!(buf, [8, 9, 0, 0, 7, 7, 7, 7]);

        let bytes = counting(8);
        let stream = ReadOnly::new(hadris_io::Cursor::new(&bytes));
        let mut device = StreamDevice::new_growable(stream, B4).unwrap();
        assert_eq!(device.max_block_count(), 2);
        assert_eq!(
            kind(device.write_blocks(BlockIndex::new(0), &[])),
            ErrorKind::ReadOnly
        );
        device.flush().unwrap();
    }

    #[test]
    fn stream_device_reports_short_streams_at_their_block() {
        let stream = StdIo::new(std::io::Cursor::new(counting(8)));
        let mut device = StreamDevice::with_block_count(stream, B4, 4);
        let err = device
            .read_blocks(BlockIndex::new(3), &mut [0; 4])
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert_eq!(err.location(), Some(Location::Block(3)));
        let err: std::io::Error = err.into();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn cache_writes_back_on_eviction_and_flush() {
        let device = MemDevice::new(counting(16), B4);
        let mut cache = Cache::new(device, 2);

        cache.write_blocks(BlockIndex::new(3), &[3; 4]).unwrap();
        assert!(!cache.is_dirty());
        assert_eq!(&cache.get_ref().get_ref()[12..], &[3; 4]);

        cache.write_blocks(BlockIndex::new(0), &[1; 4]).unwrap();
        cache.write_blocks(BlockIndex::new(1), &[2; 4]).unwrap();
        assert!(cache.is_dirty());
        assert_eq!(&cache.get_ref().get_ref()[..8], &counting(8)[..]);

        let mut buf = [0_u8; 4];
        cache.read_blocks(BlockIndex::new(1), &mut buf).unwrap();
        cache.read_blocks(BlockIndex::new(2), &mut buf).unwrap();
        assert_eq!(buf, [8, 9, 10, 11]);
        assert_eq!(&cache.get_ref().get_ref()[..4], &[1; 4]);
        assert_eq!(&cache.get_ref().get_ref()[4..8], &[4, 5, 6, 7]);

        let mut all = [0_u8; 16];
        cache.read_blocks(BlockIndex::new(0), &mut all).unwrap();
        assert_eq!(&all[..8], &[1, 1, 1, 1, 2, 2, 2, 2]);
        assert_eq!(
            kind(cache.read_blocks(BlockIndex::new(4), &mut buf)),
            ErrorKind::InvalidInput
        );

        let device = cache.finish().unwrap();
        assert_eq!(&device.get_ref()[..8], &[1, 1, 1, 1, 2, 2, 2, 2]);
    }

    /// Writes the first block of the first multi-block write while its flag
    /// is set, then fails.
    #[derive(Debug)]
    struct Torn(MemDevice<std::vec::Vec<u8>>, bool);

    impl ErrorType for Torn {
        type Error = core::convert::Infallible;
    }

    impl BlockDevice for Torn {
        fn block_size(&self) -> BlockSize {
            B4
        }
        fn block_count(&self) -> u64 {
            self.0.block_count()
        }
        fn writable(&self) -> bool {
            true
        }
        fn read_blocks(
            &mut self,
            first: BlockIndex,
            buf: &mut [u8],
        ) -> Result<(), Error<Self::Error>> {
            self.0.read_blocks(first, buf)
        }
        fn write_blocks(
            &mut self,
            first: BlockIndex,
            buf: &[u8],
        ) -> Result<(), Error<Self::Error>> {
            if self.1 && buf.len() > 4 {
                self.1 = false;
                self.0.write_blocks(first, &buf[..4])?;
                return Err(Error::new(ErrorKind::Io, "torn write"));
            }
            self.0.write_blocks(first, buf)
        }
    }

    #[test]
    fn cache_forgets_blocks_a_failed_pass_through_write_covers() {
        let mut cache = Cache::new(Torn(MemDevice::new(counting(16), B4), true), 2);
        cache.write_blocks(BlockIndex::new(3), &[3; 4]).unwrap();
        cache.write_blocks(BlockIndex::new(0), &[1; 4]).unwrap();
        cache.write_blocks(BlockIndex::new(1), &[2; 4]).unwrap();
        assert!(cache.is_dirty());
        assert!(cache.write_blocks(BlockIndex::new(0), &[9; 8]).is_err());
        assert!(!cache.is_dirty());
        cache.flush().unwrap();
        let mut buf = [0_u8; 4];
        cache.read_blocks(BlockIndex::new(0), &mut buf).unwrap();
        assert_eq!(buf, [9; 4]);
        assert_eq!(
            &cache.into_inner().0.get_ref()[..8],
            &[9, 9, 9, 9, 2, 2, 2, 2]
        );
    }

    #[test]
    fn cache_finish_returns_the_cache_when_its_flush_fails() {
        let mut cache = Cache::new(Torn(MemDevice::new(counting(16), B4), true), 4);
        cache.write_blocks(BlockIndex::new(3), &[3; 4]).unwrap();
        cache.write_blocks(BlockIndex::new(0), &[1; 4]).unwrap();
        cache.write_blocks(BlockIndex::new(1), &[2; 4]).unwrap();
        let (cache, error) = cache.finish().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Io);
        assert!(cache.is_dirty());
        let device = cache.finish().unwrap();
        assert_eq!(&device.0.get_ref()[..8], &[1, 1, 1, 1, 2, 2, 2, 2]);
    }

    #[test]
    fn cache_reports_read_only_on_the_first_write() {
        let bytes = counting(8);
        let mut cache = Cache::new(MemDevice::new(&bytes[..], B4), 4);
        assert_eq!(
            kind(cache.write_blocks(BlockIndex::new(0), &[0; 4])),
            ErrorKind::ReadOnly
        );
        assert!(!cache.is_dirty());
    }

    #[test]
    fn byte_view_handles_partial_blocks() {
        let mut view = ByteView::new(MemDevice::new(counting(16), B4));
        assert_eq!(view.len(), 16);

        let mut buf = [0_u8; 7];
        view.read_at(3, &mut buf).unwrap();
        assert_eq!(buf, [3, 4, 5, 6, 7, 8, 9]);

        view.write_at(2, &[0xEE; 11]).unwrap();
        assert_eq!(
            view.get_ref().get_ref()[..],
            [
                0, 1, 0xEE, 0xEE, 0xEE, 0xEE, 0xEE, 0xEE, 0xEE, 0xEE, 0xEE, 0xEE, 0xEE, 13, 14, 15
            ]
        );

        let err = view.read_at(12, &mut buf).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert_eq!(err.location(), Some(Location::Byte(12)));
        assert_eq!(kind(view.write_at(15, &[0; 2])), ErrorKind::InvalidInput);
    }

    #[test]
    fn byte_view_is_a_bounded_stream() {
        let mut view = ByteView::new(MemDevice::new(counting(8), B4));
        view.seek(SeekFrom::Start(6)).unwrap();
        let mut buf = [0_u8; 4];
        assert_eq!(view.read(&mut buf).unwrap(), 2);
        assert_eq!(&buf[..2], &[6, 7]);
        assert_eq!(view.read(&mut buf).unwrap(), 0);

        view.seek(SeekFrom::End(-3)).unwrap();
        assert_eq!(view.write(&[1, 2, 3, 4]).unwrap(), 3);
        assert!(matches!(
            view.write_all(&[5]),
            Err(hadris_io::ExactError::WriteZero)
        ));
        assert_eq!(&view.get_ref().get_ref()[5..], &[1, 2, 3]);

        let bytes = counting(8);
        let mut view = ByteView::new(MemDevice::new(&bytes[..], B4));
        assert_eq!(kind(view.write(&[1])), ErrorKind::ReadOnly);
    }

    fn temp_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(std::format!(
            "hadris-storage-{name}-{}.img",
            std::process::id()
        ))
    }

    #[cfg(target_os = "linux")]
    #[cfg_attr(miri, ignore = "Miri omits O_APPEND from F_GETFL")]
    #[test]
    fn file_device_rejects_append_mode() {
        let path = temp_path("append");
        std::fs::write(&path, [0u8; 512]).unwrap();
        let open = || {
            std::fs::File::options()
                .read(true)
                .append(true)
                .open(&path)
                .unwrap()
        };
        let err = FileDevice::new(open()).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        let err = FileDevice::with_block_size(open(), BlockSize::new(512).unwrap()).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        std::fs::remove_file(path).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[cfg_attr(miri, ignore = "Miri does not implement F_SETFL on files")]
    #[test]
    fn file_device_rechecks_append_mode_after_construction() {
        use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};

        let path = temp_path("append-alias");
        let original = [0u8; 512];
        std::fs::write(&path, original).unwrap();
        let file = std::fs::File::options()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let alias = file.try_clone().unwrap();
        let mut dev = FileDevice::new(file).unwrap();
        let flags = fcntl_getfl(&alias).unwrap();
        fcntl_setfl(&alias, flags | OFlags::APPEND).unwrap();
        let err = dev.write_blocks(BlockIndex::new(0), &[1; 512]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert_eq!(err.location(), Some(Location::Block(0)));
        assert_eq!(dev.block_count(), 1);
        assert_eq!(std::fs::read(&path).unwrap(), original);
        fcntl_setfl(&alias, flags).unwrap();
        dev.write_blocks(BlockIndex::new(0), &[1; 512]).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), [1; 512]);
        std::fs::remove_file(path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn file_device_writes_with_a_write_only_handle() {
        let path = temp_path("write-only");
        std::fs::write(&path, [0; 1024]).unwrap();
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        let mut device = FileDevice::new(file).unwrap();
        assert!(device.writable());
        assert_eq!(device.block_count(), 2);
        device.write_blocks(BlockIndex::new(0), &[1; 512]).unwrap();

        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes.len(), 1024);
        assert_eq!(bytes[..512], [1; 512]);
        assert_eq!(bytes[512..], [0; 512]);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn file_device_reads_writes_and_grows() {
        let path = temp_path("file");
        std::fs::write(&path, [5u8; 1100]).unwrap();
        let file = std::fs::File::options()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let mut dev = FileDevice::new(file).unwrap();
        assert!(dev.writable());
        assert_eq!(dev.block_count(), 2);
        assert!(dev.max_block_count() > dev.block_count());
        dev.write_blocks(BlockIndex::new(4), &[]).unwrap();
        assert_eq!(dev.block_count(), 2);
        assert_eq!(dev.get_ref().metadata().unwrap().len(), 1100);
        assert_eq!(
            kind(dev.write_blocks(BlockIndex::new(u64::MAX), &[])),
            ErrorKind::InvalidInput
        );
        dev.write_blocks(BlockIndex::new(1), &[9; 512]).unwrap();
        let mut block = [0u8; 512];
        dev.read_blocks(BlockIndex::new(1), &mut block).unwrap();
        assert_eq!(block, [9; 512]);
        assert_eq!(
            kind(dev.read_blocks(BlockIndex::new(2), &mut block)),
            ErrorKind::InvalidInput
        );
        dev.write_blocks(BlockIndex::new(3), &[4; 512]).unwrap();
        assert_eq!(dev.block_count(), 4);
        dev.read_blocks(BlockIndex::new(2), &mut block).unwrap();
        assert_eq!(&block[..76], &[5; 76]);
        assert_eq!(&block[76..], &[0; 436]);
        dev.flush().unwrap();
        assert_eq!(dev.get_ref().metadata().unwrap().len(), 2048);
        dev.get_mut().sync_all().unwrap();
        drop(dev);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 2048);

        let mut read_only = FileDevice::open(&path).unwrap();
        assert!(!read_only.writable());
        assert_eq!(read_only.block_count(), 4);
        assert_eq!(read_only.max_block_count(), 4);
        read_only.flush().unwrap();
        assert_eq!(
            kind(read_only.write_blocks(BlockIndex::new(0), &[])),
            ErrorKind::ReadOnly
        );
        assert_eq!(
            kind(read_only.write_blocks(BlockIndex::new(0), &block)),
            ErrorKind::ReadOnly
        );
        let file = std::fs::File::open(&path).unwrap();
        let mut read_only = FileDevice::new(file).unwrap();
        assert!(!read_only.writable());
        assert_eq!(
            kind(read_only.write_blocks(BlockIndex::new(0), &block)),
            ErrorKind::ReadOnly
        );
        read_only.flush().unwrap();
        drop(read_only);
        assert_eq!(std::fs::read(&path).unwrap()[..512], [5; 512]);
        std::fs::remove_file(&path).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn file_device_accepts_an_overlapped_image() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OVERLAPPED;

        let path = temp_path("overlapped");
        let open = || {
            std::fs::File::options()
                .read(true)
                .custom_flags(FILE_FLAG_OVERLAPPED)
                .open(&path)
                .unwrap()
        };
        std::fs::write(&path, []).unwrap();
        let file = open();
        assert_eq!(crate::host::file_len(&file).unwrap(), 0);
        drop(file);

        std::fs::write(&path, [9; 512]).unwrap();
        let mut device = FileDevice::new(open()).unwrap();
        assert_eq!(device.block_count(), 1);
        let mut block = [0; 512];
        device.read_blocks(BlockIndex::new(0), &mut block).unwrap();
        assert_eq!(block, [9; 512]);
        drop(device);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn file_device_explicit_block_size_reads_writes_and_grows() {
        let path = temp_path("4k");
        let size = BlockSize::new(4096).unwrap();
        std::fs::write(&path, [5u8; 8193]).unwrap();
        let file = std::fs::File::options()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let mut dev = FileDevice::with_block_size(file, size).unwrap();
        assert_eq!(dev.block_size(), size);
        assert_eq!(dev.block_count(), 2);
        assert_eq!(dev.max_block_count(), u64::MAX / 4096);
        assert_eq!(
            kind(dev.read_blocks(BlockIndex::new(0), &mut [0; 512])),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            kind(dev.write_blocks(BlockIndex::new(u64::MAX), &[0; 4096])),
            ErrorKind::InvalidInput
        );
        dev.write_blocks(BlockIndex::new(3), &[9; 4096]).unwrap();
        assert_eq!(dev.block_count(), 4);
        let mut block = [0; 4096];
        dev.read_blocks(BlockIndex::new(2), &mut block).unwrap();
        assert_eq!(block[0], 5);
        assert!(block[1..].iter().all(|&byte| byte == 0));
        dev.read_blocks(BlockIndex::new(3), &mut block).unwrap();
        assert_eq!(block, [9; 4096]);
        drop(dev);
        let mut dev = FileDevice::open_with_block_size(&path, size).unwrap();
        assert_eq!(dev.block_count(), 4);
        assert_eq!(dev.max_block_count(), 4);
        assert!(!dev.writable());
        assert_eq!(
            kind(dev.write_blocks(BlockIndex::new(0), &block)),
            ErrorKind::ReadOnly
        );
        drop(dev);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 16384);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn file_device_errors_keep_the_os_error() {
        let path = temp_path("missing");
        let err = FileDevice::open(&path).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);

        let path = temp_path("short");
        std::fs::write(&path, [1u8; 512]).unwrap();
        let mut dev = FileDevice::open(&path).unwrap();
        std::fs::write(&path, []).unwrap();
        let err = dev
            .read_blocks(BlockIndex::new(0), &mut [0; 512])
            .unwrap_err();
        assert_eq!(err.location(), Some(Location::Block(0)));
        drop(dev);
        std::fs::remove_file(&path).unwrap();
    }

    /// An OS refusal of a write, as write-protected media give, is
    /// `ReadOnly` with the OS error kept; other failures stay `Io`.
    #[test]
    fn file_device_write_refusals_are_read_only() {
        use crate::host::write_error;
        use std::io::{Error as IoError, ErrorKind as Io};

        let err = write_error(IoError::from_raw_os_error(30), "writing the file failed");
        #[cfg(unix)]
        assert_eq!(err.kind(), ErrorKind::ReadOnly);
        assert_eq!(err.device_error().unwrap().raw_os_error(), Some(30));
        for refused in [Io::ReadOnlyFilesystem, Io::PermissionDenied] {
            let err = write_error(refused.into(), "writing the file failed");
            assert_eq!(err.kind(), ErrorKind::ReadOnly);
            assert_eq!(err.device_error().unwrap().kind(), refused);
        }
        let err = write_error(Io::Other.into(), "writing the file failed");
        assert_eq!(err.kind(), ErrorKind::Io);
    }

    /// A disk image attached with `hdiutil` is a device node whose length
    /// `stat` and `lseek` report as 0. Skips when it cannot be attached.
    #[cfg(target_vendor = "apple")]
    #[test]
    fn apple_disk_devices_are_measured() {
        let path = std::env::temp_dir().join(std::format!(
            "hadris-storage-disk-{}.img",
            std::process::id()
        ));
        let mut image = std::vec![0u8; 1 << 20];
        image[512..1024].fill(7);
        std::fs::write(&path, &image).unwrap();
        let attached = std::process::Command::new("hdiutil")
            .args([
                "attach",
                "-nomount",
                "-imagekey",
                "diskimage-class=CRawDiskImage",
            ])
            .arg(&path)
            .output();
        let device = attached
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| {
                std::string::String::from_utf8_lossy(&out.stdout)
                    .split_whitespace()
                    .next()
                    .map(std::string::ToString::to_string)
            });
        let Some(device) = device else {
            std::fs::remove_file(&path).unwrap();
            std::eprintln!("skipped: hdiutil cannot attach an image");
            return;
        };
        let measured = FileDevice::open(&device).map(|mut file| {
            let mut block = [0u8; 512];
            let read = file
                .read_blocks(BlockIndex::new(1), &mut block)
                .map(|()| block);
            (file.block_count(), read.ok())
        });
        let _ = std::process::Command::new("hdiutil")
            .args(["detach", &device])
            .output();
        std::fs::remove_file(&path).unwrap();
        let (count, block) = measured.unwrap();
        assert_eq!(count, 2048);
        assert_eq!(block, Some([7u8; 512]));
    }

    /// A regular file measures its length, empty or not; a device that
    /// seeks to 0 and answers no size request is an error, not 0 bytes.
    #[test]
    fn file_len_measures_or_refuses() {
        let path = std::env::temp_dir().join(std::format!(
            "hadris-storage-len-{}.img",
            std::process::id()
        ));
        std::fs::write(&path, [1u8; 1000]).unwrap();
        assert_eq!(
            crate::host::file_len(&std::fs::File::open(&path).unwrap()).unwrap(),
            1000
        );
        std::fs::write(&path, []).unwrap();
        assert_eq!(
            crate::host::file_len(&std::fs::File::open(&path).unwrap()).unwrap(),
            0
        );
        std::fs::remove_file(&path).unwrap();

        #[cfg(unix)]
        {
            let null = std::fs::File::open("/dev/null").unwrap();
            let err = crate::host::file_len(&null).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
            let err = FileDevice::open("/dev/null").unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
        }
    }

    /// The disk device CI attaches (a loop device on Linux, an `md` device
    /// on FreeBSD, a VHD on Windows) at `HADRIS_TEST_DISK`, holding
    /// `HADRIS_TEST_DISK_LEN` bytes. Skips when unset, unless
    /// `HADRIS_REQUIRE_TEST_DISK` is set.
    #[test]
    fn attached_disk_device_is_measured() {
        let Some(disk) = std::env::var_os("HADRIS_TEST_DISK") else {
            assert!(
                std::env::var_os("HADRIS_REQUIRE_TEST_DISK").is_none(),
                "HADRIS_REQUIRE_TEST_DISK is set but HADRIS_TEST_DISK is not"
            );
            std::eprintln!("skipped: HADRIS_TEST_DISK is not set");
            return;
        };
        let len: u64 = std::env::var("HADRIS_TEST_DISK_LEN")
            .expect("HADRIS_TEST_DISK_LEN")
            .parse()
            .unwrap();
        let file = std::fs::File::open(&disk).unwrap();
        assert_eq!(crate::host::file_len(&file).unwrap(), len);
        let mut file = FileDevice::new(file).unwrap();
        let size: u32 = std::env::var("HADRIS_TEST_DISK_BLOCK_SIZE")
            .unwrap_or_else(|_| std::string::String::from("512"))
            .parse()
            .unwrap();
        assert_eq!(file.block_size().get(), size);
        assert_eq!(file.block_count(), len / u64::from(size));
        assert_eq!(file.max_block_count(), file.block_count());
        let mut block = std::vec![0u8; size as usize];
        file.read_blocks(BlockIndex::new(file.block_count() - 1), &mut block)
            .unwrap();
    }

    /// Overwrites the last block of the disk device at
    /// `HADRIS_TEST_WRITABLE_DISK`. Skips when unset, unless
    /// `HADRIS_REQUIRE_TEST_DISK` is set on Linux or macOS.
    #[test]
    fn attached_disk_device_is_written_and_flushed() {
        let Some(disk) = std::env::var_os("HADRIS_TEST_WRITABLE_DISK") else {
            assert!(
                !cfg!(any(target_os = "linux", target_os = "macos"))
                    || std::env::var_os("HADRIS_REQUIRE_TEST_DISK").is_none(),
                "HADRIS_TEST_WRITABLE_DISK is not set"
            );
            std::eprintln!("skipped: HADRIS_TEST_WRITABLE_DISK is not set");
            return;
        };
        let file = std::fs::File::options()
            .read(true)
            .write(true)
            .open(disk)
            .unwrap();
        let mut dev = FileDevice::new(file).unwrap();
        let last = BlockIndex::new(dev.block_count() - 1);
        let block = std::vec![0x5A; dev.block_size().get() as usize];
        dev.write_blocks(last, &block).unwrap();
        dev.flush().unwrap();
        let mut read = std::vec![0; block.len()];
        dev.read_blocks(last, &mut read).unwrap();
        assert_eq!(read, block);
    }
}
