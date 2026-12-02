#![allow(dead_code)]

use hadris_fs::MountOptions;
use std::path::Path;
use std::process::Command;

use hadris_fat::exfat::sync::{ExFatFs, format};
use hadris_fat::exfat::{Detail, ExFatOptions, VolumeLabel};
use hadris_fs::{CheckReport, DirCursor, Finding, Location, Name, NodeId, SetAttr, Severity};

#[path = "paths.rs"]
pub mod paths;
#[path = "script.rs"]
pub mod script;
use hadris_storage::{BlockSize, MemDevice};
pub use paths::sync::{FsPaths, VolumePaths};

pub type Device = MemDevice<Vec<u8>>;
pub type Fs = ExFatFs<Device>;

pub const SECTOR: usize = 512;

pub fn payload(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u32).wrapping_mul(31).wrapping_add(seed as u32) as u8)
        .collect()
}

pub fn device(image: Vec<u8>, block: u32) -> Device {
    MemDevice::new(image, BlockSize::new(block).unwrap())
}

/// Formats `size` bytes with `options` and mounts the result with a heap
/// table.
pub fn formatted(size: usize, options: ExFatOptions) -> Fs {
    let mut dev = device(vec![0u8; size], 512);
    format(&mut dev, &options).unwrap();
    mount(&dev.into_inner())
}

/// A volume of `size` bytes with `cluster`-byte clusters.
pub fn small(size: usize, cluster: u32) -> Fs {
    formatted(size, ExFatOptions::new().with_cluster_size(cluster))
}

pub fn mount(image: &[u8]) -> Fs {
    ExFatFs::mount(device(image.to_vec(), 512), MountOptions::new()).unwrap()
}

pub fn image(fs: Fs) -> Vec<u8> {
    fs.into_inner().into_inner()
}

pub fn write(fs: &mut Fs, dir: NodeId, text: &str, data: &[u8]) -> NodeId {
    let node = fs.create(dir, Name::new(text), &SetAttr::new()).unwrap();
    append(fs, node, 0, data);
    node
}

pub fn write_any<D: hadris_storage::sync::BlockDevice>(
    fs: &mut ExFatFs<D>,
    dir: NodeId,
    text: &str,
    data: &[u8],
) -> NodeId {
    let node = fs.create(dir, Name::new(text), &SetAttr::new()).unwrap();
    assert_eq!(fs.write(node, 0, data).unwrap(), data.len());
    node
}

pub fn append(fs: &mut Fs, node: NodeId, mut at: u64, mut data: &[u8]) {
    while !data.is_empty() {
        let n = fs.write(node, at, data).unwrap();
        at += n as u64;
        data = &data[n..];
    }
}

pub fn mkdir(fs: &mut Fs, dir: NodeId, text: &str) -> NodeId {
    fs.mkdir(dir, Name::new(text), &SetAttr::new()).unwrap()
}

/// The clusters of `node`'s allocation, from its extents.
pub fn chain<D: hadris_storage::sync::BlockDevice>(fs: &mut ExFatFs<D>, node: NodeId) -> Vec<u32> {
    let geo = *fs.info();
    let size = geo.cluster_size();
    let mut clusters: Vec<u32> = Vec::new();
    let mut out = [hadris_fs::Extent::new(0, 0); 4];
    let mut from = 0;
    loop {
        let n = fs.extents(node, from, &mut out).unwrap();
        if n == 0 {
            return clusters;
        }
        for extent in &out[..n] {
            let first = (extent.offset() - geo.heap_start()) / size + 2;
            let last = (extent.end() - 1 - geo.heap_start()) / size + 2;
            for cluster in first..=last {
                if clusters.last() != Some(&(cluster as u32)) {
                    clusters.push(cluster as u32);
                }
            }
            from = extent.file_offset() + extent.len();
        }
    }
}

