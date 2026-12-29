# hadris-cli

`hadris` creates, inspects, extracts and checks FAT12/16/32, exFAT,
ISO 9660, UDF, APFS and cpio images, and ISO 9660 and UDF bridge images, with one
binary. The generic read commands also open HFS+ and HFSX volumes.

With [cargo-binstall](https://github.com/cargo-bins/cargo-binstall) installed,
download a prebuilt binary:

```bash
cargo binstall hadris-cli
```

Release assets cover Linux x86-64/ARM64 (static musl binaries), macOS Intel/
Apple Silicon (macOS 11 or newer), and Windows x86-64. The `hadris` binary
includes APFS inspection and extraction as `hadris apfs`.

Or compile it from crates.io with Rust 1.89 or newer:

```bash
cargo install hadris-cli --locked
```

For development, build it from a workspace checkout:

```bash
cargo build --locked --release -p hadris-cli
```

## Commands

| Command | Subcommands |
|---|---|
| `hadris fat` | `info`, `stat`, `ls`, `tree`, `cat`, `extract`, `create`, `verify`, `fragmentation`, `chain` |
| `hadris iso` | `info`, `ls`, `tree`, `cat`, `extract`, `create`, `verify`, `mkisofs` |
| `hadris udf` | `info`, `ls`, `tree`, `cat`, `extract`, `create`, `verify`, `bridge`, `compare` |
| `hadris dmg` | `info`, `verify`, `convert` (read-only UDIF input) |
| `hadris apfs` | `info`, `ls`, `stat`, `cat`, `extract` (experimental, read-only) |
| `hadris cpio` | `info`, `ls`, `cat`, `extract`, `create` |
| `hadris detect` | Lists every format an image or device holds |
| `hadris ls`, `cat`, `extract`, `stat` | Any FAT, exFAT, ISO 9660, UDF, APFS, HFS+ or HFSX volume an image holds |

`list` is an alias of `ls` and `check` of `verify` in every format. Run
`hadris <format> <command> --help` for the options of a command.

The top-level `ls`, `cat`, `extract` and `stat` detect the filesystem, as
`hadris detect` does, and mount it read-only. On a partitioned disk they
mount the first partition holding a filesystem, or the one `--partition`
names. `stat` prints the format, label, serial number and space of the
volume, and the type, size and modification time of a path (the root by
default).

```bash
hadris ls disk.img
hadris cat disk.img /EFI/BOOT/grub.cfg --partition 0
hadris extract disk.img -o out --partition 1
hadris stat disk.img /docs/a.txt
```

`--partition <slot>` selects a zero-based GPT or Apple Partition Map entry,
an MBR slot (0 to 3), or a logical MBR partition (4 and up).
Apple Partition Map slots include the map partition itself. The `fat`, `iso` and
`udf` commands that read an image also take `--partition`, or `--offset
<bytes>` for a volume at a byte offset that is a multiple of the block size.
`hadris fat` finds FAT and exFAT with `hadris detect`'s rules, and
`--backup-boot` mounts read-only from the backup boot sector (FAT32 sector 6,
the exFAT backup boot region) when the primary one is damaged.

```bash
hadris apfs info container.img
hadris apfs ls container.img / --volume-name Data
hadris apfs cat container.img /notes.txt --volume 1
hadris apfs extract container.img /docs --volume 1 -o out
hadris detect disk.img
hadris fat create ./contents -o card.img --fat-type exfat
hadris iso create ./root -o disc.iso -J -R --boot boot/bios.img
hadris udf bridge ./root -o bridge.iso -J
hadris udf compare bridge.iso
hadris cpio create ./rootfs -o - > initramfs.cpio
hadris iso extract disc.iso -p /docs -o out
```

The read commands recognize Apple UDIF disk images by their trailer,
regardless of filename. `detect` reports the DMG and the formats inside it.
Partition slots and byte offsets refer to the decoded disk. `dmg info`
reports its logical size and compression methods. `dmg convert` writes
the entire decoded disk to a raw image, including the partition table.

```bash
hadris detect disk.dmg
hadris dmg info disk.dmg
hadris dmg verify disk.dmg
hadris ls disk.dmg
hadris apfs info disk.dmg --gpt
hadris extract disk.dmg -o files --partition 0
hadris dmg convert disk.dmg -o disk.img
```

The CLI reads single-segment UDIF v4 images with XML block maps, including
uncompressed, ADC, zlib, bzip2, LZFSE and XZ/LZMA2 images. Encrypted DMG
wrappers are unsupported. The filesystem inside must be supported to list
or extract files. HFS+ and HFSX support is read-only.
Use `hadris ls disk.dmg`, `hadris cat disk.dmg /README` or
`hadris extract disk.dmg -o files` directly. The reader supports file hard links
and decodes stored, zlib, LZVN and LZFSE files compressed with `decmpfs`.
Use `hadris cat disk.dmg /file --resource-fork > fork.bin` for the raw
resource fork. Extraction writes the logical file contents and skips resource
forks and extended attributes. The reader does not replay journals.

`hadris dmg verify` checks recorded CRC-32 values for stored data, block
maps and the master checksum. It does not check signatures.

To run the optional installer test, save these two fixtures in a temporary
directory outside the checkout. The test checks the DMG, lists its root,
extracts the app and compares its Info.plist with a direct read. It never
launches the app.

| File | Installer | SHA-256 |
|---|---|---|
| `vlc.dmg` | [VLC 3.0.24 arm64](https://download.videolan.org/pub/videolan/vlc/3.0.24/macosx/vlc-3.0.24-arm64.dmg) | `64a89d93cdd30b0e97131743e246373db82d6826ea882d265d46d74b136da2b7` |
| `rect.dmg` | [Rectangle 0.93](https://github.com/rxhanson/Rectangle/releases/download/v0.93/Rectangle0.93.dmg) | `848817526f3f7bd41f73cce295582523ff7bb4746ed64723575659574f298a76` |

```sh
HADRIS_INSTALLER_DIR=/path/to/fixtures cargo test --release -p hadris-cli --test dmg_cli real_app_installers -- --ignored
```

UDF `create` and `bridge` accept writable revisions `1.02`, `1.50`, `2.00`
and `2.01`. Revisions `2.50` and `2.60` require metadata partitions and are
rejected during argument parsing until the writer supports them.

`hadris cpio extract` streams the archive. A later entry replaces a file or
symlink an earlier entry of the same name created, and takes that name out of
its hard link group; hard links are matched by device and inode number.
Files are created anew, never through an existing symlink, and get their
mode from the open file. Modes are applied only to files and directories the
extraction creates, so an existing directory keeps its own; directory modes
are applied once the archive ends, deepest first, so a read-only directory
can still receive its children. Setuid, setgid and sticky bits are dropped
unless `--preserve-special-bits` is given.

The cpio commands read every segment of concatenated archives, as the Linux
kernel does for an x86 microcode archive followed by an initramfs
(`cat a.cpio b.cpio > c.cpio`). `ls` prints a blank line and `segment <n>:`
before the entries of each segment after the first, and `info` counts the
segments and gives each one's format and entry count. The same name in two
segments behaves as a later entry of one archive: `extract` replaces the
earlier file and `cat` prints the last one. Hard links are matched within a
segment. Data after a trailer that is not a cpio header, such as a
compressed initramfs, ends the archive with a warning.

FAT12/16/32 extraction uses a bounded one-entry listing hint by default. Tune
`hadris fat extract` independently for the access pattern:

```bash
hadris fat extract disk.img -o out --cache-directory-entries 256 --cache-blocks 8
hadris fat extract disk.img -o out --cache-chain-positions 64
hadris fat extract disk.img -o out --read-ahead-blocks 128
hadris fat extract disk.img -o out --no-directory-hint
hadris fat extract disk.img -o out --no-cache
```

Metadata blocks, chain positions and the directory-prefix index default to zero
for extraction. Each bound accepts zero to disable that component. `--no-cache`
disables every optional cache and cannot be combined with the other cache flags.
The explicit FAT cache settings are refused on exFAT images; exFAT extraction
continues to work with its existing defaults or `--no-cache`.
`--read-ahead-blocks` applies to both FAT and exFAT. It defaults to zero; 128
blocks allow up to 64 KiB of storage buffering for 512-byte sectors. Read-ahead
expands adjacent reads and keeps scattered misses at the requested size.

APFS opens a container's sole volume automatically. Multi-volume containers
require one selector: `--volume` (the APFS `fs_index` displayed by `info`),
`--volume-name`, `--volume-object-id`, or `--volume-uuid`. Ambiguous names are
refused. `info` lists volume names, object IDs and UUIDs without selecting one.
For whole-disk images, `--gpt` opens the sole APFS GPT partition; multiple
APFS partitions require `--partition <index>`. `--partition` also supports
MBR entries. `--sector-size` selects the disk's logical sector size (default
512 bytes). Password-encrypted, single-key software APFS volumes accept
`--password-stdin` on `ls`, `stat`, `cat` and `extract`; the password is one line
from standard input, with only its LF/CRLF terminator removed. Input is limited
to 4096 bytes including the line ending; a line that reaches the limit without
an LF terminator is rejected. The password buffer is reserved before reading
and zeroized after use. Add
`--crypto-user <uuid>` to select a crypto user explicitly. Passwords are not
accepted as command-line arguments. `info` inspects volume identity without
unlocking. APFS compression, hardware/per-file encryption, snapshots and writing
remain unsupported.

## Shared rules

- The image comes first, then the path inside it. Paths inside an image use
  `/` and may start with `/` or `./`: `/docs/a.txt`, `docs/a.txt` and
  `./docs/a.txt` name the same file in every format.
- `create` takes the source directory and `-o/--output`. An existing output
  is refused unless `-f/--force` is given, in which case a file is replaced
  once the new image is complete and a device is written in place. A failed
  `create` leaves no partial output. cpio also writes to standard output with
  `-o -`.
- A source entry that cannot be read fails `create`, `iso mkisofs` and
  `udf bridge` with status 3. When
  `SOURCE_DATE_EPOCH` is set, it dates the image, and later file times are
  lowered to it. FAT12/16/32 store local times
  without a zone: `create` and `extract` use the host's zone, or UTC when
  `create` sees `SOURCE_DATE_EPOCH`.
- `extract` writes into `-o/--output` (default `.`), and `-p/--path` picks
  one file or directory. The image root is merged into it and any other path
  lands at `<output>/<name>`. Existing directories
  are merged, existing files and symlinks are never replaced, and nothing is
  written outside the output directory.
- `-V/--volume-name` names a new volume, and `-v/--verbose` prints more.

## Exit status

| Status | Meaning |
|--------|---------|
| 0 | The command succeeded |
| 1 | `verify` found a problem, `udf compare` found a difference, or `detect` recognized nothing |
| 2 | The arguments are not valid |
| 3 | The command failed, for example because an image could not be read or is too damaged to open |

Commands, flags and exit statuses are stable within 3.x. The printed text and
the `hadris apfs` commands are not and may change in any release.

The 2.x binaries `hadris-fat`, `hadris-iso`, `hadris-udf`, `hadris-cpio`,
`hadris-cd`, `fatutil`, `cpioutil`, `hadris-iso-cli` and `hadris-udf-cli`
are replaced by these subcommands and no longer installed.

## Documentation

- [Migrating from the 2.x CLIs](https://github.com/hxyulin/hadris/blob/main/docs/hadris-3.0.0-migration.md#command-line-tools)
- [Detect and open images](https://hxyulin.github.io/hadris/guides/detect-open-images)
- [Read a FAT image](https://hxyulin.github.io/hadris/guides/read-fat-image)
- [Create a UDF or bridge image](https://hxyulin.github.io/hadris/creation/udf)
- [Library API](https://docs.rs/hadris/3.0.0)

## License

Licensed under the [MIT license](../../../LICENSE-MIT).
