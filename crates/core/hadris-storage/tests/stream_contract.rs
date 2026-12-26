#![cfg(feature = "sync")]

use hadris_io::sync::{Read, Seek, Write};
use hadris_io::{ErrorKind, ErrorType, SeekFrom};
use hadris_storage::sync::{BlockDevice, StreamDevice, SyncOnFlush};
use hadris_storage::{BlockIndex, BlockSize};

#[derive(Default)]
struct Stream {
    flushed: bool,
    fail_flush: bool,
}

impl ErrorType for Stream {
    type Error = std::io::Error;
}

impl Seek for Stream {
    fn seek(&mut self, _: SeekFrom) -> Result<u64, Self::Error> {
        Ok(0)
    }
}

impl Read for Stream {
    fn read(&mut self, _: &mut [u8]) -> Result<usize, Self::Error> {
        panic!("read after a misplaced seek")
    }
}

impl Write for Stream {
    fn write(&mut self, _: &[u8]) -> Result<usize, Self::Error> {
        panic!("write after a misplaced seek")
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        if self.fail_flush {
            return Err(std::io::Error::other("flush failed"));
        }
        self.flushed = true;
        Ok(())
    }
}

#[test]
fn misplaced_seek_fails_before_read_or_write() {
    let size = BlockSize::new(4).unwrap();
    let mut device = StreamDevice::with_block_count(Stream::default(), size, 2);
    let first = BlockIndex::new(1);
    let err = device.read_blocks(first, &mut [0; 4]).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Io);
    let err = device.write_blocks(first, &[0; 4]).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Io);
}

#[test]
fn flushing_buffers_alone_cannot_report_durability() {
    let size = BlockSize::new(4).unwrap();
    let mut device = StreamDevice::with_block_count(Stream::default(), size, 2);
    assert_eq!(device.flush().unwrap_err().kind(), ErrorKind::Unsupported);
    assert!(device.get_ref().flushed);
}

#[test]
fn barrier_runs_after_buffer_flush_and_can_be_retried() {
    let mut attempts = 0;
    let stream = SyncOnFlush::new(Stream::default(), |stream| {
        assert!(core::mem::take(&mut stream.flushed));
        attempts += 1;
        if attempts == 1 {
            return Err(std::io::Error::other("sync failed"));
        }
        Ok(())
    });
    let mut device = StreamDevice::with_block_count(stream, BlockSize::new(4).unwrap(), 2);
    let err = device.flush().unwrap_err();
    assert_eq!(err.device_error().unwrap().to_string(), "sync failed");
    device.flush().unwrap();
    assert_eq!(attempts, 2);
}

#[test]
fn buffer_flush_failure_skips_the_barrier() {
    let stream = Stream {
        fail_flush: true,
        ..Stream::default()
    };
    let stream = SyncOnFlush::new(stream, |_| panic!("sync after a failed flush"));
    let mut device = StreamDevice::with_block_count(stream, BlockSize::new(4).unwrap(), 2);
    let err = device.flush().unwrap_err();
    assert_eq!(err.device_error().unwrap().to_string(), "flush failed");
}
