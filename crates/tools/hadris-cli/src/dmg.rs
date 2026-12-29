use std::collections::BTreeSet;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use hadris_dmg::Dmg;
use hadris_io::{Error, ErrorType};
use hadris_storage::host::FileDevice;
use hadris_storage::sync::BlockDevice;
use hadris_storage::{BlockIndex, BlockSize};

use crate::common::Target;

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Show the logical size and compression methods
    Info { image: PathBuf },
    /// Verify the recorded UDIF CRC-32 checksums
    #[command(alias = "check")]
    Verify { image: PathBuf },
    /// Decode the whole disk to a raw image, preserving all partitions
    Convert {
        image: PathBuf,
        #[command(flatten)]
        target: Target,
    },
}

pub fn run(args: Args) -> Result<()> {
    let path = match &args.command {
        Command::Info { image } | Command::Verify { image } | Command::Convert { image, .. } => {
            image
        }
    };
    let Image::Dmg(mut disk) = Image::open(path)? else {
        bail!("{} is not a UDIF disk image", path.display());
    };
    match args.command {
        Command::Verify { .. } => {
            hadris_dmg::sync::verify(&mut disk)?;
            println!("Verified DMG checksums");
        }
        Command::Info { .. } => {
            let methods: BTreeSet<_> = disk.compression_methods().collect();
            let compression = if methods.is_empty() {
                "none".to_owned()
            } else {
                methods.into_iter().collect::<Vec<_>>().join(", ")
            };
            println!("Format:      DMG (UDIF)");
            println!("Sectors:     {}", disk.sector_count());
            println!("Disk size:   {} bytes", disk.sector_count() * 512);
            println!("Compression: {compression}");
        }
        Command::Convert { image, target } => {
            if target.force
                && target
                    .output
                    .canonicalize()
                    .is_ok_and(|out| Some(out) == image.canonicalize().ok())
            {
                bail!("input and output must be different files");
            }
            let (mut file, pending) = target.create()?;
            let mut buffer = vec![0; 128 * 1024];
            let mut first = 0;
            while first < disk.sector_count() {
                let count = (disk.sector_count() - first).min(buffer.len() as u64 / 512);
                let bytes = &mut buffer[..count as usize * 512];
                disk.read_blocks(BlockIndex::new(first), bytes)
                    .with_context(|| format!("cannot decode DMG at sector {first}"))?;
                file.write_all(bytes)?;
                first += count;
            }
            pending.commit(file)?;
        }
    }
    Ok(())
}

#[derive(Debug)]
pub enum Image {
    Plain(FileDevice),
    Dmg(Dmg<FileDevice>),
}

impl Image {
    pub fn open(path: &Path) -> Result<Self> {
        FileDevice::open(path)
            .map_err(anyhow::Error::from)
            .and_then(Self::from_device)
            .with_context(|| format!("cannot open {}", path.display()))
    }

    pub fn from_device(mut dev: FileDevice) -> Result<Self> {
        let meta = dev.get_ref().metadata()?;
        if meta.is_file() && meta.len() >= 512 {
            let mut header = [0; 12];
            dev.get_mut().seek(SeekFrom::End(-512))?;
            dev.get_mut().read_exact(&mut header)?;
            if &header[..4] == b"koly"
                && header[4..8] != [0; 4]
                && header[8..] == 512u32.to_be_bytes()
            {
                let source =
                    FileDevice::with_block_size(dev.into_inner(), BlockSize::new(1).unwrap())?;
                return hadris_dmg::sync::open(source)
                    .map(Self::Dmg)
                    .context("cannot read DMG block map");
            }
        }
        Ok(Self::Plain(dev))
    }
}

impl ErrorType for Image {
    type Error = std::io::Error;
}

impl BlockDevice for Image {
    fn block_size(&self) -> BlockSize {
        match self {
            Self::Plain(dev) => dev.block_size(),
            Self::Dmg(dev) => dev.block_size(),
        }
    }

    fn block_count(&self) -> u64 {
        match self {
            Self::Plain(dev) => dev.block_count(),
            Self::Dmg(dev) => dev.block_count(),
        }
    }

    fn read_blocks(&mut self, first: BlockIndex, buf: &mut [u8]) -> Result<(), Error<Self::Error>> {
        match self {
            Self::Plain(dev) => dev.read_blocks(first, buf),
            Self::Dmg(dev) => dev.read_blocks(first, buf),
        }
    }
}
