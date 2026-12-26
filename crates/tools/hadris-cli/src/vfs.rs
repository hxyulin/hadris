//! Commands and helpers over any [`FileSystem`] driver.

use std::borrow::Cow;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use hadris_fs::host;
use hadris_fs::sync::{FileSystem, Volume, read_tree};
use hadris_fs::{Attributes, DirCursor, DirEntry, Metadata, Name, NodeId, OpenMode, Resolve};

use crate::common::{Ancestors, print_warnings, type_char};

#[derive(Clone, Copy)]
pub enum TreeStyle {
    Fat,
    Iso,
    Udf,
}

pub fn print_tree(
    fs: &mut impl FileSystem,
    path: &str,
    max_depth: Option<usize>,
    style: TreeStyle,
) -> Result<()> {
    let top = match style {
        TreeStyle::Fat => resolve(fs, path)?,
        TreeStyle::Iso | TreeStyle::Udf => fs
            .resolve(path.as_bytes(), Resolve::Lexical)
            .with_context(|| format!("Directory not found: {path}"))?,
    };
    if max_depth == Some(0) {
        let meta = with_node(fs, top, |fs, node| fs.stat(node))?;
        if !meta.file_type().is_dir() {
            bail!("Not a directory: {path}");
        }
        writeln!(std::io::stdout().lock(), "{path}")?;
        return Ok(());
    }
    let listed = with_node(fs, top, |fs, node| match style {
        TreeStyle::Fat => read_entries(fs, node, NamePolicy::StrictUtf8),
        TreeStyle::Iso | TreeStyle::Udf => lossy_entries(fs, node),
    })?;
    writeln!(std::io::stdout().lock(), "{path}")?;
    let path = if matches!(style, TreeStyle::Udf) {
        path.trim_end_matches('/')
    } else {
        path
    };
    walk(
        fs,
        top,
        &mut path.to_owned(),
        Some(listed),
        &mut WalkState::new(top, Some(style), max_depth.unwrap_or(usize::MAX)),
        &mut |fs, node, path| match style {
            TreeStyle::Fat => list_dir(fs, path),
            TreeStyle::Iso | TreeStyle::Udf => {
                lossy_entries(fs, node).with_context(|| path.to_string())
            }
        },
        &mut |_, _, event| match event {
            WalkEvent::Entry { .. } => Ok(()),
            WalkEvent::ListError(error) | WalkEvent::AncestorError(error) => Err(error),
        },
    )
}

pub fn lossy_entries(fs: &mut impl FileSystem, node: NodeId) -> Result<Vec<ListedEntry>> {
    read_entries(fs, node, NamePolicy::Lossy)
}

/// Resolves `path` and pins the node.
pub fn resolve<F: FileSystem>(fs: &mut F, path: &str) -> Result<NodeId> {
    fs.resolve(path.as_bytes(), Resolve::Lexical)
        .with_context(|| format!("Failed to open: {path}"))
}

/// Runs an operation on a pinned node and releases that pin on return.
pub fn with_node<F: FileSystem, T>(
    fs: &mut F,
    node: NodeId,
    op: impl FnOnce(&mut F, NodeId) -> T,
) -> T {
    let result = op(fs, node);
    fs.forget(node, 1);
    result
}

fn read_entries(
    fs: &mut impl FileSystem,
    dir: NodeId,
    names: NamePolicy,
) -> Result<Vec<ListedEntry>> {
    let mut items = Vec::new();
    let mut cursor = DirCursor::START;
    while let Some(entry) = {
        let next = fs.readdir(dir, cursor);
        match names {
            NamePolicy::StrictUtf8 => next.context("Failed to read directory entry")?,
            NamePolicy::Lossy => next?,
        }
    } {
        cursor = entry.next_cursor();
        let name = entry.name().as_bytes();
        if matches!(names, NamePolicy::StrictUtf8) && std::str::from_utf8(name).is_err() {
            bail!("Directory entry name is not valid UTF-8");
        }
        items.push(ListedEntry {
            name: name.to_vec(),
            meta: *entry.metadata(),
            node: entry.node(),
        });
    }
    Ok(items)
}

pub struct ListedEntry {
    name: Vec<u8>,
    pub meta: Metadata,
    pub node: NodeId,
}

impl ListedEntry {
    pub fn name(&self) -> &Name {
        Name::new(&self.name)
    }

    fn display_name(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(&self.name)
    }
}

