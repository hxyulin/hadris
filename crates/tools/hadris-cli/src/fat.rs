//! `hadris fat`: FAT12/16/32 and exFAT images.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::common::{
    Device, Locate, Negative, Target, build_mount_options, build_time, format_size, read_source,
};
use crate::vfs::{self, WalkEvent, list_dir, resolve, walk_listed, with_node};
use anyhow::{Context, Result, bail};
use clap::{Subcommand, ValueEnum};
use hadris::ImageFormat;
use hadris::sync::AnyFs;
use hadris_fat::exfat::sync::ExFatFs;
use hadris_fat::sync::FatFs;
use hadris_fat::{CacheOptions, FatKind, exfat};
use hadris_fat_raw::{RawBpb, RawBpbExt16, RawBpbExt32};
use hadris_storage::host::FileDevice;
use hadris_storage::sync::BlockDevice;

use hadris_fs::TreeEntry;
use hadris_fs::sync::{FileSystem, copy_tree};
use hadris_fs::{
    Durability, ErrorKind, FileType, Finding, FsStats, Metadata, MountError, MountOptions, Severity,
};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Display volume information
    Info {
        #[command(flatten)]
        image: Image,
    },
    /// Display detailed filesystem statistics
    Stat {
        #[command(flatten)]
        image: Image,
    },
    /// List directory contents
    #[command(alias = "list")]
    Ls {
        #[command(flatten)]
        image: Image,
        /// Path within the filesystem (default: root)
        #[arg(default_value = "/")]
        path: String,
        /// Show long format with details
        #[arg(short, long)]
        long: bool,
    },
    /// Display directory tree
    Tree {
        #[command(flatten)]
        image: Image,
        /// Starting path within the filesystem
        #[arg(default_value = "/")]
        path: String,
        /// Maximum depth to display
        #[arg(short, long)]
        depth: Option<usize>,
    },
    /// Analyze filesystem fragmentation
    Fragmentation {
        #[command(flatten)]
        image: Image,
        /// Maximum number of fragmented files to show
        #[arg(short, long, default_value = "10")]
        top: usize,
    },
    /// Check filesystem integrity without changing the image
    #[command(alias = "check")]
    Verify {
        #[command(flatten)]
        image: Image,
        /// Show verbose output
        #[arg(short, long)]
        verbose: bool,
    },
    /// Show cluster chain for a file
    Chain {
        #[command(flatten)]
        image: Image,
        /// Path to the file within the filesystem
        file_path: String,
    },
    /// Print a file's contents to stdout
    Cat {
        #[command(flatten)]
        image: Image,
        /// Path to the file within the filesystem
        path: String,
    },
    /// Extract files from an image
    Extract {
        #[command(flatten)]
        image: Image,
        /// Output directory
        #[arg(short, long, default_value = ".")]
        output: PathBuf,
        /// Path within the filesystem (default: extract all)
        #[arg(short, long)]
        path: Option<String>,
        #[command(flatten)]
        cache: ExtractCache,
    },
    /// Create a FAT or exFAT image from a host directory
    Create {
        /// Directory containing files to import
        source: PathBuf,
        #[command(flatten)]
        target: Target,
        /// Image size in bytes; calculated automatically when omitted
        #[arg(long)]
        size: Option<u64>,
        /// Filesystem type; a FAT variant is selected by size when omitted
        #[arg(long, value_enum, default_value_t = KindArg::Auto)]
        fat_type: KindArg,
        /// Volume label
        #[arg(short = 'V', long, alias = "volume-label", default_value = "HADRIS")]
        volume_name: String,
    },
}

/// The FAT or exFAT volume a command reads.
#[derive(clap::Args)]
struct Image {
    /// Path to the FAT or exFAT image file
    image: PathBuf,
    #[command(flatten)]
    locate: Locate,
    /// Mount read-only from the backup boot sector (FAT32 sector 6, the exFAT
    /// backup boot region) when the primary one is damaged
    #[arg(long)]
    backup_boot: bool,
}

impl Image {
    fn device(&self) -> Result<Device> {
        self.locate.open(&self.image)
    }

    fn options(&self) -> MountOptions {
        let options = hadris::host::mount_options().read_only();
        if self.backup_boot {
            options.backup_boot()
        } else {
            options
        }
    }
}