/// The byte offset of the File entry of `node`, decoded from its id as
/// `ExFatFs` encodes it: the slot above as many tag bits as the slots of
/// the volume leave below bit 63, at most 32.
pub fn entry_offset<D: hadris_storage::sync::BlockDevice>(fs: &ExFatFs<D>, node: NodeId) -> u64 {
    let geo = fs.info();
    let end = geo.heap_start() + geo.cluster_count() as u64 * geo.cluster_size();
    let tag_bits = (63 - (64 - (end / 32).leading_zeros())).min(32);
    (node.get() >> tag_bits) * 32
}

/// The names in the directory at `path`, in directory order.
pub fn names(fs: &mut Fs, path: &str) -> Vec<String> {
    let dir = fs.resolve_path(path).unwrap();
    let mut cursor = DirCursor::START;
    let mut out = Vec::new();
    while let Some(entry) = fs.readdir(dir, cursor).unwrap() {
        out.push(entry.name().to_str().unwrap().to_owned());
        cursor = entry.next_cursor();
    }
    fs.forget(dir, 1);
    out
}

pub fn read(fs: &mut Fs, path: &str) -> Vec<u8> {
    fs.read_to_vec(path).unwrap()
}

/// A finding copied out of the `check` callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub detail: Detail,
    pub severity: Severity,
    pub location: Option<Location>,
    pub path: Option<String>,
    pub message: &'static str,
}

impl Found {
    pub fn new(finding: &Finding<'_>) -> Self {
        Self {
            detail: Detail::from_code(finding.detail()).unwrap(),
            severity: finding.severity(),
            location: finding.location(),
            path: finding
                .path()
                .map(|path| String::from_utf8_lossy(path).into_owned()),
            message: finding.message(),
        }
    }
}

/// Checks `dev` with `scratch` bytes of scratch space and returns every
/// finding.
pub fn check_dev<D: hadris_storage::sync::BlockDevice>(
    dev: &mut D,
    scratch: usize,
) -> (CheckReport, Vec<Found>) {
    let mut found = Vec::new();
    let mut scratch = vec![0u8; scratch];
    let report = hadris_fat::exfat::sync::check(dev, &mut scratch, |finding| {
        found.push(Found::new(finding))
    })
    .unwrap();
    assert_eq!(report.findings() as usize, found.len());
    (report, found)
}

/// Asserts that `check` finds nothing on what `fs` has written, and mounts
/// the volume again.
pub fn clean(fs: &mut Fs, what: &str) {
    static PLACEHOLDER: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    let placeholder = PLACEHOLDER.get_or_init(|| image(small(4 << 20, 4096)));
    let mut dev = std::mem::replace(fs, mount(placeholder)).into_inner();
    let (_, found) = check_dev(&mut dev, 4096);
    assert_eq!(found, [], "{what}");
    *fs = ExFatFs::mount(dev, MountOptions::new()).unwrap();
}

