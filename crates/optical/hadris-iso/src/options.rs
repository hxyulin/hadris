use alloc::string::String;
use alloc::vec::Vec;

use hadris_fs::{Content, DateTime, NoClock};

use crate::boot::{Emulation, Platform};
use crate::volume_info::{IsoDate, IsoId};

/// The ISO 9660 interchange level of the primary tree.
///
/// The level decides the primary names and whether a file may have more
/// than one extent. Joliet, Rock Ridge and the enhanced tree carry longer
/// names beside it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum IsoLevel {
    /// 8.3 names; one extent per file, so files below 4 GiB.
    #[default]
    L1,
    /// Names of up to 30 characters; one extent per file.
    L2,
    /// Level 2 names; files of 4 GiB and more take several extents.
    L3,
}

/// How primary tree names treat lowercase letters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum NameCase {
    /// Lowercase becomes uppercase, as ECMA-119 d-characters require.
    #[default]
    Upper,
    /// Lowercase is kept, as many producers do; readers accept it.
    Preserve,
}

/// The metadata Rock Ridge copies from the tree. What is not copied
/// gets a default: mode 0644 for files and 0755 for directories, owner
/// 0, the options' time.
///
/// Combine flags with `|` or [`union`](Self::union).
#[repr(transparent)]
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Preserve(u8);

impl Preserve {
    /// Permission bits.
    pub const PERMISSIONS: Self = Self(0b001);
    /// Owner user and group.
    pub const OWNERS: Self = Self(0b010);
    /// Creation, modification and access times.
    pub const TIMES: Self = Self(0b100);

    const NAMES: [(Self, &'static str); 3] = [
        (Self::PERMISSIONS, "PERMISSIONS"),
        (Self::OWNERS, "OWNERS"),
        (Self::TIMES, "TIMES"),
    ];

    /// No flag set.
    pub const fn empty() -> Self {
        Self(0)
    }

    /// Every flag set.
    pub const fn all() -> Self {
        Self(Self::PERMISSIONS.0 | Self::OWNERS.0 | Self::TIMES.0)
    }

    /// Returns the flags of `bits`, dropping bits that are not a flag.
    pub const fn from_bits_truncate(bits: u8) -> Self {
        Self(bits & Self::all().0)
    }

    /// Returns the raw bits.
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Returns whether no flag is set.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Returns whether every flag of `other` is set in `self`.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Returns the flags of `self` and `other`.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns `self` without the flags of `other`.
    #[must_use]
    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }
}

impl core::ops::BitOr for Preserve {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        self.union(other)
    }
}

impl core::ops::BitOrAssign for Preserve {
    fn bitor_assign(&mut self, other: Self) {
        *self = self.union(other);
    }
}

impl core::ops::BitAnd for Preserve {
    type Output = Self;

    fn bitand(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
}

impl core::ops::BitAndAssign for Preserve {
    fn bitand_assign(&mut self, other: Self) {
        self.0 &= other.0;
    }
}

impl core::fmt::Debug for Preserve {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Preserve(")?;
        let mut first = true;
        for (flag, name) in Self::NAMES {
            if self.contains(flag) {
                if !first {
                    f.write_str(" | ")?;
                }
                f.write_str(name)?;
                first = false;
            }
        }
        f.write_str(")")
    }
}

/// Where Rock Ridge puts directories nested deeper than ISO 9660 allows.
///
/// They move into a directory of the root, as RRIP `CL`, `PL` and `RE`
/// entries describe. libarchive (`bsdtar`) reads relocated directories only
/// from a root directory named `rr_moved` or `.rr_moved`, so those are the
/// two names offered. A directory of the tree with the chosen name is reused
/// and keeps its own entries; any other entry with that name fails with
/// [`Detail::Relocation`](crate::Detail::Relocation). libarchive takes the
/// first root directory with either name, so a tree directory with the other
/// name whose primary identifier sorts first fails too: `.rr_moved` with
/// [`NameCase::Preserve`] and [`RrMoved`](Self::RrMoved), or `rr_moved` with
/// [`DotRrMoved`](Self::DotRrMoved) and [`NameCase::Upper`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Relocation {
    /// Move them into `rr_moved`.
    #[default]
    RrMoved,
    /// Move them into `.rr_moved`.
    DotRrMoved,
    /// Fail with [`ErrorKind::InvalidInput`](hadris_fs::ErrorKind::InvalidInput).
    Refuse,
}

