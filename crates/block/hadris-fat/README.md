# Hadris FAT

Read, write, format and check FAT12, FAT16, FAT32 and exFAT filesystems.
Use the node-based drivers with `alloc` or the embedded drivers in firmware
without an allocator.

## Performance measurements

Run `cargo bench -p hadris-fat --bench performance` for FAT12/16/32
workloads through both `sync::FatFs` and `embedded::sync::Fat`. It reports
device reads, writes, transferred bytes, flushes, write amplification and
runtime. The [performance guide](../../../docs/performance.md) describes
the workloads, CSV baselines, measurement limits and firmware-size checks.

## Quick Start

### The `FatFs` Driver

`FatFs` is the node-based driver, available as
`sync::FatFs` and `async_::FatFs`. It mounts any
`hadris-storage` block device, needs `alloc` for its node table (its only
I/O buffer with caching disabled is one device block of at most 4096 bytes), and implements the `hadris-fs`
`FileSystem` trait, so `Volume` and its `File` and `ReadDir` handles work
on it. Long names are always read and written: a name
that fits 8.3 in one case per part is stored as a short entry alone, and
other names get long-name entries and a short name with a `~N` tail.

```toml
[dependencies]
hadris-fat = "3.0.0"
hadris-fs = "3.0.0"
hadris-storage = "3.0.0"
```

```rust,no_run
use hadris_fat::sync::FatFs;
use hadris_fs::sync::{FileSystem, Volume};
use hadris_fs::{MountOptions, Name, OpenOptions};
use hadris_storage::{BlockSize, MemDevice};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let image = std::fs::read("disk.img")?;
    let dev = MemDevice::new(image, BlockSize::new(512).unwrap());
    let mut fs = FatFs::mount(dev, MountOptions::new())?;

    // Node ids, no locks. `lookup` pins, `forget` unpins.
    let root = fs.root();
    let efi = fs.lookup(root, Name::new("efi"))?;
    fs.forget(efi, 1);

    // Paths and handles, shared behind a lock.
    let vol = Volume::new(fs);
    for entry in vol.read_dir("/EFI")? {
        println!("{:?}", entry?.name());
    }
    vol.create_dir_all("/logs")?;
    let mut log = vol.open("/logs/boot.txt", OpenOptions::new().write().create())?;
    log.write(b"booted")?;
    log.close()?;
    vol.lock()?.sync()?;
    Ok(())
}
```

`MountOptions` controls read-only mounts, the clock, the UTC offset, short-name
decoding and the pinned-node limit. The defaults use CP437, UTC and a fixed
1980-01-01 timestamp. Enable `std` to use `SystemClock`. A pinned-node limit
causes `lookup`, `create` and `mkdir` to return `LimitExceeded` when full.

