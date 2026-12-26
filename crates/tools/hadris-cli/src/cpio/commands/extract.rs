use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context, Result, bail};
use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt, OpenOptionsFollowExt};
use cap_std::ambient_authority;
use cap_std::fs::{Dir, DirBuilder, OpenOptions};
use hadris_fs::FileType;
use tempfile::{NamedTempFile, TempPath};

use hadris_cpio::sync::Entry;

use super::{GroupKey, Input, entry_chunks, for_each_entry, link_key, open_reader};

const MAX_SYMLINK_TARGET: usize = 64 * 1024;

fn destination(name: &str) -> Result<Option<PathBuf>> {
    let mut dest = PathBuf::new();
    for component in Path::new(name).components() {
        match component {
            Component::Normal(part) => {
                #[cfg(windows)]
                if part.as_encoded_bytes().contains(&b':') {
                    bail!("refusing to extract a drive prefix or alternate data stream: {name}");
                }
                dest.push(part);
            }
            Component::RootDir | Component::CurDir => {}
            _ => bail!("refusing to extract outside the output directory: {name}"),
        }
    }
    Ok((!dest.as_os_str().is_empty()).then_some(dest))
}

fn open_directory(
    parent: &Dir,
    name: &OsStr,
    path: &Path,
    made: Option<&mut HashSet<PathBuf>>,
) -> Result<Dir> {
    let opened = parent.open_dir_nofollow(name);
    if let (Err(err), Some(made)) = (&opened, made)
        && err.kind() == io::ErrorKind::NotFound
    {
        match parent.create_dir(name) {
            Ok(()) => {
                made.insert(path.to_path_buf());
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("Failed to create directory: {}", path.display()));
            }
        }
        return parent
            .open_dir_nofollow(name)
            .with_context(|| format!("Failed to open directory: {}", path.display()));
    }
    opened.with_context(|| format!("Failed to open directory: {}", path.display()))
}

fn walk_dirs(output: &Dir, path: &Path, mut made: Option<&mut HashSet<PathBuf>>) -> Result<Dir> {
    let mut dir = output
        .try_clone()
        .context("Failed to reopen output directory")?;
    let mut relative = PathBuf::new();
    for name in path {
        relative.push(name);
        dir = open_directory(&dir, name, &relative, made.as_deref_mut())?;
    }
    Ok(dir)
}

struct Destination<'a> {
    parent: Dir,
    name: &'a OsStr,
    path: &'a Path,
}

impl<'a> Destination<'a> {
    fn open(output: &Dir, path: &'a Path, made: Option<&mut HashSet<PathBuf>>) -> Result<Self> {
        let parent = walk_dirs(
            output,
            path.parent().context("Entry has no parent directory")?,
            made,
        )?;
        let name = path.file_name().context("Entry has no name")?;
        Ok(Self { parent, name, path })
    }

    fn replace(&self, created: &HashSet<PathBuf>) -> Result<()> {
        match self.parent.symlink_metadata(self.name) {
            Ok(meta) if !meta.is_dir() || meta.is_symlink() => {
                if !created.contains(self.path) {
                    bail!(
                        "refusing to replace an existing file: {}",
                        self.path.display()
                    );
                }
                self.parent
                    .remove_file_or_symlink(self.name)
                    .with_context(|| format!("Failed to replace {}", self.path.display()))?;
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("Failed to inspect {}", self.path.display()));
            }
        }
        Ok(())
    }

    fn create_file(&self) -> Result<File> {
        self.parent
            .open_with(self.name, OpenOptions::new().write(true).create_new(true))
            .map(cap_std::fs::File::into_std)
            .with_context(|| format!("Failed to write file: {}", self.path.display()))
    }

    fn create_symlink(&self, target: &Path) -> io::Result<()> {
        #[cfg(not(windows))]
        {
            self.parent.symlink_contents(target, self.name)
        }
        #[cfg(windows)]
        {
            if target.has_root() || matches!(target.components().next(), Some(Component::Prefix(_)))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "absolute or drive-prefixed symlink targets are unsupported on Windows",
                ));
            }
            self.parent.symlink_file(target, self.name)
        }
    }

    fn check_created_file(&self, created: &HashSet<PathBuf>) -> Result<()> {
        if !created.contains(self.path)
            || !self
                .parent
                .symlink_metadata(self.name)
                .is_ok_and(|meta| meta.is_file())
        {
            bail!(
                "refusing to hard link a file this extraction did not create: {}",
                self.path.display()
            );
        }
        Ok(())
    }
}

