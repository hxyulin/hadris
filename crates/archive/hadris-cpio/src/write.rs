use alloc::vec::Vec;

use hadris_fs::{ErrorKind, FileType, Node, PathError, Report, SetAttr, Tree};

use super::fs::ContentReader;
use super::io::Write;
use crate::build::{self, Data, Fields, Planner, error, plan_tree};
use crate::error::{Detail, Error, FinishError, write_failed};
use crate::header;
use crate::options::{CpioOptions, Format};
use hadris_cpio_raw::{self as raw, TRAILER_NAME};

/// Bytes read from a content per request.
const CHUNK: usize = 64 * 1024;

/// A streaming cpio archive writer.
///
/// Entries go out in the order they are appended, and
/// [`finish`](Self::finish) writes the trailer and returns the stream with
/// the [`Report`]. Inodes are numbered from 1. Validation errors leave the
/// writer usable. Once emission starts, a failure or cancellation prevents
/// further appends and [`finish`](Self::finish) returns the output without
/// writing a trailer.
///
/// ```rust,no_run
/// # #[cfg(all(feature = "sync", feature = "std"))]
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use hadris_cpio::{CpioOptions, FinishError, sync::Writer};
/// use hadris_fs::{Content, Node, Permissions, SetAttr};
/// # let out = hadris_io::StdIo::new(Vec::new());
/// # let content = Content::bytes(b"init".to_vec());
/// let mut writer = Writer::new(out, &CpioOptions::new());
/// writer.append("init", &Node::file(content).with_attrs(SetAttr::new().with_permissions(Permissions::new(0o755))))?;
/// let (out, report) = writer.finish().map_err(FinishError::into_error)?;
/// # Ok(())
/// # }
/// # #[cfg(not(all(feature = "sync", feature = "std")))]
/// # fn main() {}
/// ```
#[must_use = "call finish to write the trailer and flush the archive"]
pub struct Writer<W> {
    out: W,
    planner: Planner,
    bytes: u64,
    state: EntryState,
    buf: Vec<u8>,
}

#[derive(PartialEq, Eq)]
enum EntryState {
    Idle,
    Emitting,
    Streaming,
}

impl<W> core::fmt::Debug for Writer<W> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Writer")
            .field("format", &self.planner.format)
            .field("entries", &self.planner.entries())
            .field("bytes", &self.bytes)
            .finish_non_exhaustive()
    }
}

impl<W> Writer<W> {
    /// A writer of `options.format()` entries to `out`.
    pub fn new(out: W, options: &CpioOptions) -> Self {
        Self {
            out,
            planner: Planner::new(options),
            bytes: 0,
            state: EntryState::Idle,
            buf: Vec::new(),
        }
    }

    /// Entries written so far, not counting a trailer.
    pub fn entries(&self) -> u64 {
        self.planner.entries()
    }

    /// Bytes written so far.
    pub fn bytes_written(&self) -> u64 {
        self.bytes
    }

    fn check_idle(&self) -> Result<(), PathError> {
        match self.state {
            EntryState::Emitting | EntryState::Streaming => Err(PathError::new(
                ErrorKind::InvalidInput,
                "an archive entry was not finished",
            )),
            EntryState::Idle => Ok(()),
        }
    }
}

/// Checks that `data` is readable in this mode before anything is written.
fn check_data(data: &Data<'_>, path: &[u8]) -> Result<(), PathError> {
    match data {
        Data::Content(content) => ContentReader::check(content).map_err(|err| err.with_path(path)),
        _ => Ok(()),
    }
}

/// A file entry being written by [`Writer::append_file`]. It implements
/// `Write`; [`finish`](Self::finish) ends the entry once exactly the
/// announced length was written.
/// Dropping it without finishing or interrupting an output operation leaves
/// its parent writer unable to append more entries or finish the archive.
#[must_use = "call finish after writing the announced length"]
pub struct EntryWriter<'w, W> {
    writer: &'w mut Writer<W>,
    path: Vec<u8>,
    len: u64,
    remaining: u64,
}

impl<W> core::fmt::Debug for EntryWriter<'_, W> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("EntryWriter")
            .field("len", &self.len)
            .field("remaining", &self.remaining)
            .finish_non_exhaustive()
    }
}

impl<W> EntryWriter<'_, W> {
    /// Bytes still to write.
    pub fn remaining(&self) -> u64 {
        self.remaining
    }
}

impl<W: hadris_io::ErrorType> hadris_io::ErrorType for EntryWriter<'_, W> {
    type Error = Error<W::Error>;
}

