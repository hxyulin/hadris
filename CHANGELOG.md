# Changelog

All notable changes to this workspace are documented here.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).
Each published package owns its version and may be released independently.

## [Unreleased]

### Changed

- **hadris-cli:** `fat verify` lists notices, such as a stale exFAT
  `PercentInUse`, separately and no longer fails because of them.

### Fixed

- **hadris-fat:** `FatFs` flushes a renamed file's new directory entry before
  it erases the old one. A power cut during a rename could lose a synced file
  under both names. The embedded driver and exFAT were not affected.
- **hadris-fat:** A FAT rename within one directory gives the new entry a
  short name that differs from the old one when the new name allows it. A power
  cut could leave two entries with the same short name, and repairing that with
  `fsck.fat` 4.2 can damage unrelated files.
- **hadris-storage:** On macOS, `FileDevice` can flush a disk device such as
  `/dev/disk4`. Every flush failed with `Inappropriate ioctl for device`, so
  no filesystem could be written to one.
- **hadris-cli:** `fat create` can write to a block device. It fills the
  device, so `--size` is rejected there.

## [3.0.0-rc.5] - 2026-12-20

The fifth release candidate of the 3.0 API. The 3.x packages move to
`3.0.0-rc.5`. The raw crates `hadris-fat-raw` and `hadris-udf-raw` advance to
`0.3.2` and `0.1.2`.

### Breaking

- **hadris-cli:** A failed command exits with status 3 instead of 1. Status 1
  now means that `verify` found a problem, `udf compare` found a difference or
  `detect` recognized nothing. Invalid arguments still exit with 2.

### Added

