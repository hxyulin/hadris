# hadris-decmpfs

Shared decoders for compressed files on HFS+ and APFS.

## Documentation

Use the filesystem readers in `hadris-hfsplus` or `hadris-apfs` to read files.
This crate interprets compression methods and resource fork chunk tables.
Stored and zlib blocks work with an allocator. The optional `lzfse` feature
adds LZVN and LZFSE decoding with the standard library.

## License

[MIT](LICENSE-MIT)
