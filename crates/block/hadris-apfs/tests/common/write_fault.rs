use crate::common::BLOCK;
use crate::common::write::image;
use hadris_io::{Error, ErrorKind};
use hadris_storage::{BlockIndex, BlockSize};

/// Fails at a chosen write or flush, and tells completed writes apart from
/// those a flush made durable.
pub struct FaultDevice {
    pub bytes: Vec<u8>,
    /// The bytes as of the last successful flush.
    pub flushed: Vec<u8>,
    /// Writes since then, as offsets and data.
    pub pending: Vec<(usize, Vec<u8>)>,
    pub events: usize,
    pub fail_at: Option<usize>,
    pub torn: bool,
}

impl FaultDevice {
    #[allow(dead_code)]
    pub fn new() -> Self {
        Self::from_bytes(image())
    }

    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self {
            flushed: bytes.clone(),
            pending: Vec::new(),
            bytes,
            events: 0,
            fail_at: None,
            torn: false,
        }
    }

    /// Every image a crash could leave: none of the unflushed writes reached
    /// the disk, any single one did, or all of them did.
    #[allow(dead_code)]
    pub fn crash_images(&self) -> Vec<Vec<u8>> {
        let mut images = vec![self.flushed.clone(), self.bytes.clone()];
        for (start, data) in &self.pending {
            let mut image = self.flushed.clone();
            image[*start..start + data.len()].copy_from_slice(data);
            images.push(image);
        }
        images
    }

    fn store(&mut self, start: usize, data: &[u8]) {
        self.bytes[start..start + data.len()].copy_from_slice(data);
        self.pending.push((start, data.to_vec()));
    }

    fn step(&mut self) -> Result<(), Error<core::convert::Infallible>> {
        let event = self.events;
        self.events += 1;
        if self.fail_at == Some(event) {
            Err(Error::new(
                ErrorKind::Io,
                "injected transaction interruption",
            ))
        } else {
            Ok(())
        }
    }
}

impl hadris_io::ErrorType for FaultDevice {
    type Error = core::convert::Infallible;
}

impl hadris_storage::sync::BlockDevice for FaultDevice {
    fn block_size(&self) -> BlockSize {
        BlockSize::new(BLOCK as u32).unwrap()
    }
    fn block_count(&self) -> u64 {
        (self.bytes.len() / BLOCK) as u64
    }
    fn writable(&self) -> bool {
        true
    }
    fn read_blocks(&mut self, first: BlockIndex, buf: &mut [u8]) -> Result<(), Error<Self::Error>> {
        let start = first.get() as usize * BLOCK;
        buf.copy_from_slice(&self.bytes[start..start + buf.len()]);
        Ok(())
    }
    fn write_blocks(&mut self, first: BlockIndex, buf: &[u8]) -> Result<(), Error<Self::Error>> {
        let result = self.step();
        let start = first.get() as usize * BLOCK;
        if result.is_err() {
            if self.torn {
                let len = buf.len() / 2;
                self.store(start, &buf[..len]);
            }
            return result;
        }
        self.store(start, buf);
        Ok(())
    }
    fn flush(&mut self) -> Result<(), Error<Self::Error>> {
        self.step()?;
        for (start, data) in self.pending.drain(..) {
            self.flushed[start..start + data.len()].copy_from_slice(&data);
        }
        Ok(())
    }
}
