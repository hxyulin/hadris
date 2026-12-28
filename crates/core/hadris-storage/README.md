# hadris-storage

Block devices for Hadris. Filesystems read and write whole logical blocks
through `BlockDevice`, whose block size is explicit and a power of two. The crate
does not assume 512-byte sectors and does not define filesystem concepts such
as FAT clusters or ISO logical sectors.

Every device names its own error through `hadris_io::ErrorType`, and every
block operation returns `hadris_io::Error<E>` over it: `Error::device` when
the device failed, kind `ReadOnly` when it refuses a write, and a kind with
the block it concerns when an adapter refuses a request itself, such as one
past the end of a `Partition`. Adapters keep the error type of the device
underneath. Errors must be `core::error::Error + Send + Sync + 'static` in
every mode. Asynchronous devices and futures may be non-`Send`; errors may not.

A synchronous read-only device implements `block_size`, `block_count` and
`read_blocks`. Async devices implement `State`, `poll_read_blocks` and `cancel`
in addition to geometry. A device that accepts writes also
overrides `writable()`, which defaults to false, and `write_blocks` (sync) or
`poll_write_blocks` (async).
`writable()` answers whether the device accepts writes at all; a driver
mounts a device that says false read-only. A device that says true may
still refuse a later write with `ReadOnly`, as an SD card does when its
lock switch moves while mounted. `max_block_count()` is how far a device
grows when written past its end, and `disk_offset()` is the byte offset of
block 0 on the disk a device is a window of. `physical_block_size()` is the
unit the media writes without a read-modify-write, such as 4096 bytes on a
512e disk; it defaults to `block_size()`, every wrapper forwards it, and the
FAT and exFAT formatters align their layout to it.
Empty writes still check access and range. They never extend a device.

## Core types

| Type | Purpose |
|---|---|
| `BlockDevice` | Whole-block reads, optional writes and flush, in `sync` and unified `async_`. `&mut D` and `Box<D>` implement it too |
| `Vec<u8>` | With `alloc`, an in-memory image with 512-byte blocks that grows when written past its end. Device error `Infallible` |
| `MemDevice` | A fixed-size block device over `&[u8]` (read-only), `&mut [u8]`, `[u8; N]`, `Vec<u8>` or `Box<[u8]>`, with any block size. Device error `Infallible`; requests past the end fail with kind `InvalidInput` |
| `Partition` | A byte window of another device, such as an MBR or GPT partition. Its offset and length are multiples of the device block size. Requests past its end never reach the device, and `disk_offset` reports its start |
| `ReadOnly` | A read-only view. Over a block device it is a device that is not writable, so drivers mount it read-only, and writes fail with kind `ReadOnly` without reaching the device. Over a `Read + Seek` stream it lets `StreamDevice` work without `Write` |
| `host::FileDevice` | With `std`, in each enabled mode, an image file (512-byte blocks by default) or disk device (OS-reported logical blocks). `open(path)` is read-only; `new(file)` takes a file the caller opened and is writable when the file is. An image file grows when written past its end |
| `StreamDevice` | A block device over a `Read + Seek` stream in sync mode, or poll-native `Stream` in async mode. `BlockingStream` explicitly adapts synchronous streams. Growth requires `new_growable`: the sync `StreamDevice::new_growable`, or `BlockingStream::new_growable` in async mode |
| `StreamDeviceError` | A failed `StreamDevice` construction with its original stream and seek error. `into_parts()` returns both so callers can retry |
| `Cache` | Write-back LRU cache of whole blocks (`alloc`). Its first write goes straight through, so a read-only device says so at once. Requests of at least `capacity` blocks bypass it |
| `ReadAhead` | Optional, write-through read buffering (`alloc`). Two windows share a configurable block budget; adjacent access enables larger reads, while scattered misses fetch only requested blocks |
| `ByteView` | Byte-granular reads and writes over a device, also usable as a stream |
| `BlockIndex`, `BlockSize` | Value types with private fields and `const fn` constructors and accessors |

## Opening an image

