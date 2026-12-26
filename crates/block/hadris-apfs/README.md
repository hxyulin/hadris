# hadris-apfs

`hadris-apfs` is an experimental APFS container reader and filesystem driver.
Ordinary mounts are read-only; the opt-in `write` feature adds formatting of
new containers and restricted existing-volume mutations. It supports
synchronous and asynchronous I/O and can be used in `no_std` environments with
an allocator. Its API is outside the Hadris 3.x stability promise and may
change in a minor release; depend on it with `hadris-apfs = "~3.0"` to take
only compatible updates.

The crate is suitable for inspecting unencrypted APFS images and, with the
`encryption` feature, password-encrypted single-key APFS volumes made by macOS. It
is not a recovery, repair or forensic implementation.

`sync::ApfsFs` and `async_::ApfsFs` implement the V3 `FileSystem` trait,
so generic `Volume` paths, file handles, walks and extraction work on APFS.
Mounting needs an allocator, but not `std`. `Container` retains native container,
checkpoint, object-map and space-manager inspection. I/O errors retain the
backend's error through `hadris_fs::Error<D::Error>`.

`Container::open` returns an owned device on failure through `MountError` in
both modes. Use `into_parts()` to inspect the error and recover the device,
or `into_error()` to discard the device and propagate the I/O failure.

A default mount requires exactly one volume. Select another with
`ApfsFs::mount_volume(device, options, VolumeSelector::Index(index))`, or select
by APFS object ID, UUID or name. Failed mounts return the device through
`MountError`. The umbrella's `detect` lists APFS containers without
mounting them; its `unstable-apfs` feature adds mounting of single-volume
containers through `open`, native inspection and explicit volume
selection. The unified CLI provides `hadris apfs` commands.
Enable `hadris`'s `unstable-apfs-encryption` feature for password unlocking through its
native re-export. Ordinary format detection does not enable crypto dependencies.

```toml
[dependencies]
hadris-apfs = "~3.0.0"
hadris-fs = "3.0.0"
hadris-io = "3.0.0"
hadris-storage = "3.0.0"
```

```rust,no_run
use hadris_apfs::sync::ApfsFs;
use hadris_fs::{MountOptions, OpenOptions};
use hadris_fs::sync::Volume;
use hadris_storage::host::FileDevice;
use std::io::Read;

let device = FileDevice::open("container.img")?;
let volume = Volume::new(ApfsFs::mount(device, MountOptions::new())?);
for entry in volume.read_dir("/")? {
    println!("{:?}", entry?.name());
}
let mut contents = Vec::new();
volume.open("/notes.txt", OpenOptions::new().read())?.read_to_end(&mut contents)?;
Ok::<(), Box<dyn std::error::Error>>(())
```

The [V3 use cases](../../../docs/apfs-v3-use-cases.md) explain how inspection,
generic file access, VFS operations and volume selection shape this API.

## Supported scope

`VolumeSuperblock::name_comparison()` derives the volume's name policies.
For comparisons chosen by the caller, `NameComparison::new` takes
`hadris_fs::CaseRule` and `NormalizationRule` as independent axes. Case
folding alone does not enable normalization; a volume whose APFS case bit
is set still enables both, as the on-disk rules require.

- Optional software encryption: container and volume keybags, password-based
  PBKDF2-HMAC-SHA256, AES key unwrap and AES-XTS metadata/file reads on
  `APFS_FS_ONEKEY` volumes. Crypto-user selection is independent of volume
  selection; wrong credentials retain the device and report `InvalidInput`
  with `Detail::Credentials`.
- Container superblocks, the checkpoint descriptor ring and checkpoint maps.
  Block zero supplies the geometry and descriptor area; its checksum is not
  required. `latest_superblock` and mounting use the newest descriptor-area
  superblock whose checksum, checkpoint map and object map verify, falling
  back to older checkpoints, then to a verified block zero.
- Container and volume object maps, resolved at the volume's transaction.
- Physical and virtual B-trees, including sealed volumes with hashed index
  entries, nodes stored without object headers and file extents kept in the
  file extent tree.
- Incompatible features: mounting accepts the container feature
  `NX_INCOMPAT_VERSION2` and the volume features `CASE_INSENSITIVE`,
  `NORMALIZATION_INSENSITIVE`, `DATALESS_SNAPS`, `ENC_ROLLED` and
  `SEALED_VOLUME`. Version 1 and Fusion containers, volumes with
  `INCOMPLETE_RESTORE` or the reserved `0x40` bit, and any bit the
  specification does not define fail with `ErrorKind::Unsupported` and
  `Detail::Feature`. Directory keys use the hashed layout
  (`j_drec_hashed_key_t`) on case- or normalization-insensitive volumes and
  the plain layout (`j_drec_key_t`) otherwise.