#[derive(clap::Args)]
struct ExtractCache {
    /// Disable all optional FAT extraction caches
    #[arg(long, conflicts_with_all = ["cache_blocks", "cache_chain_positions", "cache_directory_entries", "no_directory_hint", "read_ahead_blocks"])]
    no_cache: bool,
    /// Total storage read-ahead budget in logical blocks (default: 0)
    #[arg(long)]
    read_ahead_blocks: Option<usize>,
    /// FAT metadata-block cache capacity (default: 0)
    #[arg(long)]
    cache_blocks: Option<usize>,
    /// FAT chain-position cache capacity (default: 0)
    #[arg(long)]
    cache_chain_positions: Option<usize>,
    /// FAT directory-prefix cache capacity (default: 0)
    #[arg(long)]
    cache_directory_entries: Option<usize>,
    /// Disable reuse of the most recently listed FAT entry
    #[arg(long)]
    no_directory_hint: bool,
}

impl ExtractCache {
    fn options(&self) -> CacheOptions {
        if self.no_cache {
            return CacheOptions::sequential().without_directory_hint();
        }
        let options = CacheOptions::sequential()
            .with_blocks(self.cache_blocks.unwrap_or(0))
            .with_chain_positions(self.cache_chain_positions.unwrap_or(0))
            .with_directory_entries(self.cache_directory_entries.unwrap_or(0));
        if self.no_directory_hint {
            options.without_directory_hint()
        } else {
            options
        }
    }