#[cfg(unix)]
fn set_mode(file: &File, mode: u32) {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(Permissions::from_mode(mode)).ok();
}

#[cfg(not(unix))]
fn set_mode(_file: &File, _mode: u32) {}

/// Makes `name` another name of `data`, replacing the file at `name`.
fn relink(
    data: &Destination<'_>,
    name: &Destination<'_>,
    created: &HashSet<PathBuf>,
) -> Result<()> {
    data.check_created_file(created)?;
    name.check_created_file(created)?;
    name.parent
        .remove_file(name.name)
        .with_context(|| format!("Failed to link {}", name.path.display()))?;
    data.parent
        .hard_link(data.name, &name.parent, name.name)
        .with_context(|| format!("Failed to link {}", name.path.display()))
}

struct RetainedDir {
    output: Rc<Dir>,
    path: PathBuf,
    identity: (u64, u64),
}

impl RetainedDir {
    fn new(output: &Rc<Dir>, dest: &Destination<'_>) -> Result<(Self, Dir)> {
        let name = format!(".hadris-{}", uuid::Uuid::new_v4());
        let path = dest
            .path
            .parent()
            .context("Entry has no parent directory")?
            .join(&name);
        let builder = DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use cap_std::fs::DirBuilderExt;
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        dest.parent.create_dir_with(&name, &builder)?;
        let (dir, metadata) = dest
            .parent
            .open_dir_nofollow(&name)
            .and_then(|dir| {
                let metadata = dir.dir_metadata()?;
                Ok((dir, metadata))
            })
            .inspect_err(|_| {
                let _ = dest.parent.remove_dir(&name);
            })?;
        Ok((
            Self {
                output: Rc::clone(output),
                path,
                identity: (metadata.dev(), metadata.ino()),
            },
            dir,
        ))
    }

    fn open(&self) -> Result<Dir> {
        let dir = walk_dirs(&self.output, &self.path, None)?;
        let metadata = dir.dir_metadata()?;
        if (metadata.dev(), metadata.ino()) != self.identity {
            bail!(
                "hard link retention directory changed: {}",
                self.path.display()
            );
        }
        Ok(dir)
    }
}

impl Drop for RetainedDir {
    fn drop(&mut self) {
        if let Ok(dir) = self.open() {
            let _ = dir.remove_file_or_symlink("data");
            let _ = dir.remove_open_dir();
        }
    }
}

#[derive(Default)]
enum GroupData {
    #[default]
    Pending,
    Linked,
    Moved(RetainedDir),
    Spooled(TempPath),
}

#[derive(Default)]
struct Group {
    names: Vec<PathBuf>,
    data: GroupData,
}

impl Group {
    fn release(
        &mut self,
        output: &Rc<Dir>,
        dest: &Destination<'_>,
        created: &HashSet<PathBuf>,
    ) -> Result<()> {
        if self.names.len() == 1 && matches!(self.data, GroupData::Linked) {
            dest.check_created_file(created)?;
            let (retained, dir) =
                RetainedDir::new(output, dest).context("Failed to retain hard link data")?;
            dest.parent
                .rename(dest.name, &dir, "data")
                .with_context(|| {
                    format!("Failed to retain hard link data: {}", dest.path.display())
                })?;
            self.data = GroupData::Moved(retained);
        }
        self.names.retain(|name| name != dest.path);
        Ok(())
    }

