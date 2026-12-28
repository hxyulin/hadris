use core::fmt;

use crate::{Clock, CodePage, Cp437, DateTimeError, NoClock};

/// Persistence ordering for writable FAT and exFAT mounts.
///
/// Both policies honor explicit synchronization and retain dirty-marker
/// ordering and allocation ownership checks. Neither makes multi-block
/// operations atomic after power loss.
///
/// Both rely on the device's `flush` being durable. A plain writable
/// `StreamDevice` only flushes its stream, so after power loss neither
/// ordering nor synchronization holds there; wrap the stream in
/// `SyncOnFlush` to supply a barrier.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Durability {
    /// Flush dependencies before publishing metadata or freeing allocations.
    #[default]
    Ordered,
    /// Skip dependency barriers to reduce flush latency. A crash before or
    /// during synchronization can corrupt the filesystem, not just lose
    /// recent writes. Suitable for disposable images published only after
    /// successful synchronization.
    Buffered,
}

/// How a filesystem is mounted. One type serves every format, and each
/// format ignores what does not apply to it.
///
/// `MountOptions::new()` mounts read-write where the format and device
/// allow, stamps times from [`NoClock`], reads timestamps without a zone as
/// UTC, reads FAT short names in [`Cp437`], and does not cap the node
/// table. FAT/exFAT use [`Durability::Ordered`]. The defaults are the same
/// on every target.
///
/// Which options each driver honours:
///
/// | Option | FAT | exFAT | ISO 9660 | UDF | NTFS | APFS |
/// |---|---|---|---|---|---|---|
/// | [`read_only`](Self::read_only) | yes | yes | always read-only | always read-only | always read-only | yes (explicit writable mount) |
/// | [`with_clock`](Self::with_clock) | yes | yes | no | no | no | yes (writable mount) |
/// | [`with_utc_offset`](Self::with_utc_offset) | yes | yes | no | no | no | no |
/// | [`with_code_page`](Self::with_code_page) | yes | no | no | no | no | no |
/// | [`with_node_limit`](Self::with_node_limit) | yes | yes | no | no | no | yes |
/// | [`backup_boot`](Self::backup_boot) | yes | yes | no | yes | no | no |
/// | [`with_durability`](Self::with_durability) | yes | yes | no | no | no | no |
///
/// An ordinary mount ignores an option its driver does not honour; it never
/// fails because of one. APFS's explicit experimental writable constructors
/// reject `read_only` rather than override it. `MountOptions` is `Clone` but not
/// `Copy`, so later 3.x releases can add options that own their values.
///
/// ```rust
/// use hadris_fs::{Ascii, MountOptions};
///
/// let options = MountOptions::new()
///     .read_only()
///     .with_utc_offset(60)?
///     .with_code_page(&Ascii)
///     .with_node_limit(1024);
/// assert!(options.is_read_only());
/// assert_eq!(options.utc_offset(), Some(60));
/// # Ok::<(), hadris_fs::DateTimeError>(())
/// ```
#[derive(Clone)]
pub struct MountOptions {
    read_only: bool,
    clock: &'static dyn Clock,
    utc_offset: Option<i16>,
    code_page: &'static dyn CodePage,
    node_limit: Option<usize>,
    backup_boot: bool,
    durability: Durability,
}

impl MountOptions {
    /// The defaults described above.
    pub const fn new() -> Self {
        Self {
            read_only: false,
            clock: &NoClock,
            utc_offset: None,
            code_page: &Cp437,
            node_limit: None,
            backup_boot: false,
            durability: Durability::Ordered,
        }
    }

