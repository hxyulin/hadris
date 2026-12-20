//! Runs random workloads on a device that records every sector write and
//! flush, then cuts the power at each flush. A cut keeps any subset of the
//! sectors written since the previous flush, each in any version it had.
//!
//! `HADRIS_POWER_LOSS_SEEDS=200 cargo test --release -p hadris-fat --test
//! power_loss` runs more workloads than the default.
#![cfg(not(miri))]

#[path = "common/paths.rs"]
mod paths;

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::sync::{Arc, Mutex};

use hadris_fat::exfat::ExFatOptions;
use hadris_fat::exfat::sync::{self as exfat, ExFatFs};
use hadris_fat::sync::{self as fat, FatFs};
use hadris_fat::{FatKind, FatOptions};
use hadris_fs::sync::FileSystem;
use hadris_fs::{DirCursor, FileType, MountOptions, Name, NodeId, OpenMode, RenameMode, SetAttr};
use hadris_io::{Error, ErrorType};
use hadris_storage::sync::BlockDevice;
use hadris_storage::{BlockIndex, BlockSize, MemDevice};
use paths::sync::FsPaths;

const SECTOR: usize = 512;
/// Fills the device before formatting. Files never contain it.
const STALE: u8 = 0xDD;
const OPS: usize = 60;
const MAX_FILES: usize = 16;

type Sector = [u8; SECTOR];

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn data(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| 1 + self.below(220) as u8).collect()
    }

    fn len(&mut self) -> usize {
        let limit = [1, 600, 3000, 9000][self.below(4)];
        self.below(limit)
    }
}

enum Event {
    Write(usize, Box<Sector>),
    Flush,
}

struct Disk {
    now: Vec<u8>,
    log: Vec<Event>,
}

#[derive(Clone)]
struct Recorder(Arc<Mutex<Disk>>);

impl Recorder {
    fn take_log(&self) -> Vec<Event> {
        std::mem::take(&mut self.0.lock().unwrap().log)
    }
}

impl ErrorType for Recorder {
    type Error = Infallible;
}

impl BlockDevice for Recorder {
    fn block_size(&self) -> BlockSize {
        BlockSize::new(SECTOR as u32).unwrap()
    }
    fn block_count(&self) -> u64 {
        (self.0.lock().unwrap().now.len() / SECTOR) as u64
    }
    fn writable(&self) -> bool {
        true
    }
    fn read_blocks(&mut self, first: BlockIndex, buf: &mut [u8]) -> Result<(), Error<Infallible>> {
        let at = first.get() as usize * SECTOR;
        buf.copy_from_slice(&self.0.lock().unwrap().now[at..at + buf.len()]);
        Ok(())
    }
    fn write_blocks(&mut self, first: BlockIndex, buf: &[u8]) -> Result<(), Error<Infallible>> {
        let mut disk = self.0.lock().unwrap();
        let first = first.get() as usize;
        disk.now[first * SECTOR..][..buf.len()].copy_from_slice(buf);
        for (index, sector) in buf.chunks_exact(SECTOR).enumerate() {
            let sector = Box::new(sector.try_into().unwrap());
            disk.log.push(Event::Write(first + index, sector));
        }
        Ok(())
    }
    fn flush(&mut self) -> Result<(), Error<Infallible>> {
        self.0.lock().unwrap().log.push(Event::Flush);
        Ok(())
    }
}

#[derive(Clone)]
struct File {
    id: u32,
    /// The directory's id, 0 for the root.
    dir: u32,
    data: Arc<Vec<u8>>,
}

/// Every file by path.
type Tree = BTreeMap<String, File>;

#[derive(PartialEq)]
enum Durable {
    No,
    File(u32),
    All,
}

struct Op {
    what: String,
    log: Vec<Event>,
    after: Tree,
    durable: Durable,
}

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

struct Workload<'a, F> {
    fs: &'a mut F,
    rng: Rng,
    tree: Tree,
    dirs: Vec<(String, u32)>,
    serial: u32,
}