`StreamDevice::new` measures a stream by seeking to its end. If the seek
fails, both modes return `StreamDeviceError<T, T::Error>` instead of dropping
the stream. Use `error()` to inspect the failure, `into_stream()` to recover
the stream, or `into_parts()` to recover both. Its position may have changed
before the seek failed. Async cancellation cancels the seek and drops the
owned stream; it does not return a construction error.
The wrapper displays the construction context. The seek context and its cause
are available through `error()` and the standard error chain.

Code that intentionally discards the stream can use
`.map_err(StreamDeviceError::into_error)?` to propagate `hadris_io::Error<E>`.

`host::FileDevice` opens a host image file with 512-byte blocks by default,
and its errors are the `std::io::Error` itself. Use
`FileDevice::open_with_block_size(path, BlockSize::new(4096).unwrap())` for a
GPT image copied from a 4Kn disk, or `FileDevice::with_block_size(file, size)`
for a file you opened. Disk devices such as `/dev/sdb`,
`/dev/disk4`, `/dev/md0` or `\\.\PhysicalDrive1` work too:
`host::file_len` measures them with the platform's disk size request
(seeking to the end on Linux), since their metadata reports 0, and
physical devices use their OS-reported logical block size on Linux, macOS,
FreeBSD and Windows, and their physical block size on Linux, macOS and
FreeBSD (`FileDevice::with_physical_block_size` sets it for an image). `FileDevice` refuses unknown capacity or logical block
size; use an explicit block-size constructor when the size is known but the
OS query is unavailable:

```toml
[dependencies]
hadris-storage = "3.0.0"
hadris-io = "3.0.0"
```

```rust,no_run
use hadris_storage::{BlockIndex, Partition};
use hadris_storage::host::FileDevice;
use hadris_storage::sync::BlockDevice;

let disk = FileDevice::open("disk.img")?;
let mut partition = Partition::new(disk, 2048 * 512, 65536 * 512);
assert_eq!(partition.disk_offset(), 2048 * 512);

let mut sector = [0_u8; 512];
partition.read_blocks(BlockIndex::new(0), &mut sector)?;
Ok::<(), Box<dyn std::error::Error>>(())
```

Any seekable stream works through `StreamDevice`, with any block size:

```rust
use hadris_io::StdIo;
use hadris_storage::{BlockIndex, BlockSize};
use hadris_storage::sync::{BlockDevice, StreamDevice};

let image = StdIo::new(std::io::Cursor::new(vec![0_u8; 1024 * 1024]));
let mut disk = StreamDevice::new(image, BlockSize::new(2048).unwrap())?;
disk.write_blocks(BlockIndex::new(16), &[1; 2048]).unwrap();
Ok::<(), std::io::Error>(())
```

## Flush and durability

`BlockDevice::flush` makes earlier writes durable on persistent storage.
`host::FileDevice` requests a storage barrier. Read-only devices have
nothing to flush. Writes to `MemDevice` and `Vec<u8>` already reach volatile
memory, so flushing succeeds without persisting data across power loss.

On a plain writable stream, `sync::StreamDevice` and `async_::BlockingStream`
only flush buffered output. That succeeds without making the data durable: a
file is not synced, so a power cut can lose or reorder writes. Wrap the stream
in `sync::SyncOnFlush` to run a durability barrier after the buffer flush
succeeds. Both operations propagate failures.

```rust,no_run
use hadris_io::StdIo;
use hadris_storage::BlockSize;
use hadris_storage::sync::{BlockDevice, StreamDevice, SyncOnFlush};

let file = std::fs::File::options().read(true).write(true).open("disk.img")?;
let stream = SyncOnFlush::new(StdIo::new(file), |io| io.get_ref().sync_all());
let mut disk = StreamDevice::new(stream, BlockSize::new(512).unwrap())?;
disk.flush()?;
Ok::<(), std::io::Error>(())
```

For a synchronous `hadris_fs::File`, use `SyncOnFlush::new(file, |f| f.sync_all())`.
Native async streams provide their barrier through `Stream::poll_flush`.
Its default succeeds without doing anything.