io_transform! {

/// Writes `tree` as a complete cpio archive to `out`, as `options` say, and
/// returns the report [`plan`](crate::plan) returns.
///
/// It plans first and checks that every file's content is readable in this
/// mode, so an error there writes nothing. Entries follow the tree
/// depth-first, each directory before its children, children in name
/// order; the root itself is not an entry. The names of a hard link share
/// one inode. In `newc` and checksum `newc`, only the last name carries the
/// data; in `odc`, every name carries it. Report offsets count from the first byte this call
/// writes. `out` is flushed, not closed.
///
/// # Errors
///
/// Returns planning and content-mode errors before writing any bytes.
/// Content-read, stream-write, or flush failures can leave an incomplete
/// archive. An owned `out` is dropped on return; pass `&mut output` to retain it.
#[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::cpio", level = "trace", skip_all))]
pub async fn write<W: Write>(out: W, tree: &Tree, options: &CpioOptions) -> Result<Report, PathError> {
    let mut entries = Vec::new();
    let report = plan_tree(tree, options, |entry| entries.push(entry))?;
    for entry in &entries {
        check_data(&entry.data, &entry.path)?;
    }
    let mut writer = Writer::new(out, options);
    for entry in &entries {
        writer.emit(&entry.path, entry.fields, entry.data).await?;
    }
    writer.write_trailer().await?;
    Ok(report)
}

async fn put<W: Write>(out: &mut W, bytes: &mut u64, data: &[u8]) -> Result<(), Error<W::Error>> {
    out.write_all(data).await.map_err(write_failed)?;
    *bytes += data.len() as u64;
    Ok(())
}

impl<W: Write> Writer<W> {
    async fn put(&mut self, data: &[u8]) -> Result<(), Error<W::Error>> {
        put(&mut self.out, &mut self.bytes, data).await
    }

    /// Writes a header and name the planner checked, or the trailer's.
    async fn header(&mut self, path: &[u8], fields: &Fields) -> Result<(), PathError> {
        let namesize = path.len() + 1;
        let mut raw = [0u8; raw::NEWC_HEADER_LEN];
        let len = build::encode::<W::Error>(self.planner.format, fields, namesize, &mut raw)
            .map_err(|err| PathError::from(err).with_path(path))?;
        self.put(&raw[..len]).await?;
        self.put(path).await?;
        self.put(&[0u8; 4][..1 + header::name_padding(self.planner.format, namesize)]).await?;
        Ok(())
    }

    async fn emit(&mut self, path: &[u8], mut fields: Fields, data: Data<'_>) -> Result<(), PathError> {
        self.state = EntryState::Emitting;
        let data = match data {
            Data::Content(content) => content.as_bytes().map_or(data, Data::Bytes),
            _ => data,
        };
        let mut reader = match data {
            Data::Content(content) => Some(ContentReader::open(content).await.map_err(|err| err.with_path(path))?),
            _ => None,
        };
        let buffer_len = fields.len.min(CHUNK as u64) as usize;
        if reader.is_some() && self.buf.len() < buffer_len {
            self.buf.reserve_exact(buffer_len - self.buf.len());
            self.buf.resize(buffer_len, 0);
        }
        if self.planner.format == Format::Crc && fields.mode & raw::S_IFMT == raw::S_IFREG {
            fields.check = match (&data, &mut reader) {
                (Data::Bytes(bytes), _) => header::checksum(0, bytes),
                (_, Some(reader)) => checksum(reader, fields.len, &mut self.buf).await
                    .map_err(|err| err.with_path(path))?,
                _ => 0,
            };
        }
        self.header(path, &fields).await?;
        match (data, &mut reader) {
            (Data::Bytes(bytes), _) => self.put(bytes).await?,
            (_, Some(reader)) => {
                self.copy(reader, fields.len).await.map_err(|err| err.with_path(path))?;
            }
            _ => {}
        }
        self.put(&[0u8; 3][..header::data_padding(self.planner.format, fields.len)]).await?;
        self.state = EntryState::Idle;
        Ok(())
    }

    async fn copy(&mut self, reader: &mut ContentReader<'_>, len: u64) -> Result<(), PathError> {
        let mut offset = 0u64;
        while offset < len {
            let take = (len - offset).min(self.buf.len() as u64) as usize;
            let chunk = &mut self.buf[..take];
            reader.read_exact_at(offset, chunk).await?;
            put(&mut self.out, &mut self.bytes, chunk).await?;
            offset += take as u64;
        }
        Ok(())
    }

    /// Appends `node` named `path`: a file, directory, symlink, device
    /// node, FIFO or socket, with the permissions, owner and modification
    /// time its attributes set.
    ///
    /// Unset fields take 0o644 permissions (0o755 for directories and
    /// sockets, 0o777 for symlinks), owner 0 and the options' time, or 0.
    /// A modification time before 1970 or past what the format stores is
    /// clamped to the nearest one it does. Other times, sub-second parts and
    /// attributes are dropped. Both are reported.
    ///
    /// # Errors
    ///
    /// Fails before writing anything of the entry, as [`plan`](crate::plan)
    /// does, and with [`ErrorKind::InvalidInput`] for an empty symlink
    /// target, and [`ErrorKind::Unsupported`] for content this mode cannot
    /// read.
    /// After emission starts, content and stream errors can leave a partial entry.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::cpio", level = "trace", skip_all, fields(node = ?node)))]
    pub async fn append(&mut self, path: impl AsRef<[u8]>, node: &Node) -> Result<(), PathError> {
        let path = path.as_ref();
        self.check_idle()?;
        let (mut fields, data) = self.planner.node(node, path)?;
        check_data(&data, path)?;
        self.planner.single_entry(path, &mut fields, node.attrs())?;
        self.emit(path, fields, data).await
    }

    /// Appends the file `node` under every name in `paths`, as a hard link
    /// group: one inode and a link count of `paths.len()`. In `newc` and
    /// checksum `newc`, only the last name carries data and all names report
    /// that extent. In `odc`, every name carries data and reports its own
    /// extent. Every name carries the node's attributes.
    ///
    /// # Errors
    ///
    /// Fails like [`append`](Self::append) before writing anything, and
    /// with [`ErrorKind::InvalidInput`] when `paths` is empty or `node` is
    /// not a file. A later content or stream failure may leave earlier names
    /// written and the current entry incomplete.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::cpio", level = "trace", skip_all, fields(node = ?node)))]
    pub async fn append_hard_links<P: AsRef<[u8]>>(&mut self, paths: &[P], node: &Node) -> Result<(), PathError> {
        self.check_idle()?;
        let Some((last, first)) = paths.split_last() else {
            return Err(Detail::Entry.invalid::<W::Error>().into());
        };
        if node.file_type() != FileType::File {
            return Err(error(Detail::Entry, ErrorKind::InvalidInput, last.as_ref()));
        }
        let (mut fields, data) = self.planner.node(node, last.as_ref())?;
        check_data(&data, last.as_ref())?;
        fields.ino = self.planner.ino();
        fields.nlink = paths.len() as u64;
        let repeat = self.planner.format == Format::Odc;
        let preceding = if repeat { fields } else { Fields { len: 0, ..fields } };
        for path in first {
            self.planner.check(path.as_ref(), &preceding)?;
        }
        self.planner.check(last.as_ref(), &fields)?;
        for path in first {
            let start = self.planner.entry(path.as_ref(), &preceding, node.attrs())?;
            if repeat {
                self.planner.extent(path.as_ref(), start, fields.len);
            }
        }
        let start = self.planner.entry(last.as_ref(), &fields, node.attrs())?;
        self.planner.take_ino();
        for path in if repeat { core::slice::from_ref(last) } else { paths } {
            self.planner.extent(path.as_ref(), start, fields.len);
        }
        for path in first {
            self.emit(path.as_ref(), preceding, if repeat { data } else { Data::None }).await?;
        }
        self.emit(last.as_ref(), fields, data).await
    }

    /// Starts a regular file of `len` bytes named `path`, for data produced
    /// while writing, and returns the writer of its data.
    ///
    /// The header is written now. Write exactly `len` bytes, then call
    /// [`EntryWriter::finish`]; until then every other call on this writer
    /// fails with [`ErrorKind::InvalidInput`].
    ///
    /// # Errors
    ///
    /// Fails like
    /// [`append`](Self::append), and with [`ErrorKind::Unsupported`] for
    /// [`Format::Crc`], whose header holds a checksum of the data.
    /// A stream failure can leave the header partly written.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::cpio", level = "trace", skip_all, fields(len = len)))]
    pub async fn append_file(&mut self, path: impl AsRef<[u8]>, attrs: &SetAttr, len: u64) -> Result<EntryWriter<'_, W>, PathError> {
        let path = path.as_ref();
        self.check_idle()?;
        if self.planner.format == Format::Crc {
            return Err(error(Detail::Entry, ErrorKind::Unsupported, path));
        }
        let mut fields = self.planner.fields(attrs, raw::S_IFREG, 0o644);
        fields.len = len;
        self.planner.single_entry(path, &mut fields, attrs)?;
        self.state = EntryState::Emitting;
        self.header(path, &fields).await?;
        self.state = EntryState::Streaming;
        Ok(EntryWriter { writer: self, path: path.to_vec(), len, remaining: len })
    }

    async fn write_trailer(&mut self) -> Result<(), PathError> {
        self.header(TRAILER_NAME, &Fields::TRAILER).await
            .map_err(|error| error.with_path(TRAILER_NAME))?;
        self.out
            .flush()
            .await
            .map_err(|err| Error::device(err, "flushing the archive failed").into())
    }

    /// Writes the trailer, flushes, and returns the stream with the report:
    /// the bytes written with the trailer, what cpio dropped, and where each
    /// file's data starts, counted from the first byte this writer wrote.
    ///
    /// On failure, [`FinishError`] retains the output for inspection. It does
    /// not retain a retryable writer: part or all of the trailer may have
    /// been emitted before failure, so retrying can corrupt the archive.
    ///
    /// In async mode, dropping the finish future drops the owned output.
    /// Cancellation does not return a [`FinishError`] or undo emitted bytes.
    /// Construct the writer with `&mut output` to retain access on cancellation.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::InvalidInput`] if any entry was left incomplete,
    /// or returns the trailer-write or flush failure with the
    /// output. Trailer-write errors identify [`TRAILER_NAME`]; flush errors
    /// concern the archive as a whole.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::cpio", level = "trace", skip_all))]
    pub async fn finish(mut self) -> Result<(W, Report), FinishError<W>> {
        let planned = self.check_idle().and_then(|()| self.planner.trailer());
        let finished = match planned {
            Ok(()) => self.write_trailer().await,
            Err(error) => Err(error),
        };
        match finished {
            Ok(()) => Ok((self.out, self.planner.finish())),
            Err(error) => Err(FinishError::new(error, self.out)),
        }
    }
}