impl<F: FileSystem<DeviceError = Infallible>> Workload<'_, F> {
    fn new_path(&mut self) -> String {
        self.serial += 1;
        let n = self.serial;
        let name = match self.rng.below(3) {
            0 => format!("F{n}.BIN"),
            1 => format!("long file name {n}.data"),
            _ => format!("a name that needs several directory slots to store {n}.data"),
        };
        match self.rng.below(self.dirs.len() + 2) {
            at if at < self.dirs.len() => format!("{}/{name}", self.dirs[at].0),
            _ => name,
        }
    }

    fn dir_id(&self, path: &str) -> u32 {
        let dir = split(path).0;
        let found = self.dirs.iter().find(|(name, _)| name == dir);
        found.map_or(0, |(_, id)| *id)
    }

    fn any_path(&mut self) -> String {
        let at = self.rng.below(self.tree.len());
        self.tree.keys().nth(at).unwrap().clone()
    }

    fn write(&mut self, path: &str, at: usize, data: &[u8]) {
        let node = self.fs.resolve_path(path).unwrap();
        self.fs.open(node, OpenMode::Write).unwrap();
        let mut done = 0;
        while done < data.len() {
            done += self
                .fs
                .write(node, (at + done) as u64, &data[done..])
                .unwrap();
        }
        self.fs.close(node).unwrap();
        self.fs.forget(node, 1);
        let file = Arc::make_mut(&mut self.tree.get_mut(path).unwrap().data);
        file.resize(file.len().max(at + data.len()), 0);
        file[at..at + data.len()].copy_from_slice(data);
    }

    fn mkdir(&mut self) -> String {
        self.serial += 1;
        let dir = format!("directory {}", self.serial);
        let root = self.fs.root();
        let node = self
            .fs
            .mkdir(root, Name::new(&dir), &SetAttr::new())
            .unwrap();
        self.fs.forget(node, 1);
        self.dirs.push((dir.clone(), self.serial));
        format!("mkdir {dir}")
    }

    fn rename(&mut self, from: &str, to: &str) {
        let ((from_dir, from_name), (to_dir, to_name)) = (split(from), split(to));
        let source = self.fs.resolve_path(from_dir).unwrap();
        let target = self.fs.resolve_path(to_dir).unwrap();
        self.fs
            .rename(
                source,
                Name::new(from_name),
                target,
                Name::new(to_name),
                RenameMode::Replace,
            )
            .unwrap();
        self.fs.forget(source, 1);
        self.fs.forget(target, 1);
    }

    fn step(&mut self) -> (String, Durable) {
        if self.dirs.len() < 2 {
            return (self.mkdir(), Durable::No);
        }
        let what = match self.rng.below(100) {
            roll if self.tree.len() < 4 || (roll < 25 && self.tree.len() < MAX_FILES) => {
                let path = self.new_path();
                let (dir, name) = split(&path);
                let dir = self.fs.resolve_path(dir).unwrap();
                let node = self
                    .fs
                    .create(dir, Name::new(name), &SetAttr::new())
                    .unwrap();
                self.fs.forget(node, 1);
                self.fs.forget(dir, 1);
                let file = File {
                    id: self.serial,
                    dir: self.dir_id(&path),
                    data: Arc::default(),
                };
                self.tree.insert(path.clone(), file);
                let len = self.rng.len();
                let data = self.rng.data(len);
                self.write(&path, 0, &data);
                format!("create {path}")
            }
            0..40 => {
                let path = self.any_path();
                let len = 1 + self.rng.len();
                let data = self.rng.data(len);
                self.write(&path, self.tree[&path].data.len(), &data);
                format!("append {path}")
            }
            40..46 => {
                let path = self.any_path();
                let at = self.rng.below(self.tree[&path].data.len() + 1);
                let len = 1 + self.rng.len();
                let data = self.rng.data(len);
                self.write(&path, at, &data);
                format!("overwrite {path}")
            }
            46..52 => {
                let path = self.any_path();
                let len = self.rng.below(self.tree[&path].data.len() + 1000);
                let node = self.fs.resolve_path(&path).unwrap();
                self.fs.truncate(node, len as u64).unwrap();
                self.fs.forget(node, 1);
                Arc::make_mut(&mut self.tree.get_mut(&path).unwrap().data).resize(len, 0);
                format!("truncate {path}")
            }
            52..58 => {
                let path = self.any_path();
                let (dir, name) = split(&path);
                let dir = self.fs.resolve_path(dir).unwrap();
                self.fs.unlink(dir, Name::new(name)).unwrap();
                self.fs.forget(dir, 1);
                self.tree.remove(&path);
                format!("unlink {path}")
            }
            roll @ 58..80 => {
                let from = self.any_path();
                let to = if roll < 72 {
                    self.new_path()
                } else {
                    self.any_path()
                };
                self.rename(&from, &to);
                let mut file = self.tree.remove(&from).unwrap();
                file.dir = self.dir_id(&to);
                self.tree.insert(to.clone(), file);
                format!("rename {from} -> {to}")
            }
            80..84 => {
                self.serial += 1;
                let at = self.rng.below(self.dirs.len());
                let to = format!("renamed directory {}", self.serial);
                let from = std::mem::replace(&mut self.dirs[at].0, to.clone());
                self.rename(&from, &to);
                let moved = |path: String| match split(&path) {
                    (dir, name) if dir == from => format!("{to}/{name}"),
                    _ => path,
                };
                self.tree = std::mem::take(&mut self.tree)
                    .into_iter()
                    .map(|(path, file)| (moved(path), file))
                    .collect();
                format!("rename {from} -> {to}")
            }
            84..92 => {
                let path = self.any_path();
                let node = self.fs.resolve_path(&path).unwrap();
                self.fs.fsync(node).unwrap();
                self.fs.forget(node, 1);
                return (format!("fsync {path}"), Durable::File(self.tree[&path].id));
            }
            _ => {
                self.fs.sync().unwrap();
                return ("sync".into(), Durable::All);
            }
        };
        (what, Durable::No)
    }
}

