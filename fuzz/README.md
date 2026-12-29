# Fuzzing

Coverage-guided fuzz harnesses for the untrusted-input parsers, one per reader,
plus one stateful writer harness per writable driver. Long fuzzing runs are
local developer work. Rust CI's `Fuzz targets` job builds every harness on the
pinned nightly and replays the committed seeds under `corpus/` with
`-runs=0`, so API drift and regressions on the seeds fail the PR. Pushes to
main also fuzz each target for 10 seconds, starting from its committed seeds,
and upload crash inputs. `Cargo.lock` is committed so those builds are reproducible.

| Target      | Entry point                          | Exercises |
|-------------|--------------------------------------|-----------|
| `cpio_read` | `CpioReader::next_entry`, partial reads and skips, `next_segment()`, `read_tree` | newc, newc-crc, odc and old binary headers, names, sizes, checksums, hard-link groups, strict trailers and concatenated archives |
| `fat_read`  | `check` + `hadris-fat-raw` checkers + `embedded::sync::Fat` + `FatFs::mount` + recursive read | BPB, FSInfo, FAT chain, directory + LFN parsing, lookups, file reads, embedded reader, raw and windowed checkers |
| `exfat_read`| `check` + `hadris-fat-raw` checkers + `exfat::embedded::sync::ExFat` + `ExFatFs::mount` + recursive read | boot region, entry sets across clusters, FAT and contiguous allocations, the up-case table, lookups, `parent`, embedded reader, `check_allocations` |
| `ntfs_read` | `NtfsFs::mount` + recursive read      | boot sector, MFT records, attributes, index walks |
| `part_read` | `sync::read` + `scan`, edits, `write` and re-read | MBR, EBR chains, GPT with the backup fallback, hybrid MBR, table edits |
| `iso_read`  | `IsoFs::mount` + `Session::open` + `Volume::read_link` / `read_tree` + recursive read | volume descriptors, El Torito and hybrid boot tables, directory records, RRIP (including file-backed symlinks), multi-extent reads |
| `udf_read`  | `UdfFs::mount` + node API walk + `read_tree` | anchor/VDS/FSD, physical/VAT/sparable/metadata partitions, File Entry, allocation descriptors, FIDs |
| `apfs_read` | `Container` + `ApfsFs::mount` / `mount_snapshot` / `mount_with_password` / `mount_writable` | container/volume superblocks, B-trees, decmpfs (stored/zlib/LZVN/LZFSE), snapshots, keybags/encryption, bounded writable mutations |
| `dmg_read` | `sync::open` and sector reads | Round-trip generated zlib UDIF data and compare cached sector reads with the source |
| `hfsplus_read` | `HfsPlusFs::mount`, `read`, `read_resource_fork` | Compare partial reads of a generated decmpfs file and its raw resource fork with the original bytes |
| `detect_open`| `hadris::sync::detect`, `detect_partitions`, `open`, `open_partition`, `open_apfs` | umbrella format detection, partition probing, and `AnyFs` mounting across block sizes |
| `fat_ops`   | `format` + fuzz-driven create/write/delete/rename/write-at/set-len ops on `FatFs` | FAT write path vs a shadow model, `check` after sync, verified after remount |
| `exfat_ops` | `format` + the same op stream on `ExFatFs` with 512-byte clusters | exFAT write path, directory growth and entry sets across clusters vs a shadow model, `check` after sync, verified after remount |

**The invariant:** feeding *arbitrary bytes* into a reader must only ever return
an `Err` or succeed, and never panic, abort, or OOM. A crash found here is a bug in
the reader, not the harness. The read harnesses also carry self-consistency
oracles (failures tagged `ORACLE:`): re-resolved names must match, repeated
reads must agree, and re-iterated listings must be stable. `fat_ops` asserts
that `check` finds nothing on the synced volume and that the on-disk tree after
a remount matches a shadow model of every successful operation, and
`exfat_ops` does the same for exFAT. `fat_read` and `exfat_read` zero-extend
an input to the volume size its boot sector declares (up to 8 MiB), because
the drivers refuse a volume larger than their device.

## Running

```bash
cargo install cargo-fuzz            # one-time
rustup toolchain install nightly    # cargo-fuzz needs nightly

cargo +nightly fuzz run cpio_read                      # fuzz until a crash / Ctrl-C
cargo +nightly fuzz run cpio_read -- -max_total_time=60 # time-boxed
cargo +nightly fuzz run cpio_read -- -runs=0           # replay corpus only, then exit
```

Replay every corpus after pulling or before a release:

```bash
for t in cpio_read fat_read exfat_read ntfs_read part_read iso_read udf_read apfs_read dmg_read hfsplus_read detect_open fat_ops exfat_ops; do
  cargo +nightly fuzz run "$t" -- -runs=0
done
```

## Seeds

`corpus/` is git-ignored (fuzzer-grown corpora are large binary churn that live
on the fuzzing machine). Regenerate the seed images with:

```bash
fuzz/scripts/gen-seeds.sh
```

It builds real images with the tools available on an Ubuntu fuzz machine
(`mkfs.vfat`, `mkntfs`, `cpio`), falls back to python3-crafted images
(minimal FAT12 with root entries, MBR/GPT disks with valid CRCs, minimal
ISO9660), and copies crate test fixtures for
exFAT/ISO/UDF where no host tool exists. The script is idempotent: seeds use
fixed names, and fuzzer-grown corpus entries are never touched. Set
`HADRIS_FUZZ_CORPUS` to generate seeds in a separate directory.

The `part_read` seeds (`corpus/part_read/part-*.img`: MBR, EBR chain, GPT
with 512- and 4096-byte blocks, hybrid MBR, and GPTs with a damaged primary
or backup) are committed. They are under 64 KiB, so
the fuzzer sees whole disks, backup GPT included; `gen-seeds.sh` rewrites
them byte for byte.