- Directory listing and path lookup, folded by case and canonical
  decomposition on volumes formatted that way. Path lookup handles `.` and
  `..`, clamps parent traversal at the volume root, and requires directories
  for intermediate components and trailing slashes. Symlinks are returned
  without following them.
- Inode metadata: mode, owner, BSD flags, timestamps and data-stream size.
- Directory names as stored, including names that are not UTF-8 and names
  longer than 255 bytes, up to the key's name-length field (1022 bytes for
  hashed keys). Listings of names longer than `DirEntry::MAX_NAME` fail with
  `NameTooLong` at that entry.
- Damage confined to one node: a directory entry whose inode is missing,
  malformed, of an unknown mode or of another type than the entry records,
  whose extents overlap or leave the container, or whose symlink target is
  stored in a data stream, is listed with the entry's type only. `stat`,
  `read`, `open` and `readlink` on that node return the error.
- File data from extents, with sparse extents and uncovered ranges read as
  zeros.
- Symlink targets and hard links.
- Space manager summaries and chunk-info blocks.

## Experimental writes

Enable `write` (which implies `alloc`) and call `ApfsFs::mount_writable` or
`mount_volume_writable`. Ordinary and password mount constructors remain
read-only even when this feature is enabled. Writable constructors require a
writable device, reject `MountOptions::read_only()`, and require exclusive
access to the backing storage for the lifetime of the mount (concurrent
writable mounts of the same image will overwrite each other's checkpoints).

The supported layout is deliberately narrow: one unencrypted, case-sensitive
volume with 4096-byte APFS blocks, plain or normalization-hashed directory
keys, ordinary files (including sparse files), directories, symbolic links, BSD
inode flags, and extended attributes stored inside their records, such as
Finder information and access control lists. Containers made by `format` and by
macOS are supported. Snapshots, hard links, clones, compressed files, resource
forks, extended attributes in their own streams, encryption/sealing, Fusion,
volume roles or reserves, and space managers without an internal pool or with
allocation zones are rejected before writing. One such file anywhere on the
volume is enough for the mount to be refused, and macOS creates them in
ordinary use: copying a file within the volume in Finder makes a clone. The default macOS format
is case-insensitive, which is rejected too. Choose "APFS (Case-sensitive)".

The first change to a volume made by macOS releases the blocks in its free
queues, which hold the blocks of checkpoints older than the current one.
Extended attributes are kept, but access control lists are neither enforced nor
inherited by new files.

Supported mutations are `create`, `mkdir`, `write` (with sparse growth),
`truncate`, `unlink`, `rmdir`, `rename`, and `setattr` for permissions,
owner and supported timestamps. `MountOptions::with_clock` supplies timestamps
for mutations. `fsync`, `sync` and writable unmount flush the device. Removing
the last name of an open node fails with `Busy`. New names must be valid UTF-8
and no longer than 255 bytes.

Each mutation caches validated container/volume state at mount time, copies
changed data blocks (avoiding read-modify-write for full-block overwrites) and
rebuilds the filesystem, extent-reference and object-map trees on free blocks.
Only dirty allocation bitmaps and chunk-info blocks are rewritten, each to a
free block of the space manager's internal pool, whose own bitmap moves through
a ring of slots. Superseded blocks from the previous checkpoint are reclaimed in
the new bitmaps after all allocations for the transaction succeed. Contiguous writes are
coalesced, inactive checkpoint-data and descriptor slots are written, the device
is flushed, a checksummed container superblock is published, and the device is
flushed again. The previous checkpoint is untouched until publication. An I/O
failure or async cancellation after writes begin disables further mutations on
that mount; reopen the device to select its valid checkpoint. Publication errors
can mean the new checkpoint reached disk despite the error. Do not retry a
mutation blindly.

Persistence, rotating checkpoints, interrupted/torn writes and async
cancellation are covered by regression tests. On macOS the tests also run
Apple's `fsck_apfs -n` on image files after each kind of mutation and during
240 mixed transactions with remounts, and it reports no errors or warnings.
The same check passes on a volume that macOS makes and fills before hadris
changes it. Mounting a written image with macOS itself has not been qualified.

## Creating a container

With `write`, `sync::format` and `async_::format` turn a writable block device
into a new APFS container holding one unencrypted, case-sensitive volume,
empty unless the options give it files. Mount the result with `ApfsFs::mount`, or with `ApfsFs::mount_writable`
to add files.

```rust,ignore
let mut device = FileDevice::new(file)?;
let options = ApfsOptions::new().with_label("Data").with_size(64 << 20);
let formatted = format(&mut device, &options)?;
let fs = ApfsFs::mount_writable(device, MountOptions::new())?;
```

The container fills the device, rounded down to whole 4096-byte blocks, unless
`ApfsOptions::with_size` asks for another size; a device that grows when
written, such as a host file, is grown to fit. The device's blocks may be 512,
1024, 2048 or 4096 bytes and give the same container. The layout is an 8-block
checkpoint descriptor area, a 52-block checkpoint data area, the internal pool
with its ring of bitmap slots, then file data, trees and object maps, with the
root directory and the private directory APFS keeps beside it. A container
is at least 1 MiB, the minimum APFS sets, and can be about 2.8 TiB at most.

The label, time and UUIDs are options. Without a seed or explicit UUIDs, the
UUIDs derive from the time, label and size, so two formats with the same
options give the same identifiers; give volumes that must stay distinguishable
distinct seeds or UUIDs. Directory entries use hashed keys, as a
normalization-insensitive volume does, by default;
`with_normalization_insensitive(false)` selects plain keys. Case-insensitive
volumes are not offered, because the writable driver rejects them.

Block 0 and the checkpoint areas are overwritten first, so no older container
or checkpoint on the device survives. The new checkpoint is published after the
metadata is flushed and block 0 is written last, so an interrupted format never
leaves a mix of the two containers. It leaves the old container if nothing
reached the device, or a device that does not mount. If the last write or flush
fails, the complete new container may mount instead. Nothing is written when an
option or the device is invalid.

To fill the volume at format time, build an `ApfsNode` tree and pass it to
`ApfsOptions::with_root`. Directories, regular files and symbolic links are
supported, each with its permission bits, owner and BSD flags (`st_flags`);
names are checked as they are added. A file built with `ApfsNode::file` holds
its bytes in memory until written; one built with `ApfsNode::file_from` takes
a `FileSource` and is read as the format writes it, so a large tree need not
fit in memory.

```rust,ignore
let mut root = ApfsNode::directory();
root.add("hello.txt", ApfsNode::file(b"hello\n".to_vec()))?;
root.add("latest", ApfsNode::symlink("hello.txt"))?;
root.add("big", ApfsNode::file_from(open_reader("big.bin")?))?;
format(&mut device, &ApfsOptions::new().with_root(root))?;
```

```rust,ignore
let mut root = ApfsNode::directory().with_flags(SF_RESTRICTED);
root.add("sealed", ApfsNode::directory().with_owner(0, 0))?;
format(&mut device, &ApfsOptions::new().with_root(root))?;
```

The container is built in one pass: each file in one
contiguous extent, then the trees. Nothing is written when the tree does not
fit (`NoSpace`), a directory holds two names the volume compares equal
(`AlreadyExists`) or a symbolic link target is empty, over 1024 bytes or holds
a NUL (`InvalidInput`). Such a container stays writable through `mount_writable`,
and superseded blocks are reclaimed across subsequent mutations.

On macOS the tests run Apple's `fsck_apfs -n` on containers from 1 MiB to
130 GiB, empty and populated, in both key layouts, and it reports no errors or
warnings. The macOS 26 `fsck_apfs` cannot open containers of 1 or 2 MiB,
including those macOS makes, so the tests skip these sizes there. Other tests
cover the layout, interrupted formats and byte-identical sync and async output.
Mounting a formatted container with macOS itself has not been qualified.

## Limitations

- Ordinary mounts are read-only, and repairing volumes is not supported.
  Experimental writes and formatting require the `write` feature, and writes
  the explicit constructors and supported layout described above.
- The `compression` feature reads zlib and stored `decmpfs` data. The
  `lzfse` feature also reads LZVN and LZFSE. Resource forks are decoded in
  64 KiB chunks. Other methods return `ErrorKind::Unsupported`.
- Software encryption requires the `encryption` feature and a password mount.
  Secure Enclave/hardware encryption, per-file keys and encryption rolling are
  not qualified. Keybags are capped at 1 MiB and 256 records, and the entire
  password-record search is capped at 1,000,000 PBKDF2 iterations.
- Name comparison uses the Unicode default case folding and canonical
  decomposition rather than Apple's unpublished tables, so a name that
  differs only where the two disagree may not match.
- `ApfsFs::xattrs` and `read_xattr` expose inline and stream-backed
  extended attributes. `ApfsFs::mount_snapshot` accepts a data-bearing,
  unencrypted snapshot by name or transaction identifier on an unencrypted
  volume. Snapshots marked deleted or reverted are hidden during cleanup.
  Fusion tier-2 devices and named file data streams are not exposed.
- Native container path lookup walks the filesystem tree; a keyed query reads
  only the nodes whose key range can hold the records it wants. The mounted
  driver reads a node's records when an operation first needs them and keeps
  them for the nodes in use, so mounting a large volume no longer reads the
  whole filesystem tree. By default it retains metadata for up to 512 recently
  used unpinned nodes, in addition to pinned and open nodes.
  `MountOptions::with_node_limit` sets a hard limit instead. An operation that
  needs one more node fails with `LimitExceeded`.

Do not rely on this crate alone for recovery or forensic conclusions from
damaged, adversarial, compressed or encrypted volumes.

## Password unlocking

`ApfsFs::mount_with_password(device, options, password, crypto_user)` mounts a
sole encrypted volume. `mount_volume_with_password` also accepts a
`VolumeSelector`. Passwords are borrowed as byte slices; host prompting and
keychain access belong to the caller. `None` for `crypto_user` searches supported
password records; an explicit UUID restricts that search.

The native `Container::unlock_volume` replaces its unlocked volume, including
when unlocking fails. Cancellation leaves a candidate key uninstalled. Retained
keys are wiped on drop and redacted from diagnostics. Native encrypted reads
require volume-scoped APIs: `read_volume_extents_at` and
`read_volume_btree_node_with_flags`; the existing unscoped methods reject
encrypted inputs. Decrypted objects still undergo checksum and bounds checks.

The [encryption qualification guide](../../../docs/apfs-encryption.md) describes
the native Apple oracle, resource limits and separate Asahi hardware path.

## Example

```rust,no_run
use std::fs::File;

use hadris_apfs::sync::Container;
use hadris_storage::sync::StreamDevice;
use hadris_storage::BlockSize;

let file = File::open("container.img")?;
let sectors = file.metadata()?.len() / 512;
let mut container = Container::open(StreamDevice::with_block_count(
    hadris_storage::ReadOnly::new(hadris_io::StdIo::new(file)),
    BlockSize::new(512).unwrap(), sectors,
))?;
let latest = container.latest_superblock()?;
for volume in container.volume_superblocks(&latest)? {
    if let Some(entry) = container.resolve_path(&volume, "/notes.txt")? {
        let data = container.read_file(&volume, entry.file_id, 1 << 20)?;
        println!("{}: {} bytes", volume.name()?, data.len());
    }
}
Ok::<(), Box<dyn std::error::Error>>(())
```

The image must start with the APFS container. For a whole-disk image, open the
APFS partition first, for example with `hadris-part`.

## Feature flags

| Feature | Default | Description |
|---------|---------|-------------|
| `std`   | Yes     | Standard library support (enables `alloc`) |
| `alloc` | via `std` | Heap allocation; required by the B-tree and file readers |
| `sync`  | Yes     | Synchronous readers in `hadris_apfs::sync` |
| `async` | No      | Unified asynchronous readers in `hadris_apfs::async_` |
| `write` | No      | Experimental container formatting and restricted mutations; implies `alloc` |
| `encryption` | No | Password-based software FileVault unlocking; implies `alloc` |
| `compression` | No | Stored and zlib-compressed files; implies `alloc` |
| `lzfse` | No | LZVN and LZFSE compression; implies `compression` and `std` |
| `tracing` | No | Operation spans through the `tracing` crate, also without `std` |

## Tracing

The opt-in `tracing` feature emits operation spans through the application’s
subscriber, with or without `std`. It is disabled by default. See the
[tracing guide](../../../docs/tracing.md) for targets, metadata and async behavior.

## Object mappings

Object-map lookups match full object identifiers and select the newest mapping
at or before the requested transaction. A deleted mapping returns no object
without resurrecting an older version. Volume enumeration uses the container
checkpoint transaction to resolve each live volume once; historical and future
mappings remain available through the raw mapping inspection APIs.

## Unified asynchronous API

One filesystem type in `async_` accepts both `Send` and non-`Send` devices
through `hadris_storage::async_::BlockDevice`. It implements
`hadris_fs::async_::FileSystem` for every compatible device, and
`hadris_fs::async_::SendFileSystem` when the device and its operation state
are `Send`.

## Documentation

- [Library API](https://docs.rs/hadris-apfs/3.0.0)
- [Unified CLI (`hadris apfs`)](../../tools/hadris-cli/README.md)

## License

Licensed under the [MIT license](../../../LICENSE-MIT).