/// The entries of the directory at `path` with their metadata, in directory
/// order. Fails on names that are not UTF-8.
pub fn list_dir<F: FileSystem>(fs: &mut F, path: &str) -> Result<Vec<ListedEntry>> {
    let dir = resolve(fs, path)?;
    with_node(fs, dir, |fs, node| {
        read_entries(fs, node, NamePolicy::StrictUtf8)
    })
}

pub enum WalkEvent {
    Entry { parent: NodeId, entry: ListedEntry },
    ListError(anyhow::Error),
    AncestorError(anyhow::Error),
}

struct WalkState {
    ancestors: Ancestors,
    branches: Vec<bool>,
    style: Option<TreeStyle>,
    max_depth: usize,
}

impl WalkState {
    fn new(root: NodeId, style: Option<TreeStyle>, max_depth: usize) -> Self {
        Self {
            ancestors: Ancestors::new(root),
            branches: Vec::new(),
            style,
            max_depth,
        }
    }

    fn line(&self, last: bool, text: impl std::fmt::Display) -> std::io::Result<()> {
        let indent: String = self
            .branches
            .iter()
            .map(|&last| if last { "    " } else { "│   " })
            .collect();
        let branch = if last { "└── " } else { "├── " };
        writeln!(std::io::stdout().lock(), "{indent}{branch}{text}")
    }
}

fn walk<F: FileSystem>(
    fs: &mut F,
    dir: NodeId,
    path: &mut String,
    listed: Option<Vec<ListedEntry>>,
    state: &mut WalkState,
    list: &mut impl FnMut(&mut F, NodeId, &str) -> Result<Vec<ListedEntry>>,
    visit: &mut impl FnMut(&mut F, &str, WalkEvent) -> Result<()>,
) -> Result<()> {
    let entries = match listed.map_or_else(|| list(fs, dir, path), Ok) {
        Ok(entries) => entries,
        Err(error) => return visit(fs, path, WalkEvent::ListError(error)),
    };
    let len = entries.len();
    let parent_len = path.len();
    let descend = state.branches.len() + 1 < state.max_depth;
    for (index, entry) in entries.into_iter().enumerate() {
        let name = entry.display_name();
        let (is_dir, node) = (entry.meta.file_type().is_dir(), entry.node);
        let last = index + 1 == len;
        if state.style.is_some() {
            let suffix = if is_dir { "/" } else { "" };
            state.line(last, format_args!("{name}{suffix}"))?;
        }
        if !path.ends_with('/') {
            path.push('/');
        }
        path.push_str(&name);
        visit(fs, path, WalkEvent::Entry { parent: dir, entry })?;
        if is_dir && (descend || matches!(state.style, Some(TreeStyle::Fat))) {
            match state.ancestors.enter(node, path) {
                Ok(()) => {
                    let walked = if descend {
                        state.branches.push(last);
                        let result = walk(fs, node, path, None, state, list, visit);
                        state.branches.pop();
                        result
                    } else {
                        Ok(())
                    };
                    state.ancestors.leave();
                    walked?;
                }
                Err(error) => visit(fs, path, WalkEvent::AncestorError(error))?,
            }
        }
        path.truncate(parent_len);
    }
    Ok(())
}

/// Walks a complete listing before moving to the next directory, in depth-first order.
pub fn walk_listed<F: FileSystem>(
    fs: &mut F,
    root: NodeId,
    mut list: impl FnMut(&mut F, NodeId, &str) -> Result<Vec<ListedEntry>>,
    mut visit: impl FnMut(&mut F, &str, WalkEvent) -> Result<()>,
) -> Result<()> {
    walk(
        fs,
        root,
        &mut String::from("/"),
        None,
        &mut WalkState::new(root, None, usize::MAX),
        &mut list,
        &mut visit,
    )
}

pub fn print_optical_listing(
    entries: Vec<ListedEntry>,
    long: bool,
    all: bool,
    mut block: Option<&mut dyn FnMut(NodeId) -> Result<u64>>,
) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    if all {
        for name in [".", ".."] {
            match (long, block.is_some()) {
                (true, true) => writeln!(stdout, "d  {:>10}  {:>8}  {name}", "", "")?,
                (true, false) => writeln!(stdout, "d  {:>10}  {name}", "")?,
                (false, _) => writeln!(stdout, "{name}/")?,
            }
        }
    }
    for entry in entries {
        let name = entry.display_name();
        let file_type = entry.meta.file_type();
        if long {
            let (kind, size) = (type_char(file_type), entry.meta.len());
            match &mut block {
                Some(block) => writeln!(
                    stdout,
                    "{kind}  {size:>10}  {:>8}  {name}",
                    block(entry.node)?
                )?,
                None => writeln!(stdout, "{kind}  {size:>10}  {name}")?,
            }
        } else if file_type.is_dir() {
            writeln!(stdout, "{name}/")?;
        } else {
            writeln!(stdout, "{name}")?;
        }
    }
    stdout.flush().context("Failed to write to stdout")
}