    fn fat_only(&self) -> bool {
        self.cache_blocks.is_some()
            || self.cache_chain_positions.is_some()
            || self.cache_directory_entries.is_some()
            || self.no_directory_hint
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
enum KindArg {
    #[default]
    Auto,
    Fat12,
    Fat16,
    Fat32,
    Exfat,
}

/// Runs a `hadris fat` command.
pub fn run(cli: Args) -> Result<()> {
    match cli.command {
        Commands::Info { image } => cmd_info(&image),
        Commands::Stat { image } => cmd_stat(&image),
        Commands::Ls { image, path, long } => vfs::ls(&mut open(&image)?, &path, long),
        Commands::Tree { image, path, depth } => {
            vfs::print_tree(&mut open(&image)?, &path, depth, vfs::TreeStyle::Fat)
        }
        Commands::Fragmentation { image, top } => cmd_fragmentation(&image, top),
        Commands::Verify { image, verbose } => cmd_verify(&image, verbose),
        Commands::Chain { image, file_path } => cmd_chain(&image, &file_path),
        Commands::Cat { image, path } => vfs::cat(&mut open(&image)?, &path),
        Commands::Extract {
            image,
            output,
            path,
            cache,
        } => {
            let dev = hadris_storage::sync::ReadAhead::new(
                image.device()?,
                cache.read_ahead_blocks.unwrap_or(0),
            );
            match *mount(dev, &image)? {
                AnyFs::ExFat(_) if cache.fat_only() => {
                    bail!("FAT cache settings apply to FAT12/16/32 images, not exFAT")
                }
                AnyFs::ExFat(fs) => vfs::extract(fs, &output, path.as_deref()),
                AnyFs::Fat(fs) => {
                    vfs::extract(fs.with_cache(cache.options()), &output, path.as_deref())
                }
                _ => unreachable!("mount selects only FAT and exFAT"),
            }
        }
        Commands::Create {
            source,
            target,
            size,
            fat_type,
            volume_name,
        } => cmd_create(&source, &target, size, fat_type, &volume_name),
    }
}

type Volume<D = Device> = Box<AnyFs<D>>;

/// Mounts the FAT12/16/32 or exFAT volume [`detect`](hadris::sync::detect)
/// finds on `dev`. With `--backup-boot`, a device whose primary boot sector
/// names no format is tried as exFAT, then as FAT32, from the backup.
fn mount<D: BlockDevice<Error = std::io::Error>>(mut dev: D, image: &Image) -> Result<Volume<D>> {
    let options = image.options();
    let found = hadris::sync::detect(&mut dev)
        .with_context(|| format!("Failed to read image file: {}", image.image.display()))?;
    let format = found
        .iter()
        .map(|candidate| candidate.format())
        .find(|format| matches!(format, ImageFormat::Fat(_) | ImageFormat::ExFat));
    let (dev, context) = match format {
        Some(ImageFormat::ExFat) => {
            return ExFatFs::mount(dev, options)
                .map(AnyFs::ExFat)
                .map(Box::new)
                .map_err(MountError::into_error)
                .context("Failed to parse exFAT filesystem");
        }
        Some(_) => (dev, "Failed to parse FAT filesystem"),
        None if image.backup_boot => {
            let dev = match ExFatFs::mount(dev, options.clone()) {
                Ok(fs) => return Ok(Box::new(AnyFs::ExFat(fs))),
                Err(err) => err.into_parts().1,
            };
            (dev, "No valid exFAT or FAT32 backup boot sector")
        }
        None if found
            .iter()
            .any(|c| matches!(c.format(), ImageFormat::Mbr | ImageFormat::Gpt)) =>
        {
            bail!(
                "No FAT or exFAT volume in {}: it holds a partition table; select a partition with --partition",
                image.image.display()
            )
        }
        None => bail!("No FAT or exFAT volume in {}", image.image.display()),
    };
    FatFs::mount(dev, options)
        .map(AnyFs::Fat)
        .map(Box::new)
        .map_err(MountError::into_error)
        .context(context)
}

/// Mounts an image read-only as FAT12/16/32 or exFAT, whichever
/// [`detect`](hadris::sync::detect) finds.
fn open(image: &Image) -> Result<Volume> {
    mount(image.device()?, image)
}

/// The boot sector the volume was mounted from.
fn boot_sector(volume: &mut Volume, image: &Image) -> Result<[u8; 512]> {
    let at = match volume.as_ref() {
        AnyFs::Fat(fs) if image.backup_boot && fs.info().kind() == FatKind::Fat32 => {
            6 * u64::from(fs.info().sector_size())
        }
        AnyFs::ExFat(fs) if image.backup_boot => 12 * fs.info().sector_size(),
        _ => 0,
    };
    let mut sector = [0u8; 512];
    match volume.as_mut() {
        AnyFs::Fat(fs) => fs.read_raw(at, &mut sector),
        AnyFs::ExFat(fs) => fs.read_raw(at, &mut sector),
        _ => unreachable!("mount selects only FAT and exFAT"),
    }
    .context("Failed to read boot sector")?;
    Ok(sector)
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim_end().to_string()
}

/// The boot sector fields of a FAT12/16/32 volume that `FatFs` does not
/// expose.
struct FatBoot {
    oem_name: String,
    label: String,
    fs_type: String,
}

fn fat_boot(sector: &[u8; 512], kind: FatKind) -> FatBoot {
    let (bpb, ext) = sector.split_at(size_of::<RawBpb>());
    let bpb: RawBpb = bytemuck::pod_read_unaligned(bpb);
    let (label, fs_type) = if kind == FatKind::Fat32 {
        let ext: RawBpbExt32 = bytemuck::pod_read_unaligned(&ext[..size_of::<RawBpbExt32>()]);
        (ext.volume_label, ext.fs_type)
    } else {
        let ext: RawBpbExt16 = bytemuck::pod_read_unaligned(&ext[..size_of::<RawBpbExt16>()]);
        (ext.volume_label, ext.fs_type)
    };
    FatBoot {
        oem_name: text(&bpb.oem_name),
        label: text(&label),
        fs_type: text(&fs_type),
    }
}

fn free_clusters(stats: &FsStats) -> Result<u64> {
    stats
        .free_blocks()
        .context("The free cluster count is unknown")
}

/// The volume label as the root directory stores it, which is what
/// Windows and `mkfs.fat` update. A FAT12/16/32 volume without one falls
/// back to the boot sector copy.
fn volume_label(volume: &mut Volume, sector: &[u8; 512]) -> Result<String> {
    const MESSAGE: &str = "Failed to read root directory from image (image may be truncated)";
    let mut buf = [0u8; 64];
    let label = volume.label(&mut buf).context(MESSAGE)?.map(str::to_string);
    match volume.image_format() {
        ImageFormat::Fat(kind) => match label {
            Some(label) if !label.is_empty() && label != "NO NAME" => Ok(label),
            _ => Ok(fat_boot(sector, kind).label),
        },
        _ => Ok(label.unwrap_or_default()),
    }
}

fn type_name<D: BlockDevice>(volume: &Volume<D>) -> String {
    match volume.image_format() {
        ImageFormat::Fat(kind) => format!("{kind:?}"),
        _ => "exFAT".to_string(),
    }
}

fn cmd_info(image: &Image) -> Result<()> {
    let mut volume = open(image)?;
    let sector = boot_sector(&mut volume, image)?;
    let label = volume_label(&mut volume, &sector)?;
    let stats = volume.statfs().context("Failed to read the volume")?;

    match volume.as_ref() {
        AnyFs::Fat(fs) => {
            let boot = fat_boot(&sector, fs.info().kind());
            println!("FAT Filesystem Information");
            println!("==========================");
            println!("FAT Type:        {:?}", fs.info().kind());
            println!("OEM Name:        {}", boot.oem_name);
            println!("Volume Label:    {label}");
            match fs.info().volume_serial() {
                Some(serial) => println!("Volume ID:       {serial:08X}"),
                None => println!("Volume ID:       none"),
            }
            println!("FS Type String:  {}", boot.fs_type);
            println!("Cluster Size:    {} bytes", stats.block_size());
        }
        AnyFs::ExFat(fs) => {
            let boot: hadris_fat_raw::exfat::BootSector = bytemuck::pod_read_unaligned(&sector);
            let revision = boot.file_system_revision.get();
            let flags = boot.volume_flags.get();
            println!("exFAT Filesystem Information");
            println!("============================");
            println!("FS Revision:     {}.{:02}", revision >> 8, revision & 0xFF);
            println!("Volume Label:    {label}");
            println!("Volume ID:       {:08X}", fs.info().volume_serial());
            println!(
                "Sector Size:     {} bytes",
                1u32 << boot.bytes_per_sector_shift
            );
            println!("Cluster Size:    {} bytes", fs.info().cluster_size());
            println!("FAT Count:       {}", boot.number_of_fats);
            println!(
                "Volume Dirty:    {}",
                if flags & hadris_fat_raw::exfat::VOLUME_DIRTY != 0 {
                    "yes"
                } else {
                    "no"
                }
            );
        }
        _ => unreachable!("mount selects only FAT and exFAT"),
    }
    println!("Total Clusters:  {}", stats.total_blocks());
    Ok(())
}

fn percent(part: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        part as f64 * 100.0 / total as f64
    }
}

fn walk_volume(fs: &mut Volume, mut visit: impl FnMut(&str, &Metadata)) -> Result<()> {
    let root = fs.root();
    walk_listed(
        fs,
        root,
        |fs, _, path| list_dir(fs, path),
        |_, path, event| {
            match event {
                WalkEvent::Entry { entry, .. } => visit(path, &entry.meta),
                WalkEvent::ListError(error) | WalkEvent::AncestorError(error) => return Err(error),
            }
            Ok(())
        },
    )
}

/// Checks the image with the checker of its kind, and returns each finding
/// as text.
fn check_image(image: &Image, volume: &Volume, clusters: u64) -> Result<Vec<(Severity, String)>> {
    let mut dev = image.device()?;
    let mut scratch = vec![0u8; 1024 + (clusters.div_ceil(8) as usize).max(512)];
    let mut findings = Vec::new();
    let mut note = |finding: &Finding<'_>| {
        findings.push((finding.severity(), finding.to_string()));
    };
    if volume.image_format() == ImageFormat::ExFat {
        exfat::sync::check(&mut dev, &mut scratch, &mut note)?;
    } else {
        hadris_fat::sync::check(&mut dev, &mut scratch, &mut note)?;
    }
    Ok(findings)
}

