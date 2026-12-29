<p align="center">
  <img src="website/static/img/favicon.svg" alt="Hadris logo" width="88" height="88">
</p>
<h1 align="center">Hadris</h1>
<p align="center">The Rust storage stack.</p>
<p align="center">
  <a href="rust-toolchain.toml"><img alt="Rust 1.89 or newer" src="https://img.shields.io/badge/Rust-1.89%2B-dea584?logo=rust"></a>
  <a href="https://github.com/hxyulin/hadris/actions/workflows/rust.yml"><img alt="Rust CI" src="https://github.com/hxyulin/hadris/actions/workflows/rust.yml/badge.svg?branch=main"></a>
  <a href="https://github.com/hxyulin/hadris/actions/workflows/docs.yml"><img alt="Documentation" src="https://github.com/hxyulin/hadris/actions/workflows/docs.yml/badge.svg?branch=main"></a>
  <a href="LICENSE-MIT"><img alt="MIT license" src="https://img.shields.io/badge/license-MIT-blue"></a>
</p>
<p align="center">
  <a href="https://hxyulin.github.io/hadris/">V3 documentation</a> ·
  <a href="examples/README.md">Examples</a> ·
  <a href="docs/hadris-3.0.0-migration.md">Migration guide</a> ·
  <a href="CHANGELOG.md">Changelog</a>
</p>

Read, inspect, edit and build filesystems and disk images in pure Rust. Hadris
supports hosted tools, bootloaders, kernels and embedded firmware, with `std`,
`alloc` and allocation-free configurations and synchronous or asynchronous I/O.
Use one format crate, or the umbrella crate to detect and open multiple formats
through a shared filesystem API.