fn record<F>(fs: &mut F, disk: &Recorder, seed: u64) -> Vec<Op>
where
    F: FileSystem<DeviceError = Infallible>,
{
    let mut work = Workload {
        fs,
        rng: Rng(seed),
        tree: Tree::new(),
        dirs: Vec::new(),
        serial: 0,
    };
    (0..OPS)
        .map(|_| {
            let (what, durable) = work.step();
            Op {
                what,
                log: disk.take_log(),
                after: work.tree.clone(),
                durable,
            }
        })
        .collect()
}

/// What a mount shows.
#[derive(Default)]
struct Seen {
    /// Every file, or why it cannot be read.
    files: BTreeMap<String, Result<Vec<u8>, String>>,
    dirs: BTreeSet<String>,
}

fn list<F: FileSystem>(fs: &mut F, dir: NodeId, prefix: &str, seen: &mut Seen) {
    let mut cursor = DirCursor::START;
    loop {
        let entry = match fs.readdir(dir, cursor) {
            Ok(Some(entry)) => entry,
            Ok(None) => return,
            Err(err) => {
                seen.files
                    .insert(format!("{prefix}/"), Err(format!("{:?}", err.kind())));
                return;
            }
        };
        cursor = entry.next_cursor();
        let path = format!("{prefix}{}", entry.name().to_str().unwrap());
        if entry.file_type() == FileType::Dir {
            match fs.lookup(dir, entry.name()) {
                Ok(node) => {
                    seen.dirs.insert(path.clone());
                    list(fs, node, &format!("{path}/"), seen);
                    fs.forget(node, 1);
                }
                Err(err) => {
                    seen.files.insert(path, Err(format!("{:?}", err.kind())));
                }
            }
        } else {
            let data = fs
                .read_to_vec(&path)
                .map_err(|err| format!("{:?}", err.kind()));
            seen.files.insert(path, data);
        }
    }
}

/// The states a file can be in after a cut: its version at its last sync and
/// every version since.
struct History<'a> {
    trees: Vec<&'a Tree>,
    /// The index in `trees` each file was last synced at.
    synced: BTreeMap<u32, usize>,
}