fn cmd_stat(image: &Image) -> Result<()> {
    let mut volume = open(image)?;
    let sector = boot_sector(&mut volume, image)?;
    let label = volume_label(&mut volume, &sector)?;
    let stats = volume.statfs().context("Failed to gather statistics")?;
    let (mut files, mut directories) = (0u64, 1u64);
    walk_volume(&mut volume, |_, meta| {
        if meta.file_type().is_dir() {
            directories += 1;
        } else {
            files += 1;
        }
    })
    .context("Failed to scan the filesystem")?;
    let cluster_size = u64::from(stats.block_size());
    let total = stats.total_bytes();
    let free_clusters = free_clusters(&stats)?;
    let used_clusters = stats.total_blocks() - free_clusters;
    let used = used_clusters * cluster_size;
    let free = free_clusters * cluster_size;
    let kind = type_name(&volume);

    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{kind} Filesystem Statistics")?;
    writeln!(stdout, "{}", "=".repeat(kind.len() + 22))?;
    writeln!(stdout, "Filesystem Type:     {kind}")?;
    writeln!(stdout, "Volume Label:        {label}")?;
    writeln!(stdout)?;
    writeln!(stdout, "Cluster Information:")?;
    writeln!(stdout, "  Cluster Size:      {cluster_size} bytes")?;
    writeln!(stdout, "  Total Clusters:    {}", stats.total_blocks())?;
    writeln!(stdout, "  Used Clusters:     {used_clusters}")?;
    writeln!(stdout, "  Free Clusters:     {free_clusters}")?;
    writeln!(stdout)?;
    writeln!(stdout, "Space Usage:")?;
    writeln!(
        stdout,
        "  Total Capacity:    {} ({total} bytes)",
        format_size(total)
    )?;
    for (label, bytes) in [("Used", used), ("Free", free)] {
        writeln!(
            stdout,
            "  {label} Space:        {} ({:.1}%)",
            format_size(bytes),
            percent(bytes, total)
        )?;
    }
    writeln!(stdout)?;
    writeln!(stdout, "File System Contents:")?;
    writeln!(stdout, "  Files:             {files}")?;
    writeln!(stdout, "  Directories:       {directories}")?;
    stdout.flush().context("Failed to write to stdout")
}

