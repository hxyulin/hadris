use hadris_io::ErrorKind::{self, Corrupt, Unsupported};
use miniz_oxide::inflate::{
    TINFLStatus,
    core::{DecompressorOxide, decompress, inflate_flags},
};

#[derive(Clone, Copy, Debug)]
pub(crate) enum Codec {
    Adc,
    Zlib,
    #[cfg(feature = "bzip2")]
    Bzip2,
    #[cfg(feature = "lzfse")]
    Lzfse,
    #[cfg(feature = "xz")]
    Xz,
}

impl Codec {
    pub(crate) fn from_kind(kind: u32) -> Result<Self, ErrorKind> {
        match kind {
            0x8000_0004 => Ok(Self::Adc),
            0x8000_0005 => Ok(Self::Zlib),
            #[cfg(feature = "bzip2")]
            0x8000_0006 => Ok(Self::Bzip2),
            #[cfg(feature = "lzfse")]
            0x8000_0007 => Ok(Self::Lzfse),
            #[cfg(feature = "xz")]
            0x8000_0008 => Ok(Self::Xz),
            _ => Err(Unsupported),
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Adc => "ADC",
            Self::Zlib => "zlib",
            #[cfg(feature = "bzip2")]
            Self::Bzip2 => "bzip2",
            #[cfg(feature = "lzfse")]
            Self::Lzfse => "LZFSE",
            #[cfg(feature = "xz")]
            Self::Xz => "XZ/LZMA2",
        }
    }

    pub(crate) fn decode(self, input: &[u8], output: &mut [u8]) -> Result<(), ErrorKind> {
        let exact = match self {
            Self::Adc => return adc(input, output),
            Self::Zlib => {
                let flags = inflate_flags::TINFL_FLAG_PARSE_ZLIB_HEADER
                    | inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF;
                decompress(&mut DecompressorOxide::new(), input, output, 0, flags)
                    == (TINFLStatus::Done, input.len(), output.len())
            }
            #[cfg(feature = "bzip2")]
            Self::Bzip2 => {
                bzip2_turbo_rs::Decompressor::new()
                    .decompress_into(input, output)
                    .map_err(|_| Corrupt)?
                    == output.len()
            }
            #[cfg(feature = "lzfse")]
            Self::Lzfse => {
                let expected = (input.len() as u64, output.len() as u64);
                lzfse_rust::LzfseRingDecoder::default()
                    .decode(&mut &input[..], &mut &mut output[..])
                    .map_err(|_| Corrupt)?
                    == expected
            }
            #[cfg(feature = "xz")]
            Self::Xz => return xz(input, output),
        };
        if exact { Ok(()) } else { Err(Corrupt) }
    }
}

fn adc(mut input: &[u8], output: &mut [u8]) -> Result<(), ErrorKind> {
    let mut pos = 0;
    while let Some((&control, rest)) = input.split_first() {
        input = rest;
        if control & 0x80 != 0 {
            let len = usize::from(control & 0x7f) + 1;
            let (literal, rest) = input.split_at_checked(len).ok_or(Corrupt)?;
            output
                .get_mut(pos..pos + len)
                .ok_or(Corrupt)?
                .copy_from_slice(literal);
            pos += len;
            input = rest;
        } else {
            let (len, distance) = if control & 0x40 != 0 {
                let (bytes, rest) = input.split_first_chunk::<2>().ok_or(Corrupt)?;
                input = rest;
                (
                    usize::from(control & 0x3f) + 4,
                    usize::from(u16::from_be_bytes(*bytes)) + 1,
                )
            } else {
                let (&low, rest) = input.split_first().ok_or(Corrupt)?;
                input = rest;
                (
                    usize::from(control >> 2) + 3,
                    usize::from(u16::from_be_bytes([control & 3, low])) + 1,
                )
            };
            if distance > pos || len > output.len() - pos {
                return Err(Corrupt);
            }
            for i in pos..pos + len {
                output[i] = output[i - distance];
            }
            pos += len;
        }
    }
    if pos == output.len() {
        Ok(())
    } else {
        Err(Corrupt)
    }
}

#[cfg(feature = "xz")]
fn xz(mut input: &[u8], mut output: &mut [u8]) -> Result<(), ErrorKind> {
    use lzma_rust2::{Action, Status, XzStream};

    let mut stream = XzStream::new_mem_limit(false, 32 * 1024);
    loop {
        let mut extra = [0];
        let buf = if output.is_empty() {
            &mut extra[..]
        } else {
            &mut *output
        };
        let step = stream.process(input, buf, Action::Finish).map_err(|_| {
            if stream
                .memory_usage()
                .is_some_and(|kb| kb > stream.mem_limit())
            {
                ErrorKind::LimitExceeded
            } else {
                Corrupt
            }
        })?;
        input = &input[step.bytes_consumed..];
        output = output.get_mut(step.bytes_produced..).ok_or(Corrupt)?;
        if step.status == Status::StreamEnd {
            return if input.is_empty() && output.is_empty() {
                Ok(())
            } else {
                Err(Corrupt)
            };
        }
        if step.bytes_consumed == 0 && step.bytes_produced == 0 {
            return Err(Corrupt);
        }
    }
}
