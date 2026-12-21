//! `StdIo` retries operations the host interrupts, as `std::io` does.

#![cfg(all(feature = "std", feature = "sync"))]

use std::io;

use hadris_io::StdIo;
use hadris_io::sync::{Read, Seek, Write};

/// Fails every other call with `Interrupted` and moves two bytes at most.
struct Flaky {
    bytes: io::Cursor<Vec<u8>>,
    interrupt: bool,
}

impl Flaky {
    fn new(bytes: Vec<u8>) -> Self {
        Self {
            bytes: io::Cursor::new(bytes),
            interrupt: false,
        }
    }

    fn step(&mut self) -> io::Result<()> {
        self.interrupt = !self.interrupt;
        if self.interrupt {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(())
    }
}

impl io::Read for Flaky {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.step()?;
        let len = buf.len().min(2);
        self.bytes.read(&mut buf[..len])
    }
}

impl io::Write for Flaky {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.step()?;
        self.bytes.write(&buf[..buf.len().min(2)])
    }

    fn flush(&mut self) -> io::Result<()> {
        self.step()
    }
}

impl io::Seek for Flaky {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        self.bytes.seek(pos)
    }
}

#[test]
fn interrupted_operations_are_retried() {
    let mut stream = StdIo::new(Flaky::new(vec![0; 5]));
    stream.write_all(b"hello").unwrap();
    stream.flush().unwrap();
    stream.seek(hadris_io::SeekFrom::Start(0)).unwrap();
    let mut out = [0; 5];
    stream.read_exact(&mut out).unwrap();
    assert_eq!(&out, b"hello");
}
