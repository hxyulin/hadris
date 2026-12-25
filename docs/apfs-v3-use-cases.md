# APFS V3 driver use cases

APFS has a container holding volumes. A container is an inspection object; a
mounted volume is a filesystem. The V3 port keeps those two operations distinct
and measures the driver through the same `FileSystem` contract as other formats.
APFS remains experimental. Ordinary mounts are read-only; explicit writable
mounts and formatting a new container require the opt-in `write` feature, and
writes a restricted supported layout.

Opt-in [software APFS encryption](apfs-encryption.md) is qualified against
native macOS fixtures; Asahi's hardware unlock path remains a separate milestone.

## Scenarios that shape the API

| User | Scenario | API requirement |
|---|---|---|
| Inspection tool | Enumerate a container's volumes and inspect their superblocks, object maps and space manager | Keep native `Container` inspection, including volume identity and name |
| Desktop application | Open an image, list paths and read or extract files through generic code | `ApfsFs` implements `FileSystem` and works with `Volume`, `Walk` and tree extraction |
| Kernel or FUSE adapter | Look up names, retain inode identifiers, page directory entries and read at an offset | Stable inode-based `NodeId`, correct cursors and metadata, and bounded reads without allocating the whole file |
| Backup or recovery tool | Read sparse files, hard links and symlink targets from an unencrypted or password-unlocked single-key volume | Preserve inode identity, fill holes with zeroes and expose symlinks without following them in the driver |
| Multi-volume application | Select one of several volumes explicitly | Select by index, APFS object ID, UUID or name; a default mount refuses ambiguity |
| Async service | Run the same operations through a generic async filesystem | Shared sync/async implementation and `Send` futures; preserve backend error payloads |
| Embedded application with an allocator | Mount without `std` over its own block device | Use `hadris-io` and `hadris-storage` throughout the library |
| Application on damaged or unsupported media | Distinguish corruption, unsupported compression/encryption and device failure | Shared error kinds and backend errors; no successful partial reads presented as complete files |

## Mounting and selection

`ApfsFs::mount(device, options)` mounts the sole volume. A multi-volume container
requires `ApfsFs::mount_volume(device, options, selector)`. The selector names an
index, object ID, UUID or volume name. A selection that does not exist fails;
duplicate names must not silently select one volume. Failed mounts return the
device through `MountError`, as the other V3 drivers do.

Mounting selects the current supported checkpoint and volume view. Unencrypted
data-bearing snapshots can be mounted with `mount_snapshot`, and compressed
files require the opt-in `compression`/`lzfse` features. It does not merge APFS
System and Data volumes into a macOS namespace or implement dataless/encrypted
snapshots, hardware/per-file encryption, Fusion containers or recovery. Those
limitations remain explicit.
Software-encrypted single-key volumes use password mount methods independently
of volume and crypto-user selection.

## Shared filesystem behavior

An ordinary APFS mount reports itself read-only even if its underlying device
can write. Mutations and writable opens are refused before reaching the device.
With `write`, `mount_writable` and `mount_volume_writable` explicitly enable
experimental mutations of supported single-volume, unencrypted images.
See the [write scope](../crates/block/hadris-apfs/README.md#experimental-writes)
for space reclamation, checkpoint publication and unsupported features.
Directory listings do not expose `.` or `..`; generic path helpers implement
those components. Directory cursors advance deterministically, hard links refer
to the same inode, metadata reflects on-disk types and times, and reads at or past
EOF follow the shared filesystem contract. Driver reads are indexed by offsets,
rather than by allocating a complete file.

Container inspection and raw parsers stay available for format-specific work.
The driver and container I/O use V3 errors retaining the backend's error; a raw
parser's structural error is translated into the corresponding filesystem kind.

## Integration and evidence

The umbrella's `detect` feature recognizes APFS containers. With the
`unstable-apfs` feature, `open` also mounts them as `AnyFs::Apfs`, following
the same single-volume rule, and the feature exposes native inspection and
explicit volume selection. Without it, `open` fails on an APFS container
with `NotRecognized`, so the stable umbrella does not depend on the preview
`hadris-apfs` crate.
Explicit APFS opening provides selection for multi-volume containers. The unified
CLI uses the driver for ordinary file operations and the container for native
inspection.

Synthetic images exercise the filesystem contract and malformed media, while
native macOS images retain a separate interoperability check. The runnable APFS
use-case example demonstrates the public interfaces through checked outcomes.
Tests cover synchronous and asynchronous behavior, selection, sparse and linked
files, backend failures and refusal to write on ordinary mounts. Experimental
write regressions cover persistence, checkpoint-ring reuse, interrupted/torn
writes and async cancellation. Feature checks, API shape/parity checks and
targeted Miri runs accompany the port.