impl Relocation {
    /// The relocation directory's name, or `None` for
    /// [`Refuse`](Self::Refuse).
    pub const fn directory(self) -> Option<&'static str> {
        match self {
            Self::RrMoved => Some("rr_moved"),
            Self::DotRrMoved => Some(".rr_moved"),
            Self::Refuse => None,
        }
    }
}

/// A boot information table written into a no-emulation boot image.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum BootInfo {
    /// Leave the image as it is.
    #[default]
    None,
    /// The 16-byte table at byte 8 and 40 zero bytes after it, as
    /// `mkisofs -boot-info-table` and `xorriso -boot-info-table` write it
    /// and ISOLINUX expects it.
    Table,
    /// The [`Table`](Self::Table), and at byte 2548 the 64-bit address of
    /// the image's second 512-byte sector, as `xorriso --grub2-boot-info`
    /// writes it for GRUB 2's `eltorito.img`. The image must be at least
    /// 2556 bytes long.
    Grub2,
}

impl BootInfo {
    /// The shortest boot image this table fits in.
    pub(crate) const fn min_len(self) -> u64 {
        match self {
            Self::None => 0,
            Self::Table => 64,
            Self::Grub2 => 2556,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum BootImage {
    Path(String),
    Appended(usize),
}

/// One El Torito boot entry.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BootEntry {
    image: BootImage,
    platform: Platform,
    emulation: Emulation,
    load_size: Option<u16>,
    load_segment: u16,
    info: BootInfo,
}

impl BootEntry {
    fn with_image(image: BootImage, platform: Platform) -> Self {
        Self {
            image,
            platform,
            emulation: Emulation::NoEmulation,
            load_size: None,
            load_segment: 0,
            info: BootInfo::None,
        }
    }

    /// A BIOS (x86) no-emulation entry booting the file at tree path
    /// `image`.
    pub fn bios(image: &str) -> Self {
        Self::with_image(BootImage::Path(String::from(image)), Platform::X86)
    }

    /// A UEFI entry booting the file at tree path `image`, usually a FAT
    /// image holding `EFI/BOOT/BOOTX64.EFI`.
    pub fn uefi(image: &str) -> Self {
        Self::with_image(BootImage::Path(String::from(image)), Platform::Efi)
    }

    /// A UEFI entry booting the partition that
    /// [`Hybrid::with_appended`] added as number `index`, counted from 0,
    /// so the image is stored once for El Torito and the partition table.
    pub fn uefi_appended(index: usize) -> Self {
        Self::with_image(BootImage::Appended(index), Platform::Efi)
    }

    /// Sets the platform.
    #[must_use]
    pub fn with_platform(self, platform: Platform) -> Self {
        Self { platform, ..self }
    }

    /// Sets the emulation. The image is used as given: for diskette and
    /// hard-disk emulation it must already hold the disk. A diskette image
    /// must be exactly the diskette's size, or writing fails with
    /// [`Detail::BootImage`](crate::Detail::BootImage).
    #[must_use]
    pub fn with_emulation(self, emulation: Emulation) -> Self {
        Self { emulation, ..self }
    }

    /// Sets how many 512-byte sectors firmware loads. The default is 1 for
    /// an emulated disk and the whole image, up to 65535, otherwise. Zero
    /// fails with [`Detail::BootImage`](crate::Detail::BootImage); a load
    /// size past the end of a no-emulation image is written as given and
    /// reported as a warning.
    #[must_use]
    pub fn with_load_size(self, sectors: u16) -> Self {
        Self {
            load_size: Some(sectors),
            ..self
        }
    }

    /// Sets the real-mode load segment; 0 means 0x7C0.
    #[must_use]
    pub fn with_load_segment(self, segment: u16) -> Self {
        Self {
            load_segment: segment,
            ..self
        }
    }

    /// Writes a boot information table into the image.
    #[must_use]
    pub fn with_boot_info(self, info: BootInfo) -> Self {
        Self { info, ..self }
    }

    /// The tree path of the image, unless it is an appended partition.
    pub fn image(&self) -> Option<&str> {
        match &self.image {
            BootImage::Path(path) => Some(path),
            BootImage::Appended(_) => None,
        }
    }

    /// The number of the appended partition the entry boots, if it boots
    /// one.
    pub fn appended(&self) -> Option<usize> {
        match self.image {
            BootImage::Appended(index) => Some(index),
            BootImage::Path(_) => None,
        }
    }

    /// The platform.
    pub fn platform(&self) -> Platform {
        self.platform
    }

    /// The emulation.
    pub fn emulation(&self) -> Emulation {
        self.emulation
    }

    /// The load size, when set.
    pub fn load_size(&self) -> Option<u16> {
        self.load_size
    }

    /// The load segment.
    pub fn load_segment(&self) -> u16 {
        self.load_segment
    }

    /// The boot information table.
    pub fn boot_info(&self) -> BootInfo {
        self.info
    }
}

/// El Torito boot: a catalog of boot entries.
///
/// The first entry is the default entry and gives the validation entry its
/// platform; each further entry gets a section of its own. A catalog
/// without entries, or with an entry whose image is empty, fails the plan
/// with [`Detail::BootImage`](crate::Detail::BootImage). More than 1024
/// entries, the most the reader accepts, fail with
/// [`ErrorKind::LimitExceeded`](hadris_fs::ErrorKind::LimitExceeded) and
/// [`Detail::BootCatalog`](crate::Detail::BootCatalog).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct ElTorito {
    entries: Vec<BootEntry>,
    catalog: Option<String>,
}

impl ElTorito {
    /// An empty catalog.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds an entry: the first is the default entry, each further one
    /// gets a section of its own.
    #[must_use]
    pub fn with_entry(mut self, entry: BootEntry) -> Self {
        self.entries.push(entry);
        self
    }