    fn restore(
        &mut self,
        output: &Dir,
        dest: &Destination<'_>,
        mode: u32,
        created: &HashSet<PathBuf>,
    ) -> Result<bool> {
        match &self.data {
            GroupData::Pending => return Ok(false),
            GroupData::Linked => {
                let source = self.names.first().context("Hard link group has no name")?;
                let source = Destination::open(output, source, None)?;
                source.check_created_file(created)?;
                source
                    .parent
                    .hard_link(source.name, &dest.parent, dest.name)
                    .with_context(|| format!("Failed to link {}", dest.path.display()))?;
                return Ok(true);
            }
            GroupData::Moved(dir) => {
                let dir = dir
                    .open()
                    .context("Failed to reopen retained hard link data")?;
                if !dir.symlink_metadata("data")?.is_file() {
                    bail!("refusing to restore a non-file: {}", dest.path.display());
                }
                match dir.hard_link("data", &dest.parent, dest.name) {
                    Ok(()) => {
                        #[cfg(unix)]
                        {
                            use cap_std::fs::{Permissions, PermissionsExt};
                            let permissions = Permissions::from_mode(mode);
                            if dir
                                .set_symlink_permissions("data", permissions.clone())
                                .is_err()
                            {
                                // Linux needs anchored chmod in the private staging directory.
                                let _ = dir.set_permissions("data", permissions);
                            }
                        }
                    }
                    Err(err)
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::CrossesDevices
                                | std::io::ErrorKind::Unsupported
                                | std::io::ErrorKind::PermissionDenied
                        ) =>
                    {
                        let data = dir
                            .open_with(
                                "data",
                                OpenOptions::new().read(true).follow(FollowSymlinks::No),
                            )
                            .context("Failed to read retained hard link data")?;
                        copy_retained(data.into_std(), dest, mode)?;
                    }
                    Err(err) => {
                        return Err(err)
                            .with_context(|| format!("Failed to link {}", dest.path.display()));
                    }
                }
            }
            GroupData::Spooled(path) => {
                let data = File::open(path).context("Failed to read retained hard link data")?;
                copy_retained(data, dest, mode)?;
            }
        }
        self.data = GroupData::Linked;
        Ok(true)
    }
}

fn copy_retained(mut data: File, dest: &Destination<'_>, mode: u32) -> Result<()> {
    let mut file = dest.create_file()?;
    std::io::copy(&mut data, &mut file)
        .with_context(|| format!("Failed to write file: {}", dest.path.display()))?;
    set_mode(&file, mode);
    Ok(())
}

/// The hard link groups, with the group each name belongs to, so a later
/// entry of that name takes it out of its group, as
/// `hadris_cpio::sync::read_tree` does.
#[derive(Default)]
struct Links {
    groups: HashMap<GroupKey, Group>,
    owners: HashMap<PathBuf, GroupKey>,
}

impl Links {
    fn release(
        &mut self,
        output: &Rc<Dir>,
        dest: &Destination<'_>,
        created: &HashSet<PathBuf>,
    ) -> Result<()> {
        if let Some(key) = self.owners.get(dest.path)
            && let Some(group) = self.groups.get_mut(key)
        {
            group.release(output, dest, created)?;
        }
        self.owners.remove(dest.path);
        Ok(())
    }
}

/// Where an entry named `name` lands when extracting `select`, the
/// components of the requested path: `None` outside it, and otherwise the
/// name below the last selected component, as `--path` works in the other
/// formats.
fn relocate(select: &[&str], name: &str) -> Option<String> {
    let Some(last) = select.last() else {
        return Some(name.to_owned());
    };
    let parts: Vec<&str> = name
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if !parts.starts_with(select) {
        return None;
    }
    let mut out = (*last).to_owned();
    for part in &parts[select.len()..] {
        out.push('/');
        out.push_str(part);
    }
    Some(out)
}

/// The state of one extraction.
struct Extractor {
    output: Rc<Dir>,
    /// The permission bits kept from the archive.
    mask: u32,
    /// Files and symlinks this run created.
    created: HashSet<PathBuf>,
    /// Directories this run created.
    made: HashSet<PathBuf>,
    /// Modes of directory entries, applied once the archive ends.
    dir_modes: HashMap<PathBuf, u32>,
    links: Links,
    buf: Vec<u8>,
}

impl Extractor {
    /// Writes the data of `entry` to a new file at `dest`.
    fn write_file(&mut self, entry: &mut Entry<'_, Input>, dest: &Destination<'_>) -> Result<()> {
        let mut file = dest.create_file()?;
        self.created.insert(dest.path.to_path_buf());
        entry_chunks(entry, &mut self.buf, "Failed to read file data", |chunk| {
            file.write_all(chunk)
                .with_context(|| format!("Failed to write file: {}", dest.path.display()))
        })?;
        set_mode(&file, entry.mode() & self.mask);
        Ok(())
    }

