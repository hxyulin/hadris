//! Flags and helpers every format's commands share.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use hadris_fs::host::{self, TreeOptions};
use hadris_fs::sync::ContentReader;
use hadris_fs::{
    Clock, DateTime, FileType, MountOptions, NodeId, Report, SystemClock, Tree, WarningKind,
};
use hadris_storage::Partition;
use hadris_storage::host::FileDevice;
use hadris_storage::sync::BlockDevice;
use hadris_udf::UdfRevision;

use crate::output::Output;

/// Where a `create` command writes its image or archive.
#[derive(Debug, Clone, clap::Args)]
pub struct Target {
    /// Output path; an existing file or device is refused without --force
    #[arg(short, long)]
    pub output: PathBuf,
    /// Replace an existing output file, or write over an existing device
    #[arg(short, long)]
    pub force: bool,
}

impl Target {
    /// Starts writing the output under the shared overwrite rule.
    pub fn create(&self) -> Result<(std::fs::File, Output)> {
        Output::create(&self.output, self.force)
            .with_context(|| format!("cannot create {}", self.output.display()))
    }

    /// Writes an image to the output with `write`, padding a regular file to
    /// at least `min_len` bytes. The file appears only once it is complete.
    pub fn write_image<T>(
        &self,
        min_len: u64,
        write: impl FnOnce(&mut FileDevice) -> Result<T>,
    ) -> Result<T> {
        let output = &self.output;
        let (file, pending) = self.create()?;
        let mut dev =
            FileDevice::new(file).with_context(|| format!("cannot create {}", output.display()))?;
        let written = write(&mut dev)?;
        let file = dev.into_inner();
        if pending.is_regular() && file.metadata()?.len() < min_len {
            file.set_len(min_len)?;
        }
        pending
            .commit(file)
            .with_context(|| format!("cannot write {}", output.display()))?;
        Ok(written)
    }
}

/// The error of a command that ran to the end and found what it looks for
/// missing or wrong, which exits with status 1 instead of 3.
#[derive(Debug)]
pub struct Negative(pub String);

impl std::fmt::Display for Negative {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Negative {}

/// The window of an image file a read command mounts.
pub type Device = Partition<FileDevice>;

/// Where in an image or disk the volume a command reads starts.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct Locate {
    /// Partition table slot of the volume: the GPT entry index, the MBR slot
    /// (0 to 3), or 4 and up for MBR logical partitions
    #[arg(long, conflicts_with = "offset")]
    pub partition: Option<usize>,
    /// Byte offset of the volume in the image, a multiple of the block size
    #[arg(long)]
    pub offset: Option<u64>,
}

impl Locate {
    /// Opens `image` read-only and selects the volume's window of it.
    pub fn open(&self, image: &Path) -> Result<Device> {
        let dev =
            FileDevice::open(image).with_context(|| format!("cannot open {}", image.display()))?;
        self.select(dev)
            .with_context(|| format!("cannot locate the volume in {}", image.display()))
    }

    /// The window of `dev` the flags select: a partition, the bytes from an
    /// offset, or the whole device.
    pub fn select(&self, mut dev: FileDevice) -> Result<Device> {
        if let Some(slot) = self.partition {
            let disk = hadris::part::sync::read(&mut dev).context("cannot read partition table")?;
            let entry = disk
                .partition(slot)
                .with_context(|| format!("no partition in slot {slot}"))?;
            return Ok(hadris::part::sync::open(dev, &entry)?);
        }
        let block = u64::from(dev.block_size().get());
        let len = dev.block_count() * block;
        let offset = self.offset.unwrap_or(0);
        if offset % block != 0 {
            bail!("offset {offset} is not a multiple of the {block}-byte block size");
        }
        if offset > len {
            bail!("offset {offset} is past the end of the {len}-byte image");
        }
        Ok(Partition::new(dev, offset, len - offset))
    }
}

/// Reads the host directory `source` into a tree, with times no later than
/// `SOURCE_DATE_EPOCH` when it is set. Fails on an entry that cannot be read.
pub fn read_source(source: &Path) -> Result<Tree> {
    let meta = std::fs::metadata(source)
        .with_context(|| format!("cannot read source {}", source.display()))?;
    if !meta.is_dir() {
        bail!("source is not a directory: {}", source.display());
    }
    let mut options = TreeOptions::new();
    if let Some(epoch) = host::source_date_epoch()? {
        options = options.with_clamp(epoch);
    }
    let (tree, _) = host::read_tree(source, &options)
        .with_context(|| format!("cannot read source {}", source.display()))?;
    let root = cap_std::fs::Dir::open_ambient_dir(source, cap_std::ambient_authority())
        .with_context(|| format!("cannot read source {}", source.display()))?;
    // Writers can omit empty extents without ever opening the source file,
    // and anchored host sources open lazily on the first non-empty read.
    for (path, entry) in tree.leaf_paths() {
        if let Some(content) = entry.node().content() {
            let display = String::from_utf8_lossy(&path);
            ContentReader::open(content).with_context(|| format!("cannot read /{display}"))?;
            check_source_file_readable(&root, &path)
                .with_context(|| format!("cannot read /{display}"))?;
        }
    }
    Ok(tree)
}

fn check_source_file_readable(root: &cap_std::fs::Dir, path: &[u8]) -> std::io::Result<()> {
    use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
    let mut parts = path.split(|&b| b == b'/').filter(|p| !p.is_empty());
    let Some(mut current) = parts.next() else {
        return Ok(());
    };
    let mut dir = None;
    for next in parts {
        let comp = component_os_str(current)?;
        let parent = dir.as_ref().unwrap_or(root);
        dir = Some(parent.open_dir(comp)?);
        current = next;
    }
    let name = component_os_str(current)?;
    let parent = dir.as_ref().unwrap_or(root);
    let mut opts = cap_std::fs::OpenOptions::new();
    opts.read(true).follow(FollowSymlinks::No);
    let _ = parent.open_with(name, &opts)?;
    Ok(())
}