impl History<'_> {
    /// Whether directory `dir` is hidden and gained an entry after `since`,
    /// which can grow it and so rewrite its own entry set.
    fn torn_directory(&self, since: usize, dir: u32, seen: &Seen) -> bool {
        let trees = &self.trees[since..];
        let files = |tree: &'_ Tree| -> BTreeSet<(String, String, u32)> {
            tree.iter()
                .filter(|(_, file)| file.dir == dir)
                .map(|(path, file)| {
                    let (dir, name) = split(path);
                    (dir.to_owned(), name.to_owned(), file.id)
                })
                .collect()
        };
        let entries = |tree| -> BTreeSet<(String, u32)> {
            let files = files(tree).into_iter();
            files.map(|(_, name, id)| (name, id)).collect()
        };
        let before = entries(trees[0]);
        dir != 0
            && trees.iter().any(|tree| !entries(tree).is_subset(&before))
            && !trees
                .iter()
                .flat_map(|tree| files(tree))
                .any(|(dir, ..)| seen.dirs.contains(&dir))
    }

    fn check(&self, seen: &Seen, torn_sets: bool) -> Result<(), String> {
        for (path, data) in &seen.files {
            match data {
                Ok(data) if data.contains(&STALE) => {
                    return Err(format!("{path} shows old disk contents"));
                }
                Ok(_) => {}
                Err(err) => return Err(format!("{path} cannot be read: {err}")),
            }
        }
        for (&id, &since) in &self.synced {
            let versions: Option<Vec<(&String, &File)>> = self.trees[since..]
                .iter()
                .map(|tree| tree.iter().find(|(_, file)| file.id == id))
                .collect();
            let Some(versions) = versions else {
                continue;
            };
            let names: BTreeSet<&String> = versions.iter().map(|(path, _)| *path).collect();
            let (_, first) = versions[0];
            let changed = versions.iter().any(|(_, file)| file.data != first.data);
            let torn = |(_, file): &(_, &File)| self.torn_directory(since, file.dir, seen);
            // A name another file also had may show that file instead.
            let hidden = names.iter().all(|name| {
                !seen.files.contains_key(*name)
                    || self.trees[since..]
                        .iter()
                        .any(|tree| tree.get(*name).is_some_and(|file| file.id != id))
            });
            if torn_sets && hidden && (changed || versions.iter().any(torn)) {
                continue;
            }
            let shortest = versions.iter().map(|(_, file)| file.data.len()).min();
            let shortest = shortest.unwrap();
            let intact = |data: &Vec<u8>| {
                if !changed {
                    return *data == *first.data;
                }
                data.len() >= shortest
                    && (0..shortest)
                        .all(|at| versions.iter().any(|(_, file)| file.data[at] == data[at]))
            };
            let found = names
                .iter()
                .any(|name| matches!(seen.files.get(*name), Some(Ok(data)) if intact(data)));
            if !found {
                return Err(format!("synced file lost, not intact under {names:?}"));
            }
        }
        Ok(())
    }
}

/// Picks the version of each pending sector that reaches the disk.
fn cut<'a>(
    rng: &mut Rng,
    round: usize,
    pending: &'a BTreeMap<usize, Vec<Sector>>,
) -> Vec<(usize, &'a Sector)> {
    let one = rng.below(pending.len());
    pending
        .iter()
        .enumerate()
        .filter_map(|(index, (&sector, versions))| {
            let newest = versions.len() - 1;
            let version = match round {
                0 => Some(newest),
                1 | 2 => (index == one).then_some(newest),
                3 | 4 => (index != one).then_some(newest),
                _ => rng.below(versions.len() + 1).checked_sub(1),
            };
            version.map(|version| (sector, &versions[version]))
        })
        .collect()
}