fn attribute_flags(attrs: Attributes) -> String {
    [
        (Attributes::READ_ONLY, 'r'),
        (Attributes::HIDDEN, 'h'),
        (Attributes::SYSTEM, 's'),
        (Attributes::ARCHIVE, 'a'),
    ]
    .iter()
    .map(|&(flag, c)| if attrs.contains(flag) { c } else { '-' })
    .collect()
}

/// Lists the directory at `path`; `long` adds the type, DOS attributes and
/// size.
pub fn ls<F: FileSystem>(fs: &mut F, path: &str, long: bool) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    for entry in list_dir(fs, path)? {
        let (name, meta) = (entry.display_name(), entry.meta);
        let is_dir = meta.file_type().is_dir();
        if long {
            writeln!(
                stdout,
                "{}{} {:>10}  {}",
                if is_dir { 'd' } else { '-' },
                attribute_flags(meta.attributes()),
                if is_dir {
                    "<DIR>".to_string()
                } else {
                    meta.len().to_string()
                },
                name
            )?;
        } else if is_dir {
            writeln!(stdout, "{name}/")?;
        } else {
            writeln!(stdout, "{name}")?;
        }
    }
    stdout.flush().context("Failed to write to stdout")
}

/// Copies the file at `path` to stdout.
pub fn cat<F: FileSystem>(fs: &mut F, path: &str) -> Result<()> {
    let node = resolve(fs, path)?;
    with_node(fs, node, copy_to_stdout).with_context(|| format!("Failed to read file: {path}"))
}

fn copy_to_stdout<F: FileSystem>(fs: &mut F, node: NodeId) -> Result<()> {
    fs.open(node, OpenMode::Read)?;
    let mut stdout = std::io::stdout().lock();
    read_open_file(fs, node, &mut vec![0; 64 * 1024], |chunk| {
        match chunk {
            Some(bytes) => stdout.write_all(bytes),
            None => stdout.flush(),
        }
        .context("Failed to write file to stdout")
    })?;
    Ok(())
}

/// Streams an open file and closes it even if reading or consuming fails.
/// The consumer receives `None` at EOF, before the file is closed.
pub fn read_open_file(
    fs: &mut impl FileSystem,
    node: NodeId,
    buffer: &mut [u8],
    mut consume: impl FnMut(Option<&[u8]>) -> Result<()>,
) -> Result<u64> {
    let copied: Result<u64> = (|| {
        let mut offset = 0;
        loop {
            let count = fs.read(node, offset, buffer)?;
            if count == 0 {
                consume(None)?;
                return Ok(offset);
            }
            consume(Some(&buffer[..count]))?;
            offset += count as u64;
        }
    })();
    drop(consume);
    let closed = fs.close(node);
    let len = copied?;
    closed?;
    Ok(len)
}

/// Extracts `path` (the root when `None`) below `output`. The root is merged
/// into `output`; anything else lands at `output/<stored name>`.
pub fn extract<F: FileSystem + Send + 'static>(
    mut fs: F,
    output: &Path,
    path: Option<&str>,
) -> Result<()> {
    let from = path.unwrap_or("/");
    let plan = Extraction::plan(&mut fs, from, output, NamePolicy::StrictUtf8)
        .with_context(|| format!("Failed to open: {from}"))?;
    plan.run(fs)
        .with_context(|| format!("Failed to extract {from} to {}", output.display()))
}

/// How the selected entry's name is converted to a host path component.
#[derive(Debug, Clone, Copy)]
pub enum NamePolicy {
    StrictUtf8,
    Lossy,
}

impl NamePolicy {
    fn decode(self, name: &[u8]) -> Result<String> {
        Ok(match self {
            Self::StrictUtf8 => std::str::from_utf8(name)
                .context("Directory entry name is not valid UTF-8")?
                .to_string(),
            Self::Lossy => String::from_utf8_lossy(name).into_owned(),
        })
    }
}