    /// Makes the catalog visible as a file at tree path `path`, whose
    /// parent directory must exist. Without it the catalog is written after
    /// the other data and no directory lists it.
    #[must_use]
    pub fn with_catalog_path(self, path: &str) -> Self {
        Self {
            catalog: Some(String::from(path)),
            ..self
        }
    }

    /// The entries, default first.
    pub fn entries(&self) -> &[BootEntry] {
        &self.entries
    }

    /// The tree path of the visible catalog.
    pub fn catalog_path(&self) -> Option<&str> {
        self.catalog.as_deref()
    }
}

/// The partition table of a hybrid image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum PartitionScheme {
    Mbr,
    Gpt,
    GptHybridMbr,
}

/// A partition stored after the files of the image, inside the ISO 9660
/// volume but in no directory, and listed in the partition table.
#[derive(Debug, Clone)]
pub struct AppendedPartition {
    content: Content,
}

impl AppendedPartition {
    /// An EFI system partition holding `content`, usually a FAT image. The
    /// first one is the EFI system partition of a GPT, and
    /// [`BootEntry::uefi_appended`] boots it from optical media.
    pub fn esp(content: Content) -> Self {
        Self { content }
    }

    /// The partition's bytes.
    pub fn content(&self) -> &Content {
        &self.content
    }
}

/// A partition table in the system area, so the image also boots from a
/// USB stick or disk.
///
/// MBR partition entries count 512-byte sectors in 32 bits, so `mbr` and
/// `gpt_hybrid_mbr` images are limited to 2 TiB. GPT images get a backup
/// GPT after the ISO data, counted in the volume space size.
///
/// A GPT gets an EFI system partition over the first appended partition,
/// or else over the image of the only UEFI boot entry after the default
/// entry. With several such entries and no appended partition it gets
/// none, and the report warns.
#[derive(Debug, Clone)]
pub struct Hybrid {
    scheme: PartitionScheme,
    bootstrap: Option<Bootstrap>,
    bootable: bool,
    appended: Vec<AppendedPartition>,
}

#[derive(Debug, Clone)]
enum Bootstrap {
    Isohybrid(Vec<u8>),
    Grub2(Vec<u8>),
}

impl Hybrid {
    fn with_scheme(scheme: PartitionScheme, bootable: bool) -> Self {
        Self {
            scheme,
            bootstrap: None,
            bootable,
            appended: Vec::new(),
        }
    }

    /// An MBR with one partition over the image, marked bootable, for BIOS
    /// USB boot.
    pub fn mbr() -> Self {
        Self::with_scheme(PartitionScheme::Mbr, true)
    }