See [Caching](#caching) for cache settings and directory space. External
writers require a remount.

`unmount` syncs and gives the device back; `into_inner` gives it back
without syncing.

A failed `mount` or `unmount` returns a `hadris_fs::MountError`, which
gives the device back through `into_device` or `into_parts`. `?` converts
it into `hadris_fs::Error`, `PathError` or `std::io::Error`, dropping the
device.

### Durability

For a pinned file, `close` publishes its size and modification time. Call
`File::sync_all`, `fsync` or `sync` for durability. `sync` also flushes the
FAT32 free count. Removing an open file fails with `Busy`. Removing a file
that is only pinned invalidates the node until its last `forget`.

FAT16/32 mark the volume dirty before modifying it. A successful `sync` or
`unmount` clears that mark if the volume was clean at mount and recovery
succeeded. A device write returning `ReadOnly` makes the mount read-only. Pending
dirty-marker updates can prevent `sync` and `unmount` from succeeding.

The default `Durability::Ordered` flushes dependencies before publishing
references or freeing clusters. `Durability::Buffered` skips those barriers
but retains dirty-marker ordering and explicit flushes. Set it with
`MountOptions::with_durability` or `embedded::Options::with_durability`.
Publish a buffered image only after a successful `sync` or `unmount`. The tree
writers `write` and `exfat::write` always buffer, since a new image has nothing
to protect until it is complete.
Both policies need a device whose `flush` is durable. A plain writable
`StreamDevice` is not; wrap its stream in `SyncOnFlush`.

A live mount recovers interrupted writes and dropped futures on the next
writing call or `sync`. A reset loses that recovery state. Interrupted
multi-block updates can require external repair, and devices must honor
`BlockDevice::flush` for the ordering guarantees to hold.

A reset during a rename leaves the file under its old name, its new name or
both. A file the rename was replacing may already be gone.

An exFAT entry set can span two sectors. A reset while such a set is rewritten
breaks its checksum, which hides that file until a repair. A directory's set
is rewritten when the directory grows, so a reset then can hide the directory
and everything in it. FAT entries never span sectors.

See [Modify FAT safely](https://hxyulin.github.io/hadris/guides/modify-fat)
for a writable mount and sync example.

### Formatting with `FatFs`

`format(&mut dev, &options)` (the `write` feature, every mode, no
allocator) lays out a volume and returns its `Geometry`; mount it with
`FatFs::mount` and the `MountOptions` of your choice. The volume fills the
device unless `with_size` asks for another size, and a growable device such
as `Vec<u8>` grows to it. Format a partition by passing a `hadris_storage`
`Partition`; its start becomes the boot sector's hidden sectors unless
`with_partition_offset` says otherwise.

FAT options control variant, cluster size and boot fields. The serial derives
from the seed or format time. Invalid options fail before writing. The tree
writer formats and copies a `hadris_fs::Tree`, returning a `Report`. The async
tree writer needs pointer-sized atomics. See
[Create a FAT filesystem](https://hxyulin.github.io/hadris/creation/fat)
for formatting and tree-writing examples.

### Checking

Run `check(&mut dev, scratch, on_finding)` after unmounting. It reports FAT
and directory problems without changing the volume. Pass at least 1536 bytes
of scratch. The first 1 KiB stores the finding path and the rest holds the
cluster bitmap. Smaller buffers need more passes. A damaged primary FAT32
boot sector is reported and the check continues from the backup.

See [Validate generated images](https://hxyulin.github.io/hadris/guides/validate-images)
for checks with independent tools.

`FatFs` and `ExFatFs` also have format extras as inherent methods: `info()`
returns the boot sector's `Geometry` (FAT variant, cluster size, serial),
`was_dirty()` whether the volume was cleanly unmounted, `extents(node,
from, &mut out)` maps a file or directory to device ranges, FIEMAP style,
for tools that show layout or fragmentation, `records(node, &mut out)`
locates its directory entries, and `read_raw(offset, buf)` reads the
device through the driver. `set_label(Some(label))` and
`set_volume_serial(serial)` change the label and serial in place.

The drivers do not enforce the read-only attribute. `stat` reports it as
mode 0o444 for a file and 0o555 for a directory, but `open` for writing, `write`, `truncate`, `unlink` and
`rename` still succeed on such an entry, as on Linux vfat, where the VFS
layer checks permissions. Callers that want Windows behavior check
`Attributes::READ_ONLY` themselves.

### Sharing a Volume Between Threads

`hadris_fs::sync::Volume` puts a `FatFs` behind a lock, so its path methods
work on `&self` and an `Arc` shares it between threads. The runnable
`shared_volume` example mounts an image with a `SystemClock` and writes from a
worker thread:

```console
cargo run -p hadris-fat --example shared_volume -- disk.img
```

## Feature Flags

| Feature | Description | Dependencies |
|---------|-------------|--------------|
| `write` | `format`, `FatOptions`/`ExFatOptions`, and (with `alloc`) the tree writers in each mode; `FatFs` and `ExFatFs` write without it | None |
| `alloc` | `FatFs`, `ExFatFs`, and (with `write`) the tree writers; without it the embedded API, `format`, `check` and the raw layer | `alloc` crate |
| `sync` | Synchronous API in `sync` | `hadris-io/sync` |
| `async` | Asynchronous API for local and `Send` devices in `async_` | `hadris-io/async` |
| `std` | `hadris_storage::host::FileDevice` for image files and `SystemClock` | `std`, `alloc` |
| `defmt` | `defmt::Format` for `FatKind` | `defmt` |
| `tracing` | [Function spans](../../../docs/tracing.md) for FAT/exFAT operations and FAT allocation/write paths, also without `std`; disabled by default | `tracing` |

Default features: `write`, `std`, `sync`

`std` selects platform integration but does not select an I/O mode. Custom
configurations should enable `sync`, `async`, or both explicitly. No feature
changes what an item does.

### exFAT

`exfat::{sync, async_}::ExFatFs` implements `FileSystem` with the same
`MountOptions`. Its `format` and `check` use types in `hadris_fat::exfat`.
TexFAT uses `ActiveFat` and keeps both FATs and bitmaps equal. TexFAT
transactions and repair are outside the supported scope.

`format` derives the Volume GUID from the seed or time unless
`ExFatOptions::with_volume_guid` sets or omits it. `volume_guid` and
`set_volume_guid` use Windows GUID byte order. exfatprogs 1.2 displays
those bytes in raw order.

The first write validates reachable allocation ownership, including system
files and vendor allocations. Overlaps, cycles, claims of free clusters and
trees deeper than 64 directories block writes. Reads remain available, and
lost clusters alone do not block writes. Validation uses 1536 bytes to 65 KiB
of temporary scratch. It caches success or corruption for the mount and
retries I/O errors or cancellation.

### For Bootloaders and Embedded Systems

```toml
[dependencies]
hadris-fat = { version = "3.0.0", default-features = false, features = ["sync"] }
```

Without `alloc` this gives the embedded API, `check` and the raw layer;
add `write` for `format`, and `alloc` for `FatFs` and `ExFatFs`.

`embedded::{sync, async_}::Fat` requires a 512-byte block device and uses
one block buffer plus a fixed number of file slots. Each mount borrows a
`MountToken`. Removal or rename invalidates earlier listing tokens, while
open files keep their identities. Name folding defaults to ASCII. Pass
`hadris_fat_raw::fold_unicode` to `Options::with_fold` for Unicode.

`exfat::embedded::{sync, async_}::ExFat` shares `File` and `Options` and
reads exFAT with the same buffer and slot budget. It uses option-based name
folding and rejects `open_dir(dir, "..")`.

[Use FAT and exFAT on a microcontroller](https://hxyulin.github.io/hadris/guides/embedded)
has examples and measured flash and stack for the supported bare-metal targets.

### For Desktop Applications (full features)

```toml
[dependencies]
hadris-fat = "3.0.0"  # Uses default features
```

## FAT Variant Support

| Variant | Max Volume Size | Max File Size | Cluster Size | Status |
|---------|----------------|---------------|--------------|--------|
| FAT12 | 128 MB | 128 MB | 512 B - 32 KB | Supported |
| FAT16 | 2 GB | 2 GB | 512 B - 32 KB | Supported |
| FAT32 | 2 TB | 4 GB | 512 B - 32 KB | Supported |
| exFAT | 128 PB | 128 PB | 512 B - 32 MB | Supported |

The FAT limits assume 512-byte sectors and the specification's 32 KB
cluster limit; larger sectors raise the volume limits. Volumes with 64 KB
clusters, which Windows NT and Linux accept, also mount and are read and
written, but `format` does not create them.

### Long filenames

VFAT names can use up to 255 UTF-16 code units and can span clusters. Names
that need long entries also receive a short alias.

## The raw layer

[`hadris-fat-raw`](../hadris-fat-raw) provides the codecs and device
primitives with its own version. The types this crate exposes in its API
remain covered by the `hadris-fat` 3.x compatibility promise. Depend on
`hadris-fat-raw` directly for the other layouts and primitives.

## Caching

`FatFs::mount` enables a bounded creation cache for one directory. Applying
`FatFs::with_cache` replaces its settings. Use a nonzero
`CacheOptions::with_directory_entries` to keep creation caching enabled.

Optional read caches bound metadata blocks, chain positions and directory
entries independently. Use `CacheOptions::sequential()` for a one-entry
listing hint during extraction. The hint works without the directory prefix
cache. `clear_cache` drops cached metadata while retaining pinned metadata.

`directory_space(dir)` on either hosted driver reports deleted slots, the
largest deleted run and unused slots after the directory's end marker. Each
slot is 32 bytes. A new entry's slot count depends on its name and format.

## Specification Compliance

See the [FAT and exFAT compliance profile](../../../docs/compliance/hadris-fat.md)
for covered features, independent readers and known limits.

## Asynchronous I/O

Use `async_` for FAT, exFAT, and the embedded drivers. The hosted drivers
implement `hadris_fs::async_::FileSystem` and support
`hadris_fs::async_::SendFileSystem` with a `SendBlockDevice`. See the
[asynchronous block device guide](https://hxyulin.github.io/hadris/guides/async-devices)
for the device and operation-state requirements.

## Documentation

- [Read a FAT image](https://hxyulin.github.io/hadris/guides/read-fat-image)
- [Modify FAT safely](https://hxyulin.github.io/hadris/guides/modify-fat)
- [Create FAT filesystems](https://hxyulin.github.io/hadris/creation/fat)
- [API reference](https://docs.rs/hadris-fat/3.0.0)

## License

This project is licensed under the [MIT license](../../../LICENSE-MIT).