    /// Writes the data of `entry` to `dest`, which is clear, and makes
    /// every name of the group `key` a link to it.
    fn fill_group(
        &mut self,
        entry: &mut Entry<'_, Input>,
        key: GroupKey,
        dest: &Destination<'_>,
    ) -> Result<()> {
        self.write_file(entry, dest)?;
        let group = self.links.groups.entry(key).or_default();
        for name in &group.names {
            if name != dest.path {
                let name = Destination::open(&self.output, name, None)?;
                relink(dest, &name, &self.created)?;
            }
        }
        group.data = GroupData::Linked;
        Ok(())
    }

    /// Hard link data whose own name is outside the selection still fills
    /// the selected names of its group.
    fn unselected(&mut self, entry: &mut Entry<'_, Input>) -> Result<()> {
        if entry.file_type() != FileType::File || entry.nlink() < 2 || entry.is_empty() {
            return Ok(());
        }
        let key = link_key(entry);
        let Some(first) = self
            .links
            .groups
            .get(&key)
            .and_then(|group| group.names.first().cloned())
        else {
            let mut data = NamedTempFile::new().context("Failed to retain hard link data")?;
            entry_chunks(entry, &mut self.buf, "Failed to read file data", |chunk| {
                Ok(data.write_all(chunk)?)
            })?;
            self.links.groups.entry(key).or_default().data =
                GroupData::Spooled(data.into_temp_path());
            return Ok(());
        };
        let first = Destination::open(&self.output, &first, None)?;
        first.check_created_file(&self.created)?;
        first
            .parent
            .remove_file(first.name)
            .with_context(|| format!("Failed to replace {}", first.path.display()))?;
        self.fill_group(entry, key, &first)
    }

    fn file(&mut self, entry: &mut Entry<'_, Input>, dest: &Destination<'_>) -> Result<()> {
        if entry.nlink() < 2 {
            return self.write_file(entry, dest);
        }
        let key = link_key(entry);
        if !entry.is_empty() {
            self.fill_group(entry, key, dest)?;
        } else {
            let group = self.links.groups.entry(key).or_default();
            if group.restore(&self.output, dest, entry.mode() & self.mask, &self.created)? {
                self.created.insert(dest.path.to_path_buf());
            } else {
                self.write_file(entry, dest)?;
            }
        }
        self.links
            .groups
            .entry(key)
            .or_default()
            .names
            .push(dest.path.to_path_buf());
        self.links.owners.insert(dest.path.to_path_buf(), key);
        Ok(())
    }

    fn symlink(&mut self, entry: &mut Entry<'_, Input>, dest: &Destination<'_>) -> Result<()> {
        if entry.len() > MAX_SYMLINK_TARGET as u64 {
            bail!(
                "symlink target for {} ({} bytes) exceeds maximum length of {} bytes",
                dest.path.display(),
                entry.len(),
                MAX_SYMLINK_TARGET
            );
        }
        let mut target = Vec::new();
        target
            .try_reserve_exact(entry.len() as usize)
            .context("Failed to allocate buffer for symlink target")?;
        entry_chunks(
            entry,
            &mut self.buf,
            "Failed to read symlink target",
            |chunk| {
                if target.len().saturating_add(chunk.len()) > MAX_SYMLINK_TARGET {
                    bail!(
                        "symlink target for {} exceeds maximum length of {} bytes",
                        dest.path.display(),
                        MAX_SYMLINK_TARGET
                    );
                }
                target.extend_from_slice(chunk);
                Ok(())
            },
        )?;
        let target = String::from_utf8(target).context("Symlink target is not valid UTF-8")?;
        dest.create_symlink(Path::new(&target))
            .with_context(|| format!("Failed to create symlink: {}", dest.path.display()))?;
        self.created.insert(dest.path.to_path_buf());
        Ok(())
    }