/// A path to extract and where it lands.
#[derive(Debug)]
pub struct Extraction {
    from: String,
    /// The host path the extracted path lands at.
    pub destination: PathBuf,
    output: PathBuf,
    wrap_dir: Option<String>,
}

impl Extraction {
    /// Plans extracting `from` below `output`. The root is merged into
    /// `output`; anything else lands at `output/<stored name>`.
    pub fn plan<F: FileSystem>(
        fs: &mut F,
        from: &str,
        output: &Path,
        names: NamePolicy,
    ) -> Result<Self> {
        let node = fs.resolve(from.as_bytes(), Resolve::Lexical)?;
        let (name, is_dir) = with_node(fs, node, |fs, node| {
            let name = stored_name(fs, from, node, names)?;
            let is_dir = fs.stat(node)?.file_type().is_dir();
            Ok::<_, anyhow::Error>((name, is_dir))
        })?;
        let (destination, wrap_dir) = match name {
            None => (output.to_path_buf(), None),
            Some(name) if is_dir => (output.join(&name), Some(name)),
            Some(name) => (output.join(name), None),
        };
        Ok(Self {
            from: from.to_string(),
            destination,
            output: output.to_path_buf(),
            wrap_dir,
        })
    }

    /// Extracts the planned path of `fs` and prints the extraction warnings.
    pub fn run<F: FileSystem + Send + 'static>(&self, fs: F) -> Result<()> {
        let from = self.from.as_str();
        let vol = Volume::new(fs);
        let tree = read_tree(&vol, from).with_context(|| format!("Failed to read {from}"))?;
        let tree = match &self.wrap_dir {
            Some(name) => wrap_dir_tree(name, &tree)?,
            None => tree,
        };
        fs::create_dir_all(&self.output).with_context(|| {
            format!(
                "Failed to create output directory: {}",
                self.output.display()
            )
        })?;
        print_warnings(&host::write_tree(&self.output, &tree)?, true);
        Ok(())
    }
}

/// Wraps a directory tree under a single top-level component `name` so
/// `host::write_tree` creates or merges `name` relative to its opened output
/// directory without following symlinks.
pub fn wrap_dir_tree(name: &str, tree: &hadris_fs::Tree) -> Result<hadris_fs::Tree> {
    let mut wrapped = hadris_fs::Tree::new();
    let base = name.as_bytes().to_vec();
    wrapped.insert(
        &base,
        hadris_fs::Node::dir().with_attrs(*tree.root().node().attrs()),
    )?;
    let mut links = std::collections::BTreeMap::<usize, Vec<u8>>::new();
    let mut pending = vec![(tree.root(), base)];
    while let Some((dir, prefix)) = pending.pop() {
        let mut subdirs = Vec::new();
        for (child_name, entry) in dir.children() {
            let mut path = Vec::with_capacity(prefix.len() + 1 + child_name.as_bytes().len());
            path.extend_from_slice(&prefix);
            path.push(b'/');
            path.extend_from_slice(child_name.as_bytes());
            if entry.links() > 1 {
                if let Some(first) = links.get(&entry.id()) {
                    wrapped.link(first, &path)?;
                    continue;
                }
                links.insert(entry.id(), path.clone());
            }
            wrapped.insert(&path, entry.node().clone())?;
            if entry.node().file_type() == hadris_fs::FileType::Dir {
                subdirs.push((entry, path));
            }
        }
        pending.extend(subdirs.into_iter().rev());
    }
    Ok(wrapped)
}

/// The name the pinned `node` at `path` is stored under in its directory, or
/// `None` for the root. Fails on names that are not one plain host path
/// component.
fn stored_name<F: FileSystem>(
    fs: &mut F,
    path: &str,
    node: NodeId,
    names: NamePolicy,
) -> Result<Option<String>> {
    if node == fs.root() {
        return Ok(None);
    }
    let name = names.decode(&find_name(fs, path, node)?)?;
    if !is_plain_name(&name) {
        bail!("Refusing to extract {path}: its stored name {name:?} is not a plain file name");
    }
    Ok(Some(name))
}

