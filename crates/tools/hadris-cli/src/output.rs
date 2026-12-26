//! Output files that appear only once they are complete.

use std::fs::{self, File, Permissions};
use std::io;
use std::path::{Path, PathBuf};

use tempfile::{Builder, TempPath};

/// An output being written. A regular file is written to a temporary file in
/// the same directory and renamed into place by [`Output::commit`]; dropping
/// the output uncommitted deletes the temporary file and leaves the path
/// untouched. A device or other non-regular file that already exists at the
/// path is written in place.
pub struct Output {
    path: PathBuf,
    temp: Option<TempPath>,
    replace: bool,
}

impl Output {
    /// Starts writing `path`. An existing path is refused unless `force` is
    /// set, in which case a file is replaced when committed and a device is
    /// written in place. A symbolic link is always refused.
    pub fn create(path: &Path, force: bool) -> io::Result<(File, Self)> {
        let permissions = match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_symlink() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing to write through an output symbolic link",
                ));
            }
            Ok(_) if !force => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "the output exists; pass --force to replace it",
                ));
            }
            Ok(meta) if meta.is_file() => kept_permissions(&meta),
            Ok(_) => {
                let file = File::options().read(true).write(true).open(path)?;
                let output = Self {
                    path: path.to_path_buf(),
                    temp: None,
                    replace: force,
                };
                return Ok((file, output));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => default_permissions(),
            Err(err) => return Err(err),
        };
        let dir = match path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => Path::new("."),
        };
        let mut prefix = std::ffi::OsString::from(".");
        prefix.push(path.file_name().unwrap_or_default());
        prefix.push(".");
        let mut builder = Builder::new();
        builder.prefix(&prefix).suffix(".tmp");
        if let Some(permissions) = permissions {
            builder.permissions(permissions);
        }
        let (file, temp) = builder.tempfile_in(dir)?.into_parts();
        let output = Self {
            path: path.to_path_buf(),
            temp: Some(temp),
            replace: force,
        };
        Ok((file, output))
    }

    /// Whether the output is a regular file rather than a device.
    pub fn is_regular(&self) -> bool {
        self.temp.is_some()
    }

    /// Flushes `file` to disk and moves it into place.
    pub fn commit(self, file: File) -> io::Result<()> {
        let Some(temp) = self.temp else {
            return Ok(());
        };
        file.sync_all()?;
        drop(file);
        let result = if self.replace {
            temp.persist(&self.path)
        } else {
            temp.persist_noclobber(&self.path)
        };
        result.map_err(|err| err.error)
    }
}

#[cfg(unix)]
fn default_permissions() -> Option<Permissions> {
    use std::os::unix::fs::PermissionsExt;
    Some(Permissions::from_mode(0o666))
}

#[cfg(not(unix))]
fn default_permissions() -> Option<Permissions> {
    None
}

#[cfg(unix)]
fn kept_permissions(meta: &fs::Metadata) -> Option<Permissions> {
    Some(meta.permissions())
}

#[cfg(not(unix))]
fn kept_permissions(_: &fs::Metadata) -> Option<Permissions> {
    None
}