These seeds are committed as well, and `gen-seeds.sh` does not rewrite them:

- `corpus/cpio_read/seed-*.cpio`: newc, newc-crc and odc archives written by
  `hadris-cpio`, an old binary archive and a newc archive with a `.` entry
  written by `bsdcpio`, and a newc archive followed by an odc one. The source
  tree has a directory, an empty directory, a symlink and a hard link.
- `corpus/exfat_read/seed-hadris-1mib.img`: a 1 MiB exFAT volume with
  512-byte clusters, nested directories, a long Unicode name and an empty
  file, cut after its last non-zero sector; the target zero-extends it.
- `corpus/udf_read/seed-mkudffs-*-512.udf`: empty UDF 1.02 and 2.01 volumes
  with 512-byte blocks made by `mkudffs`, plus `seed-vat-512.udf`,
  `seed-sparable-512.udf` and `seed-metadata-512.udf` covering virtual (VAT),
  sparable and mirrored metadata partitions.
- `corpus/fat_read/seed-hadris-fat*.img`: FAT12 and FAT16 volumes written by
  `hadris fat create`, with nested directories, a long Unicode name and an
  empty file, cut after their last non-zero byte; the target zero-extends
  them.
- `corpus/iso_read/seed-hadris-rr-joliet.iso`: a Joliet and Rock Ridge image of
  the same tree with a symlink, written by `hadris iso create` and cut after its
  last non-zero sector; plus `seed-boot-hybrid.iso` (El Torito + hybrid MBR)
  and `seed-file-backed-symlink.iso` (Rock Ridge file-backed symlink).
- `corpus/dmg_read/` and `corpus/hfsplus_read/` hold payloads for valid generated images.
- `corpus/apfs_read/seed-*`: 1-byte selector seeds exercising the plain
  writable, compressed (`decmpfs`/zlib/LZVN/LZFSE) + snapshot, and encrypted
  keybag APFS templates.
- `corpus/detect_open/seed-*`: small FAT12, MBR+FAT12, GPT+FAT12, hybrid ISO,
  CPIO and APFS images for umbrella detection and partition opening.
- `corpus/exfat_ops/seed-ops-*`: op streams taken from the `fat_ops` corpus,
  which uses the same encoding.

## Fuzzing fleet

```bash
fuzz/scripts/fuzz-fleet.sh [session-name]   # default session: fuzz
```

Launches one tmux window per target, each running
`cargo +nightly fuzz run <t> -- -fork=4 -ignore_crashes=1 -rss_limit_mb=2048
-max_len=<per-target> -len_control=0 -use_value_profile=1`. Re-running kills
and replaces the session. Attach with `tmux attach -t fuzz`; crashes land in
`fuzz/artifacts/<target>/`.

## Differential testing

`src/bin/fs_dump.rs` is a normal binary (auto-discovered, not a fuzz target)
that prints a canonical, sorted listing of an image:
`file <size> <fnv1a64-of-first-4KiB> <path>`, `dir <path>`, or
`<index> <start> <len>` (in blocks) for partition tables, and prints nothing
(exit 0) when the image does not mount. Each filesystem is opened with its own
driver, wrapped in a `Volume`, and listed by one generic walk over the
`hadris-fs` `FileSystem` node API; cpio archives and partition tables, which
are not filesystems, have their own listings:

```bash
cargo +nightly build --bin fs_dump
./target/debug/fs_dump <fat|exfat|ntfs|iso|udf|cpio|part> <image>
```

`scripts/differential_sweep.py` sweeps corpus inputs (newest 500 per target,
≤ 8 MiB), dumps each with `fs_dump`, and compares the listing against a
reference tool: `ntfsls -R` for NTFS, `cpio -itv` for cpio, `mdir -b -i` for
FAT/exFAT (root only), `bsdtar -tf` for ISO. Missing reference tools are
skipped with one notice; UDF/partition have no adapter and are skipped
silently. Mismatches, and reference-tool crashes on inputs we parsed fine,
are written to `artifacts/differential/<target>/`, deduplicated by the sha1 of
the (hadris, reference) output pair.

```bash
python3 fuzz/scripts/differential_sweep.py                 # all targets
python3 fuzz/scripts/differential_sweep.py --target cpio_read
```

## When a crash is found

cargo-fuzz writes the crashing input to `artifacts/<target>/crash-<hash>`.

1. Reproduce: `cargo +nightly fuzz run <target> artifacts/<target>/crash-<hash>`
2. Minimize: `cargo +nightly fuzz tmin <target> artifacts/<target>/crash-<hash>`
3. Fix the reader so that input returns an `Err` (or satisfies the oracle).
4. Keep the artifact in `corpus/<target>/` so it replays on every local
   `-runs=0` pass. Add a regression test in the owning crate, and commit a
   small minimized input (`git add -f`) when CI should replay it too.

## Notes

- The directory walks are depth-guarded (64 levels) with a flat work budget so
  a self-referential directory graph terminates instead of fanning out; that
  guard lives in the harnesses, not the libraries.
- Prefer adding a focused unit/integration regression under `crates/*/tests`
  for crashes that should gate PRs; keep fuzzing for discovery.
- Sync the grown corpus between machines with rsync and minimize periodically
  with `cargo +nightly fuzz cmin <target>`.

The `apfs_read` target covers the experimental APFS reader, `decmpfs`
(stored/zlib/LZVN/LZFSE), snapshots, encryption keybags, and bounded writable
mounts. An input without a container superblock uses its first byte to pick a
built-in template container and applies the remaining bytes as block patches
with Fletcher-64 checksum repair.
