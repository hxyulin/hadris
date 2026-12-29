# hadris-dmg

Open an Apple disk image as a read-only Hadris block device. This preview
supports single-segment UDIF v4 images with XML block maps. It reads raw
and zero-filled sectors and decompresses chunks on demand. The cache holds
one decoded chunk.

| Image format | Compression | Required feature |
|---|---|---|
| UDRO | None | Either I/O mode |
| UDCO | ADC | Either I/O mode |
| UDZO | zlib | Either I/O mode |
| UDBZ | bzip2 | `bzip2` |
| ULFO | LZFSE | `lzfse` (requires `std`) |
| ULMO | XZ/LZMA2 | `xz` |

## Documentation

Use `hadris_dmg::sync::open` or `hadris_dmg::async_::open` on a source with
one-byte blocks so the final 512 bytes are accessible even when the file
length is odd. The returned disk has 512-byte sectors. Pass it to
`hadris_part` for a partitioned image or to a filesystem reader for a volume
image. Both modes require an allocator. The default features are `std`,
`sync`, `bzip2`, `lzfse` and `xz`. Run `cargo doc -p hadris-dmg --all-features --open` for the API.

The reader limits the XML property list, each compressed chunk and each
inflated chunk to 16 MiB apiece. XZ decoder memory is limited to 32 MiB
per block. Opening an image with a disabled codec returns `Unsupported`.

Call `sync::verify(&mut disk)` or `async_::verify(&mut disk).await` to check
the recorded CRC-32 values for stored data, decoded block maps and the master
checksum. Verification reads the covered data and reports missing coverage
or unsupported checksum types. Opening a disk alone skips this work.
These checks do not authenticate the image or its publisher.

Encrypted images,
split images, legacy resource forks and other compression methods are
outside this preview. The filesystem inside the image needs its own reader.

On macOS, run `cargo test -p hadris-dmg --test macos -- --ignored` to compare
the decoded sectors of each enabled format with the original APFS disk.

## License

[MIT](LICENSE-MIT)
