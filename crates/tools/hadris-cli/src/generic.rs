//! `hadris ls|cat|extract|stat`: any filesystem `hadris::sync::open` mounts.

use std::io::Write as _;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use hadris::fs::sync::FileSystem;
use hadris::fs::{FileType, MountError, Resolve};
use hadris::sync::AnyFs;
use hadris::{ErrorKind, ImageFormat, Select};

use crate::common::{Device, Locate, format_size};
use crate::{detect, dmg::Image, vfs};

/// The image a generic command reads.
#[derive(clap::Args)]
pub struct Source {
    /// Path to the image or device; a partitioned disk without --partition
    /// mounts its first partition holding a filesystem
    image: PathBuf,
    #[command(flatten)]
    locate: Locate,
}

#[derive(clap::Args)]
pub struct LsArgs {
    #[command(flatten)]
    source: Source,
    /// Directory within the filesystem
    #[arg(default_value = "/")]
    path: String,
    /// Show type, attributes and size
    #[arg(short, long)]
    long: bool,
}

#[derive(clap::Args)]
pub struct CatArgs {
    /// Print the raw HFS+ or HFSX resource fork
    #[arg(long)]
    resource_fork: bool,
    #[command(flatten)]
    source: Source,
    /// File within the filesystem
    path: String,
}

#[derive(clap::Args)]
pub struct ExtractArgs {
    #[command(flatten)]
    source: Source,
    /// Output directory
    #[arg(short, long, default_value = ".")]
    output: PathBuf,
    /// Path within the filesystem (default: extract all); a path other than
    /// the root is written to `<output>/<name>`
    #[arg(short, long)]
    path: Option<String>,
}

#[derive(clap::Args)]
pub struct StatArgs {
    #[command(flatten)]
    source: Source,
    /// Path within the filesystem
    #[arg(default_value = "/")]
    path: String,
}

/// Mounts the filesystem `source` selects read-only: the partition in the
/// slot `--partition` names, the volume at `--offset`, the first partition
/// holding a filesystem when the image starts with a partition table, or
/// the image.
fn open(source: &Source) -> Result<AnyFs<Device>> {
    let image = &source.image;
    let options = hadris::host::mount_options().read_only();
    let context = || format!("cannot mount {}", image.display());
    let dev = Image::open(image)?;
    if let Some(slot) = source.locate.partition {
        return hadris::sync::open_partition(dev, Select::Slot(slot), options)
            .map_err(MountError::into_error)
            .with_context(context);
    }
    let mut dev = source.locate.select(dev)?;
    let found = hadris::sync::detect(&mut dev)
        .with_context(|| format!("cannot read {}", image.display()))?;
    if found
        .first()
        .is_some_and(|c| matches!(c.format(), ImageFormat::Cpio(_)))
    {
        bail!("{} is a cpio archive; use `hadris cpio`", image.display());
    }
    let table = found.first().is_some_and(|c| {
        matches!(
            c.format(),
            ImageFormat::Apm | ImageFormat::Mbr | ImageFormat::Gpt
        )
    });
    if table && dev.offset() == 0 {
        return hadris::sync::open_partition(dev.into_inner(), Select::First, options)
            .map_err(MountError::into_error)
            .with_context(context);
    }
    hadris::sync::open(dev, options)
        .map_err(MountError::into_error)
        .with_context(context)
}

pub fn ls(args: LsArgs) -> Result<()> {
    vfs::ls(&mut open(&args.source)?, &args.path, args.long)
}

pub fn cat(args: CatArgs) -> Result<()> {
    let mut fs = open(&args.source)?;
    if !args.resource_fork {
        return vfs::cat(&mut fs, &args.path);
    }
    let AnyFs::HfsPlus(fs) = &mut fs else {
        bail!("--resource-fork requires HFS+ or HFSX");
    };
    let node = vfs::resolve(fs, &args.path)?;
    vfs::with_node(fs, node, |fs, node| {
        let mut out = std::io::stdout().lock();
        let mut offset = 0;
        let mut buf = vec![0; 65536];
        loop {
            let n = fs.read_resource_fork(node, offset, &mut buf)?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])?;
            offset += n as u64;
        }
        out.flush()?;
        Ok(())
    })
}

pub fn extract(args: ExtractArgs) -> Result<()> {
    vfs::extract(open(&args.source)?, &args.output, args.path.as_deref())
}

pub fn stat(args: StatArgs) -> Result<()> {
    let mut fs = open(&args.source)?;
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "Format:      {}", detect::name(fs.image_format()))?;
    let mut buf = [0u8; 765];
    if let Some(label) = fs.label(&mut buf).context("cannot read the label")? {
        writeln!(stdout, "Label:       {label}")?;
    }
    match fs.volume_serial() {
        Ok(Some(serial)) => writeln!(stdout, "Serial:      {serial:08X}")?,
        Ok(None) => {}
        Err(err) if err.kind() == ErrorKind::Unsupported => {}
        Err(err) => return Err(err).context("cannot read the serial number"),
    }
    let stats = fs.statfs().context("cannot read the volume statistics")?;
    let block = u64::from(stats.block_size());
    writeln!(stdout, "Block size:  {block} bytes")?;
    writeln!(
        stdout,
        "Capacity:    {} ({} bytes)",
        format_size(stats.total_bytes()),
        stats.total_bytes()
    )?;
    let size = |blocks: Option<u64>| {
        blocks.map_or_else(|| "unknown".to_owned(), |n| format_size(n * block))
    };
    writeln!(stdout, "Used:        {}", size(stats.used_blocks()))?;
    writeln!(stdout, "Free:        {}", size(stats.free_blocks()))?;

    let node = fs
        .resolve(args.path.as_bytes(), Resolve::Lexical)
        .with_context(|| format!("cannot open {}", args.path))?;
    let meta = fs.stat(node);
    fs.forget(node, 1);
    let meta = meta.with_context(|| format!("cannot read the metadata of {}", args.path))?;
    let kind = match meta.file_type() {
        FileType::File => "file",
        FileType::Dir => "directory",
        FileType::Symlink => "symbolic link",
        FileType::CharDevice => "character device",
        FileType::BlockDevice => "block device",
        FileType::Fifo => "named pipe",
        FileType::Socket => "socket",
        _ => "other",
    };
    writeln!(stdout)?;
    writeln!(stdout, "Path:        {}", args.path)?;
    writeln!(stdout, "Type:        {kind}")?;
    writeln!(stdout, "Size:        {} bytes", meta.len())?;
    if let Some(time) = meta.modified() {
        let (date, clock) = time.to_civil_utc();
        writeln!(
            stdout,
            "Modified:    {:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
            date.year(),
            date.month(),
            date.day(),
            clock.hour(),
            clock.minute(),
            clock.second()
        )?;
    }
    stdout.flush().context("Failed to write to stdout")
}