/// The clusters of the file or directory at `path`, from its extents.
fn cluster_chain(volume: &mut Volume, path: &str) -> Result<Vec<u32>> {
    let node = resolve(volume, path)?;
    let (heap, size) = match volume.as_ref() {
        AnyFs::Fat(fs) => (fs.info().data_start(), u64::from(fs.info().cluster_size())),
        AnyFs::ExFat(fs) => (fs.info().heap_start(), fs.info().cluster_size()),
        _ => unreachable!("mount selects only FAT and exFAT"),
    };
    with_node(volume, node, |volume, node| {
        let mut chain = Vec::new();
        let mut out = [hadris_fs::Extent::new(0, 0); 16];
        let mut from = 0;
        loop {
            let n = volume
                .extents(node, from, &mut out)
                .with_context(|| format!("Failed to read cluster chain of {path}"))?;
            if n == 0 {
                return Ok(chain);
            }
            for extent in &out[..n] {
                if extent.offset() < heap {
                    bail!(
                        "{path} is the fixed FAT12/16 root directory, which has no cluster chain"
                    );
                }
                let first = (extent.offset() - heap) / size + 2;
                let last = (extent.end() - 1 - heap) / size + 2;
                for cluster in first..=last {
                    if chain.last() != Some(&(cluster as u32)) {
                        chain.push(cluster as u32);
                    }
                }
                from = extent.file_offset() + extent.len();
            }
        }
    })
}

/// The number of contiguous runs in a chain.
fn count_fragments(chain: &[u32]) -> u32 {
    if chain.is_empty() {
        return 0;
    }
    1 + chain
        .windows(2)
        .filter(|pair| pair[1] != pair[0].wrapping_add(1))
        .count() as u32
}

fn cmd_fragmentation(image: &Image, top: usize) -> Result<()> {
    let mut volume = open(image)?;
    let mut files = Vec::new();
    walk_volume(&mut volume, |path, meta| {
        if !meta.file_type().is_dir() {
            files.push((path.to_owned(), meta.len()));
        }
    })
    .context("Failed to analyze fragmentation")?;

    let mut report = Vec::with_capacity(files.len());
    for (path, size) in files {
        let fragments = count_fragments(&cluster_chain(&mut volume, &path)?);
        report.push((fragments, size, path));
    }
    let total_files = report.len() as u32;
    let total_fragments: u32 = report.iter().map(|(fragments, ..)| fragments).sum();
    let fragmented_files = report
        .iter()
        .filter(|(fragments, ..)| *fragments > 1)
        .count() as u32;
    let average = if total_files == 0 {
        0.0
    } else {
        f64::from(total_fragments) / f64::from(total_files)
    };
    report.sort_by(|a, b| b.0.cmp(&a.0));

    println!("Fragmentation Analysis");
    println!("======================");
    println!("Total Files:             {total_files}");
    println!("Fragmented Files:        {fragmented_files}");
    println!(
        "Fragmentation Rate:      {:.1}%",
        percent(u64::from(fragmented_files), u64::from(total_files))
    );
    println!("Average Fragments/File:  {average:.2}");
    println!("Total Fragments:         {total_fragments}");

    if top != 0 && report.first().is_some_and(|(fragments, ..)| *fragments > 1) {
        println!();
        println!("Most Fragmented Files:");
        println!("----------------------");
        for (fragments, size, path) in report
            .iter()
            .take_while(|(fragments, ..)| *fragments > 1)
            .take(top)
        {
            println!(
                "  {:>4} fragments  {:>10}  {}",
                fragments,
                format_size(*size),
                path
            );
        }
    }

    Ok(())
}

