# hadris-udf

A pure Rust Universal Disk Format (UDF) library for optical media and disk
images, for desktop image tools as well as `no_std` bootloaders, kernels and
firmware.

UDF (ECMA-167 with the OSTA UDF specification) is the filesystem of DVD-ROM,
DVD-Video, Blu-ray and many large removable drives.

## Features

- **Read** UDF 1.02 to 2.01 volumes with type 1 partitions, without an
  allocator, through the `hadris-fs` `FileSystem` trait: path lookup,
  streaming reads, metadata with times, permissions and owners, symlinks and
  hard links
- **Write** standalone volumes from a `hadris_fs::Tree`, reproducibly,
  with a report of where each file went
- **Bridge** images that share their file data between ISO 9660 and UDF, as
  DVD-Video uses: `plan_bridge` and `write_bridge`, with the `bridge`
  feature
- The same API in `sync`, `async_`

## Reading

```toml
[dependencies]
hadris-udf = "3.0.0-rc.4"
hadris-fs = { version = "3.0.0-rc.4", features = ["std", "sync"] }
```

```rust,no_run
use std::io::Read;

use hadris_fs::{MountOptions, OpenOptions};
use hadris_fs::sync::Volume;
use hadris_udf::UdfId;
use hadris_udf::sync::UdfFs;

let file = hadris_storage::host::FileDevice::open("movie.udf").unwrap();
let udf = UdfFs::mount(file, MountOptions::new()).unwrap();
println!("Volume: {} (UDF {})", udf.info().id(UdfId::LogicalVolume), udf.info().revision());

let vol = Volume::new(udf);
for entry in vol.read_dir("/").unwrap() {
    println!("{}", String::from_utf8_lossy(entry.unwrap().name().as_bytes()));
}
let mut readme = Vec::new();
vol.open("/README.TXT", OpenOptions::new().read())
    .unwrap()
    .read_to_end(&mut readme)
    .unwrap();
```

`UdfFs` opens any `hadris_storage` block device: a host `FileDevice`, a
`MemDevice`, a `Partition` of a disk. It finds the anchor at block 256, N-256
or N-1 for logical blocks of 512 to 4096 bytes, uses the prevailing
descriptors and falls back to the reserve sequence. `hadris_fs::sync::Volume`
gives it paths, shared access and `File` handles.

For write-once media, pass the drive's verified available capacity to
`UdfFs::with_recording_free_blocks` in UDF logical blocks.
`FsStats::known_free_blocks()` reports `None` when capacity is unavailable and
`Some(0)` when the drive confirms the recording has no writable space.
Block devices that expose only the recorded image leave capacity unknown.

### Qualifying the Linux optical drive probe

Use a Linux `hadris` build that provides `udf info --recording-space`, a drive
that supports the media, and `sg3_utils`. Collect results from single-track,
single-session CD-R and sequential BD-R UDF recordings in both appendable and
finalized states. Use already prepared media. The commands below read the drive.

```sh
drive=/dev/sr0
lsblk -bd -o NAME,TYPE,VENDOR,MODEL,REV,SIZE,LOG-SEC "$drive"
hadris udf info "$drive" --recording-space
sg_get_config --readonly --rt=2 --starting=0x21 "$drive"
sg_get_config --readonly --rt=2 --starting=0x38 "$drive" # BD-R only
sg_raw --readonly --request=36 "$drive" 51 00 00 00 00 00 00 00 24 00
sg_raw --readonly --request=36 "$drive" 52 01 00 00 00 01 00 00 24 00
```