#[cfg(unix)]
fn component_os_str(bytes: &[u8]) -> std::io::Result<&std::ffi::OsStr> {
    use std::os::unix::ffi::OsStrExt;
    Ok(std::ffi::OsStr::from_bytes(bytes))
}

#[cfg(not(unix))]
fn component_os_str(bytes: &[u8]) -> std::io::Result<&std::ffi::OsStr> {
    let text = std::str::from_utf8(bytes)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?;
    Ok(std::ffi::OsStr::new(text))
}

/// The time new images are dated with: `SOURCE_DATE_EPOCH` when set, the
/// system time otherwise.
pub fn build_time() -> Result<DateTime> {
    Ok(host::source_date_epoch()?.unwrap_or_else(|| SystemClock.now()))
}

struct BuildClock(DateTime);

impl Clock for BuildClock {
    fn now(&self) -> DateTime {
        self.0
    }
}

/// How new FAT and exFAT images are mounted: in UTC at `SOURCE_DATE_EPOCH`
/// when set, so that a build repeats on any host, else with the host's
/// clock and time zone.
pub fn build_mount_options() -> Result<MountOptions> {
    Ok(match host::source_date_epoch()? {
        Some(time) => MountOptions::new().with_clock(Box::leak(Box::new(BuildClock(time)))),
        None => host::mount_options(),
    })
}

/// The deepest directory level a recursive walk enters, the limit of
/// `hadris_fs::read_tree` and `hadris_fs::Walk`.
pub const MAX_WALK_DEPTH: usize = 1024;

/// The directories from the top of a recursive walk down to the one being
/// listed, and every directory it entered, so that a damaged image that
/// leads back to one of them fails instead of looping or multiplying the
/// walk, and a walk stops at [`MAX_WALK_DEPTH`] levels.
#[derive(Debug)]
pub struct Ancestors {
    path: Vec<NodeId>,
    entered: BTreeSet<NodeId>,
}

impl Ancestors {
    /// The ancestors of a walk starting from the directory `top`.
    pub fn new(top: NodeId) -> Self {
        Self {
            path: vec![top],
            entered: BTreeSet::from([top]),
        }
    }

    /// Descends into the directory `node` at `path`, failing when the
    /// walk already entered it or is too deep. A successful
    /// call is paired with [`Ancestors::leave`].
    pub fn enter(&mut self, node: NodeId, path: &str) -> Result<()> {
        if self.path.contains(&node) {
            bail!("Directory loop at {path}: corrupt filesystem data");
        }
        if self.path.len() >= MAX_WALK_DEPTH {
            bail!("Directory nesting exceeds {MAX_WALK_DEPTH} levels at {path}: limit exceeded");
        }
        if !self.entered.insert(node) {
            bail!("Directory listed twice at {path}: corrupt filesystem data");
        }
        self.path.push(node);
        Ok(())
    }

    /// Returns from the directory the last [`Ancestors::enter`] entered.
    pub fn leave(&mut self) {
        self.path.pop();
    }
}

/// Prints a writer's warnings. Dropped metadata, which a format without room
/// for it reports for every entry, only when `verbose`.
pub fn print_warnings(report: &Report, verbose: bool) {
    for warning in report.warnings() {
        if verbose || !matches!(warning.kind(), WarningKind::Dropped(_)) {
            eprintln!("warning: {warning}");
        }
    }
}

/// The `ls -l` type character of `file_type`.
pub fn type_char(file_type: FileType) -> char {
    match file_type {
        FileType::File => '-',
        FileType::Dir => 'd',
        FileType::Symlink => 'l',
        FileType::CharDevice => 'c',
        FileType::BlockDevice => 'b',
        FileType::Fifo => 'p',
        FileType::Socket => 's',
        _ => '?',
    }
}

/// Format a size in bytes to a human-readable string.
pub fn format_size(bytes: u64) -> String {
    for (unit, scale) in [
        ("TB", 1 << 40),
        ("GB", 1 << 30),
        ("MB", 1 << 20),
        ("KB", 1 << 10),
    ] {
        if bytes >= scale {
            return format!("{:.2} {unit}", bytes as f64 / scale as f64);
        }
    }
    format!("{bytes} B")
}

/// A writable UDF revision: `1.02`, `1.50`, `2.00` or `2.01`.
#[derive(Debug, Clone, Copy)]
pub struct RevisionArg(pub UdfRevision);

impl FromStr for RevisionArg {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let revision = match value {
            "1.02" => UdfRevision::V1_02,
            "1.50" => UdfRevision::V1_50,
            "2.00" => UdfRevision::V2_00,
            "2.01" => UdfRevision::V2_01,
            _ => return Err("expected a writable revision: 1.02, 1.50, 2.00 or 2.01"),
        };
        Ok(Self(revision))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revisions_parse_only_writable_values() {
        for (input, expected) in [
            ("1.02", UdfRevision::V1_02),
            ("1.50", UdfRevision::V1_50),
            ("2.00", UdfRevision::V2_00),
            ("2.01", UdfRevision::V2_01),
        ] {
            assert_eq!(input.parse::<RevisionArg>().unwrap().0, expected);
        }
        for input in ["2.50", "2.60", "9.99", "1.03", "2.5", "abc", ""] {
            assert!(input.parse::<RevisionArg>().is_err(), "{input:?}");
        }
    }
}