fn cmd_verify(image: &Image, verbose: bool) -> Result<()> {
    let mut volume = open(image)?;
    let stats = volume
        .statfs()
        .context("Failed to read the allocation table")?;
    let free_clusters = free_clusters(&stats)?;
    let findings = check_image(image, &volume, stats.total_blocks() + 2)
        .context("Failed to verify filesystem")?;

    println!("Filesystem Verification");
    println!("=======================");
    println!("Filesystem Type:     {}", type_name(&volume));
    println!(
        "Clusters In Use:     {}",
        stats.total_blocks() - free_clusters
    );
    if verbose {
        println!("Free Clusters:       {free_clusters}");
    }
    println!();

    let (notices, issues): (Vec<_>, Vec<_>) = findings
        .into_iter()
        .partition(|(severity, _)| *severity == Severity::Notice);
    if issues.is_empty() {
        println!("Result: PASS - No issues found");
    } else {
        println!("Result: FAIL - {} issue(s) found", issues.len());
    }
    for (title, findings) in [("Issues", &issues), ("Notices", &notices)] {
        if !findings.is_empty() {
            println!("\n{title}:");
            for (severity, finding) in findings {
                println!("  - {finding} [{severity:?}]");
            }
        }
    }
    if issues.is_empty() {
        Ok(())
    } else {
        Err(Negative(format!("{} issue(s) found", issues.len())).into())
    }
}

fn print_chain(chain: &[u32], offset: usize) {
    for (i, cluster) in chain.iter().enumerate() {
        if i > 0 {
            if *cluster != chain[i - 1].wrapping_add(1) {
                print!(" -> [gap] -> ");
            } else {
                print!(" -> ");
            }
        } else if offset > 0 {
            print!("... ");
        }
        print!("{cluster}");
    }
}

fn cmd_chain(image: &Image, file_path: &str) -> Result<()> {
    let mut volume = open(image)?;
    let node = resolve(&mut volume, file_path)?;
    let meta = with_node(&mut volume, node, FileSystem::stat)
        .with_context(|| format!("Failed to read metadata of {file_path}"))?;
    let chain = cluster_chain(&mut volume, file_path)?;
    if chain.is_empty() {
        println!("File '{file_path}' has no cluster chain (empty file)");
        return Ok(());
    }

    println!("Cluster chain for: {file_path}");
    println!("File size: {} bytes", meta.len());
    println!("Chain length: {} clusters", chain.len());
    println!();
    println!("Fragments: {}", count_fragments(&chain));
    println!();

    println!("Clusters:");
    if chain.len() <= 20 {
        print_chain(&chain, 0);
    } else {
        print_chain(&chain[..10], 0);
        println!(" ... ({} more) ...", chain.len() - 20);
        print_chain(&chain[chain.len() - 10..], chain.len() - 10);
    }
    println!();

    Ok(())
}

/// Total file bytes and entry count below `node`. Fails on entries FAT and
/// exFAT cannot store.
fn inventory(node: TreeEntry<'_>, path: &str, bytes: &mut u64, entries: &mut u64) -> Result<()> {
    for (name, child) in node.children() {
        let child_path = format!("{path}/{name}");
        *entries += 1;
        match child.node().file_type() {
            FileType::Dir => inventory(child, &child_path, bytes, entries)?,
            FileType::File => {
                let len = child.node().content().map_or(0, |content| content.len());
                *bytes = bytes.saturating_add(len);
            }
            FileType::Symlink => bail!("Symbolic links are not supported: {child_path}"),
            _ => bail!("Unsupported host entry type: {child_path}"),
        }
    }
    Ok(())
}