/// The files of [`shrink_image`], with their contents.
pub fn shrink_files() -> [(&'static str, Vec<u8>); 4] {
    [
        ("victim.bin", payload(6 * 512, 1)),
        ("target.bin", payload(5 * 512, 2)),
        ("source.bin", payload(3 * 512, 3)),
        ("chained.bin", payload(6 * 512, 4)),
    ]
}

/// A volume with 512-byte clusters holding [`shrink_files`], `victim.bin`
/// and `target.bin` as contiguous (`NoFatChain`) allocations.
pub fn shrink_image() -> Vec<u8> {
    let mut fs = small(4 << 20, 512);
    let root = fs.root();
    for (text, data) in shrink_files() {
        let node = write(&mut fs, root, text, &data);
        fs.forget(node, 1);
    }
    fs.sync().unwrap();
    let mut image = image(fs);
    let geo = Geometry::of(&image);
    for text in ["victim.bin", "target.bin"] {
        let set = geo.set(&image, geo.root, text);
        geo.unchain(&mut image, &set);
    }
    image
}

/// The operations [`check_shrink_op`] checks on [`shrink_image`]: unlink a
/// contiguous file, replace one by rename, shrink one to a non-zero length
/// and to 0, and shrink a chained file to a non-zero length.
pub const SHRINK_OPS: u32 = 5;

/// Asserts that `image`, after operation `op` on [`shrink_image`] that
/// `finished` or not, followed by recovery, checks clean and holds each
/// file either as it was or as the operation left it.
pub fn check_shrink_op(image: &[u8], op: u32, finished: bool, what: &str) {
    let (_, found) = check_dev(&mut device(image.to_vec(), 512), 8192);
    assert_eq!(found, [], "{what}");
    let [victim, target, source, chained] = shrink_files().map(|(_, data)| data);
    let mut fs = mount(image);
    let present = |fs: &mut Fs, path: &str| fs.exists(path).unwrap();
    let shrunk = |data: Vec<u8>, len: usize| {
        if finished {
            assert_eq!(data.len(), len, "{what}");
        }
        assert!(data.len() == len || data.len() == victim.len(), "{what}");
        data
    };
    match op {
        0 => {
            assert!(!finished || !present(&mut fs, "/victim.bin"), "{what}");
            if present(&mut fs, "/victim.bin") {
                assert_eq!(read(&mut fs, "/victim.bin"), victim, "{what}");
            }
        }
        1 => {
            if !present(&mut fs, "/target.bin") {
                assert!(!finished, "{what}");
                assert_eq!(read(&mut fs, "/source.bin"), source, "{what}");
                return;
            }
            let now = read(&mut fs, "/target.bin");
            assert!(now == target || now == source, "{what}");
            if finished || !present(&mut fs, "/source.bin") {
                assert_eq!(now, source, "{what}");
            }
        }
        2 | 3 => {
            let len = if op == 2 { 513 } else { 0 };
            let data = shrunk(read(&mut fs, "/victim.bin"), len);
            assert_eq!(data, victim[..data.len()], "{what}");
        }
        _ => {
            let data = shrunk(read(&mut fs, "/chained.bin"), 513);
            assert_eq!(data, chained[..data.len()], "{what}");
        }
    }
}

/// Formats a volume and fills it: nested directories, long and Unicode
/// names, a fragmented file, an empty file, attributes and a label.
pub fn build() -> Vec<u8> {
    let options = ExFatOptions::new().with_label(VolumeLabel::new("Hadris").unwrap());
    let mut fs = formatted(8 << 20, options.with_cluster_size(4096));
    let root = fs.root();
    for (text, data) in [
        ("README.TXT", &b"hello exfat"[..]),
        ("lower.txt", b"lowercase"),
        ("\u{C9}t\u{E9} \u{1F600}.txt", b"unicode"),
        (&"n".repeat(255), b"longest name"),
        ("empty.dat", b""),
    ] {
        let node = write(&mut fs, root, text, data);
        fs.forget(node, 1);
    }
    let frag = write(&mut fs, root, "frag.bin", &payload(100, 2));
    let spacer = write(&mut fs, root, "spacer.bin", &payload(100, 3));
    fs.forget(spacer, 1);
    append(&mut fs, frag, 100, &payload(40_000, 4));
    fs.forget(frag, 1);
    let nested = mkdir(&mut fs, root, "Nested Dir");
    let inner = mkdir(&mut fs, nested, "inner");
    for i in 0..300 {
        let text = format!("file number {i:03} with a longer name.txt");
        let node = write(&mut fs, inner, &text, text.as_bytes());
        fs.forget(node, 1);
    }
    let deep = write(&mut fs, inner, "deep.bin", &payload(70_000, 5));
    fs.forget(deep, 1);
    fs.forget(inner, 1);
    fs.forget(nested, 1);
    fs.sync().unwrap();
    image(fs)
}

pub fn block_on<F: core::future::Future>(future: F) -> F::Output {
    let mut context = core::task::Context::from_waker(core::task::Waker::noop());
    let mut future = core::pin::pin!(future);
    loop {
        if let core::task::Poll::Ready(out) = future.as_mut().poll(&mut context) {
            return out;
        }
    }
}

/// Little-endian fields of a raw image.
pub fn le32(image: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(image[at..at + 4].try_into().unwrap())
}

pub fn le64(image: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(image[at..at + 8].try_into().unwrap())
}

/// Copies the main boot region of a volume with `sector`-byte sectors
/// over the backup and gives both a matching checksum.
pub fn seal_boot(image: &mut [u8], sector: usize) {
    let region = 12 * sector;
    let (main, rest) = image.split_at_mut(region);
    rest[..region].copy_from_slice(main);
    for base in [0, region] {
        let mut sum = 0u32;
        for (at, &byte) in image[base..base + 11 * sector].iter().enumerate() {
            if matches!(at, 106 | 107 | 112) {
                continue;
            }
            sum = sum.rotate_right(1).wrapping_add(byte as u32);
        }
        for word in image[base + 11 * sector..base + region].chunks_exact_mut(4) {
            word.copy_from_slice(&sum.to_le_bytes());
        }
    }
}

pub fn put32(image: &mut [u8], at: usize, value: u32) {
    image[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

/// Where the structures of a raw image are.
#[derive(Debug, Clone, Copy)]
pub struct Geometry {
    pub fat: usize,
    pub heap: usize,
    pub cluster: usize,
    pub count: u32,
    pub root: u32,
}

impl Geometry {
    pub fn of(image: &[u8]) -> Self {
        let sector = 1usize << image[108];
        Self {
            fat: le32(image, 80) as usize * sector,
            heap: le32(image, 88) as usize * sector,
            cluster: sector << image[109],
            count: le32(image, 92),
            root: le32(image, 96),
        }
    }

    pub fn at(&self, cluster: u32) -> usize {
        self.heap + (cluster as usize - 2) * self.cluster
    }

    pub fn fat(&self, image: &[u8], cluster: u32) -> u32 {
        le32(image, self.fat + cluster as usize * 4)
    }

    pub fn set_fat(&self, image: &mut [u8], cluster: u32, value: u32) {
        put32(image, self.fat + cluster as usize * 4, value);
    }

    /// The clusters of the chain at `first`.
    pub fn chain(&self, image: &[u8], first: u32) -> Vec<u32> {
        let mut out = vec![first];
        let mut cluster = first;
        while let next @ 2..=0xFFFF_FFF6 = self.fat(image, cluster) {
            out.push(next);
            cluster = next;
        }
        out
    }

    /// Offsets of every in-use entry of `kind` in the root directory.
    pub fn root_entries(&self, image: &[u8], kind: u8) -> Vec<usize> {
        let mut out = Vec::new();
        for cluster in self.chain(image, self.root) {
            let base = self.at(cluster);
            for at in (base..base + self.cluster).step_by(32) {
                if image[at] == kind {
                    out.push(at);
                }
            }
        }
        out
    }

    /// Whether the bitmap marks `cluster` used.
    pub fn used(&self, image: &[u8], cluster: u32) -> bool {
        let entry = self.root_entries(image, 0x81)[0];
        let index = (cluster - 2) as usize;
        let chain = self.chain(image, le32(image, entry + 20));
        let at = self.at(chain[index / 8 / self.cluster]) + index / 8 % self.cluster;
        image[at] & (1 << (index % 8)) != 0
    }

    /// Sets or clears the bitmap bit of `cluster`.
    pub fn set_bit(&self, image: &mut [u8], cluster: u32, used: bool) {
        let entry = self.root_entries(image, 0x81)[0];
        let first = le32(image, entry + 20);
        let index = (cluster - 2) as usize;
        let chain = self.chain(image, first);
        let at = self.at(chain[index / 8 / self.cluster]) + index / 8 % self.cluster;
        if used {
            image[at] |= 1 << (index % 8);
        } else {
            image[at] &= !(1 << (index % 8));
        }
    }

    /// Moves cluster `index` of the chain at `first` to the free cluster
    /// `to`, relinking the chain and the bitmap.
    pub fn relocate(&self, image: &mut [u8], first: u32, index: usize, to: u32) {
        let chain = self.chain(image, first);
        let from = chain[index];
        assert_ne!(index, 0);
        let data = image[self.at(from)..self.at(from) + self.cluster].to_vec();
        image[self.at(to)..self.at(to) + self.cluster].copy_from_slice(&data);
        self.set_fat(image, chain[index - 1], to);
        let next = self.fat(image, from);
        self.set_fat(image, to, next);
        self.set_fat(image, from, 0);
        image[self.at(from)..self.at(from) + self.cluster].fill(0);
        self.set_bit(image, to, true);
        self.set_bit(image, from, false);
    }
}

/// A tool that checks an image without changing it.
#[derive(Debug, Clone, Copy)]
pub enum Tool {
    /// `fsck.exfat` from exfatprogs on the `PATH`.
    Local,
    /// `fsck.exfat` in the `hadris-exfatprogs` Docker image.
    Docker,
    /// macOS `fsck_exfat` on the image attached with `hdiutil`.
    MacOs,
}

fn available(tool: &Tool) -> bool {
    let probe = match tool {
        Tool::Local => Command::new("fsck.exfat").arg("-V").output(),
        Tool::Docker => Command::new("docker")
            .args(["image", "inspect", "hadris-exfatprogs"])
            .output(),
        Tool::MacOs => Command::new("hdiutil").arg("help").output(),
    };
    probe.is_ok_and(|out| out.status.success() || matches!(tool, Tool::Local))
        && (!matches!(tool, Tool::MacOs) || Path::new("/sbin/fsck_exfat").exists())
}

/// The exfatprogs version `tool` runs, or `None` for other tools.
pub fn exfatprogs_version(tool: &Tool) -> Option<(u32, u32, u32)> {
    let output = match tool {
        Tool::Local => Command::new("fsck.exfat").arg("-V").output().ok()?,
        Tool::Docker => Command::new("docker")
            .args(["run", "--rm", "hadris-exfatprogs", "fsck.exfat", "-V"])
            .output()
            .ok()?,
        Tool::MacOs => return None,
    };
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let version = text
        .split("exfatprogs version :")
        .nth(1)?
        .split_whitespace()
        .next()?;
    let mut parts = version.split('.').map(|part| part.parse().ok());
    Some((
        parts.next()??,
        parts.next()??,
        parts.next().flatten().unwrap_or(0),
    ))
}

fn attach(path: &Path, mount: Option<&Path>) -> String {
    let mut command = Command::new("hdiutil");
    command.args(["attach", "-imagekey", "diskimage-class=CRawDiskImage"]);
    match mount {
        Some(mount) => command.arg("-mountpoint").arg(mount),
        None => command.arg("-nomount"),
    };
    let out = command.arg(path).output().expect("run hdiutil attach");
    assert!(
        out.status.success(),
        "hdiutil attach {} failed: {}",
        path.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .filter(|disk| disk.starts_with("/dev/disk"))
        .unwrap_or_else(|| panic!("hdiutil did not report a device for {}", path.display()))
        .to_owned()
}

fn detach(disk: &str) -> Result<(), String> {
    let run = |extra: &[&str]| {
        Command::new("hdiutil")
            .arg("detach")
            .args(extra)
            .arg(disk)
            .output()
            .map_err(|error| format!("could not run hdiutil detach {disk}: {error}"))
    };
    for _ in 0..5 {
        if run(&[])?.status.success() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    let output = run(&["-force"])?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "hdiutil could not detach {disk}, even with -force: {}",
        String::from_utf8_lossy(&output.stderr)
    ))
}

fn run(tool: &Tool, path: &Path) -> Option<(bool, String)> {
    let output = match tool {
        Tool::Local => Command::new("fsck.exfat")
            .arg("-n")
            .arg(path)
            .output()
            .ok()?,
        Tool::Docker => {
            let dir = path.parent()?;
            let name = path.file_name()?.to_str()?;
            Command::new("docker")
                .args(["run", "--rm", "-v"])
                .arg(format!("{}:/w", dir.display()))
                .args(["hadris-exfatprogs", "fsck.exfat", "-n"])
                .arg(format!("/w/{name}"))
                .output()
                .ok()?
        }
        Tool::MacOs => {
            let disk = attach(path, None);
            let raw = disk.replace("/dev/disk", "/dev/rdisk");
            let out = Command::new("/sbin/fsck_exfat")
                .args(["-n"])
                .arg(&raw)
                .output();
            detach(&disk).unwrap_or_else(|error| panic!("{error}"));
            out.expect("run fsck_exfat")
        }
    };
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Some((output.status.success(), text))
}

/// Runs every available native checker on `image` and fails on any
/// complaint. Returns how many ran. `hdiutil` attaches with 512-byte
/// blocks, so macOS `fsck_exfat` checks only volumes with 512-byte sectors. With `HADRIS_REQUIRE_EXTERNAL_TOOLS`
/// set, a run with no checker fails.
pub fn fsck(image: &[u8], label: &str) -> usize {
    let ran = fsck_with(image, label, &[Tool::Local, Tool::Docker, Tool::MacOs]);
    if std::env::var_os("HADRIS_REQUIRE_EXTERNAL_TOOLS").is_some() {
        assert!(ran > 0, "no exFAT checker is available for {label}");
    }
    ran
}

/// Runs the available checkers of `tools` on `image`, as [`fsck`] does.
pub fn fsck_with(image: &[u8], label: &str, tools: &[Tool]) -> usize {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("image.img");
    let mut ran = 0;
    for tool in tools {
        let attaches = !matches!(tool, Tool::MacOs) || image[108] == 9;
        if !attaches || !available(tool) {
            continue;
        }
        std::fs::write(&path, image).unwrap();
        let Some((ok, text)) = run(tool, &path) else {
            continue;
        };
        ran += 1;
        assert!(ok, "{tool:?} rejected {label}:\n{text}");
    }
    ran
}

impl Geometry {
    /// Offsets of every entry of the directory whose chain starts at
    /// `first`, in order.
    pub fn slots(&self, image: &[u8], first: u32) -> Vec<usize> {
        self.chain(image, first)
            .into_iter()
            .flat_map(|cluster| (self.at(cluster)..self.at(cluster) + self.cluster).step_by(32))
            .collect()
    }

    /// The entry offsets of the set named `name` in the directory at
    /// `first`.
    pub fn set(&self, image: &[u8], first: u32, name: &str) -> Vec<usize> {
        let slots = self.slots(image, first);
        let want: Vec<u16> = name.encode_utf16().collect();
        for (index, &at) in slots.iter().enumerate() {
            if image[at] != 0x85 {
                continue;
            }
            let count = 1 + image[at + 1] as usize;
            let set = slots[index..index + count].to_vec();
            let len = image[set[1] + 3] as usize;
            let units: Vec<u16> = (0..len)
                .map(|i| {
                    let entry = set[2 + i / 15] + 2 + (i % 15) * 2;
                    u16::from_le_bytes([image[entry], image[entry + 1]])
                })
                .collect();
            if units == want {
                return set;
            }
        }
        panic!("no entry set named {name}");
    }

    /// Recomputes the `SetChecksum` of the set at `set`.
    pub fn reseal(&self, image: &mut [u8], set: &[usize]) {
        let mut sum = 0u16;
        for (index, &at) in set.iter().enumerate() {
            for i in 0..32 {
                if index == 0 && (i == 2 || i == 3) {
                    continue;
                }
                sum = sum.rotate_right(1).wrapping_add(image[at + i] as u16);
            }
        }
        image[set[0] + 2..set[0] + 4].copy_from_slice(&sum.to_le_bytes());
    }

    /// Makes the chained allocation of the set at `set` contiguous
    /// (`NoFatChain`), clearing its FAT entries. The chain must already be
    /// contiguous.
    pub fn unchain(&self, image: &mut [u8], set: &[usize]) {
        let stream = set[1];
        let first = le32(image, stream + 20);
        let chain = self.chain(image, first);
        assert!(chain.windows(2).all(|pair| pair[1] == pair[0] + 1));
        for cluster in chain {
            self.set_fat(image, cluster, 0);
        }
        image[stream + 1] |= 0x02;
        self.reseal(image, set);
    }
}

/// Formats an image of `size` bytes with exfatprogs `mkfs.exfat`, from the
/// `PATH` or the `hadris-exfatprogs` Docker image.
pub fn mkfs_exfat(size: usize, label: &str) -> Option<Vec<u8>> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mkfs.img");
    std::fs::write(&path, vec![0u8; size]).unwrap();
    let local = Command::new("mkfs.exfat")
        .args(["-L", label])
        .arg(&path)
        .output();
    let ok = match local {
        Ok(out) => out.status.success(),
        Err(_) => {
            if !available(&Tool::Docker) {
                return None;
            }
            Command::new("docker")
                .args(["run", "--rm", "-v"])
                .arg(format!("{}:/w", dir.path().display()))
                .args([
                    "hadris-exfatprogs",
                    "mkfs.exfat",
                    "-L",
                    label,
                    "/w/mkfs.img",
                ])
                .output()
                .ok()?
                .status
                .success()
        }
    };
    assert!(ok, "mkfs.exfat failed");
    Some(std::fs::read(&path).unwrap())
}

/// Formats an image of `size` bytes with macOS `newfs_exfat`.
pub fn newfs_exfat(size: usize, label: &str) -> Option<Vec<u8>> {
    if !available(&Tool::MacOs) || !Path::new("/sbin/newfs_exfat").exists() {
        return None;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("newfs.img");
    std::fs::write(&path, vec![0u8; size]).unwrap();
    let disk = attach(&path, None);
    let out = Command::new("/sbin/newfs_exfat")
        .args(["-v", label])
        .arg(disk.replace("/dev/disk", "/dev/rdisk"))
        .output();
    detach(&disk).unwrap_or_else(|error| panic!("{error}"));
    let out = out.expect("run newfs_exfat");
    assert!(
        out.status.success(),
        "newfs_exfat failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Some(std::fs::read(&path).unwrap())
}

/// Mounts `image` with the macOS kernel driver, runs `f` on the mount
/// point, unmounts it and returns the image as the kernel left it. `None`
/// when `hdiutil` is not available.
pub fn with_macos_mount(image: &[u8], f: impl FnOnce(&Path)) -> Option<Vec<u8>> {
    if !available(&Tool::MacOs) {
        return None;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kernel.img");
    let mount = tempfile::tempdir().unwrap();
    std::fs::write(&path, image).unwrap();
    let disk = attach(&path, Some(mount.path()));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(mount.path())));
    if let Err(error) = detach(&disk) {
        let path = mount.keep();
        eprintln!("{error}. Mount directory left at {}", path.display());
        if result.is_ok() {
            panic!("{error}");
        }
    }
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
    Some(std::fs::read(&path).unwrap())
}

/// Runs exfatprogs `tune.exfat` with `args` on a copy of `image`, from the
/// `PATH` or the `hadris-exfatprogs` Docker image, and returns its output
/// and the image afterwards, or `None` when neither is available.
pub fn tune_exfat(image: &[u8], args: &[&str]) -> Option<(String, Vec<u8>)> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tune.img");
    std::fs::write(&path, image).unwrap();
    let output = match Command::new("tune.exfat").args(args).arg(&path).output() {
        Ok(output) => output,
        Err(_) if available(&Tool::Docker) => Command::new("docker")
            .args(["run", "--rm", "-v"])
            .arg(format!("{}:/w", dir.path().display()))
            .args(["hadris-exfatprogs", "tune.exfat"])
            .args(args)
            .arg("/w/tune.img")
            .output()
            .ok()?,
        Err(_) => return None,
    };
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.status.success(),
        "tune.exfat {args:?} failed:\n{text}"
    );
    Some((text, std::fs::read(&path).unwrap()))
}