#[cfg(any(windows, test))]
fn is_windows_special(name: &str) -> bool {
    const DEVICES: [&str; 6] = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"];
    if name.ends_with(['.', ' '])
        || name
            .chars()
            .any(|c| c < ' ' || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
    {
        return true;
    }
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    if DEVICES
        .iter()
        .any(|device| stem.eq_ignore_ascii_case(device))
    {
        return true;
    }
    let mut chars = stem.chars();
    let prefix: String = chars.by_ref().take(3).collect();
    let digit = chars.next();
    (prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT"))
        && matches!(digit, Some('1'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}'))
        && chars.next().is_none()
}

pub fn is_plain_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if name.contains(['\\', '\0'])
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
    {
        return false;
    }
    #[cfg(windows)]
    if is_windows_special(name) {
        return false;
    }
    let mut components = Path::new(name).components();
    matches!(
        (components.next(), components.next()),
        (Some(std::path::Component::Normal(part)), None) if part == std::ffi::OsStr::new(name)
    )
}

/// Scans the parent of `path` for the entry listed with id `node`.
fn find_name<F: FileSystem>(fs: &mut F, path: &str, node: NodeId) -> Result<Vec<u8>> {
    let parent_path = format!("{path}/..");
    let parent = fs.resolve(parent_path.as_bytes(), Resolve::Lexical)?;
    let entry = with_node(fs, parent, |fs, dir| find_entry(fs, dir, node))?
        .with_context(|| format!("{path} is not listed in its directory"))?;
    Ok(entry.name().as_bytes().to_vec())
}

pub fn find_entry(fs: &mut impl FileSystem, dir: NodeId, node: NodeId) -> Result<Option<DirEntry>> {
    let mut cursor = DirCursor::START;
    while let Some(entry) = fs.readdir(dir, cursor)? {
        if entry.node() == node {
            return Ok(Some(entry));
        }
        cursor = entry.next_cursor();
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use hadris_fs::{Content, FileType, Metadata, Node, NodeId, Permissions, SetAttr, Tree};

    use super::{ListedEntry, NamePolicy, is_plain_name, is_windows_special, wrap_dir_tree};

    #[test]
    fn directory_listing_preserves_raw_lookup_names() {
        let bytes = b"bad\xff.txt";
        let entry = ListedEntry {
            name: bytes.to_vec(),
            meta: Metadata::new(FileType::File, Permissions::new(0o644)),
            node: NodeId::new(1).unwrap(),
        };
        assert_eq!(entry.display_name(), "bad\u{fffd}.txt");
        assert_eq!(entry.name().as_bytes(), bytes);
    }

    #[test]
    fn extraction_name_policies_preserve_valid_names_and_handle_invalid_utf8() {
        for policy in [NamePolicy::StrictUtf8, NamePolicy::Lossy] {
            assert_eq!(policy.decode("café.txt".as_bytes()).unwrap(), "café.txt");
        }
        assert!(NamePolicy::StrictUtf8.decode(b"bad\xff.txt").is_err());
        assert_eq!(
            NamePolicy::Lossy.decode(b"bad\xff.txt").unwrap(),
            "bad\u{fffd}.txt"
        );
    }

    #[test]
    fn plain_name_rejects_traversal_drive_prefixes_and_windows_specials() {
        assert!(is_plain_name("docs"));
        assert!(is_plain_name("guide.txt"));
        for bad in [
            "", ".", "..", "a/b", "/etc", "a\\b", "a\0b", "C:", "C:evil", "c:sub",
        ] {
            assert!(!is_plain_name(bad), "{bad:?}");
        }
        for special in [
            "CON", "con.txt", "NUL", "AUX ", "PRN", "COM1", "LPT3", "CONIN$", "CONOUT$",
            "a:stream", "dot.", "space ", "a*b",
        ] {
            assert!(is_windows_special(special), "{special:?}");
        }
    }

    #[test]
    fn wrap_dir_tree_preserves_root_attrs_children_and_hard_links() {
        let mut tree = Tree::new();
        tree.replace(
            "/",
            Node::dir().with_attrs(SetAttr::new().with_permissions(Permissions::new(0o750))),
        )
        .unwrap();
        tree.insert("a.txt", Node::file(Content::bytes("hello")))
            .unwrap();
        tree.link("a.txt", "sub/b.txt").unwrap();

        let wrapped = wrap_dir_tree("docs", &tree).unwrap();
        assert_eq!(
            wrapped
                .get("docs")
                .unwrap()
                .attrs()
                .permissions()
                .map(|p| p.bits()),
            Some(0o750)
        );
        assert_eq!(
            wrapped
                .get("docs/a.txt")
                .unwrap()
                .content()
                .unwrap()
                .as_bytes(),
            Some(&b"hello"[..])
        );
        assert_eq!(
            wrapped.entry("docs/a.txt").unwrap().id(),
            wrapped.entry("docs/sub/b.txt").unwrap().id()
        );
    }
}