fn estimate_image_size(bytes: u64, entries: u64, fat_type: KindArg) -> u64 {
    const MIB: u64 = 1024 * 1024;
    let minimum = match fat_type {
        KindArg::Fat12 => 2 * MIB,
        KindArg::Fat16 => 16 * MIB,
        KindArg::Fat32 => 64 * MIB,
        KindArg::Exfat => 8 * MIB,
        KindArg::Auto => 4 * MIB,
    };
    let estimated = bytes
        .saturating_add(bytes / 2)
        .saturating_add(entries.saturating_mul(4096))
        .saturating_add(2 * MIB);
    estimated.max(minimum).div_ceil(MIB) * MIB
}

/// Formats `file` as `fat_type`, stamped with `SOURCE_DATE_EPOCH` or the
/// current time, and mounts it for writing.
fn format_image(
    mut file: FileDevice,
    fat_type: KindArg,
    label: &str,
) -> Result<Volume<FileDevice>> {
    let time = build_time()?;
    let mount = build_mount_options()?.with_durability(Durability::Buffered);
    if fat_type == KindArg::Exfat {
        let label = exfat::VolumeLabel::new(label)
            .map_err(|kind| anyhow::anyhow!("Invalid volume label {label:?}: {kind}"))?;
        let options = exfat::ExFatOptions::new().with_label(label).with_time(time);
        exfat::sync::format(&mut file, &options)?;
        let fs = ExFatFs::mount(file, mount).context("Failed to mount the formatted image")?;
        return Ok(Box::new(AnyFs::ExFat(fs)));
    }
    let label = hadris_fat::VolumeLabel::new(label)
        .map_err(|kind| anyhow::anyhow!("Invalid volume label {label:?}: {kind}"))?;
    let mut options = hadris_fat::FatOptions::new()
        .with_label(label)
        .with_time(time);
    if let Some(kind) = match fat_type {
        KindArg::Fat12 => Some(FatKind::Fat12),
        KindArg::Fat16 => Some(FatKind::Fat16),
        KindArg::Fat32 => Some(FatKind::Fat32),
        KindArg::Auto | KindArg::Exfat => None,
    } {
        options = options.with_kind(kind);
    }
    hadris_fat::sync::format(&mut file, &options)?;
    let fs = FatFs::mount(file, mount).context("Failed to mount the formatted image")?;
    Ok(Box::new(AnyFs::Fat(fs)))
}

fn cmd_create(
    source: &Path,
    target: &Target,
    requested_size: Option<u64>,
    fat_type: KindArg,
    volume_label: &str,
) -> Result<()> {
    let output = &target.output;
    let tree = read_source(source)?;
    let (mut bytes, mut entries) = (0, 0);
    inventory(tree.root(), "", &mut bytes, &mut entries)?;

    let (file, pending) = target.create()?;
    if pending.is_regular() {
        let size = requested_size
            .unwrap_or_else(|| estimate_image_size(bytes, entries, fat_type))
            .checked_next_multiple_of(512)
            .context("--size is too large")?;
        file.set_len(size)
            .with_context(|| format!("Failed to size image to {size} bytes"))?;
    } else if requested_size.is_some() {
        bail!(
            "--size applies to image files; {} keeps its own size",
            output.display()
        );
    }

    let handle = file
        .try_clone()
        .and_then(FileDevice::new)
        .with_context(|| format!("Failed to create image: {}", output.display()))?;
    let image_size = handle.block_count() * u64::from(handle.block_size().get());
    let mut volume = format_image(handle, fat_type, volume_label).with_context(|| {
        format!(
            "Failed to format {image_size}-byte image; choose a compatible type or increase --size"
        )
    })?;
    let kind = type_name(&volume);
    let root = volume.root();
    copy_tree(&tree, &mut volume, root).map_err(|err| {
        let context = match err.kind() {
            ErrorKind::NoSpace => "Failed to import source tree; increase --size",
            _ => "Failed to import source tree",
        };
        anyhow::Error::new(err).context(context)
    })?;
    volume.sync().context("Failed to write the image")?;
    drop(volume);
    pending
        .commit(file)
        .with_context(|| format!("Failed to write image: {}", output.display()))?;
    println!("Created {} ({kind}, {image_size} bytes)", output.display());
    Ok(())
}