## Features

| Feature | Default | Purpose |
|---|---:|---|
| `std` | Yes | `host::FileDevice`, `host::file_len` and `alloc` |
| `alloc` | Via `std` | `Cache`, the `Vec<u8>` device, `Box` impls, and block sizes above 4096 bytes in `ByteView` |
| `sync` | Yes | Synchronous device traits and adapters |
| `async` | No | Unified poll-based devices and adapters in `async_`; futures are Send when the device and its state are Send |

`std` and the I/O mode are independent. Disable default features and select
`sync`, `async`, or both explicitly for custom configurations.

## Bounded read-ahead

Wrap the device before mounting a filesystem to combine nearby small reads:

```rust,no_run
use hadris_storage::host::FileDevice;
use hadris_storage::sync::ReadAhead;

let device = ReadAhead::new(FileDevice::open("disk.img")?, 128);
Ok::<(), std::io::Error>(())
```

For 512-byte blocks, 128 blocks bound the two buffers together to 64 KiB.
The buffers allocate lazily. Zero disables buffering, and direct devices remain
unchanged. The budget is clamped to the initial device size and addressable
allocation size. The adapter keeps two windows so metadata and data can alternate.
A miss adjacent to a retained window reads ahead; other misses fetch exactly the
requested blocks. Requests larger than the selected window bypass buffering.

All writes go through immediately and invalidate the windows they overlap
before starting.
Reads never speculate outside the device or partition. If an expanded read
fails, the adapter retries the original request. `get_mut()` and `clear()`
invalidate retained data; callers must clear after changes through external
handles. Like any read cache, it cannot detect external modifications itself.
The same adapter is available in `sync` and `async_`.

## Hardware adapters

`BlockDevice` accepts caller buffers at any memory address and any whole-block
length. An adapter uses suitable bounce buffers for hardware alignment or DMA
memory restrictions and splits requests to fit transfer limits. The logical
block size does not specify buffer-address alignment. `flush` makes earlier
writes durable. Async poll hooks must stop accessing borrowed caller buffers
before returning, including Pending. Hardware I/O that continues between polls
needs owned stable transfer buffers; cancellation must also be safe when idle.

The [aligned-device example](examples/aligned_device.rs) adapts unaligned,
multi-block requests to a controller requiring 64-byte alignment and one block
per transfer. Its adapter uses only `core` and a fixed 512-byte buffer:

```sh
cargo run -p hadris-storage --no-default-features --features sync --example aligned_device
```

Raw NOR/NAND flash needs a layer providing block overwrite semantics, including
erase handling and any required translation. It cannot be treated as an ordinary
rewritable disk solely by implementing whole-block reads.

## Unified asynchronous devices

Use `async_::BlockDevice` to implement a backend and `SendBlockDevice` when
generic code requires Send futures. The
[asynchronous block device guide](https://hxyulin.github.io/hadris/guides/async-devices)
covers operation state, poll hooks, buffer ownership, and cancellation.

Borrowed devices, boxes, partitions, byte views, read-ahead and write-back caches
use the same contract. Cancellation of a cache flush preserves dirty blocks for
retry; completed partial writes are not rolled back. `host::FileDevice` implements
the contract through synchronous OS I/O and therefore blocks the polling thread.

`StreamDevice` wraps the poll-native `Stream` trait. CPIO and lazy tree content
use the `hadris_io` async byte-stream traits, which `ByteView` implements over a
block device.
`BlockingStream::new` keeps a fixed size; use `new_growable` only for a stream
known to support extension. Reconstruct a `StreamDevice` after changing its
length through `get_mut` so its readable block count stays accurate.

## Documentation

- [Storage and I/O model](https://hxyulin.github.io/hadris/concepts/storage-model)
- [Adapt a custom device](https://hxyulin.github.io/hadris/guides/custom-io)
- [API reference](https://docs.rs/hadris-storage/3.0.0)

## License

Licensed under the [MIT license](../../../LICENSE-MIT).