- **hadris-apfs:** With the `write` feature, `sync::format` and
  `async_::format` create a new APFS container holding one empty,
  unencrypted, case-sensitive volume on a writable device, configured by
  `ApfsOptions` (label, size, time, seed or explicit UUIDs, and hashed or
  plain directory keys) and returning `Formatted`. The container is the same
  for 512- to 4096-byte device blocks. Block 0 and the checkpoint areas are
  overwritten first so no older checkpoint survives, and the new checkpoint is
  published before block 0 is written last, so an interrupted format never
  leaves a mix of the old and new containers. The result passes Apple's
  `fsck_apfs -n` from 1 MiB to 130 GiB and can be changed through
  `mount_writable`.
  Contributed by Theo Paris (@theoparis) in
  [#369](https://github.com/hxyulin/hadris/pull/369).
- **hadris-apfs:** `ApfsOptions::with_root` takes an `ApfsNode` tree of
  directories, regular files and symbolic links (modes, owners, BSD flags and
  names checked as they are added) and `format` writes it in one pass, with each
  file in one contiguous extent. A file built with `ApfsNode::file_from` takes a
  `FileSource` and is read as the format writes it, so a large tree need not
  fit in memory. A populated container can be filled to capacity, fails with
  `NoSpace` before writing when the tree does not fit, and stays writable
  through `mount_writable`.
  Contributed by Theo Paris (@theoparis) in
  [#369](https://github.com/hxyulin/hadris/pull/369).
- **hadris-apfs:** The opt-in `write` feature adds `ApfsFs::mount_writable`
  and `mount_volume_writable` for experimental existing-volume writes:
  create, mkdir, write/grow, truncate, unlink, rmdir, rename, inode attribute
  changes, fsync and sync. Ordinary mounts remain read-only. The writer
  accepts a restricted 4096-byte, single-volume, unencrypted case-sensitive
  layout, as created by `format` or by macOS. Changed data and metadata are
  copied to free blocks; checkpoint maps and data are flushed before the new
  container superblock is published and flushed. Interrupted writes require
  reopening before further mutations. Superseded data, metadata, bitmap, and
  chunk-info blocks are reclaimed once the new checkpoint is committed.
  Snapshots, clones, compression, encryption, sealing, Fusion, hard links, resource forks, extended attributes
  in their own streams and space managers without an internal pool are rejected
  before writes. Modified images pass Apple's `fsck_apfs -n`; mounting them
  with macOS is not qualified.
  Contributed by Theo Paris (@theoparis) in
  [#369](https://github.com/hxyulin/hadris/pull/369).
- **hadris-storage:** `BlockCache` provides a bounded LRU cache of whole blocks
  for callers that handle device reads and writes themselves.
- **hadris-cli:** `udf info --recording-space` can query a Linux optical drive
  for remaining recording space on supported single-track CD-R and BD-R discs.

### Changed

- **hadris-apfs:** `BTreeNode::fixed_entries` returns an empty value for an
  entry stored without one in a tree that allows it, instead of failing with
  `InputTooSmall`.
- **hadris-cli:** On Windows, CPIO extraction refuses absolute and
  drive-prefixed symlink targets.
- The minimum supported Rust version is 1.89.0.
- GPT and UDF checksums and APFS directory hashes use the `crc` crate.
  The public checksum APIs retain their existing signatures.
- `Guid` uses `uuid` for parsing, formatting, and version 4 generation.
  Its on-disk byte order and accepted text forms are unchanged.
- **hadris-apfs:** The default mount limits retained unpinned metadata and keeps
  nodes pinned by lookups or open handles.
- **hadris-apfs:** `Container::directory_owned_entry_by_key` can look up a
  directory name using the B-tree's on-disk name or hash ordering.
- **hadris-fat:** FAT and exFAT reuse slot and name information when appending
  to dense directories, including FAT long names and hashed short aliases.
- **hadris-fat:** FAT and exFAT remember runs of deleted directory slots to
  reduce metadata reads when subsequent creates reuse them, including after
  deletion and when the directory has more runs than the cache can hold.
- **hadris-fat:** `FatFs::directory_space` and `ExFatFs::directory_space` report
  deleted slots, the largest deleted run, and the unused allocated tail.
- **hadris-ntfs:** With `alloc`, listings reuse validated index blocks and open
  files retain recent unnamed-data extension records.
- **hadris-apfs:** Adjacent file extents with compatible mappings share a device
  read, including encrypted extents with consecutive tweaks.
- **hadris-fat:** Mounted FAT volumes use bounded append planning for dense
  short-name directories. exFAT indexes the current offsets of moved pinned
  entries.
- **hadris-iso:** With `alloc`, mounts retain bounded read checkpoints across
  files and index version choices for directory listings. Rock Ridge caches
  relocation results and builds a bounded hard-link index on demand.
- **hadris-udf:** With `alloc`, mounts retain bounded file entries and read
  checkpoints across files. Standalone and bridge writers encode metadata
  as they write it after validating the layout.
- **hadris-fs:** `FsStats::known_free_blocks` distinguishes an unknown free
  block count from a known zero. Write-once UDF mounts can take a verified
  free block count from the caller's optical drive.
- **hadris-cpio, hadris-storage:** `FinishError` and `StreamDeviceError`
  display the failed operation. The standard source chain reports the
  original context and cause once. Use `error()` for the underlying message.

### Fixed

- **hadris-fs:** Reading a host tree on FreeBSD preserves device major and
  minor numbers.
- **hadris-fs, hadris-cli:** Tree writes and CPIO extraction resolve output
  paths through directory handles and refuse symlink directory components.
- **hadris-macros:** `send_async!` handles method type parameters with
  function bounds that have their own return types.
- **hadris-storage:** `FileDevice` rejects append-mode handles on Linux and
  Android so a block write cannot silently append to the image.
- **hadris-storage:** Windows disk geometry queries wait for pending I/O on
  handles opened for overlapped I/O before releasing their buffers.
- **hadris-apfs:** Snapshot mounts reject dataless, encrypted, deleted, and
  reverted snapshots. Keyed and fully loaded object maps skip mappings pending
  revert. Extended attribute listings report duplicates, and inline
  decompression reports allocation failures.
- **hadris-fs:** Tree export preserves I/O and corruption errors when it probes
  an oversized symlink to determine whether the driver can export it.
- **hadris-ntfs:** Tree exports can skip unsupported Windows links even when
  their targets exceed the buffer limit. LZNT1 reads accept one trailing
  padding byte, validate compression flags and extent VCNs, and reject
  truncated chunks. Index lookup can find an exact match in another tied
  branch when a branch is damaged.
- **hadris-udf:** Write-once volumes report clean when a valid VAT ends the
  recorded image, or unknown when the recording end cannot be established.
- The partition-list example reports stream sizing context once when printing
  the error chain. cpio and storage document how to pass their underlying
  errors to chain formatters.
- **hadris-iso:** Session rewrites update the isohybrid or GRUB2 MBR boot
  address when the default BIOS boot image moves. An unrecognized bootstrap
  prevents the rewrite before any data is written. Rewrites place new data
  after appended extended MBR partitions and identify truncated containers.
- **hadris-iso:** Planning no longer slows quadratically when many names in
  a directory repeat: names cut to the same suffixed candidates share one
  search, so 20,000 names that share a long prefix plan in a tenth of a
  second instead of a minute. The suffixes are unchanged.
  Contributed by Josh Close (@JoshClose) in
  [#377](https://github.com/hxyulin/hadris/pull/377).
- **hadris-iso:** Rock Ridge symlink targets keep the `/` of empty
  components and of roots in the middle of a target, as Linux and
  libarchive read them: `.///file` no longer reads as `./file`.
  Contributed by Josh Close (@JoshClose) in
  [#380](https://github.com/hxyulin/hadris/pull/380).
- **hadris-iso:** In the Rock Ridge tree, `read` fails with the same
  `Corrupt` error as `open` for a file whose system use area or
  continuation areas are malformed, such as a continuation area that loops.
  `readdir` still lists the file.
  Contributed by Josh Close (@JoshClose) in
  [#381](https://github.com/hxyulin/hadris/pull/381).
- **hadris-iso:** `VolumeInfo::id` drops trailing NULs as well as spaces, which
  macOS `hdiutil` pads identifiers with.

## [3.0.0-rc.4] - 2026-11-22

The fourth release candidate of the 3.0 API. The 3.x packages move to
`3.0.0-rc.4` except `hadris-common` and `hadris-macros`, which stay at
`3.0.0-rc.2`. The FAT raw crate advances to `0.3.1`.

### Breaking

- **hadris-io:** The `embedded-io` feature is renamed `embedded-io-07`, after
  the embedded-io and embedded-io-async 0.7 lines its impls use, so a later
  embedded-io release can get its own feature. The unused
  `try_io_result_option!` macro is removed. The crate advances to
  `3.0.0-rc.4`.
- **hadris-storage:** `BlockSize::new` returns `None` unless the size is a
  power of two, as every format needs. The crate advances to `3.0.0-rc.4`.
- **hadris-fs:** `DateTime` equality, ordering and hashing compare only the
  instant, so the same instant recorded with two UTC offsets is equal.
  `utc_offset_minutes` still tells them apart. The crate advances to
  `3.0.0-rc.4`.
- **hadris-fat:** `FatFs::volume_serial` and `ExFatFs::volume_serial` are
  removed; use `info().volume_serial()`, as the embedded drivers already do.
  The read-only embedded exFAT driver's `unmount(self) -> D` is renamed
  `into_inner`, the name every other driver uses for giving the device back
  without a sync. The crate advances to `3.0.0-rc.4`.
- **hadris-part:** `Gpt::set_type` is renamed `set_type_guid`, matching the
  `GptEntry::type_guid` getter. `PartitionFlags` is a Hadris type instead of
  a `bitflags` type, so a `bitflags` major release no longer changes its API.
  It keeps the flag constants, `empty`, `all`, `bits`, `contains`, `|` and
  `&`, adds `from_bits_truncate`, `is_empty`, `union` and `without`, and drops
  the other `bitflags` methods and traits. The crate advances to
  `3.0.0-rc.4`.
- **hadris-iso:** `Preserve` is a Hadris type instead of a `bitflags` type,
  with the same methods as `hadris_part::PartitionFlags`. The crate advances
  to `3.0.0-rc.4`.
- **hadris-udf:** `UdfFs::was_dirty` returns `Option<bool>`, `None` when the
  integrity sequence is empty, damaged or cannot be read, or records an
  integrity type other than open or closed, instead of reporting such a
  volume as clean. A damaged descriptor after a readable one also gives
  `None`; only a zeroed block ends an extent early. The crate advances to `3.0.0-rc.4`.
- **hadris:** Advances to `3.0.0-rc.4` for the re-exported format APIs.

- **hadris-fat:** Embedded FAT listing tokens expire after a removal or
  rename anywhere on the same mount. Open file handles keep their identities.

### Changed

- **hadris-fat-raw:** The new sync and async barrier helpers flush write
  dependencies according to the FAT or exFAT durability policy.

- **hadris-fs:** Drivers can mark a `DirEntry`'s metadata as complete.
  `read_tree` reuses it for files and symlinks, validating partial entries
  of those types with `stat`.
- **hadris-fs:** `read_tree_with_options` can omit symlinks whose targets
  the source driver cannot export, such as Windows junctions.

- **hadris-ntfs:** Symbolic link and junction reparse points appear as
  symlinks. `NtfsFs::read_windows_link` reads the original Windows target.

- **hadris-ntfs:** Directory lookup follows the relevant B-tree branches
  and preserves exact spelling preference among names tied by case folding.

- **hadris-ntfs:** With `alloc`, reads of the most recently opened ordinary
  file reuse its base record and small unnamed non-resident runlists.

- **hadris-ntfs:** Reads decode LZNT1-compressed streams, including units
  split across attribute-list extents.

- **hadris-iso:** `Hybrid::with_grub2_bootstrap` patches the MBR boot code
  with the boot image address GRUB2 expects.

- **hadris-iso:** `Session::export_session` exports a new session to a
  separate device at a caller-chosen disc LBA, reusing old file extents.

- **hadris-apfs:** `ApfsFs::xattrs` lists extended attributes and
  `read_xattr` reads inline and stream-backed values at byte offsets.

- **hadris-apfs:** Opt into stored and zlib `decmpfs` file reads with
  `compression`, or add LZVN and LZFSE with `lzfse`.

- **hadris-apfs:** `ApfsFs::mount_snapshot` mounts an unencrypted volume
  snapshot by name or transaction identifier.

- **hadris-udf:** With `alloc`, read virtual, sparable and metadata
  partitions. Metadata reads can fall back to the mirror.

- **hadris-iso, hadris-udf:** `PreparedIso` and `write_prepared` retain and
  write an ISO layout without planning again. Bridge writing reuses that
  layout and maps its extents into UDF without rebuilding the input tree.
- **hadris-fs:** Tree copies share content and attribute helpers while
  retaining mode-specific cleanup on errors and cancellation.
- **hadris-fat:** Node tables own lifecycle accounting, and allocated and
  embedded FAT drivers share rename phases.
- **hadris-cli:** Extraction uses one execution path with an explicit name
  conversion policy. A failed source-tree traversal leaves the output
  directory uncreated; command-specific error context stays at the command
  boundary.

- **hadris-part:** `Mbr::set_block_count` updates the disk size an MBR checks
  partitions against, allowing partitions to grow onto a larger disk.
- **hadris-fat:** The README states that the drivers do not enforce the
  read-only attribute, as on Linux vfat.
- **hadris-fs:** `Volume::read` documents that a crafted image can make it
  allocate a file's whole declared length.

### Fixed

- **hadris-iso:** `Session::write` with `SessionMode::Rewrite` grows MBR-only
  hybrid partitions when the image grows, preserving existing disk capacity
  when an extended partition ends past the new image.
  Contributed by Daniel Pedigo (@dpedigo) in
  [#356](https://github.com/hxyulin/hadris/pull/356).

- **hadris-storage, hadris-cpio:** `StreamDeviceError` and `FinishError`
  include the failure context in their display messages, including the
  trailer path for cpio trailer writes.

- **hadris-ntfs:** Read-only mounts can recover MFT record zero from
  `$MFTMirr`. `VolumeInfo` reports mirror use, the dirty flag, and
  hibernation status.

- **hadris-iso:** Automatic mounting reports malformed root Rock Ridge data
  through `IsoFs::mount_warning` when it falls back to another namespace.

- **hadris-cli:** cpio extraction retains overwritten hard-link data on the
  destination filesystem and restores it without copying on that filesystem.

- **hadris-fs:** Async tree copy and sync `VolumeGuard::copy_tree` can copy
  lazy files within one volume. `ContentReader::read_at_with_guard` reads
  through an existing guard in either mode.

- **hadris-fat:** FAT directory IDs verify that their slots belong to the
  directory and reject stale IDs after a slot is reused.

- **hadris-fs, hadris-fat:** Guarded async reads mark a volume failed if
  the filesystem panics. Cancelled async FAT and exFAT closes leave their
  open available for retry, and cancelling deferred cleanup keeps the close
  queued.

## [3.0.0-rc.3] - 2026-11-04

The third release candidate of the 3.0 API. The 3.x packages move to
`3.0.0-rc.3`, except `hadris-common` and `hadris-macros`, which have no code
changes and stay at `3.0.0-rc.2`. The raw-format crates advance to
`hadris-fat-raw` `0.3.0`, `hadris-iso-raw` `0.2.0`, `hadris-cpio-raw` `0.2.0`
and `hadris-udf-raw` `0.1.1`.

### Breaking

- **hadris-fat-raw, hadris-fat:** `FatKind::entry_offset` accepts a `u32` cluster
  number, matching the on-disk width, and still returns a `u64` byte offset.
  Every accepted input now fits without arithmetic overflow. The raw crate
  advances to `0.3.0`; `hadris-fat` RC3 uses this new raw dependency line.
- **hadris-iso-raw:** `DirectoryRecord::parse` returns
  `ParseDirectoryRecordError` instead of `()`, distinguishing malformed
  record fields without changing which bytes are accepted. The raw crate
  advances to `0.2.0`; `hadris-iso` advances to `3.0.0-rc.3` for the new
  raw dependency line and re-exported layout identities.
- **hadris-cpio, hadris-cpio-raw:** `Writer::finish` returns
  `FinishError<W>`, retaining the owned output and original `PathError` on
  failure. `NewcHeader::new` no longer takes a boolean; use `new(&fields)`
  for newc and `new_crc(&fields)` for checksum newc. The crates advance to
  `3.0.0-rc.3` and `0.2.0`, respectively.
- **hadris-apfs:** `Container::open` returns `MountError` with the device
  on failure, replacing `try_open`. `NameComparison::new` takes `CaseRule`
  and `NormalizationRule` instead of booleans. The preview advances to
  `3.0.0-rc.3`.
- **hadris:** Advances to `3.0.0-rc.3` for the re-exported format APIs.
- **hadris-fat:** `CacheOptions::with_directory_hint(bool)` becomes
  `with_directory_hint()` to enable the hint and `without_directory_hint()`
  to disable it. Other cache bounds are unchanged. The crate advances to
  `3.0.0-rc.3` for this API change.
- **hadris-storage:** `sync::StreamDevice::{new, new_growable}` and
  `async_::StreamDevice::new` return `StreamDeviceError<T, T::Error>` on
  failure, retaining the stream instead of dropping it. Use `into_parts()`
  to recover the error and stream, or `into_error()` to discard the stream
  and propagate `hadris_io::Error<T::Error>`. The crate advances to
  `3.0.0-rc.3` for this API change.
- **hadris-fs:** Async `copy_tree` now takes `&Volume<F>` rather than
  `&mut F` and requires pointer-sized atomics, so cancelled copies queue
  their file closes and pin releases for the next volume operation.
  Async FAT/exFAT tree writers consequently require pointer-sized atomics;
  sync tree writers and raw formatting retain their existing target support.
  Copying a tree that `read_tree` read from the destination volume itself
  returns `Unsupported` before writing, instead of waiting forever on the
  volume.
- **hadris-iso, hadris-udf, hadris-cpio:** The writers moved from `alloc`
  to a new default `write` feature, so `alloc` now only means a heap. In
  hadris-iso, `write` adds `plan`, `{sync, async_}::{write, Session}` and
  `IsoOptions` with its option types, and only it pulls in `hadris-part`.
  In hadris-udf, `write` adds `plan`, `{sync, async_}::write` and
  `UdfOptions`, and a new `bridge` feature (off by default) adds
  `plan_bridge` and `write_bridge`. Only `bridge` pulls in `hadris-iso`.
  In hadris-cpio, `write` adds `plan` and `{sync, async_}::{write, Writer,
  EntryWriter}`, while `read_tree` and `normalize_path` stay on `alloc`.
  A reader built with `alloc` no longer compiles any writer. Builds with
  `default-features = false` that write add `write`, or `bridge` for the
  bridge writer.
- **hadris:** `write` now enables the ISO 9660, UDF (with the bridge) and
  cpio writers of the enabled formats as well as FAT formatting.
- **hadris-fs:** `FuseOnError` is removed; the crate advances to
  `3.0.0-rc.3` for this intentional API break.
- **hadris-io, hadris-fs:** The `local` modules are merged into `async_`.
  `hadris_io::async_::{Read, Write, Seek}` and `hadris_fs::async_::FileSystem`
  no longer have `Send` supertraits or return `Send` futures, so they serve
  non-`Send` devices and streams, and there is one `async_::Volume`, `File`,
  `ReadDir` and `WalkDir`. The futures of a concrete filesystem or stream are
  still `Send` whenever its device is, so `Volume<IsoFs<D>>` over a `Send`
  device can be spawned as before. Code generic over the filesystem that
  needs `Send` futures bounds on the new `hadris_fs::async_::SendFileSystem`,
  which every format implements for `SendBlockDevice` devices, and shares it
  through `SendVolume<F>`, a `Volume` over `Sendable::new(fs)`. Async `read_tree`
  takes a `SendVolume`. `MaybeSend` is removed. Replace `hadris_fs::local::`
  and `hadris_io::local::` with `async_::`. `hadris-io` advances to
  `3.0.0-rc.3` for these intentional API removals.

### Added

- **hadris-ntfs:** `NtfsFs::info()` returns an owned `VolumeInfo` snapshot
  of the boot-sector geometry and serial number without I/O. Existing
  geometry getters remain available.
- **hadris-fat:** FAT and exFAT volume labels implement `FromStr`; FAT
  volume labels also implement `Display`.
- **hadris-fat-raw:** `LayoutError` implements `Display` and
  `core::error::Error`.
- **hadris-part:** `PartitionName` implements `FromStr`; `MbrType`
  implements `LowerHex` and `UpperHex`, including numeric formatting flags.
- **hadris-udf, hadris-udf-raw:** `UdfRevision` and little-endian integer
  fields support standard conversions to and from their integer values.
- **hadris-cpio:** `Entry::is_empty()` reports whether an entry stores no data.
- **hadris-apfs:** `Detail::from_code` and conversion into `DetailCode`
  match the detail-code APIs of the other format crates.
- **hadris-fs:** `Name::is_empty()` and `Debug` for `VolumeGuard` without
  requiring the filesystem to implement `Debug`.
- **hadris-storage:** `Debug` for async `Operation` without requiring the
  device or its operation state to implement `Debug`.
- **hadris-fs:** `async_::SendFileSystem`, `async_::Sendable` and
  `async_::SendVolume`. Every format's `SendFileSystem` impl forwards every
  method, including writes and `resolve`, where the old `Send` tier of ISO,
  UDF, NTFS and APFS forwarded only reads.
- **hadris-io:** `FromEmbedded` implements the `async_` traits over
  `embedded-io-async`.
- **hadris-fs, hadris-fat, hadris-fat-raw:** `Durability::{Ordered, Buffered}`
  and `MountOptions::with_durability` select FAT/exFAT persistence ordering
  at runtime; embedded FAT exposes the same setter on `embedded::Options`,
  and raw `Fat`/`ExFat` states have matching builders. Ordered remains the
  default. Buffered skips dependency barriers while retaining explicit
  synchronization, dirty-marker ordering and ownership validation. A crash
  before or during buffered synchronization can corrupt the filesystem.

- **hadris-apfs:** `Container::filesystem_records(volume, id, record_type)`
  returns one object's records of one type in key order, descending the
  filesystem tree by key instead of walking every leaf.
  `Container::read_apfs_blocks` reads consecutive container blocks in one
  call, and `NameComparison`, `VolumeSuperblock::name_comparison` and
  `VolumeSuperblock::is_normalization_insensitive` expose how a volume
  compares directory entry names.

### Changed

- **CI:** Clippy checks the workspace for macOS, Windows and FreeBSD as well
  as Linux. Every library feature tier is linted independently, including
  no-std configurations.
- **Workspace:** Clippy checks unsafe safety comments and the `# Safety`,
  `# Errors` and `# Panics` documentation sections in every workspace member.
  Public fallible APIs document their failure conditions and partial effects.
- **hadris-fat, hadris-part, hadris-iso, hadris-udf, hadris-cpio,
  hadris-ntfs, hadris-apfs:** Public APIs document failure, partial-output,
  and ownership contracts. Discarding consuming option and cache builders
  now warns where the configuration would otherwise be lost.
- **hadris-cpio:** Async documentation now describes support for non-`Send`
  streams and caller-provided name storage.
- **hadris-ntfs:** Attribute and mapping-pair decoders implement
  `FusedIterator`, matching their existing behavior after an error.
- **hadris-fs:** `async-lock` is now only a dependency of `async` builds on
  targets with pointer-sized atomics, so sync-only `alloc` builds no longer
  compile it or `event-listener`.
- **hadris-apfs:** Directory, inode, extent and size queries descend the
  filesystem tree by key, and object-map lookups (`object_map_lookup`,
  `volume_superblocks`, `resolve_volume_object`) descend the object map the
  same way, so they read only the nodes whose key range can hold the records
  they want. Mounting no longer walks and indexes the whole filesystem tree:
  `ApfsFs` reads a node's inode, directory entries, extents and symlink
  target when an operation first needs them and keeps them for the nodes in
  use. `MountOptions::with_node_limit` therefore caps how many nodes are held
  and an operation that needs one more fails with `LimitExceeded`, while
  `forget` drops a node's records. Because a record is checked when its node
  is read, damage that the mount found while indexing now surfaces through
  `stat`, `read`, `open` and `readlink` instead of at mount, and a damaged
  entry is still listed with the type its directory record holds. File reads
  check their stream's extents once, read only the range asked for and read
  whole runs per device call; `read_extents_at` and
  `read_volume_extents_at` now document that the extents they are given are
  sorted by logical address and do not overlap. Listing a directory reads
  each child's inode and extents without holding them, so a listing neither
  fills the node limit nor keeps every listed child's records.

- **hadris-storage:** The async adapters report the same error messages and
  locations as the sync ones for out-of-range block requests, buffers that
  are not whole blocks, unaligned partitions, `ByteView` byte ranges past
  the end of the device and writes to a read-only `MemDevice`.

- **hadris-io:** The `hadris-macros` proc-macro is built only with the
  `sync` or `async` feature, and the unused `bytemuck` dependency is gone.

### Fixed

- **hadris-apfs:** The root inode identifier is checked at compile time,
  removing a runtime `unwrap` from `ApfsFs::root`.
- **hadris-fat-raw:** FAT layout sizing rejects zero dimensions and FAT
  copies that exceed the available sectors without panicking or reporting
  an invalid layout.
- **hadris-cpio-raw:** `OdcHeader::max` saturates at `u64::MAX` for octal
  widths above 21 digits instead of overflowing its shift.
- **hadris-udf:** Writers reject unsupported raw revisions before touching
  the output, with `Detail::Revision`. Supported revisions remain 1.02,
  1.50, 2.00, and 2.01; 2.50 and 2.60 keep `Detail::PartitionMap`, and
  other revisions at or above 2.50 report `Detail::Revision`.
- **hadris-apfs:** `ApfsError` implements `core::error::Error` without
  requiring `std`.
- **hadris-fat, hadris-fat-raw:** FAT/exFAT flush dependencies before
  publishing directory entries and file sizes, linking new allocation runs,
  and releasing clusters. exFAT entry-set blocks have durability barriers,
  and interrupted dirty-marker flushes are retried. This adds flush latency
  to metadata operations; `close` may flush preceding data but still needs
  `fsync` or `sync` to make its metadata durable. Multi-block updates remain
  non-atomic after power loss, and persistent recovery is not implemented.

- **hadris-fat:** Validate exFAT allocation ownership before the first mutation
  of a mount. Corrupt `NoFatChain` lengths that overlap fully allocated neighbors
  now fail with `Corrupt` before truncation, unlink, replacing rename or writes
  can free or overwrite another owner's clusters. Validation includes nested
  directories, FAT chains, system files and vendor allocations, uses bounded
  temporary scratch, and caches the result across dirty nodes and recovery.
- **hadris-fat-raw:** Add sync/async `exfat::io::check_allocations`, reusing the
  checker's windowed ownership walk without changing the device.
- **hadris-iso:** Sessions retain newly written El Torito catalogs across
  successive writes and update every boot entry in catalogs larger than 16 KiB.
  Malformed catalogs beyond the reader limit now fail instead of being truncated.
  The 1024-entry limit counts boot entries rather than 32-byte records, so
  catalogs the writer produces with up to 1024 entries read back. Plans with
  more entries fail with `LimitExceeded` and `Detail::BootCatalog`.
- **hadris-iso:** Editing sessions preserve hard links for empty files,
  symlinks and special nodes, and accept long Rock Ridge symlink targets
  supported by the reader and writer.

- **hadris-fat:** Reject invalid formatter sector sizes before arithmetic, including
  zero, without modifying the device.
- **hadris-iso:** Preserve literal semicolon names in ISO 9660:1999 enhanced
  trees during listing and lookup instead of interpreting them as versions.
- **hadris-cli:** Selected cpio hard links retain data from earlier
  unselected entries, including stdin archives. Data is retained in closed
  temporary files only while no extracted name holds it, so archives with
  many hard link groups no longer exhaust file descriptors or temporary
  storage.
- **hadris-fs:** Host tree extraction finalizes directory permissions and
  times after deferred symlinks; `create_dir_all` follows the configured
  symlink resolution policy.

- **hadris-apfs:** Name comparison folds case and canonical decomposition as
  the volume's flags ask, following the default case algorithms of the
  Unicode Standard. A name spelled with a combining accent finds the entry
  stored in precomposed form on a volume that sets
  `APFS_INCOMPAT_CASE_INSENSITIVE` or `APFS_INCOMPAT_NORMALIZATION_INSENSITIVE`
  (a case-insensitive volume is always normalization-insensitive), and case
  folding matches
  Unicode's for the Greek final sigma, the sharp s and other characters,
  where lowercasing alone did not. Apple's own tables are not published, so
  names that differ only where the tables disagree may still not match. The
  comparison builds on `icu_casemap` and `icu_normalizer`, both without
  `std`, enabled by the `alloc` feature.

- **hadris-apfs:** An inode whose `INO_EXT_TYPE_DSTREAM` field is truncated,
  or too short to hold a `j_dstream_t`, is now reported as damaged instead of
  recording no size. Such a file was sized from its extents and read
  successfully with the wrong length; `stat`, `read`, `open` and `readlink`
  on it fail with `Corrupt`.

- **hadris-storage:** The sync `Partition` rejects a request past the end
  of the device (its `block_count` for reads, `max_block_count` for
  writes) with `InvalidInput` before it reaches the device, as the async
  `Partition` already did.

- **hadris-cli:** `hadris iso` and `hadris udf` errors include their
  cause, such as the OS error when an image cannot be opened, as
  `hadris fat` and `hadris cpio` already did.

- **hadris-udf:** The standalone and bridge writers end the file set
  descriptor sequence with a Terminating Descriptor in the block after the
  File Set Descriptor, and the logical volume descriptor's file set extent
  covers both. pycdlib logged `Missing UDF File Set Terminator` for bridge
  images. The root directory and everything after it move one block later
  in the partition.

### Security

- **hadris-cli:** The lockfile uses `ctutils` 0.4.4, fixing
  RUSTSEC-2026-0385 (non-constant-time mask generation) in the APFS
  key-derivation dependencies for `cargo install --locked` builds.

## [3.0.0-rc.2] - 2026-10-15

The second release candidate of the 3.0 API. All 3.x packages, including
`hadris-common`, `hadris-macros` and the unified CLI, now use `3.0.0-rc.2`.
The raw-format crates retain independent versions: `hadris-fat-raw` is
`0.2.0`, and the new ISO, UDF and CPIO raw crates start at `0.1.0`.

### Breaking

- **Async device API:** Promote the poll-based contract into `hadris-storage`.
  One `BlockDevice` implementation supports local operations and automatically
  supplies `SendBlockDevice` when the device and operation state are Send.
  References, partitions, memory devices, caches, read-ahead and byte views use
  the common contract. Poll-native streams have `StreamDevice`; synchronous
  streams use explicit `BlockingStream`. The older async-stream adapters,
  first kept in `legacy_async`/`legacy_local`, are removed (see below).
  Custom async devices must migrate to poll hooks. Cancellation must be safe
  before I/O starts and must not panic.

- **Format APIs:** FAT/exFAT (hosted and embedded), ISO, UDF, NTFS, APFS,
  partition tables and umbrella detection/opening use the common device
  contract. Each driver supports local devices and conditional Send futures
  through one filesystem type. `async_` is canonical; the `r#async` alias is
  removed (see below). CPIO adopts the naming convention while retaining its
  existing byte-stream contract. Lazy tree-content sources retain their Send
  requirements.

- **All crates (breaking):** `async_` is the only name of the async mode
  module. The `r#async` aliases of `async_` are removed from `hadris-io`,
  `hadris-storage`, `hadris-fs`, `hadris`, `hadris-fat` (including
  `exfat`, `embedded` and `exfat::embedded`), `hadris-fat-raw` (`io` and
  `exfat::io`), `hadris-part`, `hadris-ntfs`, `hadris-apfs`, `hadris-iso`,
  `hadris-udf` and `hadris-cpio`. Replace `r#async::` with `async_::`.

- **hadris-storage, hadris-fat-raw (breaking):** The `local` aliases of
  `async_` are removed; `hadris_storage::local`, `hadris_fat_raw::io::local`
  and `hadris_fat_raw::exfat::io::local` were the same items as `async_`,
  which already accepts devices whose futures are not `Send`. `local` now
  always names a separate contract without `Send` bounds, in `hadris-io`
  and `hadris-fs` only.

- **hadris-storage (breaking):** The `legacy_async` and `legacy_local`
  modules are removed. No driver accepted their `BlockDevice` traits;
  implement the poll-based `async_::BlockDevice` or `async_::Stream`, or
  bridge a synchronous stream with `BlockingStream`.

- **Features (breaking):** `hadris-apfs` drops its `read` feature (it was
  on by default); the readers need only `sync` or `async`, and the
  umbrella no longer forwards `hadris-apfs/read`. `hadris-iso` drops
  `cache`: `CacheOptions`, `IsoFs::with_cache` and `IsoFs::clear_cache`
  need only `alloc`. `hadris-fs` and `hadris-iso` drop `async-local`;
  `async` already enabled `hadris_fs::local`, and builds on the same
  targets.

- **hadris-fs (breaking):** The `contract` feature is renamed
  `unstable-contract`. The driver contract kit (`contract::check`,
  `contract::check_read_only`, `ContractViolation`) is outside semver and
  hidden from the rendered docs; enable it in dev-dependencies only.

- **tracing (breaking):** `tracing` no longer implies `std` in any crate,
  and the `tracing` dependency is built without its default features, so
  `no_std` builds can trace (the `tracing` crate needs a global allocator
  there). `std` turns on `tracing/std`. Builds that relied on `tracing` for
  `std` must enable `std` themselves.

- **hadris-io, hadris (breaking):** `Error<E>` is no longer `Copy`; it
  stays `Clone` when `E` is. A `Copy` impl would have frozen every private
  field to `Copy` for all of 3.x. `hadris::Candidate` and
  `hadris::Detection`, which hold an `Error<Infallible>`, are `Clone` but
  no longer `Copy`. Call `.clone()` where an error was copied.

- **hadris-fs (breaking):** `MountOptions` is no longer `Copy`; it stays
  `Clone`, so later options can own their values. Clone it to mount more
  than once with the same options. Its rustdoc now lists which driver
  honours which option.

- **hadris-fs, hadris-part, hadris-fat (breaking for hadris-fat's
  dependencies):** `Guid` and `GuidParseError` move from `hadris-part` to
  `hadris-fs`, the stable base. `hadris_part::{Guid, GuidParseError}` and
  `hadris_fat::exfat::Guid` re-export them, so every path and method stays
  the same; `Guid::random` needs the `std` feature of `hadris-fs`, which
  `std` of `hadris-part` and `hadris-fat` enables. `hadris-fat` no longer
  depends on `hadris-part`, so a FAT build no longer compiles the
  partition crate and a `hadris-part` major release is not a `hadris-fat`
  one.

- **hadris-fs (breaking):** `Attributes` is a hand-written
  `#[repr(transparent)]` newtype over `u32` instead of a `bitflags` type,
  so `bitflags` is no longer part of the `hadris-fs` API. It keeps `NONE`,
  `READ_ONLY`, `HIDDEN`, `SYSTEM`, `ARCHIVE`, `contains`, `union`,
  `without`, `is_empty`, `bits`, `from_bits_truncate`, `|`, `|=`, `&` and
  `&=`, and its `Debug` output still names the flags. The rest of the
  `bitflags` surface is gone: use `NONE` for `empty()`, and
  `from_bits_truncate` for `from_bits` and `from_bits_retain`.

- **hadris-common (breaking):** The crate is internal: it keeps a 3.x
  version but is exempt from semver, so a 3.y minor release may break it
  and users pin it with `~3.0`. The raw crates' public layout fields use its
  integers; no stable 3.x crate exposes its types. It keeps only `U16`, `U32`
  and `U64` with inherent `new`, `get` and `set`, the `Endianness` trait
  and `LittleEndian`. Removed, all without users: the `zerocopy`
  re-exports `U16Le` through `I64Be` and the `zerocopy` dependency, `U24`,
  `BigEndian`, `NativeEndian`, the `Endian` trait, `Endianness::is_le`,
  `get_u24` and `set_u24`, and `align_up`.

- **hadris (breaking):** The APFS preview is no longer part of the stable
  `detect` feature. `AnyFs::Apfs`, APFS mounting in `open`,
  `open_partition` and `host::open`, and the APFS damage check in `detect`
  need `unstable-apfs`, and `detect` no longer depends on `hadris-apfs`.
  Without `unstable-apfs`, `detect` still lists an APFS container as
  `ImageFormat::Apfs` from its `NXSB` signature, with no damage, and `open`
  fails on it with `NotRecognized` and message `"apfs"`, as it does for
  NTFS. Enable `unstable-apfs` to keep mounting APFS through `open`.
  `AnyFs` is `#[non_exhaustive]`, so the variant returns without a break
  when APFS is stable.

- **Raw crate re-exports (breaking):** `hadris-iso`, `hadris-udf` and
  `hadris-cpio` no longer re-export their whole 0.x raw crate, which made
  every breaking raw release a breaking change of the 3.x driver.
  `hadris_iso::raw` keeps only `VolumeDescriptor`, `BootSectionEntry` and
  the types of their fields and methods (the descriptors,
  `VolumeDescriptorHeader`, `DescriptorType`, `RootDirectoryRecord`,
  `DirectoryRecordHeader`, `FileFlags`, `DecDateTime`, `DirDateTime`,
  `IsoStr`, `U16Both`, `U32Both`, `U16Le`, `U32Le` and `U32Be`).
  `hadris_udf::raw` and `hadris_cpio::raw` are removed. Depend on
  `hadris-iso-raw`, `hadris-udf-raw` or `hadris-cpio-raw` for the other
  layouts and codecs. `hadris-fat` also re-exports `RootLocation` and
  `ChainError`, which `Geometry::root` and `FatKind::next` return. The items
  each driver re-exports are frozen for its 3.x series, as
  `website/docs/stability.md` lists; `scripts/check-non-exhaustive.py`
  rejects wholesale raw re-exports.

- **hadris-iso-raw, hadris-udf-raw, hadris-cpio-raw (breaking):** Each item
  has one path, at the crate root. The `raw` module that duplicated every
  item (`hadris_iso_raw::raw::DirectoryRecord` and
  `hadris_iso_raw::DirectoryRecord`) is removed.

- **A panic fails the `Volume`:** a panic during a call on a sync or async
  `Volume`, in the driver, the device or code holding its `lock()` guard,
  used to be ignored, leaving later calls to run on a driver left
  mid-change. The volume now fails for good: every later path and handle
  call returns kind `Io` with the new `hadris_fs::Detail::VolumeFailed`,
  calls queued by dropped handles are discarded, `lock()` now returns a
  `FsResult` and fails with `VolumeFailed` too instead of panicking, and the
  new `Volume::is_failed` tells. `into_inner` still gives the filesystem
  back. The async volume detects the panic without `std` too.

- **Embedded FAT (breaking):** `Node` and `Entry` carry the mount's
  lifetime, as `File` does: they are `Node<'mount>` and `Entry<'a, 'mount>`,
  and `open_node` refuses a node of another mount with `InvalidHandle`.

- **CLI (`hadris cpio extract`), breaking:** Setuid, setgid and sticky bits
  are dropped by default; `--preserve-special-bits` keeps them.

- **hadris-part (breaking):** `Disk::partition` takes the slot the `Gpt` and
  `Mbr` edit methods and `Gpt::add` use, instead of counting the listed
  partitions; an empty slot or the MBR extended partition gives `None`.
  `Partition::index` is renamed to `Partition::slot`. Callers that indexed
  past an empty GPT slot or an MBR extended partition must pass the slot.

- **hadris-storage (breaking):** `Cache::finish` returns
  `Result<D, (Cache<D>, Error<D::Error>)>` in every mode. A failed flush hands
  the cache back with its unwritten dirty blocks instead of dropping them with
  the device. Callers that used `?` map the error first, for example
  `.map_err(|(_, error)| error)?`.

### Added

- **hadris-cpio-raw:** Extracted the existing on-disk layouts and I/O-free
  codecs into an independently versioned, allocation-free `no_std` crate.
  `hadris-cpio` uses the same implementation; `hadris_cpio::raw` is
  removed (see the raw crate re-export entry under Breaking).
  The driver advances to `3.0.0-rc.2` for the crate-boundary change.

- **hadris-udf-raw:** Extracted the existing on-disk layouts and I/O-free
  codecs into an independently versioned, allocation-free `no_std` crate.
  `hadris-udf` uses the same implementation; `hadris_udf::raw` is
  removed (see the raw crate re-export entry under Breaking).
  The driver advances to `3.0.0-rc.2` for the crate-boundary change.

- **hadris-iso-raw:** Extracted the existing on-disk layouts and I/O-free
  codecs into an independently versioned, allocation-free `no_std` crate.
  `hadris-iso` uses the same implementation; `hadris_iso::raw` keeps a
  subset (see the raw crate re-export entry under Breaking).
  The driver advances to `3.0.0-rc.2` for the crate-boundary change.

- **Partition-aware open:** `hadris::sync::open_partition` and
  `hadris::async_::open_partition` read the MBR or GPT of a device and mount
  the partition a `hadris::Select` names (`Index(slot)`, `Guid(guid)` or
  `First`), returning an `AnyFs` over the partition's window and the device
  on failure. `detect_partitions` returns each partition with the
  `Detection` of its contents. The `detect` feature now enables `part`.

- **`AnyFs` format extras:** `AnyFs::extents`, `AnyFs::volume_serial` and
  `AnyFs::set_label` dispatch to the drivers that have them and fail with
  `Unsupported` elsewhere. `FatFs::volume_serial` and `ExFatFs::volume_serial`
  return the boot sector's serial number.

- **CLI:** Top-level `hadris ls`, `cat`, `extract` and `stat` mount any
  filesystem `hadris detect` finds, on a whole image, its first partition
  holding one, or the partition `--partition` names. The `fat`, `iso` and
  `udf` read commands take `--partition` and `--offset`. `hadris fat` finds
  FAT and exFAT through `detect` instead of reading the boot sector itself,
  and `--backup-boot` mounts from the backup boot sector of a volume whose
  primary one is damaged. `fat info` reads the boot sector through the
  mounted volume.

- **hadris-fs shared tier:** `Volume` gains `read`, `write` and `exists` as
  in `std::fs`, `walk`, a depth-first `WalkDir` that yields each entry with
  its path and ends at a directory loop with `Corrupt`, and `open_node`,
  which opens an entry a `ReadDir` or `WalkDir` listed by looking its name
  up in its directory and fails with `NotFound` once the name leads
  elsewhere (`ReadDir::open` is the shorthand). `File` gains `read_at`,
  `write_at` and `set_attr`. `OpenOptions::with_attr` sets the initial
  attributes of a file the open creates, in `Volume::open` and the embedded
  FAT `open`, which previously created every file with default attributes.
  `read_tree` takes the metadata of directories and special files from the
  listing instead of a `lookup` and `stat` per entry; files and symlinks
  are still looked up and stated, so an entry a driver lists as damaged
  fails with `Corrupt`. `Volume::read` treats the reported length as a hint,
  so a damaged image claiming a huge file cannot abort the process. All are in
  every mode.

- **hadris-storage:** `BlockDevice::physical_block_size` (sync and async)
  reports the media's write unit and defaults to `block_size`. `&mut`,
  `Box`, `Cache`, `ReadAhead`, `ReadOnly` and `Partition` forward it, and
  `host::FileDevice` reads it from the OS on Linux, macOS and FreeBSD, with
  `FileDevice::with_physical_block_size` to set it for an image.

- **Partition tables:** `Gpt::relocate_backup(block_count)` moves the backup
  header and entry array to the end of a grown disk and moves the last
  usable block with them, byte for byte as `sgdisk -e` does.
  `Gpt::set_entry_count(n)` resizes the entry arrays and the usable area as
  `sgdisk --resize-table` does, and fails without changes when the arrays
  would cover a partition, drop a used slot or pass the 64 MiB array
  `read` accepts. Counts below 128 are accepted, as sgdisk does, though
  UEFI asks for at least 16 KiB of entries. `Hybrid::gpt_mut()` edits the
  GPT of a hybrid table, and `Hybrid::mirror()` returns the `HybridMbr`
  that rebuilds its MBR, so hybrids written by `sgdisk -h` round-trip.

- **exFAT Volume GUID:** `ExFatFs::volume_guid()` reads the root
  directory's Volume GUID entry (0xA0), and `set_volume_guid` writes,
  replaces or removes it with its `SetChecksum`. The GUID is stored as the
  Microsoft `GUID` structure (mixed-endian, `Guid::to_bytes`), as Windows
  writes it; exfatprogs 1.2 `tune.exfat` parses and prints the same 16
  bytes in raw order, so its text form differs in the first three groups. `format` and `write` now write a Volume GUID derived
  from the seed, or the time without one, so output stays reproducible;
  `ExFatOptions::with_volume_guid` sets it or, with `None`, leaves it out.
  `hadris_fat::exfat::Guid` is `hadris_fs::Guid`.

- **Embedded FAT:** New `set_label`, `set_volume_serial`, `extents` and
  `stat` (by `File`) match the hosted `FatFs` methods.

- **ISO 9660 verification:** Add 13 Kani proofs for byte-order fields, path
  table and directory record layout, directory and descriptor dates, SUSP
  entry walking, the El Torito validation checksum, the boot info table
  checksum, and file identifier versions and d-characters. A daily scheduled
  workflow runs them; the FAT/exFAT and ISO proof stages now share
  `scripts/verify-proofs.py`, which replaces `scripts/verify-fat.py`.

- **ISO raw codecs:** Add `BootInfoTable::word_sum`, the zero-padded word sum
  a boot information table records. The writer now uses it.

- **FAT/exFAT verification:** Add 25 Kani proofs for entry codecs, boot geometry,
  formatter bounds, allocation, names, timestamps and checksums. A daily
  scheduled workflow runs the pinned verifier and retains per-proof reports;
  PR checks validate the proof inventory and runner without executing proofs.

- **hadris:** `AnyFs::image_format` reports the format of the mounted
  filesystem, so callers can dispatch to a format's own API without matching
  every variant.

- **hadris:** `sync::format` and `async_::format` (with `detect`, `alloc` and
  `write`) write an empty FAT, exFAT or UDF volume to a device from a
  `FormatOptions`, the counterpart of `open`. They return `PathError`; call
  the format's own function for its result, such as the FAT geometry.

- **hadris:** `host::open_with(path, options)` detects and mounts an image
  file with the caller's `MountOptions`, opening the file for writing unless
  the options are read-only. `host::open` is `open_with` with
  `mount_options().read_only()`.

- **hadris-cpio:** `normalize_path` names an entry as `read_tree` places it
  (leading `/` and `./` removed, repeated and trailing `/` dropped, `None` for
  the root), so stream readers can follow the same rule.

- **hadris-fat:** `FatFs::mark_clean`, `ExFatFs::mark_clean` and the embedded
  `Fat::mark_clean` have the next sync mark a volume clean that was dirty at
  mount (or, on FAT, that recovery left dirty), for use after `check` found
  it clean, as `fsck.fat -a` and `fsck.exfat` do for the dirty flag. They fail
  with `ReadOnly` on a read-only mount. `hadris-fat-raw` adds
  `io::Fat::mark_clean` and `exfat::io::ExFat::mark_clean`; `was_dirty` still
  reports what mount saw.

- **hadris-io:** `&[u8]` implements `Read`, reading from its front, and with
  `alloc` `Vec<u8>` implements `Write`, appending, in every mode, as `std` and
  `embedded-io` do. The crate docs claimed both traits for `Vec<u8>`; they now
  say what is implemented.

- **hadris-storage:** `ReadOnly<D>` over a block device is a block device in
  every mode: not writable, so drivers mount it read-only, with reads passed
  through and writes refused with `ReadOnly` before they reach the device.

- **hadris-storage:** The synchronous `StreamDevice::new_growable` wraps a
  stream that can be extended past its end: when it accepts writes,
  `max_block_count` is unbounded and writes past the end grow the device,
  as `BlockingStream::new_growable` already allowed in async mode.

- **hadris-storage:** `Cache::capacity` and `Cache::get_mut` in every mode,
  matching `ReadAhead`. `get_mut` drops clean cached blocks so later reads
  see changes made through it; dirty blocks stay. `CacheOperation` and
  `ReadAheadOperation` implement `Debug`.

- **hadris-storage:** `host::FileDevice::get_ref` and `get_mut` borrow the
  file.

### Changed

- **hadris-fs:** `async` enables both the local filesystem contract/handles and
  the stronger Send contract. The `async-local` feature is dropped (see
  the features entry under Breaking).

- **Release candidates:** Advance the affected 3.x core/block packages to
  `3.0.0-rc.2` and `hadris-fat-raw` to `0.2.0` for the device-contract break.
  Replace the temporary async device experiment with production regression
  tests and CI coverage on Rust 1.88 and 1.97.1.

- **Release:** Joint releases that include the umbrella crate now create a
  workspace `v<version>` tag and GitHub release alongside the per-crate
  releases, with shared notes and pre-release status for release
  candidates.

- **Release:** Release events rebuild documentation from `main` so tagged
  releases respect the GitHub Pages environment's branch deployment policy.

- **Docs:** Current crate READMEs, installation and migration recipes, and the
  documentation site describe RC2, with corrected feature and local/Send
  support summaries.

- **Docs:** The V3 migration guide describes RC2 local filesystem support,
  conditional Send guarantees and explicit stream adapters.

- **Docs:** Correct remaining async migration documentation and firmware
  example imports; clarify local/Send tiers, operation-state bounds and
  poll-buffer safety. Add umbrella detection/opening regressions for local
  devices and non-Send state, and include the umbrella in the dual-toolchain
  async contract CI job.

- **Docs:** Installation guides and the README name 3.0.0-rc.1 as the
  latest published release candidate.

- **Host tier without `sync`:** `hadris_storage::host::FileDevice` needs
  only `std` and implements `async_::BlockDevice` with `async` alone, so a
  `std,async` build has a host file device. `hadris_fs::host` needs only
  `std`; `mount_options`, `local_utc_offset` and `source_date_epoch` no
  longer need `sync`, while `file`, `read_tree` and `write_tree` still do.
  `hadris-fs` `sync` and `async` forward to `hadris-storage`.

- **hadris-fs dependencies:** `hadris-storage` is an optional dependency
  enabled by `std`, so `hadris-fat-raw` and `hadris-iso-raw` without `std`
  no longer pull in `hadris-storage`.

- **hadris-apfs, hadris-ntfs:** The preview crates keep 3.x version
  numbers but are outside the 3.x stability promise: a 3.y minor release
  may break their native API, and patch releases stay compatible. Pin them
  with `~3.0` to take only compatible updates. Everything the
  `unstable-ntfs` and `unstable-apfs` features of `hadris` add is outside
  semver and may change in any `hadris` release.

- **`PathError` keeps its paths in `std::io::Error`:** converting a
  `PathError` whose source is an `std::io::Error` now wraps it instead of
  returning the source, so host failures propagated with `?` keep the tree
  and host paths in `Display` and in the payload. `raw_os_error()` of the
  converted error is now `None`; downcast `get_ref()` to `PathError` and use
  the new `PathError::raw_os_error()`.

- **`std::io::Error` conversion keeps the context:** `Error<E>` (and
  `MountError`) converted to `std::io::Error` no longer drops the kind,
  message, location and detail when a device error is present. The device
  `io::Error` comes back as itself only when the `Error<E>` adds nothing to
  it; otherwise the result has the mapped kind (`Io` takes the device
  error's kind), the `Error<E>` as its payload and the device error as its
  `source()`. `raw_os_error()` of such a converted error is now `None`; read
  the code from `source()` downcast to `std::io::Error`, or from
  `device_error()` before converting.

- **FAT/exFAT format:** Without `with_alignment`, the FAT data region and
  the exFAT FAT and cluster heap are aligned to the device's physical block
  size when it is larger than a sector. FAT measures this alignment from the
  disk start, counting the partition offset, and skips it when
  `with_reserved_sectors` is set; exFAT measures it from the volume start,
  so a partition whose offset is not a multiple of the physical block size
  stays misaligned. Devices whose physical block size equals their logical
  one format as before.

- **Embedded FAT:** `rename` replaces an existing target as the hosted
  `FatFs::rename` does (a file by a file, an empty directory by a
  directory) instead of failing with `AlreadyExists`. Type mismatches,
  non-empty directories and open targets fail with `IsADirectory`,
  `NotADirectory`, `DirectoryNotEmpty` and `Busy`. The new entry is
  written before the target is removed, so a move that fails leaves both
  the source and the target in place; a replace in a full FAT12/16 root
  directory, where the new name has no free slots, fails with `NoSpace`.

- **ISO 9660:1999 tree:** Identifiers keep the name as given, with only NUL
  mapped to `_`, up to 207 bytes cut at a character boundary, for files and
  directories alike. Every character outside `[A-Za-z0-9_]` previously
  became `_` and directories were cut to 31 characters.

- **CLI (`hadris cpio`):** `ls`, `info`, `cat` and `extract` read every
  segment of concatenated archives, such as an x86 microcode archive followed
  by an initramfs, instead of stopping at the first trailer. `ls` marks each
  segment after the first with `segment <n>:`, and `info` reports the
  segment count and each segment's format. A name in a later segment replaces
  the earlier one in `extract`, and `cat` prints the last entry of a name.
  For a zero-length hard link name, `cat` prints the data of the group's
  member that carries it, whether that member comes before or after the
  name. `cat` reads the data through the handle it scanned instead of
  reopening the archive, and fails if the file ends inside the data. Non-cpio
  data after a trailer ends the archive with a warning.

- **hadris-cpio:** A modification time before 1970, or past what the format
  stores (2^32 - 1 seconds for newc and crc, 2^33 - 1 for odc), is clamped
  to the nearest stored time and reported as a dropped `Modified` field
  instead of failing the entry with `LimitExceeded` (META-TIME-02).

- **hadris-fat:** `FatFs`, `ExFatFs` and the exFAT formatter write zeros for
  gap fills and cleared regions up to 64 KiB per device call instead of one
  4096-byte buffer per call. A 1 MiB gap on FAT32 with 512-byte sectors took
  292 device writes and now takes 52. The embedded drivers are unchanged.

- **hadris-fat (exFAT):** Freeing or shrinking a contiguous (`NoFatChain`)
  allocation clears its bitmap bits with one write per device block, and
  giving one a FAT chain writes its entries a device block at a time.
  Removing a 64-cluster contiguous file took 66 device writes and now takes
  at most 4. `hadris-fat-raw` exports the primitives as `exfat::io::set_bits`
  and `exfat::io::link_run` in each mode.

- **hadris-fat-raw:** FAT allocation fails with `NoSpace` without scanning the
  FAT once a scan found no cluster free and none was freed since (an FSInfo
  count of 0 is still only a hint), and exFAT allocation when the counted
  free clusters are 0. A full FAT16 volume with 512-byte clusters took 127
  device reads per failed allocation before.

- **hadris-fs:** `Volume::remove_dir_all` continues each directory's listing
  from the cursor after the entry it removed instead of listing from the
  start after every removal, so emptying a directory of n entries reads it
  O(n) times fewer. The listing is read once more from the start when it ends.

- **hadris-storage:** The poll-based `Cache` copies each dirty run once per
  flush write instead of on every poll, and dropping cached blocks before a
  pass-through write no longer allocates, in every mode.

- **hadris-storage:** `ReadAhead` writes invalidate only the windows they
  overlap, in every mode, so interleaved metadata writes no longer discard a
  data window elsewhere on the device.

- **hadris-storage:** `host::FileDevice` reads and writes with positional
  I/O (`pread`/`pwrite` on Unix, `seek_read`/`seek_write` on Windows), one
  system call per request instead of a seek and a transfer. Other platforms
  keep seeking. The file's own position is no longer moved on Unix.

- **hadris-storage:** `ByteView` keeps the last partial block it read or
  wrote, so consecutive small reads and writes within one block cost one
  device read instead of one per call, in every mode. `get_mut` forgets the
  kept block.

- **Fuzzing:** The `exfat_read` harness excuses a `NotFound` from `lookup`
  exactly where `check` reports an invalid up-case table or a wrong
  `NameHash` — documented behavior the re-resolution oracle tripped on —
  while still reading files and walking directories. Hash findings are
  matched by disk location so truncated diagnostic paths cannot defeat the
  oracle. `apfs_read` joins the fleet script and the replay list.

- **Packaging:** Every published package includes `LICENSE-MIT`. `hadris`
  has its own crates.io README instead of the repository README, whose
  relative links did not resolve there. Every library crate builds its
  docs.rs pages with `--cfg docsrs` and feature badges, and `hadris-io`'s
  include the `embedded-io` bridges. The `@hadris-spec` annotation blocks
  are no longer part of the rendered rustdoc.

- **Packaging:** Every package sets the documentation site as its
  homepage.

- **Docs:** The async block-device contract is one site page, "Implement
  an asynchronous block device", which replaces `docs/async-devices.md`.
  Audits, performance investigations and V2 release notes move to
  `docs/internal/` and `docs/releases/`, indexed by `docs/README.md`.
  `SECURITY.md` has a supported-versions policy, and crate README examples
  compile as doctests. The umbrella docs no longer mention a nonexistent
  `archive` feature, and the migration guide's feature table matches the
  manifests.

### Removed

- **CLI RC2:** Remove the standalone `hadris-apfs-cli` package; APFS commands
  remain in `hadris-cli` as `hadris apfs info`, `ls`, `stat`, `cat` and `extract`.
  Advance the unified CLI to `3.0.0-rc.2` and add cargo-binstall metadata,
  prebuilt release archives, SHA-256 checksums and a release-assets backfill
  mode for Linux x86-64/ARM64, macOS Intel/Apple Silicon and Windows x86-64.

### Fixed

- **Async storage:** Validate block alignment and bounds in direct cache,
  read-ahead and stream poll hooks. Invalid requests return `InvalidInput`
  before touching the backend or dirty cache data, preventing read-ahead
  slice panics and partial-block stream writes.

- **Embedded FAT stale directories:** Using an embedded `Dir` of a removed
  subdirectory fails with `InvalidHandle` instead of reading or writing
  entries in its old cluster, which may since hold file data. Each use of
  a subdirectory checks that its first sector begins with its own `.`
  entry, and `remove_dir`, `remove_dir_all` and a rename that replaces a
  directory delete that entry before freeing the clusters. A `Dir` whose
  cluster has become the first cluster of a new directory still names
  that directory.

- **`hadris-fat` features without a mode:** `--no-default-features` with
  `alloc`, `std` or `alloc,write` and neither `sync` nor `async` builds
  again. `CacheOptions`, like `FatFs`, needs `alloc` and a mode. CI checks
  these tiers.

- **FAT reserved sectors:** A FAT12, FAT16 or FAT32 boot sector with a
  reserved sector count of 0, whose first FAT would overlap the boot
  sector, no longer mounts: `parse_boot`, `FatFs::mount`, the embedded
  `Fat::mount` and `check` fail with `Corrupt` and `Detail::BootSector`, as
  Linux rejects it. Setting the label or serial of a FAT32 volume no longer
  writes sector 6 as a backup boot sector unless it lies within the
  reserved sectors; a copy there would be FAT data.

- **hadris-fat (FAT, embedded FAT):** A `truncate` or `set_len` that shrinks
  a file to a non-zero length records the clusters past the new size before
  it writes the size. A failed or interrupted size write that still reached
  the disk previously left those clusters chained past the size, lost until
  `fsck`. The next writing operation or `sync` now frees them when the entry
  records the new size, and leaves the file whole when it does not.

- **hadris-fat (exFAT):** Clusters of a contiguous (`NoFatChain`) allocation
  that `unlink`, `rmdir`, a replacing `rename` or `truncate` frees are
  recorded as pending before the entry set changes, as chained ones were,
  so a failed write or a dropped future no longer leaves them allocated
  with nothing naming them. The next writing operation or `sync` frees them
  unless the entry set still names them. A shrink to a non-zero length,
  chained or contiguous, frees the clusters past the new size only once the
  entry set records it; a size write that landed but failed, or a set
  written across two device blocks and interrupted between them, previously
  left them allocated past the size.

- **hadris-fat (exFAT):** `ExFatFs` node ids carry a hash of the entry set's
  creation time, type, name length and `NameHash` in their low bits, as
  `FatFs` ids carry one of the short entry, and the slot above as many of
  them as the volume needs. An unpinned id whose slot now holds another
  set, such as one created after the old one was removed, fails with
  `InvalidHandle` instead of naming the new set, and so does one that
  points into the clusters of a directory removed during the mount unless
  the tree still reaches a set there. Ids are opaque, so callers see only
  different values; ids from `readdir` still match `lookup` and survive
  writes and renames of other entries.

- **ISO 9660 Rock Ridge continuation bounds:** The continuation areas of one
  record are limited to 4 MiB in total, so a crafted `CE` length (up to
  4 GiB) fails with `Corrupt` and `Detail::SystemUse` before it is read,
  instead of every listing and `stat` reading it. The limit on chained
  areas rises from 16 to 256: images with 17 to 31 areas, which Linux and
  libisofs read, and Hadris's own images with symlink targets over about
  32 KiB were reported as damaged.

- **ISO 9660 damaged Rock Ridge entries:** One record with a malformed Rock
  Ridge area no longer makes its directory unlistable or its siblings
  unfindable. In the Rock Ridge tree `readdir` lists it under its ISO 9660
  identifier with no permissions and length 0, `lookup` finds it by that
  name, and `stat`, `open` and `readlink` on it fail with `Corrupt`, as the
  UDF reader does for a damaged file entry. Hard-link resolution skips such
  records. Symlinks whose targets are longer than 4096 bytes are listed and
  `stat`ed with their full length instead of failing with `LimitExceeded`;
  `readlink` reads them into a large enough buffer.

- **NTFS sparse directory indexes:** `NtfsFs::lookup` and `readdir` no
  longer take ~2^40 steps on a directory whose `$INDEX_ALLOCATION` declares
  a huge, sparse allocation. They find index blocks in use by reading the
  `$I30` bitmap a chunk at a time, skipping zero bytes eight blocks at a
  time and skipping the bitmap's sparse and uninitialized parts without
  reading them, as those read as zeros. Results and cursors are unchanged:
  a bit set for an index block in a sparse run still fails with `Corrupt`,
  as does a bitmap with fewer bits than the allocation has blocks.

- **APFS per-node damage:** One unusable record no longer fails an APFS
  mount or a whole `readdir`. A directory entry whose inode is missing,
  malformed, duplicated, of an unknown mode or of another type than the entry
  records, a directory whose inode names another parent, a file whose extents
  overlap, overflow or leave the container, and a symlink whose target is
  stored in a data stream are listed with the type the directory record holds;
  `stat`, `open`, `read` and `readlink` on that node return the error
  (`Corrupt`, or `Unsupported` for stream targets). Unparsable directory and
  extended-attribute records are skipped. The case-folding duplicate-name
  check, which did not use Apple's folding, is removed. Directory names are
  kept as their on-disk bytes: names that are not UTF-8 are listed and looked
  up by those bytes, and the 255-byte limit is replaced by the key's
  name-length field (`Capabilities::max_name_bytes` reports 1022 for hashed
  keys). Symlink targets are returned as bytes without UTF-8 validation.
  `DirectoryEntryRecord::name` is now `&[u8]`, with `name_str` for UTF-8;
  `OwnedDirectoryEntryRecord` keeps a `String` name and still rejects names
  that are not UTF-8.

- **APFS incompatible features and directory keys:** Mounting now checks the
  checkpoint's and the selected volume's incompatible features against
  `NX_READABLE_INCOMPAT_MASK` and `APFS_READABLE_INCOMPAT_MASK`. The container
  feature `NX_INCOMPAT_VERSION2` and the volume features `CASE_INSENSITIVE`,
  `NORMALIZATION_INSENSITIVE`, `DATALESS_SNAPS`, `ENC_ROLLED` and
  `SEALED_VOLUME` are accepted; version 1 and Fusion containers, volumes with
  `INCOMPLETE_RESTORE` or the reserved `0x40` bit, and undefined bits fail with
  `Unsupported` and `Detail::Feature`. All `NX_INCOMPAT_*` and
  `APFS_INCOMPAT_*` constants from the specification are defined, with
  `check_incompatible_features` on both superblocks. Directory records on
  volumes that are neither case- nor normalization-insensitive are read with
  the plain `j_drec_key_t` layout instead of the hashed one:
  `DirectoryEntryRecord::parse`, `OwnedDirectoryEntryRecord::parse`,
  `parse_directory_entries` and `parse_owned_directory_entries` take a
  `DirectoryKeyLayout`, chosen by `VolumeSuperblock::directory_key_layout`.
  Sealed volumes read file extents from the file extent tree
  (`VolumeSuperblock::fext_tree_oid`, `Container::sealed_file_extents`,
  `FileExtentRecord::parse_fext`), so their files no longer read as zeros.

- **APFS checkpoint selection:** `Container::open` reads block zero's
  geometry and checkpoint descriptor area, requiring the `NXSB` magic and
  in-bounds geometry but no longer its checksum, so a single damaged block
  zero no longer fails a mount when valid checkpoints exist.
  `Container::latest_superblock` (and mounting) now uses the newest
  descriptor-area superblock whose checksum, checkpoint map blocks, object
  map and object-map root node verify, falling back to older checkpoints and
  then to block zero when its checksum is valid. Device errors are returned
  immediately; when nothing verifies, the error is `Corrupt` with
  `Detail::Checksum` (or the newest candidate's error). Without `alloc`,
  `Container::open` still requires block zero's checksum. Refs #295.

- **CLI directory loops:** `iso tree`, `iso verify --strict`, `udf tree`,
  `udf verify` and `udf compare` stop at a directory that leads back to one
  on its own path, as in a damaged image, and report
  `Directory loop at <path>: corrupt filesystem data` with a non-zero exit
  instead of running forever. Every CLI tree walk, including the `fat`
  ones, now fails past 1024 levels, the limit of `read_tree` (`iso verify`
  previously stopped at 256), and the `iso` and `udf` walks list
  directories by node instead of resolving each path from the root.

- **exFAT directory loops:** `ExFatFs::parent` of a node whose parent is not
  remembered, and `rename` of a directory, no longer hang on a volume whose
  directories hold one of their ancestors or are cross-linked into a graph
  that grows exponentially. The tree search fails with `Corrupt` when a
  directory names an ancestor's first cluster or once the directories it
  entered, each counted at its `DataLength`, add up to more than the heap.
  `exfat::check` reports such a loop as a cross-link without entering it,
  and ends a walk with a new `Detail::LimitExceeded` finding once the
  clusters it claimed, counted again for each cross-linked claim, exceed
  twice the volume's clusters, so a branching graph of cross-linked
  directories or files no longer keeps each bitmap pass busy.

- **ISO 9660 writer:** Trees with names that are not UTF-8 are written.
  Files, write regions and report extents are keyed by the tree's byte path
  instead of a lossy copy, so `write`, `write_bridge` and `Session::write`
  no longer fail mid-image, `Report::extents` finds such files by their
  bytes, and a kept boot catalog follows boot images with such names. Rock
  Ridge `NM` entries store the name's bytes as they are; the primary,
  ISO 9660:1999 and Joliet identifiers still map U+FFFD for each invalid
  sequence. Such names warn "iso 9660 names are unicode" without Rock
  Ridge; with it, only when a Joliet or ISO 9660:1999 tree is written, with
  a message naming those trees. A planned file missing from the tree, or whose length
  changed, now fails with `Corrupt` and its path before any block is
  written, instead of during the write.

- **FAT:** A node id or embedded `Node` whose directory slot now holds an
  entry with another short name, creation time or type, or bytes that only
  look like an entry, fails with `InvalidHandle` instead of naming that
  entry. `FatFs` ids carry a tag of those fields beside the slot, so their
  values change; an id stays the same while it is pinned. The long name is
  not covered: with a clock that does not move, such as the default
  `NoClock`, a file created in the slot of a removed one under the same
  `~N` short name (`Quarterly report two.txt` after
  `Quarterly report one.txt`) is not detected, and the stale id names it.

- **Embedded FAT:** A file whose `close` failed no longer holds its slot
  until `unmount`: the next `sync` that writes its size frees it.

- **hadris-storage:** `host::FileDevice::new` and `with_block_size` read the
  descriptor's access mode on Unix to decide whether the device is
  writable, instead of a zero-length write, which POSIX lets succeed on a
  read-only descriptor (Miri's does), so a read-only file could be reported
  writable.

- **ISO El Torito:** `BootInfo::Table` writes the 56-byte table with its 40
  reserved bytes cleared, as mkisofs and xorriso `-boot-info-table` do.
  `BootInfo::Grub2` now also patches byte 2548 of the image with the
  address of its second 512-byte sector, as `xorriso --grub2-boot-info`
  does for GRUB 2's `eltorito.img`, and the checksum covers that patch;
  it previously wrote only the table. `Grub2` needs a boot image of at
  least 2556 bytes. Sessions recognise both forms.

- **ISO hybrid boot:** With MBR boot code and a BIOS default El Torito
  entry, bytes 432 to 439 of the MBR record the boot image's address in
  512-byte sectors, as syslinux `isohdpfx.bin` expects and
  `xorriso -isohybrid-mbr` writes; isohybrid images previously could not
  find their boot image. Boot code with a plain GPT, which has nowhere to
  hold it, now fails the plan with `HybridBoot` instead of being dropped.

- **ISO writer:** The boot information table checksum counts a boot image's
  last 1 to 3 bytes as a zero-padded word, matching xorriso 1.5.8 and
  cdrtools mkisofs 3.02. Images whose length after byte 64 was not a
  multiple of four previously recorded a different sum.

- **hadris-fat (exFAT):** Removing, replacing by rename, truncating or
  growing a file or directory with a contiguous (`NoFatChain`) allocation
  checks that the allocation bitmap marks every cluster its `DataLength`
  covers used, and fails with `Corrupt` before writing anything otherwise.
  A corrupt `DataLength` reaching into free clusters previously freed the
  clusters of other files past it, which were then allocated twice. The
  same applies to contiguous vendor allocations of a removed entry set.
  `hadris-fat-raw` exports the check as `exfat::io::run_used` in each mode.

- **CLI (`hadris fat`):** `chain` on the fixed FAT12/16 root directory
  reports that it has no cluster chain instead of underflowing, and `tree`,
  `stat` and `fragmentation` stop with an error at a directory loop in a
  damaged image instead of recursing until the stack overflows.

- **hadris-fs async API:** Dropping a `File::close` future while the driver
  closes the file, or a `Volume::open` future while it closes a file whose
  truncation failed, queues the close for the next call instead of leaking
  the driver's open count, which made later removes and renames fail with
  `Busy`.

- **UDF reader:** Every logical volume integrity descriptor recorded in an
  integrity extent is read, up to a terminating descriptor or unrecorded
  block, and the last one decides `was_dirty` and the free space, as
  ECMA-167 requires. Previously only the first descriptor of each extent
  was read.

- **FAT32:** The FSInfo free cluster count is ignored on a volume that was
  dirty at mount and is recounted from the FAT when first needed, so
  `statfs` no longer reports a stale count after an unclean shutdown.

- **FAT:** Volumes with 64 KiB clusters (for example `sectors_per_cluster`
  128 with 512-byte sectors), which Windows NT and Linux accept, now mount
  and are read and written. Formatting still keeps the specification's
  32 KiB limit.

- **CPIO:** In `crc` (`070702`) archives only regular files carry and are
  checked against a data sum, as GNU cpio 2.15 writes and reads them.
  Archives GNU cpio made with symlinks (`find . | cpio -o -H crc`) now read;
  the writer stores a zero sum for symlinks.

- **ISO writer:** The ECMA-119 255-byte path limit counts the identifiers
  recorded in the primary tree instead of the source names, so deep trees
  with long names are no longer refused or needlessly relocated to
  `rr_moved`.

- **ISO reader:** A malformed Rock Ridge area on the root directory's `.`
  record is read as no Rock Ridge, so the image still mounts through its
  Joliet, enhanced or primary tree. Mounting `Namespace::RockRidge`
  explicitly still fails with the area's error.

- **exFAT:** Timestamps without a recorded offset, which include every time
  stamped with the default `MountOptions` and `SystemClock`, are written as
  UTC with `OffsetValid` set instead of with no valid offset. Windows, Linux
  and macOS previously read them as local time. `hadris_fat_raw::exfat::encode_time`
  changes accordingly; reading is unchanged.

- **UDF writer:** Trees with names that are not UTF-8 are written: content is
  looked up by the original byte path instead of a lossy copy, so `write`
  no longer fails mid-image. Lossy names that collide with another name in
  the same directory get a `~N` suffix and a `Deduplicated` warning.

- **APFS:** Container mount scans the whole checkpoint descriptor area and
  takes the valid superblock with the highest transaction identifier whose
  geometry and UUID match block zero, skipping blocks with bad checksums or
  mismatched identity and falling back to block zero. A single damaged
  checkpoint no longer fails the mount, and newer checkpoints outside the
  range block zero names are no longer missed.

- **NTFS:** Reading a file whose data a WOF (CompactOS) or Data Deduplication
  reparse point keeps elsewhere fails with `Unsupported`
  (`Detail::ReparseData`) instead of returning the sparse placeholder as zeros.

- **hadris-fat:** Node ids and embedded `Node` locators are checked harder
  before use: the slot must lie in the fixed root or the cluster heap (the
  embedded `open_node` accepted offsets in the FAT region), and the entry must
  have no control bytes in its name, clear reserved attribute bits and a first
  cluster of 0 or in range. Others fail with `InvalidHandle`. A stale id whose
  slot now holds file data that looks like a valid entry is still accepted.

- **hadris-storage:** Before a write goes straight to the device, every
  `Cache` writes back the dirty blocks it covers and then drops all cached
  copies of them. A failed write no longer leaves stale dirty blocks that a
  later flush writes over the new data (synchronous and legacy async caches),
  and no longer discards earlier buffered writes (poll-based cache).

- **hadris-fat:** Shrinking a FAT file (`FatFs::truncate`, embedded
  `Fat::set_len`) reads the chain before writing the new size and records the
  clusters to free as soon as the size is written. An error or a dropped
  future in between no longer leaves clusters past the new size that recovery
  never frees.

- **hadris-fat (exFAT):** Freeing or shrinking a contiguous (`NoFatChain`)
  allocation whose `DataLength` runs past the cluster heap fails with
  `Corrupt` before anything is written. It previously could free the bitmap
  bits of other files.

- **hadris-fs:** `Volume::remove_dir_all` rejects a path ending in `.` or
  `..` with `InvalidInput` before removing anything. It previously emptied the
  directory and then failed.

- **hadris-part:** `write` fails with `LimitExceeded` (`Detail::FieldOverflow`)
  when an MBR holds a logical partition whose position no extended boot
  record can express, instead of truncating the 32-bit fields and writing a
  table that reads back different partitions. Only a table read from a
  corrupt image can hold such a partition; tables built through `Mbr` edits
  or `DiskLayout` were and are always writable. Found by the `part_read`
  fuzz target.

- **hadris-part:** MBR edits reject more than 256 logical partitions with
  `LimitExceeded` (`Detail::TableFull`), matching the reader's EBR chain
  limit, so a successfully built table cannot exceed what the reader accepts.
  The reader now enforces the intended 256-record limit rather than 257.

### Security

- **CLI (`hadris cpio extract`), security:** A hard link group no longer
  writes data to, or changes the mode of, a name that a later entry replaced
  with a symlink, which let an archive write or chmod a host file outside the
  output directory. Files are created with `create_new` and `O_NOFOLLOW` and
  their mode is set on the open file, and a name only becomes a hard link to
  a regular file this extraction created. Hard links are matched by device
  and inode number instead of inode alone. Modes are applied only to files
  and directories the extraction creates, so an existing directory such as
  `~/.ssh` keeps its mode, and directory modes are applied after the archive
  ends, so a read-only directory with children extracts.

## [3.0.0-rc.1] - 2026-10-06

The first release candidate of the 3.0 API. Every published crate moves to
`3.0.0-rc.1` together; `hadris-fat-raw` is new and starts at 0.1.0. After
3.0.0 each crate versions independently. This section describes 3.0 as a
whole against 2.4; the 2.5.0 changes it merges are listed under
[2.5.0](#250---2026-10-03). The
[migration guide](docs/hadris-3.0.0-migration.md) maps every 2.4 crate, item
and command to its 3.0 replacement, and
[`docs/v3-api-design.md`](docs/v3-api-design.md) records the design.

### Added

- **hadris-fs:** New crate with the vocabulary every format shares
  (`NodeId`, `Name`, `Metadata`, `DateTime`, `MountOptions`), one
  `FileSystem` trait per mode, `Volume` with `File` and `ReadDir` handles,
  `Walk`, the writer input `Tree`, `Node` and `Content`, `Report`,
  `copy_tree`, `read_tree`, `Finding` and `CheckReport`, a `host` module
  (`read_tree`, `write_tree`, `file`, `source_date_epoch`,
  `local_utc_offset`, `mount_options`) and the `contract` driver test kit.
  `Content::stored` rejects length or range overflow and unwritten extents.
  The `FileSystem` contract separates preflight rejection from partial
  effects after an I/O failure or cancellation; a failed write has no
  reliable byte count and is not rolled back.

- **hadris-fat-raw:** New crate, version 0.1.0. FAT12/16/32 and exFAT
  on-disk layouts, codecs that do no I/O, device primitives and checkers
  that need no allocator.

- **hadris-cli:** New package that installs one `hadris` binary with `fat`,
  `iso`, `udf`, `cpio` and `detect` commands.

- **hadris:** `hadris::{sync, r#async}::{detect, open, AnyFs}`,
  `ImageFormat` and `hadris::host::open`. `detect` recognizes FAT12/16/32,
  exFAT, ISO 9660, UDF, ISO/UDF bridges, cpio, MBR, GPT and NTFS and
  reports damage; `open` mounts the first filesystem it finds.

- **hadris-fat:** The embedded API for firmware without an allocator:
  `embedded::{sync, r#async}::Fat<'mount, D, FILES>` reads and writes
  FAT12/16/32, and `exfat::embedded::{sync, r#async}::ExFat<'mount, D, FILES>`
  reads exFAT, over 512-byte blocks in about 1 KiB of state. A mount borrows a
  caller-owned `MountToken`, and file handles refuse a mount they did not come
  from. Sizes per target are in the
  [embedded guide](website/docs/guides/embedded.md).

- **hadris-fat:** exFAT is stable as `ExFatFs`, with reads, writes,
  `format` and `check`. `fat::{sync, r#async}::write` builds a FAT volume
  from a `Tree`.

- **hadris-fat, hadris-iso, hadris-udf:** Format extras on each driver:
  `info()`, file extents, raw records and `read_raw`, El Torito boot
  catalogs and `MountOptions::backup_boot`.

- **hadris-iso:** Appended partitions (`Hybrid::with_appended`) so an EFI
  system partition is stored once for El Torito and GPT, `IsoId` and
  `IsoDate`, and ISO 9660 sessions over a mounted image. `Session::export`
  streams an edited session to a separate output device in bounded memory.
  `IsoOptions::with_min_image_blocks` pads an image to a minimum size, with
  the backup GPT at its end.

- **hadris-storage:** `Partition<D>`, a byte window of a device;
  `host::FileDevice`, which reports the size of disk devices on macOS,
  FreeBSD, Windows and Linux; `Vec<u8>` as a device; `max_block_count`.

- **hadris-io:** `Error<E>` with `ErrorKind` (including `NotRecognized`),
  a static message, `Location`, per-format detail codes and `errno()`.
  Optional `embedded-io` and `embedded-io-async` bridges through
  `FromEmbedded`.

- **hadris-ntfs:** A read-only `NtfsFs` without an allocator, in both
  modes. It stays a preview behind the umbrella's `unstable-ntfs`.

- **Docs:** A versioned documentation site, the migration guide, guides
  for detection, the embedded API and each format, and seven use-case
  examples that build their own images, check every result and run in CI.

- **hadris-fat-raw:** Added `io::{sync, r#async, local}::allocate_after` with
  caller-owned recovery state for single-cluster chain extension.

- **hadris-fat-raw:** Added `Geometry::cluster_shift()` for the validated
  cluster-size exponent, available without I/O mode features or an allocator.

- **hadris-fat, hadris:** An opt-in `tracing` feature requiring `std`, with
  function spans for FAT/exFAT operations and FAT allocation/write paths in
  sync and async modes. Default and embedded no-allocator builds omit tracing.

- Extend opt-in hosted tracing to ISO, UDF, APFS, NTFS, CPIO and partition
  operations, with umbrella forwarding, writer phase spans and credential-safe
  APFS password mounts.

- Add opt-in software APFS encryption: bounded keybag and DER parsing,
  PBKDF2-HMAC-SHA256 password derivation, AES key unwrap, and AES-XTS metadata
  and file reads on single-key volumes. Add sync/async password mounts, explicit
  crypto-user selection, volume-scoped native reads and CLI `--password-stdin`
  with a preallocated, zeroizing buffer and a 4096-byte input limit.
  Verify decrypted reads and extraction against Apple-generated images; hardware
  encryption and per-file keys remain unsupported.

- Add a macOS APFS encryption fixture harness with native password checks,
  read-only remount hashes and plaintext-driver comparison, and document the
  separate software-encryption and Asahi Secure Enclave paths.

- Merge the V2 2.5.0 history into V3, including the experimental APFS reader
  and inspection CLI adapted to V3 storage devices.

- Complete the read-only APFS V3 driver: generic `Volume` access, inode-based
  directory cursors, bounded random reads, sparse files, hard links, symlinks,
  explicit multi-volume selection and backend-preserving errors in sync and
  async modes. Add umbrella detection/mounting, native access through
  `unstable-apfs`, unified
  `hadris apfs` commands and checked inspection/extraction use cases.

- Host file devices query physical devices' logical block sizes on Linux,
  macOS, FreeBSD and Windows, and accept explicit image geometry through
  `open_with_block_size` and `with_block_size`, including 4Kn GPT images.
  Unknown device geometry is refused instead of assuming 512-byte sectors.

- FAT/exFAT extraction exposes optional storage buffering with
  `--read-ahead-blocks`, defaulting to zero.

- Storage supports optional, bounded adaptive read-ahead in all I/O modes.
  Writes always go directly to the underlying device.

- FAT drivers support an optional one-entry listing hint for sequential traversal,
  selected with `CacheOptions::sequential()` or `with_directory_hint`. Other
  cache bounds remain independently configurable; ordinary mounts stay uncached.

- FAT adds opt-in bounded directory-prefix indexing through
  `CacheOptions::with_directory_entries`, avoiding repeated parsing and traversal
  during lookups while retaining short aliases and mutation recovery.

- FAT adds configurable metadata-block caching, with payload reads bypassing
  the cache and overlapping writes invalidating entries before I/O.

- FAT adds opt-in bounded chain-position caching through `CacheOptions` and
  `FatFs::with_cache`, reducing repeated traversal after backward seeks.

- ISO reader caches can optionally build a bounded hard-link index on demand, preserving canonical IDs and falling back to scanning for uncached keys.

- ISO adds an opt-in `cache` feature with bounded metadata-sector and parsed-record caches, configurable through `CacheOptions` and `IsoFs::with_cache`.

- Extend the FAT performance harness with nested EFI file loading, backward
  and shuffled reads, unaligned buffers, fragmented chains, and long-name
  directory lookup/listing workloads.

- A dependency-free FAT performance harness covering hosted and embedded
  FAT12/16/32 drivers, with device I/O counts, write amplification, repeatable
  timing samples, CSV write-region attribution and host driver-state sizes.

- FAT peer profiling supports isolated extraction workers for process RSS,
  with speed, image-read and disabled-cache overhead comparisons documented.

- FAT profiling includes the public lazy-tree extraction workflow, nested and
  long-name fixtures, and comparisons of independently configured caches.

- FAT32 profiling accepts independent cache bounds and fixed sample counts,
  with extraction timing, I/O scaling and sampled-stack results documented.

- The peer performance runner supports sustained FAT32 profiling loops and
  controlled cache probes, with setup and validation outside the profile window.

- The performance harness optionally compares FAT workflows with a pinned,
  officially patched ChaN FatFs C helper and records its sector-callback I/O.

- The performance harness compares shared host workflows with rust-fatfs,
  dosfstools/mtools, xorriso, mkisofs/genisoimage and bsdtar, including larger
  directory fixtures, output image sizes and stream seek counts.

- The detached test harness measures common V3 filesystem workloads across
  FAT12/16/32, exFAT, ISO and UDF, reporting per-sample time and requested device I/O.

- Repository editor defaults include EditorConfig, VS Code workspace and
  conformance-suite integration, LF text attributes and focused search ignores.
  Local Nix state and nested Rust build output are ignored consistently.
  Stable rustfmt configuration pins the 2024 style edition and LF output;
  configuration changes trigger both formatting hooks and CI formatting.
  APFS docs.rs metadata includes async and encryption APIs.

- The Nix shell provides 7-Zip and, on Linux, exfatprogs, udftools and
  ntfs-3g for external-format qualification. The README has a source-based
  V3 quickstart and links to the detailed guides.

### Changed

- **All crates:** The format crates, `hadris-io`, `hadris-storage`,
  `hadris-fs` and the umbrella have the `std`, `alloc`, `sync` and `async`
  feature axes, with `std` and `sync` on by default. `hadris-fat-raw` has
  only `sync`, `async` and `defmt`, all off by default;
  `hadris-common` has only `bytemuck`, and `hadris-macros` has none.
  Features only add items and never change behaviour. I/O items live in
  the mode modules (`hadris_fat::sync::FatFs`) and are not re-exported at
  crate roots.

- **All crates:** One async mode, `r#async`, whose futures are `Send`
  when the device is. The `async_send` modules are gone; non-`Send` async
  uses the `local` device traits or the embedded API.

- **All crates:** One error shape. Format crates return `Error<E>` with a
  `Detail` read by `Detail::of`, mounts return `MountError`, which gives
  the device back, and writers return `PathError` with the failing path.
  Bytes that are not the format fail with `NotRecognized`.

- **All filesystems:** Mount a `hadris-storage` `BlockDevice` with
  `mount(dev, MountOptions)`, implement the one `FileSystem` trait, and
  get paths and handles through `Volume`. `IsoImage` and `IsoView` merge
  into `IsoFs`, `UdfVolume` becomes `UdfFs`, and FAT's `FatVolume`
  becomes `FatFs`.

- **All writers:** ISO 9660, UDF, the ISO/UDF bridge, cpio and FAT take a
  `hadris_fs::Tree`. `plan` does no I/O and returns the `Report`; `write`
  runs in each mode. Writers read no clock and no RNG: `with_time` and
  `with_seed` set the inputs, serials and ids derive from them and the
  tree, and the same input gives the same image.

- **hadris-fat:** Short names use CP437 by default, FAT times are local
  time with a UTC offset from `MountOptions`, and names compare by folding
  UTF-16 units. `format` takes a `Geometry` with `FatOptions` or
  `ExFatOptions`.

- **hadris-iso:** The options follow one shape: `IsoId`, `Hybrid`,
  `ElTorito` with `BootEntry` values, and `Relocation`.

- **hadris-udf:** The ISO 9660 and UDF bridge writer moves here from
  `hadris-cd` as `plan_bridge` and `write_bridge`.

- **hadris-cpio:** `CpioReader` streams entries with configurable name storage,
  `path`/`path_str`, absolute header/data offsets and `next_segment` for
  concatenated archives; oversized names return `LimitExceeded`. `into_parts`
  preserves the byte peeked at a segment boundary. CRC trailers are checked.
  `Writer` appends entries
  and returns its sink from `finish`; `Format` names Newc, Crc, Odc and
  Binary. Odc is new.

- **hadris-part:** Partition tables work on block devices, `open` returns
  a `hadris_storage::Partition`, and GUIDs are passed in.

- **hadris:** Re-exports `io`, `storage` and `fs` in every build and each
  enabled format at a flat path (`hadris::fat`, `hadris::cpio`).

- **hadris-common, hadris-macros:** Internal. `hadris-common` keeps only
  the endian integers.

- **CLI:** `hadris <format> <command>` replaces the per-format binaries.
  `create` takes `-o` and refuses an existing output without `-f`, then
  replaces it atomically; `extract` never replaces an existing file;
  `verify` exits non-zero on findings; `hadris fat` handles exFAT; cpio
  accepts `-` for standard input and output and `extract --path`.

- **Release:** Releases are per crate, tagged `<crate>-v<version>`.

- Separate ISO directory encoding and image placement from tree preparation,
  with explicit placement phases shared by image and session writes. Share
  directory metadata construction, iterate relocated children without a temporary
  list, name path-table locations and move boot catalog buffers into the plan.

- **hadris-fat-raw:** Byte-range reads, writes and zero-filling compute their
  initial block address once and advance a block cursor between transfers.
  Bulk data and zero writes share a transfer path, reducing measured FAT and
  exFAT firmware size without additional buffer state or allocator requirements.
  Arbitrary block sizes, device requests and interruption behavior are preserved.

- **hadris-fat-raw:** FAT timestamp encoding clamps local timestamps before
  calendar conversion and uses 32-bit arithmetic within the format's date
  range, reducing measured embedded flash without additional state or
  changes to timestamp precision, time-zone handling or device I/O.

- **hadris-fat, hadris-fat-raw:** Embedded file addressing, cluster rounding,
  directory indexing and FAT-copy selection use bounded shifts, masks and
  toggles; allocation scans avoid modulo for wraparound. The cluster shift
  is computed during boot parsing. Device I/O and recovery ordering are
  preserved, with smaller measured firmware on all CI targets.

- **hadris-fat:** Embedded FAT16/32 single-cluster file growth combines
  allocation and the tail link when their entries share a device block in
  every written FAT copy, reducing metadata reads and writes without extra
  driver state. FAT12 and cross-block links retain the separate-write path.

- Compile-check V3 API examples, expand documentation link validation and
  require runnable tests as specification-annotation evidence. Add conservative
  CPIO/APFS annotations and refresh UDF tag-validation coverage.

- UDF readers reuse a bounded, allocation-free directory-sector buffer to
  reduce repeated file-identifier reads without changing validation or file I/O.

- The V3 harness measures isolated file-backed process RSS alongside timing
  and backend I/O, with cold/warm and batch lookups, full reads, cache policies
  and build provenance. Compliance evidence mappings track current symbols
  and FAT32 backup-boot recovery.

- The documentation site defaults to V3 `3.0.0-rc.1`, preserves released V2
  snapshots and redirects old `next/` guide links. Migration and task guides
  use working source dependency recipes, one-dependency umbrella imports and
  explicit feature tiers. A self-contained migration example verifies shared
  FAT/ISO operations and embedded FAT handles; the basic tool examples also
  use the umbrella.

- The device contract documents arbitrary buffer addresses, transfer splitting,
  durable flushes and async buffer lifetimes, with a compiled allocation-free
  aligned-buffer example. Migration and design docs clarify that local devices
  and futures may be non-`Send`, while error bounds apply in every mode.

- UDF create/bridge commands advertise only writable revisions through 2.01
  and reject 2.50/2.60 during argument parsing, before accessing the source
  or output.

- ISO interoperability checks assert Rock Ridge extraction, Unicode file
  contents, boot catalog fields and inspection command success. A historical
  test-migration audit records coverage and manual qualification boundaries.

- Repository hooks use native `prek.toml` with built-in file checks; `prek`
  is available in the Nix development shell. Formatting and Clippy hooks also
  check the detached conformance suite. `AGENTS.md` is the sole agent
  instruction file.

- API compatibility CI uses `cargo-semver-checks` without textual snapshot,
  feature-subset or mode-parity diffs; feature builds and contract tests remain.

- V3 development, documentation and releases now use `main`; the `v2` branch
  preserves the previous maintenance line. Unreleased documentation keeps its
  `/next/` URL.

- The semver CI check skips crates absent from its baseline, allowing the V3
  promotion to compare existing crates against V2.

- The APFS fixture generator keeps its public test password in the fixture
  manifest without printing it to the console.

- `hadris fat extract` enables the sequential listing hint by default and accepts
  independent cache bounds, `--no-directory-hint`, and `--no-cache`.

- Hosted FAT first writes into newly allocated, exclusive device blocks avoid
  reading old free-space data for small payloads; shared blocks retain their
  existing bytes. Short-name insertion indexing falls back for the escaped
  high-byte prefix `0x05`, preserving custom code-page alias collisions.

- FAT bulk image writing avoids repeated directory scans for dense ASCII 8.3
  names using a bounded insertion index. Directory-cached mounts use the same
  optimization, with normal planning retained for complex names and layouts.

- Hosted FAT entry insertion resumes from the directory position reached by its
  planner, avoiding a second traversal of the directory chain.

- UDF allocation walks resume in place, reducing temporary buffer movement
  during directory traversal and file reads.

- UDF documents and tests optional bounded caching through the shared storage
  adapter; the reader benchmark measures cache capacity and underlying device I/O.

- UDF directory reads reuse identifier bytes for CRC validation and name decoding,
  avoiding duplicate name reads without enabling a cache or allocating memory.

- CPIO writers combine name terminators and alignment padding into one write.

- CPIO writers borrow memory-backed payloads directly and allocate reusable
  scratch only for streamed content, bounded by its length and 64 KiB.

- Hosted exFAT appends reuse guarded chain positions when finding the tail,
  avoiding repeated traversal of the full existing allocation.

- Hosted exFAT contiguous reads size NoFatChain runs directly while checking
  their final cluster against the allocation heap.

- Embedded exFAT reads coalesce adjacent allocation clusters into device reads,
  preserving initialized-data boundaries and guarded fragmented-chain traversal.

- FAT12 batches packed allocation entries and same-block append tail updates,
  preserving neighboring nibbles and split-entry recovery while reducing FAT
  traffic. Multi-cluster requests preflight free space before modifying the FAT.

- FAT indexed reads reuse a current-cluster hint immediately and precompute
  checkpoint buckets to reduce forward-read cache bookkeeping.

- FAT metadata caching reuses allocated block buffers after invalidation and
  cache clearing, avoiding repeated allocation during metadata writes.

- FAT node-driver multi-cluster growth batches tail linking with the final
  FAT16/32 allocation group, using the new raw `allocate_run_after` primitive.
  FAT12 keeps its packed-entry recovery path.

- FAT node-driver lookup and creation scans prepare folded UTF-16 queries
  once, preserving long names, short aliases, and runtime code-page behavior.

- FAT node-driver single-cluster growth combines allocation and tail linking
  when their FAT16/32 entries share a device block.

- ISO writer planning reuses final directory identifiers for both path tables, halving repeated directory-record construction.

- ISO directory listing reuses parsed file records and Rock Ridge metadata instead of rereading them for `stat`.

- ISO lookup compares names before resolving canonical hard-link IDs, avoiding global link scans for nonmatching entries.

### Removed

- **Crates:** `hadris-block` and `hadris-optical` (use `hadris::detect`
  and `hadris::open`), `hadris-cd` (use the bridge writer in
  `hadris-udf`), `hadris-archive` (use `hadris-cpio`), `hadris-path`
  (merged into `hadris-fs`), `hadris-fixed`, and the five CLI crates.

- **Features:** `read` wherever it existed; `write` in `hadris-iso`,
  `hadris-udf`, `hadris-cpio` and `hadris-part`; `lfn`, `cache`, `tool`,
  `unstable-exfat` and `dirty-file-panic` in `hadris-fat`; `crc` and
  `rand` in `hadris-part`; `joliet` in `hadris-iso`; `unstable-streaming`;
  `sync`, `async`, `alloc`, `std` and `optical` in `hadris-common`; and
  the umbrella's `block`, `optical`, `cd`, `archive`, `path`, `fixed` and
  `storage`.

- **hadris-io:** The V2 stream traits and `hadris_io::legacy`.

- **hadris-storage:** `WriteError`, `StorageError`, `OutOfRange`,
  `PartitionView`, and `BlockDevice` for `std::fs::File` (use
  `host::FileDevice`).

- **Format crates:** Their own error enums and `Report` types, and every
  V2 reader and writer type; the migration guide lists each with its
  replacement.

- Obsolete FUSE experiments and manual V2 test-image fixtures are removed;
  fuzz seeds use current crate fixtures and support an isolated output path.

### Fixed

- **hadris-iso:** Joliet and enhanced volume descriptors pad their escape
  sequence field with zeros (ECMA-119 8.5.6); `bsdtar` read images with
  an enhanced tree as empty.

- **hadris-iso:** Every directory record of a file over 4 GiB carries its
  Rock Ridge entries, which `bsdtar` and xorriso need.

- **hadris-iso:** Images end in 150 zero blocks counted in the volume
  space size, as xorriso writes; `isoinfo` refused images under 48 blocks.

- **hadris-iso:** Level 1 and 2 identifiers keep the `.` separator of names
  without an extension (ECMA-119 7.5.1), map each character to one byte,
  and keep the extension when a long name is cut. Joliet names replace
  forbidden characters.

- **hadris-iso:** Rock Ridge relocation writes placeholders libarchive
  reads and reuses an existing root `rr_moved` directory. Hard link names
  share one node id in the Rock Ridge view.

- **hadris-iso:** A session that replaces a boot image updates the boot
  catalog's load size and boot information table.

- **hadris-iso:** Boot code over 446 bytes and invalid El Torito load
  sizes fail instead of being cut or written.

- **hadris-iso:** A directory holding a file with several extents is sized
  for every extent record; records past the planned size were dropped.

- **hadris-iso:** A session whose descriptor set grows over stored file
  data moves those files instead of overwriting them.

- **hadris-iso:** Opening a session on an image whose directories form a
  cycle fails with `Corrupt` instead of looping forever.

- **hadris-iso:** Rock Ridge continuation areas no longer cross a block
  boundary, which Linux rejected.

- **hadris-iso:** A Rock Ridge name longer than `DirEntry::MAX_NAME` lists
  and looks up under its ISO 9660 identifier; it failed the listing, and
  over 1024 bytes every lookup after it.

- **hadris-iso:** `stat` reports a length of 0 for a directory, as
  `Metadata::len` specifies.

- **hadris-iso:** Deduplicated Joliet names stay within 64 characters.

- **hadris-iso:** An El Torito entry with an empty boot image fails with
  `InvalidInput` instead of writing a catalog entry at block 0.

- **hadris-iso:** Rock Ridge names of some lengths no longer fail the write
  with `Detail::DirectoryRecord`; inline system use left no room for the
  record's padding byte.

- **hadris-iso:** Listing a directory whose recorded size nears 4 GiB stops
  at the end, or fails with `Corrupt`, instead of overflowing and scanning
  again from the start.

- **hadris-iso:** Opening a session reads each file's extent records once,
  instead of a number of times quadratic in the extent count.

- **hadris-udf:** The writer refuses UDF 2.50 and 2.60, which need a
  metadata partition it does not write.

- **hadris-udf:** The volume space size of a bridge image's ISO 9660 side
  covers the whole image.

- **hadris-fat:** Generated short names map non-ASCII characters through
  the code page correctly, and short names that differ only in bytes above
  `0x7F` stay distinct.

- **hadris-fat:** A looping cluster chain fails with `Corrupt` instead of
  listing entries forever.

- **hadris-fat:** An interrupted exFAT grow whose entry set crosses a device
  block recovers to the old size and chain; it kept the new size over
  freed clusters.

- **hadris-fat:** A `truncate` whose end-of-chain write fails is cut back
  by the next write instead of leaving a chain longer than the file.

- **hadris-fat:** After a device refuses a write, `sync` and `unmount` fail
  with `ReadOnly` while sizes or interrupted work are left unwritten,
  instead of reporting success.

- **hadris-fat:** exFAT flushes the device after setting `VolumeDirty` and
  before clearing it, so a clean flag never reaches the medium before the
  writes it covers.

- **hadris-fat:** The embedded FAT driver's `sync` and `unmount` also fail
  with `ReadOnly` after a refused write while file sizes or interrupted
  work are left unwritten.

- **hadris-fat:** An exFAT directory grow whose size write fails is cut
  back by recovery instead of leaving zeroed clusters past its end.

- **hadris-fat:** An exFAT rename whose old entry set cannot be removed, or
  that is dropped part way, leaves exactly one name for the node; two names
  shared one chain, or neither kept it.

- **hadris-fat:** Growing a contiguous exFAT file whose size runs past the
  cluster heap fails with `Corrupt` before any FAT entry is written.

- **hadris-fat:** exFAT `format` gives the volume the largest cluster count
  that fits; some sizes, 4 MiB among them, got one cluster fewer.

- **hadris-fat:** `set_label` and `create`, and embedded `open` with
  `create`, no longer fail with `AlreadyExists` when a root file and the
  volume label share a name.

- **hadris-fs:** Copying or extracting a tree whose directory entries loop
  fails with `Corrupt` instead of running forever.

- **hadris-part:** GPT writes always fill in the header and partition
  array CRCs; 2.4 left them zero unless the `crc` feature was on.

- **hadris-macros:** `send_async!` passes malformed input through to rustc
  instead of panicking.

- **CLI:** A failed `create` no longer truncates an existing output, and
  cpio and UDF extraction refuse paths that escape the output directory.

- **hadris-fs:** A dropped async `File::close` future still closes the
  file, and dropped async `Volume` path calls release the pins and opens
  they held, so a cancelled call no longer leaves a file `Busy` or fills
  the node table.

- **hadris-storage:** `FileDevice` reports a write or flush the OS refuses
  as read-only or not permitted as `ReadOnly`, keeping the OS error, so
  FAT and exFAT switch to read-only. `hadris_io::Error::with_kind` sets the
  kind of a device error.

- **hadris-cpio:** `read_tree` accepts a hard link name listed twice, and
  applies hard link groups in archive order, so a later entry replaces an
  earlier hard link name as it does any other.

- **hadris-cpio:** `read_tree` fails with `LimitExceeded` for entry data
  that does not fit in memory, such as an `odc` file of 4 GiB or more on a
  32-bit target, instead of reporting a truncated archive.

- **hadris-udf:** Directory metadata reports length 0, as the `Metadata`
  contract says, instead of the size of the identifier stream.

- **hadris-udf:** Each descriptor tag's CRC covers the whole descriptor.
  File entries with more than 42 allocation descriptors were not fully
  covered, the terminating descriptor was not covered at all, and the
  logical volume, unallocated space and integrity descriptors covered
  bytes past their end. The reader still checks the length each tag
  records, so older images read as before.

- **hadris-udf:** Sequential reads of a directory or file resume their
  walk of the allocation descriptors, so listing a directory whose
  descriptors span continuation extents takes linear time instead of
  rewalking them for every entry.

- **hadris-udf:** A logical volume descriptor with a partition map table
  length near `u32::MAX` fails with `Corrupt` on 32-bit targets instead of
  panicking on overflow.

- **hadris-udf:** A bridge image with a GPT hybrid keeps its backup GPT in
  the last sectors of the image instead of before the UDF tail, and its
  hybrid partitions cover the UDF structures.

- **hadris-fs:** The default `FileSystem::sync` and `fsync` succeed instead
  of failing with `ReadOnly`, so `sync` and `File::sync_all` work on every
  read-only mount with nothing to write, as they already did on FAT and
  exFAT; the trait docs state the rule.

- **hadris-fs:** The default `FileSystem::resolve` and `read_tree` leave no
  pin when their future is dropped, and a dropped read of `read_tree`
  content closes the file on the next lock.

- **hadris-fs:** The contract kit checks that directories report length 0,
  that the root is its own parent, that symlinks refuse `open` with
  `Symlink`, that `readlink` of anything else fails with `InvalidInput`,
  that reads past the end return 0, that names holding NUL are refused,
  that `sync` and `fsync` succeed on a read-only mount, and, in the async
  mode, that a dropped `resolve` leaves no pin.

- **hadris-ntfs:** A node id that names a damaged record fails with
  `Corrupt` and the record's detail instead of `InvalidHandle`, and
  `readdir` lists an entry whose record cannot be read with its type
  instead of failing, so a listing moves past a torn record.

- **hadris-iso:** The writer reports a `Renamed` warning for each Rock
  Ridge name longer than 768 bytes, which readers list under its ISO 9660
  identifier.

- FAT embedded rename installs the successor directory end marker before
  inserting the destination, keeping stale trailing records hidden even when
  read-only lookups follow cancellation before recovery.

- FAT node-driver rename recovery completes a published destination before
  reclaiming the replaced target, or restores the original target when
  publication was interrupted. Pending state survives cancelled recovery,
  preserves pinned nodes and directory parents, and keeps stale entries after
  the directory end marker hidden.

- FAT embedded rename recovery completes a published move or rolls back an
  incomplete destination while the driver remains alive. Recovery survives
  repeated cancellation and write failures, preserves open files and directory
  parents, and keeps stale entries after the directory end marker hidden.

- Reject malformed ISO Rock Ridge metadata, unfinished SUSP continuation
  chains, invalid continuation pointers and directory records crossing their
  declared directory length. Read continuation areas spanning multiple blocks
  completely instead of silently truncating them at 2048 bytes.

- Reject mismatched multi-extent file identifiers in ISO raw record mapping,
  using the same bounded continuation traversal as file reads and extent mapping.

- Select the hosted CI toolchain explicitly so the repository MSRV toolchain
  file does not override the newer Clippy configuration.

- UDF readers validate file-identifier versions, reserved fields, tag locations,
  implementation-use lengths and padding across extents. ISO readers resolve
  explicit file versions, list the highest version independently of record
  order, and hide generated relocation directories while preserving user ones.
  FAT/exFAT tree writers preflight advertised content and directory capacity
  before formatting, rejecting known oversized trees without changing output.

- ISO Rock Ridge metadata preserves the directory-record modification time
  when a partial `TF` entry supplies only creation, access or change time.

- exFAT allocation skips clusters marked bad in the FAT even when their bitmap
  bit is clear, for both single-cluster and batched allocations.

- Hosted and embedded FAT16/32 drivers flush the dirty marker before writes
  and restore the clean bit after a successful sync or unmount. Interrupted
  marker updates are retried; volumes dirty at mount or with unrecoverable
  corruption stay dirty. Other reserved bits and inactive FATs are preserved.
  Dirty-marker I/O reuses the block cache to retain existing async future-size
  budgets without additional allocations.

- Default-feature workspace tests gate async-only cases correctly, with a CI
  job covering the default build used by the release workflow.

- NTFS mounts reject declared volumes larger than the device and bound MFT
  records and physical data runs to the declared volume, including on devices
  with trailing data.

- APFS object-map lookups preserve full object identifiers and deleted mappings;
  volume enumeration resolves each live volume at the container checkpoint,
  excluding historical and future versions.

- UDF readers honor extended allocation information lengths, exclude allocation
  padding from file data, validate recorded lengths, and reject transformed extents and ICBs.

- UDF mounts preserve device failures when falling back to the reserve descriptor
  sequence.

- UDF symlink metadata propagates target read and decoding failures instead of
  reporting encoded component lengths; directory listing retains damaged-entry
  fallback for malformed targets while preserving device failures.

- CPIO `odc` writers include payloads for every hard-link name and report each
  stored extent, preventing empty-file extraction with GNU `cpio`.

- CPIO tree extraction tracks hard-link ownership using normalized path separators,
  preserving archive-order replacements under equivalent path spellings.

- Interrupted FAT12 entries spanning device blocks are completed in the active
  FAT before mirroring or reclaiming chains, preserving unrelated files and
  exactly-once free-cluster accounting.

## [2.5.0] - 2026-10-03

### Added

- **hadris-apfs:** An experimental, read-only APFS reader with sync and async
  APIs. It reads containers, checkpoints, object maps, physical and virtual
  B-trees (including sealed volumes), directories, inode metadata, file data
  with sparse extents, and symlink targets. Lookups are case-insensitive on
  case-insensitive volumes. Compressed files return `ApfsError::Unsupported`,
  and encrypted volumes are rejected. Like `hadris-ntfs`, it is outside the
  V2 stability promise and is not opened by `hadris-block`.
  Contributed by Theo Paris (@theoparis) in #68.
- **hadris-apfs-cli:** A `hadris-apfs` tool with `info`, `ls`, `stat` and `cat`
  for APFS images and whole-disk images with a GPT.
  Contributed by Theo Paris (@theoparis) in #68.

### Changed

- **CI:** Run hosted checks on Rust 1.97.1 and retain Rust 1.88 compilation
  coverage, with grouped feature checks and shared Linux interoperability tests.
- **hadris-io:** Remove the unused direct `cfg-if` dependency.
- **Docs site:** The documentation site is versioned. It serves the newest
  released minor at the root, every earlier released minor under `/X.Y/`
  and the unreleased docs under `/next/`, with a version dropdown and
  Docusaurus version banners. Snapshots are generated from the release tags
  at build time by `npm run versions`, and a published release rebuilds the
  site.

### Tests

- **APFS:** Validate macOS-generated APFS fixtures with `fsck_apfs -n`.
- **exFAT:** Run existing writer round trips against macOS `fsck_exfat -n`
  using temporary read-only disk-image attachments.

- **ISO:** Rock Ridge relocation extraction is also checked with xorriso/libisofs
  alongside libarchive/bsdtar.

### Fixed

- **hadris-fat:** Reject FAT16 and FAT32 geometries that exceed their
  addressable data clusters. Cached FAT-chain reads now report cycles instead
  of returning a truncated chain and reject entries outside the FAT.
- **hadris-fat (`unstable-exfat`):** Formatting uses the largest cluster count
  that fits and rejects cluster sizes that are not powers of two or exceed
  32 MiB. Deletion deactivates every entry in a file's entry set and reuses
  inactive secondary entries, eliminating orphaned entries rejected by macOS
  `fsck_exfat`. Reject stale deletion handles and reclaim the current on-disk
  allocation. Reject layouts unable to hold the bitmap, upcase table, and root
  directory before writing.
- **hadris-iso:** Zero-pad Joliet and enhanced descriptor escape sequences,
  fixing enhanced-image interoperability with libarchive. Readers and modifiers
  continue to recognize Joliet descriptors written with legacy space padding.
  Reject empty El Torito boot images instead of writing a zero-sector load.
- **hadris-apfs:** Path lookup handles `.` and `..` and requires directories
  for intermediate components and trailing slashes in both sync and async APIs.
  Paths resolving to the volume root return its directory entry.

- **hadris-udf:** The root directory's parent file identifier now points to
  the root ICB rather than the File Set Descriptor, so filesystem checkers no
  longer reject otherwise mountable UDF images.
- **hadris-cpio-cli:** `extract` now skips, with a warning, entries whose names
  are absolute, contain `..`, or lead through a symlink extracted earlier.
  Before, such entries were written outside the output directory.
- **hadris-iso:** Write Rock Ridge relocation placeholders compatible with
  libarchive/bsdtar and use only recognized relocation container names. An
  existing root `rr_moved` or `.rr_moved` directory is reused as the container
  when it is the name libarchive will select, so user trees and relocated paths
  are preserved together. Creation still fails when both recognized names are
  occupied by non-directory entries.
- **hadris-part:** The `write` feature now enables `crc`. Without it,
  `GptDisk` wrote GPT headers whose header and entry-array CRC32 fields were
  zero, which firmware and partitioning tools reject. With `write` enabled,
  reads now also verify these checksums.
- **hadris-udf-cli:** `extract` now fails on entry names that are `.`, `..`,
  or contain a path separator instead of writing outside the output directory.

## [2.4.0] - 2026-09-08

### Added

- **hadris-iso (`unstable-streaming`):** `InputEntryKind::Source` streams a
  file's contents from a reader that is opened while the image is written, so a
  large input no longer has to be held in memory. `FileSource::from_path`
  streams a file on disk. The feature is outside the V2 stability promise.
  ([@zone117x](https://github.com/zone117x),
  [#111](https://github.com/hxyulin/hadris/pull/111))
- **hadris-udf (`unstable-streaming`):** `SimpleFile::from_source` streams a
  file's contents from a `FileSource` that is opened while the image is
  written. The feature is outside the V2 stability promise.
  ([@zone117x](https://github.com/zone117x),
  [#115](https://github.com/hxyulin/hadris/pull/115))

### Fixed

- **hadris-fat (`unstable-exfat`):** The exFAT writer now records a file's size
  as the stream extension's `DataLength` instead of its cluster-rounded
  allocation, and an empty file keeps `AllocationPossible` set with
  `NoFatChain` clear so both `fsck_exfat` and `fsck.exfat` accept it.
  ([@zone117x](https://github.com/zone117x),
  [#116](https://github.com/hxyulin/hadris/pull/116))
- **hadris-iso:** Directory iteration now stops after a malformed record or I/O
  error instead of returning the same error on every call.
  ([@zone117x](https://github.com/zone117x),
  [#113](https://github.com/hxyulin/hadris/pull/113))
- **hadris-iso:** Images too large for an MBR partition entry or for the
  32-bit ISO 9660 volume space size now fail with `InvalidInput` instead of
  writing a truncated sector count.
  ([#105](https://github.com/hxyulin/hadris/issues/105))
- **hadris-iso:** Path table iteration now stops after an I/O or parse error
  instead of returning the same error on every call.
- **hadris-udf:** Files of 1 GiB or more are now recorded with several short
  allocation descriptors. The single descriptor written before overflowed its
  30-bit extent length, so such files read back empty or truncated.
- **hadris-udf (`unstable-streaming`):** An interrupted read from a
  `FileSource` is retried instead of failing the image.

## [2.3.0] - 2026-09-02

### Added

- **hadris-iso:** The ISO writer now emits multi-extent files larger than 4 GiB.
  The allocating reader can consume them incrementally with
  `read_file_chunked`.
  ([@Jozefpodlecki](https://github.com/Jozefpodlecki),
  [#96](https://github.com/hxyulin/hadris/pull/96))
- **hadris-part:** Added `MbrPartition::new_iso_partition` for whole-image
  ISO 9660 partitions in isohybrid-style MBRs.
  ([@Jozefpodlecki](https://github.com/Jozefpodlecki),
  [#96](https://github.com/hxyulin/hadris/pull/96))

### Changed

- **Tests:** FAT and ISO now use the same hosted, external-tool, and manual
  test tiers. CI requires mtools and dosfstools for FAT interoperability and
  xorriso for ISO interoperability, while local runs skip unavailable tools.
- **Development:** The pinned Rust toolchain now installs `rust-analyzer` for
  editor support. ([@Jozefpodlecki](https://github.com/Jozefpodlecki),
  [#100](https://github.com/hxyulin/hadris/pull/100))

### Fixed

- **hadris-iso:** Multi-extent directory planning now counts continuation
  records before assigning file data, preventing creation failures when a
  continuation crosses a directory-sector boundary. `WrittenFile` retains its
  v2.2 field layout for source compatibility.
- **hadris-fat:** FAT name handling is now case-insensitive for long names,
  rejects reserved characters, permits case-only renames, prevents moving a
  directory into its own subtree, and generates valid aliases for leading-dot
  names. Readers still accept existing nonconforming names and prefer an exact
  long-name match when an old image contains entries that differ only by case.
- **hadris-fat:** Failed writes caused by a full data region now release their
  uncommitted clusters and persist a valid FAT32 FSInfo count and next-free
  hint instead of leaving orphaned allocations or stale metadata.
- **hadris-fat:** File and directory creation and rename now allocate distinct
  8.3 aliases when long filenames share the same generated short name. Such
  entries previously appeared through their long names but were rejected as
  duplicate directory entries by `fsck.fat`.
- **hadris-iso:** Non-final extents of multi-extent files are now sized as a
  multiple of the configured logical block size instead of always 2048 bytes,
  as required by ECMA-119 6.5.4.

## [2.2.0] - 2026-08-24

### Added

- **hadris-fat:** `FileReader` now supports start-, current-, and end-relative
  seeking in both the synchronous and asynchronous APIs, including buffered
  and cached-chain readers.
  ([@stlankes](https://github.com/stlankes),
  [#89](https://github.com/hxyulin/hadris/pull/89))
- **hadris-fat:** New `Error::StaleEntry` (with the `write` feature) reported by
  the mutating APIs and `FileReader` when a `FileEntry` handle no longer refers
  to the same on-disk directory entry (see below).
- **hadris-fat:** New `Error::WriterConflict` (with the `write` feature) returned
  when a second `FileWriter` is opened for a directory entry that already has one
  open (see below).
- **hadris-iso:** New `HybridBootOptions::efi_boot_partition` field and
  `with_efi_boot_partition` builder to expose an El Torito UEFI boot image as a
  GPT EFI System Partition (the equivalent of xorriso's
  `-efi-boot-part --efi-boot-image`). When unset, the writer automatically uses
  the boot image of the single `PlatformId::UEFI` El Torito entry, if there is
  exactly one, so existing UEFI/hybrid consumers gain the ESP without code
  changes. `PlatformId` now derives `PartialEq`/`Eq`.
- **hadris-iso:** New `SizeBreakdown::backup_gpt` estimator component covering
  the backup-GPT region appended to GPT/Hybrid images, so size estimates keep
  their never-underestimates contract for those schemes.

### Fixed

- **hadris-iso:** GPT and Hybrid images now write a complete GPT. The writer
  appends a backup-GPT region (backup entry array plus backup header) after the
  ISO data, so `alternate_lba` points at a real backup header instead of
  unwritten sectors, and both headers use the standard 128-entry array via
  `hadris-part::GptDisk` (previously 4 or 2 entries were advertised and no
  backup was written). `volume_space_size` covers the appended region, so tools
  that copy `volume_space_size` logical sectors preserve the backup GPT.
- **hadris-iso:** The GPT partition layout is now meaningful: basic-data
  partitions cover exactly the ISO data area (the previous single partition
  spanned LBA 34 to `disk_size - 34`, an extent with no valid filesystem), and
  the EFI System Partition entry covers the El Torito UEFI image's exact
  sectors. Partitions start no earlier than 512-byte LBA 64, where the ISO
  volume descriptors begin; tools that convert ISOHYBRID GPT images to MBR
  (such as `limine bios-install`) embed boot code below sector 63 and reject
  partitions starting earlier. The hybrid MBR mirrors the ESP as type `0xEF` alongside the `0x17`
  ISO partition instead of mirroring only the bogus basic-data range.
- **hadris-part:** `HybridMbrBuilder` no longer undersizes the protective MBR
  entry by one sector. The entry now covers LBA 1 through the sector before the
  first mirrored partition inclusive (33 sectors for a partition starting at
  LBA 34), and `end_chs` is consistent with `sector_count` in every branch.
- **hadris-part:** Corrected the byte values of many well-known partition-type
  `Guid` constants, which did not match their canonical GUIDs (all `FREEBSD_*`,
  `SOLARIS_*`, `NETBSD_*`, and `VMWARE_*` constants, the `LINUX_ROOT_*`,
  `LINUX_HOME`, `LINUX_SRV`, and `LINUX_LUKS` constants,
  `WINDOWS_STORAGE_SPACES`, and several `APPLE_*` constants). All constants are
  now defined from their canonical GUID strings at compile time, with the
  sources referenced in the code and a regression test asserting each
  constant's textual form.

- **hadris-fat:** Overwriting an existing file through `write_file` no longer
  leaks the file's previous cluster chain. The writer now follows and reuses
  the existing chain, and `finish()` frees any tail clusters left over when
  the new contents are shorter than the old, keeping the FAT and the FSInfo
  free-cluster count consistent. Previously every overwrite of a multi-cluster
  file orphaned all but its first cluster, eventually failing with
  `NoFreeSpace` (#90).
- **hadris-fat:** `create_dir` no longer leaks a cluster when it fails after
  allocating the directory's data cluster (e.g. `DirectoryFull` on a full
  fixed root, or an over-long name). The data cluster is now allocated only
  after the fallible name/slot steps succeed, matching `create_file`.
- **hadris-fat:** `FileWriter::new_append` no longer overwrites the last
  cluster of a file whose size is an exact multiple of the cluster size. The
  writer now positions past the full final cluster so appended data extends
  the file instead of clobbering its tail.
- **hadris-fat:** Stale `FileEntry` handles can no longer corrupt an unrelated
  file. If a file is deleted and its directory slot reused, operating through
  the old handle previously freed the new file's chain, cleared its
  `DIRECTORY` bit, moved it, or clobbered its entry. `delete`, `rename`,
  `truncate`, `set_attributes`, `set_times`, and `FileWriter::finish` now
  revalidate the slot's on-disk short name, creation timestamp, and
  not-deleted marker before acting and return `Error::StaleEntry` on mismatch.
  FAT carries no per-entry identity, so this is best-effort: a slot re-taken by
  a same-named file is distinguished only by the creation timestamp, which has
  10 ms resolution and is constant under the `no_std` `EpochTimeProvider`.
  Passing `created` to `set_times` rewrites that field and therefore
  invalidates other handles to the same file. `delete` also marks the
  entry deleted before freeing its chain so a mid-operation error cannot leave
  a live entry pointing at freed clusters.
- **hadris-fat:** A `FileReader` held across a delete and cluster reuse no
  longer discloses the reusing file's data. The reader revalidates its
  directory slot before serving bytes and returns `Error::StaleEntry` instead.
- **hadris-fat:** `create_file` and `create_dir` through a stale `FatDir` (its
  directory was deleted and the cluster reused) no longer write directory
  entries into an unrelated file's data. Both revalidate the directory's own
  entry first and return `Error::StaleEntry` on mismatch. The root directory,
  which cannot be deleted, is always accepted.
- **hadris-fat:** `FileWriter::finish` now reports I/O and FAT-update failures
  instead of masking them. With the `dirty-file-panic` feature, an error
  returned part-way through `finish` used to trip the drop guard on the way
  out, panicking about a writer that had in fact been finished. The guard now
  fires only for a genuinely forgotten `finish()`.
- **hadris-fat:** Opening two `FileWriter`s for the same file no longer lets
  them independently allocate and cross-link one cluster chain (the last
  `finish()` won and orphaned the other writer's clusters). The volume now
  tracks the directory slot of each open writer and returns
  `Error::WriterConflict` for a second writer on the same entry; the slot is
  released when the writer is finished or dropped.
- **hadris-fat (`unstable-exfat`):** Extending a file across a cluster boundary
  onto a fragmented layout now writes the FAT chain links, so data past the
  first cluster is reachable on read-back. The writer linearizes a contiguous
  file's prefix into the FAT when it first becomes fragmented and links each
  appended cluster onto the tail.
- **hadris-fat (`unstable-exfat`):** `allocate_clusters` is now authoritative
  against the allocation bitmap. Its fragmented fallback previously scanned the
  FAT for zero entries and re-handed-out clusters the contiguous (bitmap-only)
  path had already allocated; it now reserves clusters from the bitmap and
  links them in the FAT, rolling the reservations back if either step fails
  and returning `NoFreeSpace` when the volume is full.
- **hadris-fat (`unstable-exfat`):** `create_dir`, `delete`, and `truncate` now
  flush the allocation bitmap. Previously only the file writer persisted it, so
  a directory's allocation or a freed chain was lost on remount.
- **hadris-fat (`unstable-exfat`):** Truncating a fragmented file now frees the
  dropped tail clusters in the allocation bitmap, not only in the FAT, so the
  space is reclaimed and the bitmap and FAT stay consistent.
- **hadris-fat (`unstable-exfat`):** Directory entry sets are no longer placed
  across a cluster boundary (they were written linearly, which is wrong for a
  fragmented directory), and scanning a directory with an unknown size no longer
  walks past its allocation into unrelated data.
- **hadris-fat (`unstable-exfat`):** Overwriting a contiguous, multi-cluster
  file in place now reuses the file's own already-allocated clusters. Crossing a
  cluster boundary during an overwrite previously saw the file's next cluster as
  "already allocated" and allocated a brand-new cluster instead, orphaning the
  old one in the bitmap and needlessly fragmenting the file (the #90 pattern for
  the exFAT path).
- **hadris-fat (`unstable-exfat`):** exFAT formatting computes its cluster-heap
  geometry in 64-bit arithmetic and range-checks the results. A volume larger
  than ~2 TiB previously truncated the sector count to `u32`, silently sizing
  the filesystem to a fraction of the device; oversized geometry now returns
  `VolumeTooLarge` instead of corrupting the layout.
- **hadris-udf:** dstring decoding no longer includes one trailing garbage byte
  (usually a NUL). The dstring length byte counts the compression-ID byte, so
  `PrimaryVolumeDescriptor::volume_id()`, `LogicalVolumeDescriptor::volume_id()`,
  and `FileSetDescriptor::file_set_id()` previously returned values like
  `"LABEL\0"` and equality comparisons against the written label failed. The
  decoder also guards hostile length bytes without panicking.
- **hadris-udf:** 16-bit (UTF-16) dstrings and filenames are now decoded with
  proper surrogate-pair handling. Characters outside the Basic Multilingual
  Plane were previously dropped from names, so files written with such names
  could not be listed or found by name. Unpaired surrogates decode to U+FFFD.
- **hadris-cd:** Creating an image without a name-preserving namespace (Joliet
  disabled and Rock Ridge off) no longer fails with `ISO writer did not produce
  the planned file` for names the ISO 9660 charset sanitizes, and no longer
  produces images whose ISO and UDF namespaces diverge for sanitized directory
  names. The writer now maps ISO names onto the shared tree before writing and
  deduplicates them within each directory.
- **hadris-cd:** Rock Ridge metadata requested with `rock_ridge` creation
  options or the CLI's `-R` flag is now written. The base ISO namespace did not
  advertise RRIP support, so hadris-iso silently skipped the system-use fields.
- **hadris-cd:** The CLI's `verify` command now compares Rock Ridge alternate
  names when present, so `-R` images verify cleanly.
- **hadris-iso:** `PrimaryVolumeDescriptor::new` and
  `SupplementaryVolumeDescriptor::new_evd` no longer panic on volume names
  longer than 32 characters. The constructors truncate or substitute invalid
  input, while the writer rejects an over-long `volume_name` with
  `InvalidInput`.
- **hadris-io:** Converting `ErrorKind::UnexpectedEof` and
  `ErrorKind::WouldBlock` to `std::io::ErrorKind` now preserves the kind instead
  of mapping both to `Other` through the embedded-io conversion.
- **hadris-io:** `Cursor::seek` uses checked position arithmetic. Overflowing
  seeks return `InvalidInput`, and `SeekFrom::Start` accepts offsets above
  `i64::MAX`, matching `std::io::Cursor`.
- **hadris-storage:** Building with neither the `sync` nor `async` feature no
  longer emits dead-code warnings.
- **tools:** All five CLI tools reset `SIGPIPE` to the default disposition on
  Unix, so piping output into commands such as `head` exits without a
  broken-pipe panic.
- **hadris-udf-cli:** `create --revision` now accepts only the supported UDF
  revisions: 1.02, 1.50, 2.00, 2.01, 2.50, and 2.60.

### Documentation

- **hadris-io:** Corrected the claim that the I/O traits re-export from
  `std::io` under the `std` feature. They are Hadris traits with blanket impls
  for standard-library types. The docs now mark `alloc` as a no-op, and the
  package no longer contains the unused `traits.rs`.
- **hadris-cd:** The README quick start now opens the output file for reading
  and writing, as required by `OpticalImageWriter::finish`. The runtime error
  for a write-only target now states that requirement.
- **hadris-fixed:** Documented that `From<&[u8]>` for `FixedBytes` panics on
  over-long slices and that `try_from_slice` is the fallible alternative.
- **hadris-common:** Corrected the `sync` feature's default in the crate-level
  feature table.

## [2.1.0] - 2026-08-18

### Added

- **hadris-fat:** Directory entries and parse results now implement `Clone`,
  allowing parsed metadata to be retained independently of directory iterators.
  ([@stlankes](https://github.com/stlankes),
  [#84](https://github.com/hxyulin/hadris/pull/84))
- **Release automation:** Added a manually triggered GitHub Actions workflow
  that validates and publishes the workspace crates in dependency order, tags
  the release, and creates GitHub release notes from this changelog entry.

### Changed

- **hadris-fat:** `TimeProvider` and `OemCpConverter` now require `Sync`, which
  allows a `FatVolume` that uses them to be moved into a mutex and shared across
  threads. ([@stlankes](https://github.com/stlankes),
  [#83](https://github.com/hxyulin/hadris/pull/83))

### Fixed

- **hadris-common:** Replaced the GPL-licensed `noalloc` dependency with a
  compatibility layer backed by `heapless` while preserving the existing
  fixed-capacity collection API.
- **Build:** Added a `cargo-deny` CI gate that rejects dependencies outside the
  workspace's permissive-license allowlist.
- **hadris-fat:** Rejected FAT32 images whose BPB root cluster is outside the
  data-cluster range at mount time, and treated directory entries whose first
  cluster is below 2 as empty, fixing `attempt to subtract with overflow`
  panics on corrupt images (found by `cargo fuzz run fat_read`).
- **hadris-fat:** Short (8.3) names containing OEM high bytes no longer panic
  `FileEntry::name`, `ShortFileName::matches`, or the `Debug` impl on
  untrusted images; such names are decoded lossily, and a non-panicking
  `ShortFileName::try_as_str` was added.
- **hadris-fat:** `FileReader::read_to_vec` no longer pre-allocates the full
  claimed file size, so a corrupt entry advertising gigabytes on a tiny image
  cannot force an out-of-memory abort.
- **hadris-part:** Partition end-LBA and size computations now saturate
  instead of panicking on corrupt MBR/GPT entries whose start + size exceeds
  the integer range (found by the new `part_read` fuzz target).
- **hadris-part:** GPT reads bound the untrusted partition-entry array
  (entry count and LBAs) against the actual image size before allocating or
  seeking, returning `DiskTooSmall`/`BackupHeaderIo` instead of panicking on
  multiply overflow or allocating hundreds of GiB.
- **hadris-fat (exFAT):** Boot-sector validation no longer panics on shift
  fields whose sum overflows `u8`, and cluster arithmetic (`cluster_to_offset`,
  `is_valid_cluster`, FAT table bounds) saturates instead of over- or
  underflowing on corrupt boot-region values (found by the new `exfat_read`
  fuzz target).
- **hadris-ntfs:** Mount-time record sizes (MFT/index) and per-stream sizes
  (`$BITMAP`, index allocation blocks, `FileReader::read_to_vec`) derived
  from untrusted on-disk fields are now bounded against the actual data
  source or volume capacity, so a corrupt boot sector or attribute cannot
  force an out-of-memory abort (found by `cargo fuzz run ntfs_read`).
- **hadris-ntfs:** Mount rejects a `$UpCase` stream whose declared size is
  not exactly the 128 KiB table before reading it, so a corrupt attribute
  claiming gigabytes (backed by a huge claimed volume) cannot force an
  out-of-memory abort (found by `cargo fuzz run ntfs_read`).
- **hadris-fat:** An LFN entry with the last-entry flag but a sequence count
  of zero no longer starts a long-name sequence, fixing an
  `attempt to subtract with overflow` panic in the sequence countdown
  (found by `cargo fuzz run fat_read`).
- **hadris-fat:** FAT12/16 fixed-root directory iteration no longer stops
  after the first 4 KiB window, which silently dropped entries past slot 128
  of larger roots (e.g. the standard 224-entry floppy root) and could make
  `find`/`open_path` miss existing files (found by manual audit).
- **hadris-fat (exFAT):** Mount rejects an allocation bitmap whose claimed
  `data_length` exceeds the cluster heap, directory iteration and file
  reads/seeks return `ClusterLoop` on cyclic FAT chains instead of looping
  forever, and allocation-bitmap cluster arithmetic saturates instead of
  over- or underflowing (found by manual audit).
- **hadris-fat (tool):** `scan_fat`/`verify` no longer pre-allocate from
  claimed BPB geometry, and the recursive directory walks cap nesting depth
  with a `CorruptFilesystem` error instead of overflowing the stack on cyclic
  directory graphs (found by manual audit).
- **hadris-ntfs:** `attr::parse_index_entries` validates a caller-supplied
  node-header offset with checked arithmetic and returns
  `InvalidIndexEntry` instead of panicking on out-of-range values
  (found by manual audit).
- **hadris-part:** `PartitionInfo::size_bytes`, CHS-to-LBA conversion,
  hybrid-MBR building, `GptDisk` geometry helpers, and the GPT write path
  now use checked or saturating arithmetic, fixing divide-by-zero and
  overflow panics on crafted tables — and, in release builds, potential
  writes to wrapped offsets. Reading a GPT with `block_size` below the
  header size returns `InvalidBlockSize`. The GPT fuzz-regression tests are
  now gated off the `crc` feature, which rejects the crafted images earlier
  with a checksum error (found by manual audit).
- **hadris-iso:** `IsoDir::read_entries` bounds a directory's claimed size
  against the actual image before allocating, matching `read_file`.
  `IsoModifier::open` returns an error on images without a primary volume
  descriptor instead of panicking, rejects cyclic directory graphs (depth
  cap plus extent-visit tracking) instead of overflowing the stack, and
  skips version-only (`;1`) directory names instead of panicking in
  `finish()` (found by manual audit).
- **hadris-iso:** Rock Ridge continuation areas are now written after the
  directory records that reference them, directory extents are assigned
  pre-order (parents before children), and file data is written after the
  whole directory region. Streaming readers only follow CE pointers to
  later positions and ignore directories whose extent is lower than their
  scan position, so libarchive/bsdtar previously rejected hadris-written
  Rock Ridge images outright with "Invalid parameter in SUSP CE
  extension" and still could not list nested directories once the CE
  placement was fixed. bsdtar now lists hadris-written images cleanly.
  The writer plans the full layout (sizes are extent-independent) before
  writing, so emitted images are deterministic and the floor set by
  `create_with_allocation_floor` still reserves the low sectors.
- **hadris-iso:** `pad_align_sector` now zero-fills padding instead of
  seeking past it, so emitted bytes no longer depend on the target
  reading unwritten regions back as zeros (reused buffers, block
  devices). Output on fresh files and memory cursors is unchanged.
- **hadris-udf:** `UdfWriter::write_file_entry` returns
  `TooManyAllocationDescriptors` instead of panicking when the descriptors
  exceed a file entry, and `UdfWriter::create` rejects directory trees
  deeper than 128 levels with `DirectoryNestingTooDeep` instead of
  overflowing the stack (found by manual audit).
- **hadris-udf:** Allocation descriptors and file-identifier ICBs are now
  parsed without requiring pointer alignment, so a corrupt File Entry with an
  odd `extended_attributes_length` (or FIDs at unaligned offsets) no longer
  panics inside bytemuck on the misaligned cast (found by
  `cargo fuzz run udf_read`).
- **hadris-cpio:** `read_entry_data` returns `Error::BufferSizeMismatch`
  before consuming any bytes instead of panicking when the caller's buffer
  does not match the entry's claimed file size (found by manual audit).
- **hadris-fat:** Directory enumeration now skips any entry carrying the
  `VOLUME_ID` attribute bit (except exact LFN components), so a corrupt
  entry combining `VOLUME_ID` with `DIRECTORY` is no longer listed and
  recursed into as a directory, matching the FAT spec and mtools (found by
  differential fuzzing against mdir).

## [2.0.0] - 2026-08-09

First stable release of the V2 API. This entry consolidates the changes made
across the `2.0.0-rc.4` candidate and the subsequent specification-conformance
work; the public API frozen during the release-candidate series is now stable
under Semantic Versioning.

### Added

- **hadris-ntfs:** Added an experimental, read-only NTFS leaf crate with
  validated boot geometry, MFT and directory traversal, resident/non-resident
  file reading, sparse runs, Unicode names, and sync/async `no_std` support.
  ([@aruiz](https://github.com/aruiz))
- **Facade crates:** Added package READMEs for `hadris-archive`,
  `hadris-block`, and `hadris-optical`.
- **Specification compliance:** Added a compliance catalog framework with
  pinned source digests and extracted requirement sets for ECMA-119, ECMA-167,
  UDF 1.02, the ECMA TR/71 bridge format, and source-bounded NTFS MFT
  behavior.

### Fixed

- **hadris-iso:** Enforced ECMA-119 invariants and validated descriptor
  conformance; the aligned image tail is now preserved.
- **hadris-udf:** Corrected anchor and Volume Descriptor Sequence layout, and
  made descriptor validation and decoding portable across targets.
- **hadris-cd:** Conformed the UDF bridge descriptor layout and reserved space
  for the trailing UDF anchor.
- **hadris-cpio:** Enforced `newc` archive invariants and accepted aligned
  trailerless archives.
- **hadris-fat:** Validated BPB geometry, enforced filesystem integrity rules,
  and supported checksum validation across read tiers.
- **hadris-part:** Hardened partition metadata handling.
- **hadris-iso-cli:** Extension filenames are displayed correctly and filename
  namespace semantics are respected.

### Changed

- **Build / MSRV:** The workspace now uses Cargo resolver 3 so dependency
  resolution prefers releases compatible with the declared Rust 1.88 MSRV.
- **Documentation:** Removed superseded V2 planning, migration, performance,
  and internal agent-design notes; consolidated the active specification
  annotation rules in `docs/spec-coverage.md`.
- **hadris-fat:** Expanded cache documentation with the builder, transparent
  routing, explicit flush, capacity, and sync-only behavior.
- **Specification compliance:** Full claims now require runnable test evidence;
  CI checks evidence existence and bidirectional coverage-table parity.
- **hadris-ntfs:** Public API documentation is now enforced with
  `deny(missing_docs)`.
- **hadris-cpio:** The optional parser is now crate-internal.

## [2.0.0-rc.3] - 2026-07-22

### Added

- **hadris-iso:** Added an explicit ISO interchange `BaseIsoLevel::Level3` and
  corrected the CLI `--level 3` mapping.
- **hadris-iso:** Allocation-free readers now discover and explicitly select
  the ISO 9660:1999 enhanced namespace, including its root directory.

### Fixed

- **hadris-udf:** Directory FID extents are planned from exact encoded record
  lengths instead of an unsafe per-entry estimate.
- **hadris-udf:** OSTA CS0 filenames now select compression ID 8 or 16 from
  their Unicode contents, enforce the 255-byte encoded limit, and decode
  8-bit values as one-byte Unicode code points.
- **hadris-iso:** `has_evd()` now reports an ISO 9660:1999 Enhanced Volume
  Descriptor rather than implying that UDF is present.

### Changed

- **hadris-io / hadris-common:** `std` no longer activates `sync`; hosted
  support and I/O mode selection are independent.
- Broken Markdown links now fail the documentation build.

## [2.0.0-rc.2] - 2026-07-19

### Added

- **hadris-iso:** Added a zero-allocation `IsoReader` for sync and async
  `no_std` builds, including ISO 9660/Joliet namespace selection, nested path
  lookup, caller-buffered reads, and multi-extent file streaming.
- **hadris-fat:** Added `NtCaseFlags` and `FileEntry::nt_case` /
  `ShortFileName::with_nt_case` so lowercase 8.3 short names round-trip in their
  original case.
- **hadris-iso:** `EmulationType` now names the El Torito boot media types
  (1.2/1.44/2.88 MB floppy and hard-disk emulation) with an `is_emulated`
  helper, so bootable images can request emulated media. Emulated boot entries
  default their load size to one virtual sector.
- **hadris-iso:** Rock Ridge `TF` timestamp entries now include the creation
  time when the input entry carries one (new `RripBuilder::add_tf`), alongside
  the existing modify and access times.
- **hadris-fat:** `Fat12` and `Fat16` now expose `allocate_chain` and
  `extend_chain`, matching `Fat32`, for callers doing manual multi-cluster
  allocation.
- **hadris-iso:** The allocation-free `IsoReader` can now resolve Rock Ridge
  alternate names: `IsoDirEntry::rrip_name_into` decodes the `NM` field into a
  caller buffer and `rrip_name_matches` compares it, both without allocating.
  (Inline system-use areas only; `CE`-continued names are not followed.)

### Removed

- **hadris-iso:** Removed the unused, always-empty `read::SupportedFeatures`
  bitflags stub.

### Fixed

- **hadris-iso:** `IsoImage::open` now rejects images that declare a logical
  block size other than 2048 with a clear `Unsupported` error, instead of
  silently misreading their extents. (The allocation-free `IsoReader` honors the
  declared block size; full non-2048 support in `IsoImage` remains future work.)
- **hadris-iso:** Joliet file identifiers are now encoded as conformant UCS-2:
  characters outside the Basic Multilingual Plane are substituted with `_`
  instead of leaking UTF-16 surrogate pairs into the field, and names are capped
  at the Joliet 64-character limit (previously up to 103). `encode_joliet_name`
  is likewise BMP-safe.
- **hadris-iso:** Directory records are now written in ascending File Identifier
  order (ECMA-119 9.3) instead of input/tree order, so images validate against
  strict readers.
- **hadris-iso:** Writing a file larger than 4 GiB now fails with a clear error
  instead of silently truncating its length to 32 bits. Multi-extent records
  (which would lift the limit) are not yet emitted.
- **hadris-fat:** Lowercase 8.3 names (e.g. `readme.txt`) are now stored as a
  single short entry with the Windows NT `DIR_NTRes` case flags and read back in
  their original case, instead of being uppercased on read or spending a
  long-file-name entry. `rename` now records case flags for the new name rather
  than carrying over the source entry's.

### Documentation

- Expanded the `@hadris-spec` compliance annotations and `docs/spec-coverage.md`
  to cover more ISO volume descriptors, path tables, and El Torito section
  entries, the FAT FSInfo sector, and a new `hadris-part` (MBR/GPT) section.
- Completed the in-repo ISO 9660 specification notes (volume descriptors, path
  table, directory record, and an extensions index) and documented the ISO
  writer's known limitations.
- Recorded caching and performance findings deferred out of 2.0.
- Added a Docusaurus documentation site with getting-started, crate-selection,
  migration, release-candidate, and task-oriented FAT, partition, ISO, CPIO,
  and `no_std` guides.
- Added GitHub Pages build and deployment automation for the documentation
  site.
- Added runnable workspace examples for listing FAT images and partition
  tables, detecting optical formats, and creating CPIO archives.

### Changed

- Removed the unused top-level `tests` and `resources` placeholders; tests and
  fixtures remain colocated with their owning crates.

## [2.0.0-rc.1] - 2026-07-16

### Added

- **hadris-cd-cli:** New `hadris-cd` utility for creating, inspecting, and
  verifying ISO 9660/UDF bridge images, including Joliet, Rock Ridge, El Torito,
  and hybrid MBR/GPT options.
- **hadris-cd / hadris-iso:** Direct non-empty bridge qualification through
  both concrete readers and an ISO allocation-floor API for collision-free
  composition with other on-disc metadata.
- **hadris-fat-cli:** `cat`, selective and recursive extraction, and recursive
  FAT image creation with automatic or explicit sizing.
- **hadris-part:** `read` is now a default feature; I/O extension traits
  (`MasterBootRecordReadExt`, `GptDiskReadExt`, `DiskPartitionSchemeReadExt`,
  and write counterparts) are re-exported at the crate root.
- **hadris-part:** Explicit `crc` / `rand` feature flags; docs.rs builds with
  all features.
- **hadris-part:** I/O roundtrip integration tests for MBR read/write and
  scheme detection.
- **hadris-macros:** Dual sync/async integration guide in the crate README.
- **CI:** `check-features` tiers for `hadris-io` async and `hadris-part`
  async-read / crc.
- **hadris-udf:** Public `UdfFs::read_file`; directory listings populate
  `UdfDirEntry::size` from each file ICB.
- **hadris-udf-cli:** `cat` and `extract` subcommands.
- **Async integration coverage:** Direct leaf-level runtime tests for FAT
  traversal and multi-cluster reads, GPT detection/opening, ISO descriptor and
  file reads, and UDF nested traversal/file reads.

### Changed

- **CLI tools:** Canonical installed binaries now form the `hadris-fat`,
  `hadris-iso`, `hadris-udf`, and `hadris-cpio` family. Existing executable
  names remain compatibility aliases, and CPIO standardizes on `ls` with
  `list` retained as an alias.
- **Workspace cleanup:** Removed the unpublished `hadris-cli` FAT debug stub;
  the supported V2 command-line surface is the specialized `hadris-*` family.
- **Project positioning and package metadata:** Reframed Hadris as a layered
  Rust storage stack, documented its architecture and target environments, and
  refreshed the `hadris`, FAT, ISO, UDF, block, and storage crate descriptions
  and search keywords.
- **Public API documentation:** Completed and now enforce missing-doc coverage
  for the fixed-capacity, I/O, common, storage, block facade, optical facade,
  FAT, partition, ISO, UDF, CPIO, and hybrid optical writer crates.
- **Release process:** Removed shared workspace versioning and the obsolete
  `cargo-release` configuration. Every current package now declares version
  `2.0.0-rc.1` in its own manifest.

- **hadris-part:** `PartitionError::Io` now wraps `hadris_io::Error` (with
  `std::error::Error::source` under `std`) instead of discarding context.
- **hadris-cd:** Missing/unreadable source paths during ISO tree conversion
  now return `CdError` instead of silently writing empty files.
- **hadris-iso / hadris-fat / hadris-udf:** Documented known limitations in
  crate-level rustdoc.
- **CI / process:** MSRV pinned to Rust 1.88.0 (required for `let`-chains in
  `hadris-macros`; `rust-toolchain.toml`, workspace `rust-version`, CI
  toolchain); CLI `--help` smoke job; workspace `cargo doc` job; Dependabot
  for Cargo and GitHub Actions; CONTRIBUTING.md. Fuzz harnesses remain
  local-only (not PR CI).

## [1.2.1] - 2026-07-09

### Added

- **Fuzzing:** Coverage-guided fuzz harnesses for `cpio_read`, `fat_read`,
  `iso_read`, and `udf_read`, with a committed seed corpus (including CPIO
  allocation-DoS regressions).
- **SECURITY.md:** Project security policy.

### Fixed

- **hadris-fat / hadris-iso / hadris-udf / hadris-cpio:** Bound untrusted length
  fields before allocating; reject inputs that previously panicked readers.
- **hadris-udf:** Validate File Entry allocation window before slicing.
- **hadris-fat:** Skip volume label entries when listing directories.

### Documentation

- Workspace and crate READMEs updated for API accuracy and version `1.2.1`.

## [1.2.0] - 2026-06-13

### Added

- **hadris-fat:** `FatFs::builder` / `FatFsBuilder` for configuring a volume
  before mount, with pluggable providers:
  - `with_time_provider` — custom clock (`TimeProvider`) for directory-entry
    timestamps.
  - `with_oem_converter` — custom OEM codepage (`OemCpConverter`) for short
    (8.3) filename encoding.
  - `with_fat_cache` — optional LRU FAT-sector cache (requires the `cache`
    feature; sync API only).
- **hadris-fat:** Long filename (VFAT/LFN) **write** support — create and
  delete entries with names up to the 255 UTF-16 code-unit spec cap, including
  supplementary-plane (surrogate-pair) characters.
- **hadris-fat:** Volume timestamp, label, and status-flag (`dirty`,
  `io_errors`) read APIs, sourced from the FAT-resident status word (`FAT[1]`).
- **hadris-fat:** `cache` feature — LRU FAT-sector cache reducing redundant
  seek+read I/O for FAT entry access; dirty entries flush to all FAT copies on
  eviction. `cache` implies `sync`.
- **hadris-fat:** `defmt` support for error types in embedded/no-std contexts.
- **CI/safety:** Miri jobs covering historically-unsafe code paths — LFN
  UTF-16 / surrogate-pair handling and LFN write encoding / union access.

### Changed

- **hadris-fat:** Errors now carry I/O context (`IoContext`) describing the
  failed operation instead of a bare I/O error.
- **hadris-part:** MBR LBA and GPT on-disk fields use `endian-num` typed
  endian fields instead of manual byte handling.
  ([@aruiz](https://github.com/aruiz),
  [#21](https://github.com/hxyulin/hadris/pull/21))
- **Workspace:** endianness types moved to `zerocopy`; `alloc` error types
  supported in no-std builds.

### Fixed

- **Soundness:** Eliminated UTF-8 undefined behavior when converting disk
  bytes to `&str` in LFN, `IsoStr`, and `IsoString`; removed unsoundness in
  `FixedFilename::as_str`.
- **hadris-fat:** Guard against infinite loops on corrupt cluster chains
  (cluster-loop / out-of-bounds / bad-cluster markers now return errors).
- **hadris-fat:** FAT32 `FSInfo` was not flushed on some write paths.
- **hadris-udf:** Fixed errors when parsing Windows 11 ISO images.
  ([@Jozefpodlecki](https://github.com/Jozefpodlecki),
  [#29](https://github.com/hxyulin/hadris/pull/29))
- **hadris-iso:** Auto-convert lowercase in PVD string fields instead of
  panicking.
- **Docs:** Fixed broken rustdoc intra-doc links (`OemCpConverter`, `FAT[1]`);
  docs.rs builds `hadris-fat` with the full stable sync feature set while the
  unstable exFAT preview remains opt-in.
- **hadris-fat:** The `tool` feature now implies `sync` and is emitted only
  in the sync slice — the analysis/verify utilities iterate directories
  synchronously, so `--features async,tool` previously failed to compile.
- **hadris-fat:** All sync-only cache code (`with_cached_fat`,
  `with_fat_cache_locked`, `fat_cache`, internal `*_via_cache` helpers) is
  now confined to the sync slice, so `--features async,cache` and
  `--all-features` compile (the cache is simply bypassed under async).
- **hadris-fat:** Long-filename entry runs may now cross directory cluster
  boundaries, including maximum-length names and directory extension.

### Known limitations

- **async + cache:** The FAT-sector cache is sync-only. Driving a volume
  through the async API silently bypasses the cache (async-aware caching is
  deferred — see the `cache` feature note in `hadris-fat/Cargo.toml`).
- **exFAT:** Available only as the leaf-crate `unstable-exfat` preview. It is
  outside the V2 API stability promise and unified block opener; fragmented
  system metadata, directory growth/general cross-cluster entry placement,
  async operation, TexFAT, and repair workflows remain unsupported.

## [1.1.0] - 2026-03-12

### Added

- **hadris-fat:** Added configurable FAT table readahead and reduced fragmented
  file reads to one I/O operation when `FileReader` uses a cached chain.
  ([@aruiz](https://github.com/aruiz),
  [#13](https://github.com/hxyulin/hadris/pull/13),
  [#15](https://github.com/hxyulin/hadris/pull/15))

### Fixed

- **hadris-fat:** Corrected FAT32 entry endianness and fixed cached builds to use
  the volume's cluster bounds. ([@aruiz](https://github.com/aruiz),
  [#11](https://github.com/hxyulin/hadris/pull/11),
  [#12](https://github.com/hxyulin/hadris/pull/12))
- **Build:** Disabled `thiserror` default features so the workspace builds as
  `no_std`. ([@aruiz](https://github.com/aruiz))

[Unreleased]: https://github.com/hxyulin/hadris/compare/v3.0.0-rc.5...HEAD
[3.0.0-rc.5]: https://github.com/hxyulin/hadris/compare/v3.0.0-rc.4...v3.0.0-rc.5
[3.0.0-rc.4]: https://github.com/hxyulin/hadris/compare/v3.0.0-rc.3...v3.0.0-rc.4
[3.0.0-rc.3]: https://github.com/hxyulin/hadris/compare/v3.0.0-rc.2...v3.0.0-rc.3
[3.0.0-rc.2]: https://github.com/hxyulin/hadris/compare/v3.0.0-rc.1...v3.0.0-rc.2
[3.0.0-rc.1]: https://github.com/hxyulin/hadris/compare/v2.5.0...v3.0.0-rc.1
[2.5.0]: https://github.com/hxyulin/hadris/compare/v2.4.0...v2.5.0
[2.4.0]: https://github.com/hxyulin/hadris/compare/v2.3.0...v2.4.0
[2.3.0]: https://github.com/hxyulin/hadris/compare/v2.2.0...v2.3.0
[2.2.0]: https://github.com/hxyulin/hadris/compare/v2.1.0...v2.2.0
[2.1.0]: https://github.com/hxyulin/hadris/compare/v2.0.0...v2.1.0
[2.0.0]: https://github.com/hxyulin/hadris/compare/v2.0.0-rc.3...v2.0.0
[2.0.0-rc.3]: https://github.com/hxyulin/hadris/compare/v2.0.0-rc.2...v2.0.0-rc.3
[2.0.0-rc.2]: https://github.com/hxyulin/hadris/compare/v2.0.0-rc.1...v2.0.0-rc.2
[2.0.0-rc.1]: https://github.com/hxyulin/hadris/compare/v1.2.1...v2.0.0-rc.1
[1.2.1]: https://github.com/hxyulin/hadris/compare/v1.2.0...v1.2.1
[1.2.0]: https://github.com/hxyulin/hadris/compare/v1.1.0...v1.2.0
[1.1.0]: https://github.com/hxyulin/hadris/releases/tag/v1.1.0