**Stable:** V3 [3.0.0](CHANGELOG.md#300---2026-12-26), which the recipes below
use. The previous version, V2 [2.5.0](https://github.com/hxyulin/hadris/tree/v2.5.0),
is maintained on [`v2`](https://github.com/hxyulin/hadris/tree/v2).
The [migration guide](docs/hadris-3.0.0-migration.md) covers the API and CLI changes.

| Format | Read | Create or edit | Crate |
|---|---|---|---|
| FAT12, FAT16, FAT32 | Files, directories, VFAT long names | Edit, format, check | [hadris-fat](crates/block/hadris-fat) |
| exFAT | Files and directories | Edit, format, check | [hadris-fat](crates/block/hadris-fat) |
| ISO 9660 | Primary, Rock Ridge, Joliet and enhanced trees | Image authoring, sessions, El Torito and hybrid boot | [hadris-iso](crates/optical/hadris-iso) |
| UDF | Mastered volumes | Image authoring and ISO/UDF bridges | [hadris-udf](crates/optical/hadris-udf) |
| CPIO | newc, CRC, odc and old binary archives | Streaming newc, CRC and odc writers | [hadris-cpio](crates/archive/hadris-cpio) |
| MBR and GPT | Partition tables and recovery copies | Partition tables and whole-disk layouts | [hadris-part](crates/block/hadris-part) |
| Apple Partition Map | Partition entries and volume selection | Read-only | [hadris-part](crates/block/hadris-part) |
| DMG | UDIF sectors, compression and CRC-32 verification | Read-only | [hadris-dmg](crates/block/hadris-dmg) |
| HFS+ and HFSX | Preview reader with resource forks and decmpfs | Read-only | [hadris-hfsplus](crates/block/hadris-hfsplus) |
| NTFS and APFS | Preview readers | APFS only, experimental behind `write` | [hadris-ntfs](crates/block/hadris-ntfs), [hadris-apfs](crates/block/hadris-apfs) |

## Quickstart

Install the CLI with
[cargo-binstall](https://github.com/cargo-bins/cargo-binstall):

```sh
cargo binstall hadris-cli
hadris --help
```

Or compile it using Rust 1.89 or newer:

```sh
cargo install hadris-cli --locked
hadris --help
```

Inspect an existing image, or create one from a directory:

```sh
hadris detect disk.img
hadris ls disk.img --partition 1
hadris fat ls disk.img
hadris iso create ./files -o image.iso --joliet --rock-ridge
hadris iso extract image.iso -o extracted
```

The `hadris` command has `fat`, `iso`, `udf`, `cpio`, `apfs`, `dmg` and `detect`
subcommands, and `ls`, `cat`, `extract` and `stat` for any filesystem it
detects, on a whole image or one partition. `fat` handles FAT and exFAT;
`udf bridge` authors hybrid optical images. Image creation refuses an existing output unless `--force` is supplied;
extraction refuses to replace existing files.

For a self-contained source example that creates, detects and extracts FAT,
exFAT, ISO and UDF images in a temporary directory:

```sh
git clone https://github.com/hxyulin/hadris.git
cd hadris
cargo run --locked -p hadris-example-extract
```

<details>
<summary><strong>Use the Rust libraries</strong></summary>

One dependency reaches the format drivers and the shared I/O, device and
filesystem APIs. For a hosted FAT application:

```toml
[dependencies.hadris]
version = "3.0.0"
default-features = false
features = ["std", "sync", "fat"]
```

For development snapshots, use a Git dependency pinned to a reviewed `rev`.
Use `hadris::fat`, `hadris::fs`, `hadris::storage` and `hadris::io`; enabling
only `fat` does not add other formats. Add `write` for FAT formatting, or
`detect` and `part` for unknown/partitioned images. Individual crates remain
available when their versions and dependencies should be managed separately.

For allocation-free ISO reading use `features = ["sync", "iso"]`; for
allocation-free embedded FAT use `["sync", "fat"]`. Keep defaults disabled.
The shared FAT driver instead needs `["alloc", "sync", "fat"]` without `std`.

```sh
cargo run --locked -p hadris-example-migrate-v3
```

The [embedded guide](website/docs/guides/embedded.md) and
[firmware examples](examples/firmware) cover the APIs without an allocator.
For hosted use, [hadris-fs](crates/core/hadris-fs) provides `FileSystem`, `Volume`,
file handles and tree operations. The
[async guide](website/docs/guides/async-io.md) covers asynchronous use and explicit
close/sync. Add `write` to the ISO crate for image writing and sessions.

</details>

## Architecture

![Hadris architecture: applications use the umbrella over block, optical and archive formats backed by shared I/O, block devices and filesystem APIs](website/static/img/architecture-v3.svg)

[hadris-io](crates/core/hadris-io) defines portable I/O;
[hadris-storage](crates/core/hadris-storage) supplies block devices, slices,
caching and read-ahead; [hadris-fs](crates/core/hadris-fs) supplies the shared
filesystem and image-tree APIs. Format crates retain their native operations,
and [hadris](crates/core/hadris) re-exports the stack with detection and opening.

Sync and `Send` async APIs share implementations generated by
[hadris-macros](crates/core/hadris-macros). The
[crate guide](website/docs/crates.md) explains package selection and features;
[Principles and features](docs/v3-api-design.md) states the API principles
and feature rules.

The [async device guide](website/docs/guides/async-devices.md) describes the
unified local/Send device contract.

## Compatibility and qualification

Public API compatibility uses `cargo-semver-checks`, supported by feature-tier
builds, contract tests and the non-exhaustive lint. Format qualification uses
independent raw-image oracles and external implementations, including mtools,
dosfstools, xorriso, libarchive, udftools and native OS readers. See the
[FAT](docs/compliance/hadris-fat.md), [ISO](docs/compliance/hadris-iso.md) and
[UDF](docs/compliance/hadris-udf.md) profiles for results and coverage boundaries.

The HFS+ and HFSX preview uses `unstable-hfsplus` with `detect`. It can change in a minor release.

NTFS and APFS remain previews: `hadris-ntfs` and `hadris-apfs` carry 3.x
versions but are outside the 3.x stability promise, and may break in a
minor release (pin them with `~3.0`). The umbrella reaches them only
through its `unstable-ntfs` and `unstable-apfs` features. See
[stability](website/docs/stability.md). Optional APFS software unlocking
uses the `encryption` feature; Apple-silicon hardware FileVault needs separate
support. [Known issues](KNOWN_ISSUES.md) document remaining correctness and
durability limits. [Performance measurements](docs/peer-performance.md) record
workload, I/O and memory tradeoffs rather than a universal speed claim.

## Contributing

[CONTRIBUTING.md](CONTRIBUTING.md) covers the toolchain, tests, CI and PR workflow.
Use the repository's Nix shell for external image tools and prek hooks:

```sh
nix develop
prek install
cargo test --workspace --locked
```

Runnable [examples](examples/README.md), the [tooling index](scripts/README.md)
and the [fuzz harness](fuzz/README.md) provide focused entry points.
Repository conventions for coding assistants are in [AGENTS.md](AGENTS.md).

## License

Hadris is available under the [MIT license](LICENSE-MIT).