Record the Hadris revision, Linux version, drive and firmware, medium and
recording state, and command output and errors. The last two commands read
standard disc information and track 1 information. Compare each outcome with
the drive response. See [MMC-6, sections 6.21 and 6.26](https://www.13thmonkey.org/documentation/SCSI/mmc6r02g.pdf).

- On a supported appendable recording, check that the valid next writable
  address aligns with the UDF logical block size. Convert the track's
  `Free Blocks` (bytes 16–19, big-endian) from 2048-byte MMC blocks to UDF
  logical blocks, rounding down. Compare that number with `Recording space`.
- On a supported finalized recording, check that the disc status confirms
  finalization and the track has no valid next writable address. Expect zero.
  Record `unknown` if the drive cannot establish support or the recording is
  outside the prototype's scope.
- If mounting fails, keep the reported device extent and compare it with the
  track's last recorded address when valid. Record whether the same volume
  opens with the Linux UDF driver in read-only mode. Linux UDF can use the
  last written block during volume discovery. The next writable address and
  free space describe recording, so use the readable extent to look for the VAT.
  See [Linux UDF device discovery](https://github.com/torvalds/linux/blob/master/fs/udf/lowlevel.c).

### Optional block caching

With `hadris-storage`'s `alloc` feature, wrap the device in its shared cache
before mounting. The same pattern works with `async_::Cache` and
`async_::UdfFs`, including `no_std` callers with an allocator.

```rust,no_run
use hadris_fs::MountOptions;
use hadris_storage::{host::FileDevice, sync::Cache};
use hadris_udf::sync::UdfFs;

let dev = FileDevice::open("movie.udf").unwrap();
let udf = UdfFs::mount(Cache::new(dev, 32), MountOptions::new()).unwrap();
```

The bound counts device blocks, rather than UDF logical blocks: 32 blocks
hold up to 16 KiB of payload on a 512-byte device or 64 KiB on a 2,048-byte
device, plus cache bookkeeping. Cache slots allocate as they are used.
Large reads bypass the cache; small reads can cache file data as well as
metadata. Too few slots can increase I/O through eviction, and LRU maintenance
can cost CPU on memory devices. UDF performs no writes through the adapter.
The reader works without an allocator. Each mount keeps a fixed 4 KiB buffer
for one directory sector, reusing file-identifier header, name and padding
bytes across calls. Name lookup scans directory records. With `alloc`, the
reader also retains the file entry and up to four allocation checkpoints
each for eight recently read files. Closing a file discards its entry and
checkpoints.
See the [UDF benchmark](../../../docs/performance.md#udf-benchmark) for measured
tradeoffs and commands.

## Writing

```rust,no_run
use hadris_fs::{Content, Node, Tree, host};
use hadris_udf::sync::write;
use hadris_udf::{UdfId, UdfOptions, UdfRevision};

let mut tree = Tree::new();
tree.insert("readme.txt", Node::file(Content::bytes("Hello, World!"))).unwrap();
tree.insert("video.bin", Node::file(host::file("/data/video.bin").unwrap())).unwrap();

let options = UdfOptions::default()
    .with_id(UdfId::Volume, "MY_DISC")
    .with_revision(UdfRevision::V2_01);
let out = hadris_storage::host::FileDevice::new(std::fs::File::create("disc.udf").unwrap()).unwrap();
let report = write(out, &tree, &options).unwrap();
println!("{} bytes", report.size());
for warning in report.warnings() {
    eprintln!("{warning}");
}
```

The writer stores files, directories, symlinks and hard links with their
modification and access times, permissions and owners. Creation times, DOS
attributes and special files are reported as warnings. Output is
reproducible: the writer reads no clock, and `with_time` dates the volume,
1980-01-01 by default. `plan` returns the report without I/O, to size a
device first. The writers validate the layout before writing and encode one
metadata region at a time.

With the `bridge` feature, `write_bridge` writes an ISO 9660 image, then a UDF volume over the same
file data, from one tree and the `IsoOptions` and `UdfOptions` of the two
volumes; `plan_bridge` returns its report.

## Feature Flags

| Feature | Default | Description |
|---------|---------|-------------|
| `std` | Yes | Implies `alloc`; `std::io::Error` conversions and host files as tree content |
| `alloc` | via `std` | Heap allocation; implied by `write` |
| `write` | Yes | Implies `alloc`; the writer, `plan` and `UdfOptions` |
| `bridge` | No | Implies `write`; `write_bridge` and `plan_bridge`, through `hadris-iso` |
| `sync` | Yes | The blocking API in `sync` |
| `async` | No | The common asynchronous API in `async_`; futures are Send for Send devices and operation state |
| `tracing` | No | Operation spans through the `tracing` crate, also without `std` |

No feature changes what an item does.

## UDF scope

The writer produces mastered, read-only type 1 volumes and can label them
UDF 1.02, 1.50, 2.00 or 2.01; 2.00 and later use ECMA-167 3rd edition
structures. With `alloc`, the reader supports type 2 partition maps for
virtual allocation tables, sparing tables and metadata partitions with
mirrors. Packet writing and named streams are not implemented; the reader
refuses such partitions as unsupported, and the writer refuses UDF 2.50
and 2.60, which require a metadata partition. Writing to a mounted volume
(`FileSystem` write methods) reports read-only for now.

## Specifications

- ECMA-167: Volume and File Structure for Write-Once and Rewritable Media
- OSTA UDF Specification (udf260.pdf)

## Tracing

The opt-in `tracing` feature emits operation spans through the application’s
subscriber, with or without `std`. It is disabled by default. See the
[tracing guide](../../../docs/tracing.md) for targets, metadata and async behavior.

## Standalone codecs

The on-disk layouts and I/O-free codecs live in
[`hadris-udf-raw`](../hadris-udf-raw), which has its own 0.x version and
needs neither an allocator nor a sync/async feature. This crate's API uses
none of its types and does not re-export it; depend on `hadris-udf-raw`
directly to read or write the layouts.

## Unified asynchronous API

`UdfFs`, `write` and `write_bridge` accept the common
`hadris_storage::async_::BlockDevice` contract. Local devices, borrowed devices,
partitions, caches and read-ahead adapters compose directly.

Reader operations and writers produce Send futures when the device implements
`SendBlockDevice`, derived automatically from a Send device and Send operation
state. The same `UdfFs` implements both the local filesystem contract and,
for those devices, the Send filesystem contract. The `async` feature enables
both capabilities; the reader still works without an allocator.

## Documentation

- [Read and extract UDF](https://hxyulin.github.io/hadris/guides/read-udf)
- [Create UDF filesystems](https://hxyulin.github.io/hadris/creation/udf)
- [API reference](https://docs.rs/hadris-udf/3.0.0-rc.4)

## License

Licensed under the [MIT license](../../../LICENSE-MIT).