    /// A GPT with a protective MBR, for UEFI boot.
    pub fn gpt() -> Self {
        Self::with_scheme(PartitionScheme::Gpt, false)
    }

    /// A GPT whose MBR mirrors the ISO partition, marked bootable, and the
    /// EFI system partition, for BIOS and UEFI boot.
    pub fn gpt_hybrid_mbr() -> Self {
        Self::with_scheme(PartitionScheme::GptHybridMbr, true)
    }

    /// Sets the boot code in the MBR, at most 446 bytes. Longer code fails
    /// the plan with [`ErrorKind::LimitExceeded`](hadris_fs::ErrorKind::LimitExceeded)
    /// and [`Detail::HybridBoot`](crate::Detail::HybridBoot). A plain GPT
    /// has no boot code: setting it there fails the plan with
    /// [`ErrorKind::InvalidInput`](hadris_fs::ErrorKind::InvalidInput) and
    /// [`Detail::HybridBoot`](crate::Detail::HybridBoot).
    ///
    /// When the default El Torito entry boots a BIOS image, bytes 432 to 439
    /// of the MBR get that image's block address in 512-byte sectors, as
    /// isohybrid boot code such as syslinux `isohdpfx.bin` reads it and as
    /// `xorriso -isohybrid-mbr` writes it.
    #[must_use]
    pub fn with_bootstrap(self, code: &[u8]) -> Self {
        Self {
            bootstrap: Some(Bootstrap::Isohybrid(code.to_vec())),
            ..self
        }
    }

    /// Sets the MBR boot code and patches it for GRUB2.
    ///
    /// The first El Torito entry must be a BIOS boot image. Bytes 432 to
    /// 439 receive its address in 512-byte sectors plus four. This patch
    /// can be selected independently of [`BootInfo::Grub2`].
    /// The MBR code and partition scheme have the same limits as
    /// [`with_bootstrap`](Self::with_bootstrap).
    #[must_use]
    pub fn with_grub2_bootstrap(self, code: &[u8]) -> Self {
        Self {
            bootstrap: Some(Bootstrap::Grub2(code.to_vec())),
            ..self
        }
    }

    /// Marks the ISO partition bootable (active) in the MBR, as `mbr` and
    /// `gpt_hybrid_mbr` do. A plain GPT has no such entry and ignores it.
    #[must_use]
    pub fn with_bootable(self) -> Self {
        Self {
            bootable: true,
            ..self
        }
    }

    /// Leaves the ISO partition inactive in the MBR.
    #[must_use]
    pub fn without_bootable(self) -> Self {
        Self {
            bootable: false,
            ..self
        }
    }

    /// Adds a partition after the files. Only a GPT lists it; an `mbr`
    /// table fails the plan with
    /// [`Detail::HybridBoot`](crate::Detail::HybridBoot).
    #[must_use]
    pub fn with_appended(mut self, partition: AppendedPartition) -> Self {
        self.appended.push(partition);
        self
    }

    pub(crate) fn scheme(&self) -> PartitionScheme {
        self.scheme
    }

    /// The MBR boot code.
    pub fn bootstrap(&self) -> Option<&[u8]> {
        match &self.bootstrap {
            Some(Bootstrap::Isohybrid(code) | Bootstrap::Grub2(code)) => Some(code),
            None => None,
        }
    }

    pub(crate) fn grub2_bootstrap(&self) -> bool {
        matches!(self.bootstrap, Some(Bootstrap::Grub2(_)))
    }

    /// Whether the ISO partition is marked bootable in the MBR.
    pub fn is_bootable(&self) -> bool {
        self.bootable
    }

    /// The appended partitions, in order.
    pub fn appended(&self) -> &[AppendedPartition] {
        &self.appended
    }
}

