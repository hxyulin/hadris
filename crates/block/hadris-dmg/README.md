# hadris-dmg

Open an Apple disk image as a read-only Hadris block device. This preview
supports single-segment UDIF v4 images with XML block maps, including UDRO
and UDZO images. It reads raw and zero-filled sectors and inflates zlib
chunks on demand. The cache holds one decoded chunk.

## Documentation

Use `hadris_dmg::sync::open` or `hadris_dmg::async_::open` on a source with
one-byte blocks so the final 512 bytes are accessible even when the file
length is odd. The returned disk has 512-byte sectors. Pass it to
`hadris_part` for a partitioned image or to a filesystem reader for a volume
image. Both modes require an allocator. The default features are `std` and
`sync`. Run `cargo doc -p hadris-dmg --all-features --open` for the API.

The reader limits the XML property list, each compressed chunk and each
inflated chunk to 16 MiB apiece. It checks the zlib stream during reads.
It does not verify UDIF disk checksums or signatures. Encrypted images,
split images, legacy resource forks and other compression methods are
outside this preview. The filesystem inside the image needs its own reader.

On macOS, run `cargo test -p hadris-dmg --test macos -- --ignored` to compare
the decoded sectors of UDRO and UDZO images with their original APFS disk.

## License

[MIT](LICENSE-MIT)