    /// Mounts for reading only: the driver never writes to the device, not
    /// even a dirty flag, and writing methods fail with
    /// [`ErrorKind::ReadOnly`](crate::ErrorKind::ReadOnly). FAT, exFAT and
    /// APFS's explicit experimental writable constructors support writes;
    /// ordinary APFS mounts and the other drivers remain read-only.
    pub const fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }

    /// Selects persistence ordering for FAT and exFAT. Defaults to
    /// [`Durability::Ordered`]. Explicit `fsync`, `sync` and unmount still
    /// flush in [`Durability::Buffered`]; crashes during buffered writes
    /// or synchronization can leave filesystem corruption.
    pub const fn with_durability(mut self, durability: Durability) -> Self {
        self.durability = durability;
        self
    }

    /// The persistence ordering policy.
    pub const fn durability(&self) -> Durability {
        self.durability
    }

    /// Stamps new and changed nodes with the time from `clock`. FAT, exFAT
    /// and writable APFS.
    pub const fn with_clock(mut self, clock: &'static dyn Clock) -> Self {
        self.clock = clock;
        self
    }

    /// Reads and writes timestamps stored without a zone, such as FAT's,
    /// as local time `minutes` east of UTC. Fails when `minutes` is beyond
    /// a day. FAT and exFAT only.
    ///
    /// # Errors
    ///
    /// Returns [`DateTimeError::InvalidOffset`] outside −1439..=1439 minutes.
    pub const fn with_utc_offset(mut self, minutes: i16) -> Result<Self, DateTimeError> {
        match NoClock::TIME.with_utc_offset_minutes(Some(minutes)) {
            Ok(_) => {
                self.utc_offset = Some(minutes);
                Ok(self)
            }
            Err(err) => Err(err),
        }
    }

    /// Reads and generates FAT short names in `code_page`. FAT only.
    pub const fn with_code_page(mut self, code_page: &'static dyn CodePage) -> Self {
        self.code_page = code_page;
        self
    }

    /// Caps the nodes a driver keeps pinned or open at once. Past the cap,
    /// `lookup`, `create` and `mkdir` fail with
    /// [`ErrorKind::LimitExceeded`](crate::ErrorKind::LimitExceeded).
    /// FAT, exFAT and APFS only.
    pub const fn with_node_limit(mut self, nodes: usize) -> Self {
        self.node_limit = Some(nodes);
        self
    }

    /// Mounts from the backup boot structures instead of the primary ones,
    /// where the format has them: the FAT32 backup boot sector, the exFAT
    /// backup boot region, and for UDF the anchors at the end of the volume
    /// and the reserve volume descriptor sequence.
    pub const fn backup_boot(mut self) -> Self {
        self.backup_boot = true;
        self
    }

    /// Whether the mount is read-only.
    pub const fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// The clock.
    pub const fn clock(&self) -> &'static dyn Clock {
        self.clock
    }

    /// The UTC offset of zoneless timestamps in minutes, or `None` for UTC.
    pub const fn utc_offset(&self) -> Option<i16> {
        self.utc_offset
    }

    /// The code page of FAT short names.
    pub const fn code_page(&self) -> &'static dyn CodePage {
        self.code_page
    }

    /// The node cap, or `None` when there is none.
    pub const fn node_limit(&self) -> Option<usize> {
        self.node_limit
    }

    /// Whether to mount from the backup boot structures.
    pub const fn is_backup_boot(&self) -> bool {
        self.backup_boot
    }
}

impl Default for MountOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for MountOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MountOptions")
            .field("read_only", &self.read_only)
            .field("utc_offset", &self.utc_offset)
            .field("node_limit", &self.node_limit)
            .field("backup_boot", &self.backup_boot)
            .field("durability", &self.durability)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Ascii;

    #[test]
    fn defaults_and_builders() {
        let options = MountOptions::new();
        assert!(!options.is_read_only());
        assert_eq!(options.utc_offset(), None);
        assert_eq!(options.node_limit(), None);
        assert!(!options.is_backup_boot());
        assert_eq!(options.durability(), Durability::Ordered);
        assert_eq!(options.clock().now(), NoClock::TIME);
        assert_eq!(options.code_page().decode(0x82), '\u{E9}');
        let options = options
            .with_code_page(&Ascii)
            .with_node_limit(2)
            .with_durability(Durability::Buffered)
            .backup_boot()
            .with_utc_offset(-300)
            .unwrap();
        assert_eq!(options.code_page().decode(0x82), '\u{F782}');
        assert_eq!(options.node_limit(), Some(2));
        assert_eq!(options.durability(), Durability::Buffered);
        assert!(options.is_backup_boot());
        assert_eq!(options.utc_offset(), Some(-300));
        assert!(MountOptions::new().with_utc_offset(i16::MAX).is_err());
    }
}