/// Options for `write`, `plan` and `Session::write`.
///
/// The default is a Level 1 image named `CDROM` with no extensions, dated
/// 1980-01-01 ([`NoClock::TIME`]), so the same tree always gives the same
/// bytes.
///
/// ```rust
/// use hadris_iso::{IsoId, IsoLevel, IsoOptions};
///
/// let options = IsoOptions::new()
///     .with_id(IsoId::Volume, "INSTALL")
///     .with_level(IsoLevel::L3)
///     .with_joliet()
///     .with_rock_ridge();
/// assert!(options.rock_ridge());
/// assert_eq!(options.id(IsoId::Volume), Some("INSTALL"));
/// ```
#[derive(Debug, Clone)]
pub struct IsoOptions {
    ids: [Option<String>; 9],
    dates: [Option<DateTime>; 4],
    level: IsoLevel,
    name_case: NameCase,
    joliet: bool,
    rock_ridge: bool,
    relocation: Relocation,
    preserve: Preserve,
    iso1999: bool,
    el_torito: Option<ElTorito>,
    hybrid: Option<Hybrid>,
    first_data_block: u64,
    min_image_blocks: u64,
    time: DateTime,
    seed: Option<u64>,
}

impl Default for IsoOptions {
    fn default() -> Self {
        let mut ids = [const { None }; 9];
        ids[IsoId::Volume.index()] = Some(String::from("CDROM"));
        ids[IsoId::Application.index()] = Some(String::from("HADRIS-ISO"));
        Self {
            ids,
            dates: [None; 4],
            level: IsoLevel::default(),
            name_case: NameCase::default(),
            joliet: false,
            rock_ridge: false,
            relocation: Relocation::default(),
            preserve: Preserve::all(),
            iso1999: false,
            el_torito: None,
            hybrid: None,
            first_data_block: 0,
            min_image_blocks: 0,
            time: NoClock::TIME,
            seed: None,
        }
    }
}

impl IsoOptions {
    /// The defaults.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets a descriptor identifier. It is stored as given, as xorriso and
    /// genisoimage do, in UCS-2 for Joliet; one longer than its field fails
    /// the plan with [`Detail::Identifier`](crate::Detail::Identifier).
    /// An empty identifier leaves the field blank.
    #[must_use]
    pub fn with_id(mut self, id: IsoId, value: &str) -> Self {
        self.ids[id.index()] = Some(String::from(value));
        self
    }

    /// Sets a descriptor date.
    #[must_use]
    pub fn with_date(mut self, date: IsoDate, time: DateTime) -> Self {
        self.dates[date.index()] = Some(time);
        self
    }

    /// Sets the interchange level of the primary tree.
    #[must_use]
    pub fn with_level(self, level: IsoLevel) -> Self {
        Self { level, ..self }
    }

    /// Sets how primary names treat lowercase.
    #[must_use]
    pub fn with_name_case(self, name_case: NameCase) -> Self {
        Self { name_case, ..self }
    }

    /// Adds a Joliet tree with UCS-2 names of up to 64 characters.
    #[must_use]
    pub fn with_joliet(self) -> Self {
        Self {
            joliet: true,
            ..self
        }
    }

    /// Adds Rock Ridge to the primary tree. Without it, symlinks and device
    /// nodes are left out and reported, and deep trees fail.
    #[must_use]
    pub fn with_rock_ridge(self) -> Self {
        Self {
            rock_ridge: true,
            ..self
        }
    }

    /// Sets where Rock Ridge puts deep directories; `rr_moved` by default.
    #[must_use]
    pub fn with_relocation(self, relocation: Relocation) -> Self {
        Self { relocation, ..self }
    }

    /// Sets which metadata Rock Ridge copies from the tree; all of it by
    /// default.
    #[must_use]
    pub fn with_preserve(self, preserve: Preserve) -> Self {
        Self { preserve, ..self }
    }

    /// Adds an ISO 9660:1999 tree with names of up to 207 bytes that keep
    /// their case.
    #[must_use]
    pub fn with_iso1999(self) -> Self {
        Self {
            iso1999: true,
            ..self
        }
    }

    /// Makes the image bootable from optical media.
    #[must_use]
    pub fn with_el_torito(self, el_torito: ElTorito) -> Self {
        Self {
            el_torito: Some(el_torito),
            ..self
        }
    }

    /// Adds a partition table, so the image boots from disks too.
    #[must_use]
    pub fn with_hybrid(self, hybrid: Hybrid) -> Self {
        Self {
            hybrid: Some(hybrid),
            ..self
        }
    }

    /// Places directories and files at or after logical block `blocks`,
    /// leaving room for another format's structures after the descriptors,
    /// as the ISO 9660 and UDF bridge writer does.
    #[must_use]
    pub fn with_first_data_block(self, blocks: u64) -> Self {
        Self {
            first_data_block: blocks,
            ..self
        }
    }