impl<W: Write> EntryWriter<'_, W> {
    /// Ends the entry with its padding.
    ///
    /// # Errors
    ///
    /// Fails with
    /// [`ErrorKind::InvalidInput`] naming the entry when fewer bytes than
    /// its length were written.
    /// Also propagates padding-write errors. On failure the parent writer
    /// cannot append further entries or finish the archive.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::cpio", level = "trace", skip_all))]
    pub async fn finish(self) -> Result<(), PathError> {
        if self.writer.state != EntryState::Streaming || self.remaining != 0 {
            return Err(error(Detail::Entry, ErrorKind::InvalidInput, &self.path));
        }
        let format = self.writer.planner.format;
        self.writer.put(&[0u8; 3][..header::data_padding(format, self.len)]).await?;
        self.writer.state = EntryState::Idle;
        Ok(())
    }
}

impl<W: Write> Write for EntryWriter<'_, W> {
    /// Writes data of the entry. Fails with [`ErrorKind::InvalidInput`]
    /// past its length.
    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::cpio", level = "trace", skip_all, fields(bytes = buf.len())))]
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        if self.writer.state != EntryState::Streaming || buf.len() as u64 > self.remaining {
            return Err(Detail::Entry.invalid());
        }
        self.writer.state = EntryState::Emitting;
        let written = self.writer.out.write(buf).await.map_err(|err| Error::device(err, "writing the archive failed"))?;
        if written != 0 || buf.is_empty() {
            self.writer.state = EntryState::Streaming;
        }
        self.remaining -= written as u64;
        self.writer.bytes += written as u64;
        Ok(written)
    }

    #[cfg_attr(feature = "tracing", tracing::instrument(target = "hadris::cpio", level = "trace", skip_all))]
    async fn flush(&mut self) -> Result<(), Self::Error> {
        if self.writer.state != EntryState::Streaming {
            return Err(Detail::Entry.invalid());
        }
        self.writer.state = EntryState::Emitting;
        self.writer.out.flush().await.map_err(|err| Error::device(err, "flushing the archive failed"))?;
        self.writer.state = EntryState::Streaming;
        Ok(())
    }
}

/// The byte sum of the first `len` bytes of `reader`.
async fn checksum(reader: &mut ContentReader<'_>, len: u64, buf: &mut [u8]) -> Result<u32, PathError> {
    let mut sum = 0u32;
    let mut offset = 0u64;
    while offset < len {
        let take = (len - offset).min(buf.len() as u64) as usize;
        reader.read_exact_at(offset, &mut buf[..take]).await?;
        sum = header::checksum(sum, &buf[..take]);
        offset += take as u64;
    }
    Ok(sum)
}

}
