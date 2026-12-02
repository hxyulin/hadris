//! The host tier (`std`): the host's defaults for mounting and
//! reproducible builds and, with `sync`, trees from and to host directories
//! and host files as tree content.
//!
//! Errors are [`PathError`]s that carry the tree path and the host path.
//!
//! ```rust,no_run
//! # #[cfg(feature = "sync")] {
//! use hadris_fs::host::{self, TreeOptions};
//!
//! let options = match host::source_date_epoch()? {
//!     Some(epoch) => TreeOptions::new().with_clamp(epoch),
//!     None => TreeOptions::new(),
//! };
//! let (tree, skipped) = host::read_tree("rootfs", &options)?;
//! assert!(skipped.is_empty());
//! let report = host::write_tree("copy-of-rootfs", &tree)?;
//! for warning in report.warnings() {
//!     eprintln!("{warning}");
//! }
//! # }
//! # Ok::<(), hadris_fs::PathError>(())
//! ```

#[cfg(feature = "sync")]
mod tree;

#[cfg(feature = "sync")]
pub use tree::{OnError, Symlinks, TreeOptions, file, read_tree, write_tree};

use crate::{DateTime, ErrorKind, MountOptions, PathError, SystemClock};

/// `SOURCE_DATE_EPOCH` from the environment, the time reproducible builds
/// pass to `with_time` and `TreeOptions::with_clamp`. `None` when it is
/// not set; [`ErrorKind::InvalidInput`] when it is not a decimal number of
/// seconds.
///
/// # Errors
///
/// Returns [`ErrorKind::InvalidInput`] when the value is not a decimal
/// integer or does not fit the supported [`DateTime`] range.
pub fn source_date_epoch() -> Result<Option<DateTime>, PathError> {
    let Some(value) = std::env::var_os("SOURCE_DATE_EPOCH") else {
        return Ok(None);
    };
    let bad = || {
        PathError::new(
            ErrorKind::InvalidInput,
            "SOURCE_DATE_EPOCH is not a decimal number of seconds",
        )
    };
    let text = value.to_str().ok_or_else(bad)?;
    let digits = text.strip_prefix('-').unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(bad());
    }
    let seconds: i64 = text.parse().map_err(|_| bad())?;
    DateTime::from_unix_seconds(seconds)
        .map(Some)
        .map_err(|_| bad())
}

/// The host's defaults for mounting: [`MountOptions::new`] with
/// [`SystemClock`] and the host's current UTC offset for FAT times, as
/// Windows and Linux vfat assume. Each stays overridable with the `with_`
/// methods.
pub fn mount_options() -> MountOptions {
    static CLOCK: SystemClock = SystemClock;
    let options = MountOptions::new().with_clock(&CLOCK);
    options
        .clone()
        .with_utc_offset(local_utc_offset())
        .unwrap_or(options)
}

/// The host's current offset from UTC in minutes, east positive. 0 when the
/// host cannot tell.
pub fn local_utc_offset() -> i16 {
    #[cfg(any(unix, windows))]
    {
        use crate::Clock;

        time::OffsetDateTime::from_unix_timestamp(SystemClock.now().unix_seconds())
            .ok()
            .and_then(|now| time::UtcOffset::local_offset_at(now).ok())
            .map_or(0, |offset| offset.whole_minutes().clamp(-24 * 60, 24 * 60))
    }
    #[cfg(not(any(unix, windows)))]
    {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_local_offset_is_within_a_day() {
        let offset = local_utc_offset();
        assert!((-24 * 60..=24 * 60).contains(&offset));
        assert_eq!(mount_options().utc_offset(), Some(offset));
    }
}
