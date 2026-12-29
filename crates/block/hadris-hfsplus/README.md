# hadris-hfsplus

A read-only preview for HFS+ and HFSX volumes. Use a raw volume or a
partition from `hadris-part`. For a DMG, open the disk with `hadris-dmg`
before selecting the partition.

## Documentation

`sync::HfsPlusFs::mount` and `async_::HfsPlusFs::mount` return a
`hadris_fs` filesystem. Both modes work with `no_std` and an allocator.
The default features are `std` and `sync`. The umbrella crate enables
mounting with `unstable-hfsplus` and `detect`.

Mounting indexes the catalog and extents overflow B-tree leaves in memory.
Each tree can have up to 262,144 leaf records, including catalog threads.
File reads fetch only the requested data fork ranges. The reader supports
regular files, directories, symbolic links and file hard links. It exposes
ownership, permissions, timestamps, the volume name and space usage.

Names retain their stored Unicode spelling. A slash in a catalog name
appears as a colon. Lookup tries the exact spelling first, then canonical
decomposition and, on case-insensitive catalogs, Unicode simple case
folding. This can differ from Apple's historical comparison tables.
Ambiguous fallback matches return `Unsupported`.

Use clean, unmounted volumes. The reader does not replay journals, repair
damage, or read classic HFS wrappers, resource forks, extended attributes,
directory hard links or compressed file contents (`decmpfs`). The image
container may still use any compression method supported by `hadris-dmg`.

The disk layout follows Apple's [HFS Plus Volume Format](https://developer.apple.com/library/archive/technotes/tn/tn1150.html).
Run `cargo test -p hadris-hfsplus --all-features` for portable tests.
On macOS, `cargo test -p hadris-cli --test dmg_cli macos_hfsplus_dmg -- --ignored`
also creates and extracts a compressed, partitioned volume with `hdiutil`.

## License

[MIT](LICENSE-MIT)