fn replay(
    mut disk: Vec<u8>,
    ops: &[Op],
    rng: &mut Rng,
    torn_sets: bool,
    read: impl Fn(&[u8]) -> Result<Seen, String>,
) {
    let mut history = History {
        trees: Vec::new(),
        synced: BTreeMap::new(),
    };
    let mut pending: BTreeMap<usize, Vec<Sector>> = BTreeMap::new();
    for (index, op) in ops.iter().enumerate() {
        history.trees.push(&op.after);
        let last = (index + 1 == ops.len()).then_some(&Event::Flush);
        for event in op.log.iter().chain(last) {
            if let Event::Write(sector, data) = event {
                pending.entry(*sector).or_default().push(**data);
                continue;
            }
            if pending.is_empty() {
                continue;
            }
            for round in 0..8 {
                let kept = cut(rng, round, &pending);
                let mut undo = Vec::new();
                for (sector, data) in &kept {
                    let at = sector * SECTOR;
                    undo.push((at, disk[at..at + SECTOR].to_vec()));
                    disk[at..at + SECTOR].copy_from_slice(*data);
                }
                let checked = read(&disk).and_then(|seen| history.check(&seen, torn_sets));
                if let Err(err) = checked {
                    let kept: Vec<usize> = kept.iter().map(|(sector, _)| *sector).collect();
                    panic!(
                        "{err}\nduring operation {index}: {}\nsectors kept: {kept:?} of {:?}",
                        op.what,
                        pending.keys()
                    );
                }
                for (at, data) in undo {
                    disk[at..at + SECTOR].copy_from_slice(&data);
                }
            }
            for (sector, versions) in std::mem::take(&mut pending) {
                disk[sector * SECTOR..][..SECTOR].copy_from_slice(versions.last().unwrap());
            }
        }
        match op.durable {
            Durable::No => {}
            Durable::File(id) => {
                history.synced.insert(id, index);
            }
            Durable::All => {
                history.synced = op.after.values().map(|file| (file.id, index)).collect();
            }
        }
    }
}

fn run(kind: Option<FatKind>, size: usize, cluster: u32) {
    let seeds = std::env::var("HADRIS_POWER_LOSS_SEEDS").map_or(6, |seeds| seeds.parse().unwrap());
    assert!(seeds > 0, "HADRIS_POWER_LOSS_SEEDS must be at least 1");
    for seed in 0..seeds {
        println!("seed {seed}");
        let disk = Recorder(Arc::new(Mutex::new(Disk {
            now: vec![STALE; size],
            log: Vec::new(),
        })));
        let mut dev = disk.clone();
        match kind {
            Some(kind) => {
                let options = FatOptions::new().with_kind(kind).with_cluster_size(cluster);
                fat::format(&mut dev, &options).unwrap();
            }
            None => {
                let options = ExFatOptions::new().with_cluster_size(cluster);
                exfat::format(&mut dev, &options).unwrap();
            }
        }
        disk.take_log();
        let blank = disk.0.lock().unwrap().now.clone();
        let ops = match kind {
            Some(_) => record(
                &mut FatFs::mount(dev, MountOptions::new()).unwrap(),
                &disk,
                seed,
            ),
            None => record(
                &mut ExFatFs::mount(dev, MountOptions::new()).unwrap(),
                &disk,
                seed,
            ),
        };
        let read = |image: &[u8]| {
            let dev = MemDevice::new(image, BlockSize::new(SECTOR as u32).unwrap());
            let options = MountOptions::new().read_only();
            let mut seen = Seen::default();
            if kind.is_some() {
                let mut fs = FatFs::mount(dev, options).map_err(|err| err.to_string())?;
                let root = fs.root();
                list(&mut fs, root, "", &mut seen);
            } else {
                let mut fs = ExFatFs::mount(dev, options).map_err(|err| err.to_string())?;
                let root = fs.root();
                list(&mut fs, root, "", &mut seen);
            }
            Ok(seen)
        };
        // An exFAT entry set can span two sectors, so a cut while it is
        // rewritten can leave a checksum mismatch that hides the file or
        // directory.
        replay(blank, &ops, &mut Rng(!seed), kind.is_none(), read);
    }
}

#[test]
fn fat12_keeps_synced_files() {
    run(Some(FatKind::Fat12), 1 << 20, 512);
}

#[test]
fn fat16_keeps_synced_files() {
    run(Some(FatKind::Fat16), 3 << 20, 512);
}

#[test]
fn fat32_keeps_synced_files() {
    run(Some(FatKind::Fat32), 35 << 20, 512);
}

#[test]
fn exfat_keeps_synced_files() {
    run(None, 2 << 20, 512);
}

#[test]
fn exfat_keeps_synced_files_with_large_clusters() {
    run(None, 8 << 20, 4096);
}