    /// Applies the directory modes, deepest first so a read-only directory
    /// does not block its children, and only to directories this run
    /// created.
    fn finish(self) {
        drop(self.links);
        let mut dirs: Vec<(PathBuf, u32)> = self
            .dir_modes
            .into_iter()
            .filter(|(dir, _)| self.made.contains(dir))
            .collect();
        dirs.sort_by_key(|(dir, _)| std::cmp::Reverse(dir.components().count()));
        for (dir, mode) in dirs {
            if let Ok(dir) = walk_dirs(&self.output, &dir, None) {
                #[cfg(unix)]
                {
                    use cap_std::fs::{Permissions, PermissionsExt};
                    let _ = dir.set_permissions(".", Permissions::from_mode(mode & self.mask));
                }
                #[cfg(not(unix))]
                let _ = (dir, mode);
            }
        }
    }
}

pub fn extract(
    archive: PathBuf,
    output: PathBuf,
    path: Option<&str>,
    preserve_special_bits: bool,
) -> Result<()> {
    let select: Vec<&str> = path
        .unwrap_or("/")
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if select.contains(&"..") {
        bail!(
            "refusing to extract a path with `..`: {}",
            path.unwrap_or("/")
        );
    }
    let mut reader = open_reader(&archive)?;
    let output_path = if output.as_os_str().is_empty() {
        Path::new(".")
    } else {
        output.as_path()
    };
    Dir::create_ambient_dir_all(output_path, ambient_authority())
        .with_context(|| format!("Failed to create output directory: {}", output.display()))?;

    let mut count: u64 = 0;
    let mut x = Extractor {
        output: Rc::new(
            Dir::open_ambient_dir(output_path, ambient_authority()).with_context(|| {
                format!("Failed to open output directory: {}", output.display())
            })?,
        ),
        mask: if preserve_special_bits { 0o7777 } else { 0o777 },
        created: HashSet::new(),
        made: HashSet::new(),
        dir_modes: HashMap::new(),
        links: Links::default(),
        buf: vec![0u8; 64 * 1024],
    };

    let mut current = 1;
    for_each_entry(&mut reader, |segment, entry| {
        if segment != current {
            current = segment;
            x.links = Links::default();
        }
        let stored = entry
            .path_str()
            .context("Entry name is not UTF-8")?
            .to_string();
        let Some(name) = relocate(&select, &stored) else {
            return x.unselected(entry);
        };
        let Some(path) = destination(&name)? else {
            if entry.file_type() != FileType::Dir {
                bail!("refusing to extract an entry without a name: {name}");
            }
            count += 1;
            return Ok(());
        };
        let file_type = entry.file_type();
        if !matches!(
            file_type,
            FileType::Dir | FileType::File | FileType::Symlink
        ) {
            eprintln!("warning: skipping {name} ({file_type:?})");
            count += 1;
            return Ok(());
        }
        let dest = Destination::open(&x.output, &path, Some(&mut x.made))?;
        x.links.release(&x.output, &dest, &x.created)?;
        dest.replace(&x.created)?;
        match file_type {
            FileType::Dir => {
                open_directory(&dest.parent, dest.name, dest.path, Some(&mut x.made))?;
                x.dir_modes.insert(path, entry.mode());
            }
            FileType::File => x.file(entry, &dest)?,
            _ => x.symlink(entry, &dest)?,
        }
        count += 1;
        Ok(())
    })?;
    x.finish();

    if count == 0 && !select.is_empty() {
        bail!("Not found in archive: {}", path.unwrap_or("/"));
    }
    println!("Extracted {} entries to {}", count, output.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_stay_inside_the_output() {
        let at = |name| destination(name).unwrap().unwrap();
        assert_eq!(at("a/b"), Path::new("a/b"));
        assert_eq!(at("/etc/x"), Path::new("etc/x"));
        assert_eq!(at("./a"), Path::new("a"));
        assert!(destination("../x").is_err());
        assert!(destination("a/../../x").is_err());
        assert_eq!(destination(".").unwrap(), None);
        assert_eq!(destination("./").unwrap(), None);
    }

    #[cfg(windows)]
    #[test]
    fn rejects_windows_drive_prefixes_and_alternate_streams_in_nested_names() {
        assert!(destination("folder/C:entry").is_err());
        assert!(destination("folder/file:stream").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn rejects_absolute_and_drive_prefixed_symlink_targets() {
        let temp = tempfile::tempdir().unwrap();
        let output = Dir::open_ambient_dir(temp.path(), ambient_authority()).unwrap();
        let dest = Destination::open(&output, Path::new("link"), None).unwrap();
        for target in [r"C:\archive\target", "C:target", r"\target"] {
            let err = dest.create_symlink(Path::new(target)).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
        assert!(!temp.path().join("link").exists());
    }

    #[test]
    fn a_selected_path_lands_below_its_last_component() {
        let select = ["usr", "lib"];
        assert_eq!(relocate(&select, "./usr/lib").as_deref(), Some("lib"));
        assert_eq!(
            relocate(&select, "/usr/lib/a.so").as_deref(),
            Some("lib/a.so")
        );
        assert_eq!(relocate(&select, "usr/libexec"), None);
        assert_eq!(relocate(&select, "usr"), None);
        assert_eq!(relocate(&[], "a/b").as_deref(), Some("a/b"));
    }
}

#[cfg(all(test, unix))]
mod retention_tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    #[test]
    fn restoring_a_spooled_link_copies_to_a_new_inode() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("dest");
        let output = Dir::open_ambient_dir(dir.path(), ambient_authority()).unwrap();
        let dest_entry = Destination::open(&output, Path::new("dest"), None).unwrap();
        let mut spool = NamedTempFile::new_in(dir.path()).unwrap();
        spool.write_all(b"payload").unwrap();
        let inode = spool.as_file().metadata().unwrap().ino();
        let mut group = Group {
            names: Vec::new(),
            data: GroupData::Spooled(spool.into_temp_path()),
        };
        assert!(
            group
                .restore(&output, &dest_entry, 0o644, &HashSet::new())
                .unwrap()
        );
        assert_ne!(fs::metadata(&dest).unwrap().ino(), inode);
        assert_eq!(fs::read(&dest).unwrap(), b"payload");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn restoring_a_moved_link_preserves_its_inode() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        let revived = dir.path().join("revived");
        let output = Rc::new(Dir::open_ambient_dir(dir.path(), ambient_authority()).unwrap());
        let first_entry = Destination::open(&output, Path::new("first"), None).unwrap();
        let revived_entry = Destination::open(&output, Path::new("revived"), None).unwrap();
        fs::write(&first, b"original").unwrap();
        fs::set_permissions(&first, fs::Permissions::from_mode(0o000)).unwrap();
        let inode = fs::metadata(&first).unwrap().ino();
        let mut group = Group {
            names: vec![first_entry.path.to_path_buf()],
            data: GroupData::Linked,
        };
        let created = HashSet::from([first_entry.path.to_path_buf()]);
        group.release(&output, &first_entry, &created).unwrap();
        fs::write(&first, b"replacement").unwrap();
        assert!(
            group
                .restore(&output, &revived_entry, 0o600, &created)
                .unwrap()
        );
        assert_eq!(fs::metadata(&revived).unwrap().ino(), inode);
        assert_eq!(fs::metadata(&revived).unwrap().mode() & 0o777, 0o600);
        assert_eq!(fs::read(&revived).unwrap(), b"original");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn displaced_link_cleanup_checks_the_retention_directory_identity() {
        let work = tempfile::tempdir().unwrap();
        let output = Rc::new(Dir::open_ambient_dir(work.path(), ambient_authority()).unwrap());
        let dest = Destination::open(&output, Path::new("entry"), None).unwrap();
        let (retained, staging) = RetainedDir::new(&output, &dest).unwrap();
        staging.write("data", b"retained").unwrap();
        drop(staging);

        output.rename(&retained.path, &output, "moved").unwrap();
        let replacement = retained.path.clone();
        output.create_dir(&replacement).unwrap();
        output.write(replacement.join("data"), b"kept").unwrap();

        assert!(retained.open().is_err());
        drop(retained);
        assert_eq!(output.read(replacement.join("data")).unwrap(), b"kept");
        assert_eq!(output.read("moved/data").unwrap(), b"retained");
    }
}