    /// Pads the image to at least `blocks` logical blocks, as the ISO 9660
    /// and UDF bridge writer does to cover its UDF structures after the
    /// ISO 9660 data. The volume space size and the hybrid partitions cover
    /// the padding, and a backup GPT stays in the last blocks.
    #[must_use]
    pub fn with_min_image_blocks(self, blocks: u64) -> Self {
        Self {
            min_image_blocks: blocks,
            ..self
        }
    }

    /// Sets the time that dates the volume and the entries without times,
    /// such as `SOURCE_DATE_EPOCH`. The writer reads no clock.
    #[must_use]
    pub fn with_time(self, time: DateTime) -> Self {
        Self { time, ..self }
    }

    /// Sets the seed the GPT disk and partition GUIDs derive from, with the
    /// tree's paths, sizes and times. Without one they derive from the time
    /// and the tree, so the same inputs give the same image and different
    /// trees different GUIDs.
    #[must_use]
    pub fn with_seed(self, seed: u64) -> Self {
        Self {
            seed: Some(seed),
            ..self
        }
    }

    /// A descriptor identifier, or `None` when it is blank.
    pub fn id(&self, id: IsoId) -> Option<&str> {
        self.ids[id.index()].as_deref().filter(|id| !id.is_empty())
    }

    /// A descriptor date, as written: the options' time for
    /// [`IsoDate::Created`] and [`IsoDate::Modified`] unless set, `None`
    /// for an unspecified date.
    pub fn date(&self, date: IsoDate) -> Option<DateTime> {
        match (self.dates[date.index()], date) {
            (Some(time), _) => Some(time),
            (None, IsoDate::Created | IsoDate::Modified) => Some(self.time),
            (None, _) => None,
        }
    }

    /// The interchange level.
    pub fn level(&self) -> IsoLevel {
        self.level
    }

    /// How primary names treat lowercase.
    pub fn name_case(&self) -> NameCase {
        self.name_case
    }

    /// Whether a Joliet tree is written.
    pub fn joliet(&self) -> bool {
        self.joliet
    }

    /// Whether Rock Ridge is written.
    pub fn rock_ridge(&self) -> bool {
        self.rock_ridge
    }

    /// Where Rock Ridge puts deep directories.
    pub fn relocation(&self) -> Relocation {
        self.relocation
    }

    /// The metadata Rock Ridge copies from the tree.
    pub fn preserve(&self) -> Preserve {
        self.preserve
    }

    /// Whether an ISO 9660:1999 tree is written.
    pub fn iso1999(&self) -> bool {
        self.iso1999
    }

    /// The El Torito options.
    pub fn el_torito(&self) -> Option<&ElTorito> {
        self.el_torito.as_ref()
    }

    /// The hybrid boot options.
    pub fn hybrid(&self) -> Option<&Hybrid> {
        self.hybrid.as_ref()
    }

    /// The first logical block available to directories and files.
    pub fn first_data_block(&self) -> u64 {
        self.first_data_block
    }

    /// The fewest logical blocks the image takes.
    pub fn min_image_blocks(&self) -> u64 {
        self.min_image_blocks
    }

    /// The time that dates the volume and the entries without times.
    pub fn time(&self) -> DateTime {
        self.time
    }

    /// The seed of the GUIDs, if set.
    pub fn seed(&self) -> Option<u64> {
        self.seed
    }
}

/// How `Session::write` puts a changed tree back on the image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SessionMode {
    /// A new session after the last one: its own descriptor set, directory
    /// tree and new file data, reusing the extents of unchanged files. The
    /// descriptors at logical sector 16 are replaced by a copy of the new
    /// set, so readers without a table of contents see the new session; the
    /// system area and its partition tables are left as they are, even
    /// when the options have hybrid boot. The session starts after the old
    /// volume and after every partition and backup GPT of the image.
    Append,
    /// The same image updated in place, for rewritable media and image
    /// files: new directories, path tables and file data after the old
    /// volume and every partition, and the descriptors at sector 16
    /// replaced. Hybrid boot data is kept, and GPT and MBR partitions that
    /// ended with the old volume are extended unless that would overlap
    /// another partition, with the backup GPT moved to the new end.
    Rewrite,
}
