//! The reader on structures the writer does not make: every allocation
//! descriptor form, continuation extents, embedded data, extended file
//! entries, identifiers that cross extents, prevailing descriptors, and
//! reads that resume their walk of the allocation descriptors.

mod common;

use common::Paths;
use common::{image, open, pattern, reseal};
use hadris_fs::{Content, Node, Tree};
use hadris_udf::UdfOptions;
use hadris_udf_raw::{ExtendedFileEntry, FileEntry, Tag, Timestamp, U16Le, U32Le, U64Le, tag};

const PARTITION: u64 = 290;

/// A volume with `f.bin` and free blocks after the allocated ones.
fn volume() -> (Vec<u8>, u64, u64, u64) {
    let mut tree = Tree::new();
    tree.insert("f.bin", Node::file(Content::bytes(pattern(5000, 7))))
        .unwrap();
    for i in 0..80 {
        tree.insert(
            format!("many/file-{i:03}.txt"),
            Node::file(Content::bytes(format!("file {i}"))),
        )
        .unwrap();
    }
    let options = UdfOptions::default().with_min_blocks(1000);
    let report = hadris_udf::plan(&tree, &options).unwrap();
    let bytes = image(&tree, &options);
    let mut udf = open(bytes.clone());
    let f = udf.resolve_path("/f.bin").unwrap();
    let icb = PARTITION + f.get() - 1;
    let data = report.extents("f.bin").map(|e| e[0]).unwrap().offset() / 2048;
    let allocated_end = report
        .files()
        .flat_map(|(_, extents)| extents)
        .map(|extent| extent.end().div_ceil(2048))
        .max()
        .unwrap();
    (bytes, icb, data, allocated_end + 8)
}

fn sector(bytes: &mut [u8], sector: u64) -> &mut [u8] {
    &mut bytes[sector as usize * 2048..(sector as usize + 1) * 2048]
}

/// Rewrites the file entry at `icb` with allocation type `kind`, size
/// `size` and allocation descriptors `ads`.
fn set_ads(bytes: &mut [u8], icb: u64, kind: u16, size: u64, ads: &[u8]) {
    let fe = sector(bytes, icb);
    let flags = u16::from_le_bytes([fe[34], fe[35]]) & !7 | kind;
    fe[34..36].copy_from_slice(&flags.to_le_bytes());
    fe[56..64].copy_from_slice(&size.to_le_bytes());
    fe[172..176].copy_from_slice(&(ads.len() as u32).to_le_bytes());
    fe[176..].fill(0);
    fe[176..176 + ads.len()].copy_from_slice(ads);
    reseal(bytes, icb, 160 + ads.len());
}

fn ad(len: u32, kind: u32, block: u64) -> [u8; 8] {
    let mut out = [0u8; 8];
    out[..4].copy_from_slice(&(len | kind << 30).to_le_bytes());
    out[4..].copy_from_slice(&((block - PARTITION) as u32).to_le_bytes());
    out
}

fn type2_map(name: &[u8], revision: u16) -> [u8; 64] {
    let mut map = [0; 64];
    map[..2].copy_from_slice(&[2, 64]);
    let mut id = hadris_udf_raw::EntityId::new(name);
    id.suffix[..2].copy_from_slice(&revision.to_le_bytes());
    map[4..36].copy_from_slice(bytemuck::bytes_of(&id));
    map[36..38].copy_from_slice(&1u16.to_le_bytes());
    map
}

fn set_partition_map(bytes: &mut [u8], map: &[u8; 64], alongside_physical: bool) {
    let start = if alongside_physical { 446 } else { 440 };
    for block in [260, 276] {
        let lvd = sector(bytes, block);
        lvd[264..268].copy_from_slice(&((start + 64 - 440) as u32).to_le_bytes());
        lvd[268..272].copy_from_slice(&(1 + u32::from(alongside_physical)).to_le_bytes());
        lvd[start..start + 64].copy_from_slice(map);
        if alongside_physical {
            lvd[256..258].copy_from_slice(&1u16.to_le_bytes());
        }
        reseal(bytes, block, start + 64 - 16);
    }
}

fn set_partition_end(bytes: &mut [u8], end: u64) {
    for block in [259, 275] {
        let pd = sector(bytes, block);
        pd[192..196].copy_from_slice(&((end - PARTITION) as u32).to_le_bytes());
        reseal(bytes, block, 496);
    }
}

fn remap_root(bytes: &mut [u8]) -> (u64, u64, usize) {
    let mut fsd: hadris_udf_raw::FileSetDescriptor =
        bytemuck::pod_read_unaligned(&sector(bytes, PARTITION)[..512]);
    let root = PARTITION + u64::from(fsd.root.location.block.get());
    fsd.root.location.partition = U16Le::new(1);
    sector(bytes, PARTITION)[..512].copy_from_slice(bytemuck::bytes_of(&fsd));
    reseal(bytes, PARTITION, 496);
    let entry: FileEntry = bytemuck::pod_read_unaligned(&sector(bytes, root)[..176]);
    let at = PARTITION
        + u64::from(u32::from_le_bytes(
            sector(bytes, root)[180..184].try_into().unwrap(),
        ));
    let dir = sector(bytes, at);
    let mut pos = 0;
    while pos < entry.information_length.get() as usize {
        let fid: hadris_udf_raw::FileIdentifierDescriptor =
            bytemuck::pod_read_unaligned(&dir[pos..pos + 38]);
        let end = pos + fid.total_len();
        dir[pos + 28..pos + 30].copy_from_slice(&1u16.to_le_bytes());
        Tag::seal(
            &mut dir[pos..end],
            tag::FILE_IDENTIFIER,
            fid.tag.version.get(),
            fid.tag.location.get(),
            fid.tag.crc_length.get() as usize,
        );
        pos = end;
    }
    (root - PARTITION, at, pos)
}

fn write_special(
    bytes: &mut [u8],
    block: u64,
    file: u64,
    kind: u8,
    form: u16,
    size: u64,
    payload: &[u8],
) {
    let template = sector(bytes, file).to_vec();
    sector(bytes, block).copy_from_slice(&template);
    sector(bytes, block)[27] = kind;
    set_ads(bytes, block, form, size, payload);
    Tag::seal(
        sector(bytes, block),
        tag::FILE_ENTRY,
        2,
        (block - PARTITION) as u32,
        160 + payload.len(),
    );
}

#[test]
fn metadata_partitions_read_the_mirror_when_descriptors_are_damaged() {
    let (mut bytes, file, _, free) = volume();
    let blocks = free - PARTITION;
    let primary = free + 2;
    let mirror = primary + blocks;
    let end = mirror + blocks;
    bytes.resize(bytes.len().max(end as usize * 2048), 0);
    let (root, dir, dir_len) = remap_root(&mut bytes);
    let original = bytes[PARTITION as usize * 2048..free as usize * 2048].to_vec();
    for start in [primary, mirror] {
        let offset = start as usize * 2048;
        bytes[offset..offset + original.len()].copy_from_slice(&original);
    }
    let mut map = type2_map(b"*UDF Metadata Partition", 0x0250);
    map[40..44].copy_from_slice(&((free - PARTITION) as u32).to_le_bytes());
    map[44..48].copy_from_slice(&((free + 1 - PARTITION) as u32).to_le_bytes());
    map[48..52].copy_from_slice(&u32::MAX.to_le_bytes());
    map[52..56].copy_from_slice(&1u32.to_le_bytes());
    map[56..58].copy_from_slice(&1u16.to_le_bytes());
    map[58] = 1;
    set_partition_map(&mut bytes, &map, true);
    set_partition_end(&mut bytes, end);
    let integrity = sector(&mut bytes, PARTITION - 1);
    integrity[72..76].copy_from_slice(&2u32.to_le_bytes());
    integrity[76..80].copy_from_slice(&0u32.to_le_bytes());
    integrity[80..84].copy_from_slice(&7u32.to_le_bytes());
    integrity[84..88].copy_from_slice(&u32::MAX.to_le_bytes());
    integrity[88..92].copy_from_slice(&((end - PARTITION) as u32).to_le_bytes());
    integrity[92..96].copy_from_slice(&(blocks as u32).to_le_bytes());
    reseal(&mut bytes, PARTITION - 1, 80);
    write_special(
        &mut bytes,
        free,
        file,
        0xFA,
        0,
        blocks * 2048,
        &ad((blocks * 2048) as u32, 0, primary),
    );
    write_special(
        &mut bytes,
        free + 1,
        file,
        0xFB,
        0,
        blocks * 2048,
        &ad((blocks * 2048) as u32, 0, mirror),
    );
    sector(&mut bytes, primary)[4] ^= 1;
    sector(&mut bytes, primary + root)[172..176].copy_from_slice(&2048u32.to_le_bytes());
    reseal(&mut bytes, primary + root, 168);
    sector(&mut bytes, primary + file - PARTITION)[4] ^= 1;
    let mut udf = open(bytes.clone());
    let kind = hadris_udf::PartitionKind::Metadata;
    assert_eq!(udf.info().partitions()[1].kind(), kind);
    let stats = hadris_fs::sync::FileSystem::statfs(&mut udf).unwrap();
    assert_eq!(stats.total_blocks(), end - PARTITION);
    assert_eq!(stats.free_blocks(), Some(7));
    assert_eq!(udf.read_to_vec("/f.bin").unwrap(), pattern(5000, 7));
    let node = udf.resolve_path("/f.bin").unwrap();
    let mut out = [hadris_fs::Extent::new(0, 0)];
    udf.records(node, &mut out).unwrap();
    assert_eq!(out[0].offset(), (mirror + file - PARTITION) * 2048);
    assert_eq!(
        udf.records(node, &mut []).unwrap_err().kind(),
        hadris_fs::ErrorKind::LimitExceeded
    );

    let mut identifiers = sector(&mut bytes, dir)[..dir_len].to_vec();
    let mut pos = 0;
    while pos < identifiers.len() {
        let fid: hadris_udf_raw::FileIdentifierDescriptor =
            bytemuck::pod_read_unaligned(&identifiers[pos..pos + 38]);
        let end = pos + fid.total_len();
        Tag::seal(
            &mut identifiers[pos..end],
            tag::FILE_IDENTIFIER,
            fid.tag.version.get(),
            root as u32,
            fid.tag.crc_length.get() as usize,
        );
        pos = end;
    }
    set_ads(&mut bytes, mirror + root, 3, dir_len as u64, &identifiers);
    identifiers[4] ^= 1;
    set_ads(&mut bytes, primary + root, 3, dir_len as u64, &identifiers);
    assert_eq!(
        open(bytes.clone()).read_to_vec("/f.bin").unwrap(),
        pattern(5000, 7)
    );

    sector(&mut bytes, free)[4] ^= 1;
    assert_eq!(open(bytes).read_to_vec("/f.bin").unwrap(), pattern(5000, 7));
}

#[test]
fn sparable_partitions_choose_the_latest_table_and_split_extents() {
    let (mut bytes, _, data, free) = volume();
    let mut map = type2_map(b"*UDF Sparable Partition", 0x0150);
    map[40..42].copy_from_slice(&1u16.to_le_bytes());
    map[42] = 2;
    map[44..48].copy_from_slice(&2048u32.to_le_bytes());
    for (i, block) in [free, free + 1].into_iter().enumerate() {
        map[48 + i * 4..52 + i * 4].copy_from_slice(&(block as u32).to_le_bytes());
        let table = sector(&mut bytes, block);
        let id = hadris_udf_raw::EntityId::new(b"*UDF Sparing Table");
        table[16..48].copy_from_slice(bytemuck::bytes_of(&id));
        table[48..50].copy_from_slice(&1u16.to_le_bytes());
        table[52..56].copy_from_slice(&(i as u32).to_le_bytes());
        table[56..60].copy_from_slice(&((data + 1 - PARTITION) as u32).to_le_bytes());
        table[60..64].copy_from_slice(&((free + 2 + i as u64) as u32).to_le_bytes());
        Tag::seal(table, 0, 2, block as u32, 48);
    }
    let original = sector(&mut bytes, data + 1).to_vec();
    sector(&mut bytes, free + 3).copy_from_slice(&original);
    sector(&mut bytes, data + 1).fill(0);
    set_partition_map(&mut bytes, &map, false);
    let mut udf = open(bytes);
    assert_eq!(
        udf.info().partitions()[0].kind(),
        hadris_udf::PartitionKind::Sparable
    );
    assert_eq!(udf.read_to_vec("/f.bin").unwrap(), pattern(5000, 7));
    let node = udf.resolve_path("/f.bin").unwrap();
    let mut out = [hadris_fs::Extent::new(0, 0); 3];
    assert_eq!(udf.extents(node, 0, &mut out).unwrap(), 3);
    assert_eq!(out[1].offset(), (free + 3) * 2048);
}

#[test]
fn write_once_free_space_comes_from_recording_information() {
    use hadris_fs::sync::FileSystem;

    let (mut bytes, _, _, _) = volume();
    let mut ordinary = open(bytes.clone()).with_recording_free_blocks(Some(17));
    assert_eq!(ordinary.statfs().unwrap().free_blocks(), Some(0));

    for pd in [259, 275] {
        sector(&mut bytes, pd)[184..188].copy_from_slice(&2u32.to_le_bytes());
        reseal(&mut bytes, pd, 496);
    }
    let integrity = sector(&mut bytes, PARTITION - 1);
    integrity[80..84].copy_from_slice(&99u32.to_le_bytes());
    let crc_len = u16::from_le_bytes(integrity[10..12].try_into().unwrap());
    reseal(&mut bytes, PARTITION - 1, usize::from(crc_len));

    let mut udf = open(bytes);
    assert_eq!(udf.statfs().unwrap().free_blocks(), None);
    udf = udf.with_recording_free_blocks(Some(17));
    assert_eq!(udf.statfs().unwrap().free_blocks(), Some(17));
    udf = udf.with_recording_free_blocks(Some(0));
    assert_eq!(udf.statfs().unwrap().free_blocks(), Some(0));
}

#[test]
fn virtual_partition_maps_read_udf_15_and_20_vats() {
    let (base, file, data, free) = volume();
    for (revision, kind) in [(0x0150, 0), (0x0201, 0xF8)] {
        let mut bytes = base.clone();
        let map = type2_map(b"*UDF Virtual Partition", revision);
        set_partition_map(&mut bytes, &map, true);
        set_partition_end(&mut bytes, free + 3);
        remap_root(&mut bytes);
        let mut vat = if kind == 0 { Vec::new() } else { vec![0; 152] };
        if kind != 0 {
            vat[..2].copy_from_slice(&152u16.to_le_bytes());
        }
        let relocated = free + 1;
        let original = sector(&mut bytes, data + 1).to_vec();
        sector(&mut bytes, relocated).copy_from_slice(&original);
        sector(&mut bytes, data + 1).fill(0);
        for block in PARTITION..free {
            let mapped = if block == data + 1 { relocated } else { block };
            vat.extend_from_slice(&((mapped - PARTITION) as u32).to_le_bytes());
        }
        if kind == 0 {
            let id = hadris_udf_raw::EntityId::new(b"*UDF Virtual Alloc Tbl");
            vat.extend_from_slice(bytemuck::bytes_of(&id));
            vat.extend_from_slice(&u32::MAX.to_le_bytes());
        }
        write_special(&mut bytes, free + 2, file, kind, 3, vat.len() as u64, &vat);
        let integrity = sector(&mut bytes, PARTITION - 1);
        integrity[28..32].copy_from_slice(&0u32.to_le_bytes());
        let crc_len = u16::from_le_bytes(integrity[10..12].try_into().unwrap());
        reseal(&mut bytes, PARTITION - 1, usize::from(crc_len));
        for (extra_sectors, dirty) in [(0, Some(false)), (1, None)] {
            let end = (free + 3 + extra_sectors) as usize * 2048;
            let mut udf = open(bytes[..end].to_vec());
            assert_eq!(
                udf.info().partitions()[1].kind(),
                hadris_udf::PartitionKind::Virtual
            );
            assert_eq!(
                udf.was_dirty(),
                dirty,
                "UDF {revision:x} with {extra_sectors} extra sectors"
            );
            assert_eq!(udf.read_to_vec("/f.bin").unwrap(), pattern(5000, 7));
        }
    }
}

#[test]
fn allocation_descriptors_of_every_form_read_back() {
    let (base, icb, data, free) = volume();
    let expected = pattern(5000, 7);

    let mut bytes = base.clone();
    let mut long = [0u8; 16];
    long[..4].copy_from_slice(&5000u32.to_le_bytes());
    long[4..8].copy_from_slice(&((data - PARTITION) as u32).to_le_bytes());
    set_ads(&mut bytes, icb, 1, 5000, &long);
    assert_eq!(open(bytes).read_to_vec("/f.bin").unwrap(), expected);

    let mut bytes = base.clone();
    let mut ext = [0u8; 20];
    for at in [0, 4, 8] {
        ext[at..at + 4].copy_from_slice(&5000u32.to_le_bytes());
    }
    ext[12..16].copy_from_slice(&((data - PARTITION) as u32).to_le_bytes());
    set_ads(&mut bytes, icb, 2, 5000, &ext);
    assert_eq!(open(bytes).read_to_vec("/f.bin").unwrap(), expected);

    let mut bytes = base.clone();
    let (first, aed, rest) = (free, free + 1, free + 2);
    sector(&mut bytes, first).copy_from_slice(&expected[..2048]);
    let at = rest as usize * 2048;
    bytes[at..at + 2952].copy_from_slice(&expected[2048..]);
    let descriptors = [ad(2048, 1, PARTITION), ad(2952, 0, rest)].concat();
    let block = sector(&mut bytes, aed);
    block.fill(0);
    block[20..24].copy_from_slice(&(descriptors.len() as u32).to_le_bytes());
    block[24..24 + descriptors.len()].copy_from_slice(&descriptors);
    Tag::seal(
        block,
        tag::ALLOCATION_EXTENT,
        2,
        (aed - PARTITION) as u32,
        8 + descriptors.len(),
    );
    set_ads(
        &mut bytes,
        icb,
        0,
        7048,
        &[ad(2048, 0, first), ad(2048, 3, aed)].concat(),
    );
    let read = open(bytes).read_to_vec("/f.bin").unwrap();
    assert_eq!(&read[..2048], &expected[..2048]);
    assert!(read[2048..4096].iter().all(|&b| b == 0));
    assert_eq!(&read[4096..], &expected[2048..]);

    let mut bytes = base.clone();
    set_ads(&mut bytes, icb, 3, 100, &expected[..100]);
    let mut udf = open(bytes);
    assert_eq!(udf.read_to_vec("/f.bin").unwrap(), &expected[..100]);
    let f = udf.resolve_path("/f.bin").unwrap();
    let mut out = [hadris_fs::Extent::new(0, 0); 4];
    assert_eq!(udf.extents(f, 0, &mut out).unwrap(), 1);
    let mut embedded = [0u8; 100];
    udf.read_raw(out[0].offset(), &mut embedded).unwrap();
    assert_eq!(embedded, expected[..100]);

    let mut bytes = base;
    let looped = sector(&mut bytes, aed);
    looped.fill(0);
    let own = ad(2048, 3, aed);
    looped[20..24].copy_from_slice(&8u32.to_le_bytes());
    looped[24..32].copy_from_slice(&own);
    Tag::seal(
        looped,
        tag::ALLOCATION_EXTENT,
        2,
        (aed - PARTITION) as u32,
        16,
    );
    set_ads(&mut bytes, icb, 0, 7048, &ad(2048, 3, aed));
    let err = open(bytes).read_to_vec("/f.bin").unwrap_err();
    assert_eq!(err.kind(), hadris_fs::ErrorKind::Corrupt);
}

#[test]
fn extended_file_entries_read() {
    let (mut bytes, icb, _, _) = volume();
    let fe: FileEntry = bytemuck::pod_read_unaligned(&sector(&mut bytes, icb)[..176]);
    let ads = sector(&mut bytes, icb)[176..184].to_vec();
    let created = Timestamp {
        type_and_zone: U16Le::new(0x1000),
        year: U16Le::new(2001),
        month: 2,
        day: 3,
        hour: 4,
        minute: 5,
        second: 6,
        ..Default::default()
    };
    let efe = ExtendedFileEntry {
        tag: fe.tag,
        icb_tag: fe.icb_tag,
        uid: fe.uid,
        gid: fe.gid,
        permissions: fe.permissions,
        link_count: fe.link_count,
        record_format: 0,
        record_display_attributes: 0,
        record_length: U32Le::new(0),
        information_length: fe.information_length,
        object_size: fe.information_length,
        blocks_recorded: U64Le::new(3),
        accessed: fe.accessed,
        modified: fe.modified,
        created,
        attributes_changed: fe.attributes_changed,
        checkpoint: fe.checkpoint,
        reserved: U32Le::new(0),
        extended_attribute_icb: fe.extended_attribute_icb,
        stream_directory_icb: Default::default(),
        implementation: fe.implementation,
        unique_id: fe.unique_id,
        extended_attributes_length: U32Le::new(0),
        allocation_descriptors_length: U32Le::new(8),
    };
    let block = sector(&mut bytes, icb);
    block.fill(0);
    block[..216].copy_from_slice(bytemuck::bytes_of(&efe));
    block[216..224].copy_from_slice(&ads);
    Tag::seal(
        block,
        tag::EXTENDED_FILE_ENTRY,
        2,
        efe.tag.location.get(),
        208,
    );
    let mut udf = open(bytes);
    assert_eq!(udf.read_to_vec("/f.bin").unwrap(), pattern(5000, 7));
    let created = udf.metadata("/f.bin").unwrap().created().unwrap();
    assert_eq!(created.unix_seconds(), 981_173_106);
}

#[test]
fn identifiers_cross_extent_boundaries() {
    let (mut bytes, _, _, free) = volume();
    let mut udf = open(bytes.clone());
    let many = udf.resolve_path("/many").unwrap();
    let icb = PARTITION + many.get() - 1;
    let fe = sector(&mut bytes, icb).to_vec();
    let len = u32::from_le_bytes(fe[176..180].try_into().unwrap());
    let start = PARTITION + u64::from(u32::from_le_bytes(fe[180..184].try_into().unwrap()));
    assert!(len > 4096);
    let mut identifiers =
        bytes[start as usize * 2048..start as usize * 2048 + len as usize].to_vec();
    let mut pos = 0;
    while pos < identifiers.len() {
        let fid: hadris_udf_raw::FileIdentifierDescriptor =
            bytemuck::pod_read_unaligned(&identifiers[pos..pos + 38]);
        let block = pos / 2048;
        let location = if block == 0 {
            start
        } else {
            free + block as u64 - 1
        };
        Tag::seal(
            &mut identifiers[pos..pos + fid.total_len()],
            tag::FILE_IDENTIFIER,
            fid.tag.version.get(),
            (location - PARTITION) as u32,
            usize::from(fid.tag.crc_length.get()),
        );
        pos += fid.total_len();
    }
    bytes[start as usize * 2048..start as usize * 2048 + len as usize]
        .copy_from_slice(&identifiers);
    for i in 1..3 {
        let moved = sector(&mut bytes, start + i).to_vec();
        sector(&mut bytes, free + i - 1).copy_from_slice(&moved);
        sector(&mut bytes, start + i).fill(0xEE);
    }
    set_ads(
        &mut bytes,
        icb,
        0,
        u64::from(len),
        &[ad(2048, 0, start), ad(len - 2048, 0, free)].concat(),
    );
    let mut udf = open(bytes);
    let names = udf.names("/many").unwrap();
    assert_eq!(names.len(), 80);
    assert_eq!(names[79], "file-079.txt");
    assert_eq!(udf.read_to_vec("/many/file-050.txt").unwrap(), b"file 50");
}

#[test]
fn prevailing_descriptors_win() {
    let (mut bytes, ..) = volume();
    let pvd = sector(&mut bytes, 257).to_vec();
    let newer = sector(&mut bytes, 262);
    newer.copy_from_slice(&pvd);
    newer[16..20].copy_from_slice(&7u32.to_le_bytes());
    newer[24..56].fill(0);
    newer[24] = 8;
    newer[25..30].copy_from_slice(b"NEWER");
    newer[55] = 6;
    Tag::seal(newer, tag::PRIMARY_VOLUME, 2, 262, 496);
    let terminator = sector(&mut bytes, 263);
    terminator.fill(0);
    Tag::seal(terminator, tag::TERMINATING, 2, 263, 0);
    let udf = open(bytes);
    assert_eq!(udf.info().id(hadris_udf::UdfId::Volume), "NEWER");
    assert_eq!(
        udf.info().id(hadris_udf::UdfId::LogicalVolume),
        "UDF_VOLUME"
    );
}

/// Counts the reads of a device.
struct Counting {
    inner: hadris_storage::MemDevice<Vec<u8>>,
    reads: usize,
}

impl hadris_io::ErrorType for Counting {
    type Error = core::convert::Infallible;
}

impl hadris_storage::sync::BlockDevice for Counting {
    fn block_size(&self) -> hadris_storage::BlockSize {
        self.inner.block_size()
    }

    fn block_count(&self) -> u64 {
        self.inner.block_count()
    }

    fn read_blocks(
        &mut self,
        first: hadris_storage::BlockIndex,
        buf: &mut [u8],
    ) -> Result<(), hadris_io::Error<Self::Error>> {
        self.reads += 1;
        self.inner.read_blocks(first, buf)
    }
}

#[test]
fn interleaved_file_reads_reuse_their_icbs_until_close() {
    use hadris_fs::sync::FileSystem;

    let (bytes, _, _, _) = volume();
    let dev = Counting {
        inner: hadris_storage::MemDevice::new(bytes, common::SECTOR),
        reads: 0,
    };
    let mut udf = hadris_udf::sync::UdfFs::mount(dev, hadris_fs::MountOptions::new()).unwrap();
    let node = udf.resolve_path("/f.bin").unwrap();
    let expected = pattern(5000, 7);
    let mut out = [0; 4];
    assert_eq!(udf.read(node, 0, &mut out).unwrap(), out.len());
    let other = udf.resolve_path("/many/file-000.txt").unwrap();
    assert_eq!(udf.read(other, 0, &mut out).unwrap(), out.len());
    let before = udf.device().reads;
    assert_eq!(udf.read(node, 2048, &mut out).unwrap(), out.len());
    assert_eq!(out, expected[2048..2052]);
    assert_eq!(udf.device().reads - before, 1);
    udf.close(node).unwrap();
    let before = udf.device().reads;
    assert_eq!(udf.read(node, 2048, &mut out).unwrap(), out.len());
    assert_eq!(out, expected[2048..2052]);
    assert_eq!(udf.device().reads - before, 2);
}

#[test]
fn directory_reads_resume_their_allocation_walk() {
    const ENTRIES: usize = 1000;
    let mut tree = Tree::new();
    for i in 0..ENTRIES {
        tree.insert(format!("big/entry-{i:04}"), Node::file(Content::empty()))
            .unwrap();
    }
    let mut bytes = image(&tree, &UdfOptions::default().with_min_blocks(3000));
    let mut udf = open(bytes.clone());
    let big = udf.resolve_path("/big").unwrap();
    let icb = PARTITION + big.get() - 1;
    let fe = sector(&mut bytes, icb).to_vec();
    let len = u32::from_le_bytes(fe[176..180].try_into().unwrap());
    let start = PARTITION + u64::from(u32::from_le_bytes(fe[180..184].try_into().unwrap()));
    let blocks = u64::from(len.div_ceil(2048));
    assert!(blocks > 20);
    let free = 2000;
    for i in 1..blocks {
        let aed = free + i - 1;
        let descriptors = match i + 1 < blocks {
            true => [ad(2048, 0, start + i), ad(2048, 3, aed + 1)].concat(),
            false => ad(len - (blocks as u32 - 1) * 2048, 0, start + i).to_vec(),
        };
        let block = sector(&mut bytes, aed);
        block.fill(0);
        block[20..24].copy_from_slice(&(descriptors.len() as u32).to_le_bytes());
        block[24..24 + descriptors.len()].copy_from_slice(&descriptors);
        Tag::seal(
            block,
            tag::ALLOCATION_EXTENT,
            2,
            (aed - PARTITION) as u32,
            8 + descriptors.len(),
        );
    }
    set_ads(
        &mut bytes,
        icb,
        0,
        u64::from(len),
        &[ad(2048, 0, start), ad(2048, 3, free)].concat(),
    );

    let dev = Counting {
        inner: hadris_storage::MemDevice::new(bytes, common::SECTOR),
        reads: 0,
    };
    let mut udf = hadris_udf::sync::UdfFs::mount(dev, hadris_fs::MountOptions::new()).unwrap();
    let before = udf.device().reads;
    let names = udf.names("/big").unwrap();
    assert_eq!(names.len(), ENTRIES);
    assert_eq!(names[ENTRIES - 1], "entry-0999");
    let listed = udf.device().reads - before;
    assert!(
        listed < 12 * ENTRIES,
        "{listed} reads to list {ENTRIES} entries"
    );

    let before = udf.device().reads;
    assert!(udf.exists("/big/entry-0999").unwrap());
    let looked_up = udf.device().reads - before;
    assert!(
        looked_up < 12 * ENTRIES,
        "{looked_up} reads to look up the last entry"
    );
}

fn ext_ad(length: u32, recorded: u32, information: u32, kind: u32, block: u64) -> [u8; 20] {
    let mut out = [0u8; 20];
    out[..4].copy_from_slice(&(length | kind << 30).to_le_bytes());
    out[4..8].copy_from_slice(&recorded.to_le_bytes());
    out[8..12].copy_from_slice(&information.to_le_bytes());
    out[12..16].copy_from_slice(&((block - PARTITION) as u32).to_le_bytes());
    out
}

#[test]
fn files_with_short_allocation_lists_report_corruption() {
    let (base, icb, data, _) = volume();
    let endings: [&[u8]; 2] = [&[], &[0; 8]];
    for last in endings {
        let mut bytes = base.clone();
        let mut ads = ad(2048, 0, data).to_vec();
        ads.extend_from_slice(last);
        set_ads(&mut bytes, icb, 0, 4096, &ads);
        let mut udf = open(bytes);
        let node = udf.resolve_path("/f.bin").unwrap();
        let mut extents = [hadris_fs::Extent::new(0, 0); 2];
        for failure in [
            udf.read_to_vec("/f.bin").unwrap_err(),
            udf.extents(node, 0, &mut extents).unwrap_err(),
        ] {
            assert_eq!(failure.kind(), hadris_fs::ErrorKind::Corrupt);
            assert_eq!(
                failure.detail().and_then(hadris_udf::Detail::from_code),
                Some(hadris_udf::Detail::AllocationDescriptor)
            );
        }
        assert_eq!(extents[0], hadris_fs::Extent::new(data * 2048, 2048));
    }
}

#[test]
fn extended_allocations_use_information_lengths() {
    let (base, icb, data, free) = volume();
    for kind in 0..=2 {
        let mut bytes = base.clone();
        sector(&mut bytes, data).fill(0x11);
        sector(&mut bytes, data + 1).fill(0x22);
        sector(&mut bytes, free).fill(0x33);
        let ads = [
            ext_ad(4096, if kind == 0 { 2048 } else { 0 }, 2048, kind, data),
            ext_ad(2048, 2048, 2048, 0, free),
        ]
        .concat();
        set_ads(&mut bytes, icb, 2, 4096, &ads);
        let expected = [
            vec![if kind == 0 { 0x11 } else { 0 }; 2048],
            vec![0x33; 2048],
        ]
        .concat();
        let mut udf = open(bytes.clone());
        assert_eq!(udf.read_to_vec("/f.bin").unwrap(), expected);
        let node = udf.resolve_path("/f.bin").unwrap();
        let mut extents = [hadris_fs::Extent::new(0, 0); 2];
        let count = udf.extents(node, 0, &mut extents).unwrap();
        assert_eq!(count, if kind == 2 { 1 } else { 2 });
        if kind != 2 {
            assert_eq!(extents[0].len(), 2048);
            assert_eq!(extents[0].is_unwritten(), kind == 1);
        }
        assert_eq!(
            extents[count - 1],
            hadris_fs::Extent::new(free * 2048, 2048).with_file_offset(2048)
        );
        #[cfg(feature = "async")]
        common::block_on(async {
            let mut udf = hadris_udf::async_::UdfFs::mount(
                hadris_storage::MemDevice::new(bytes, common::SECTOR),
                hadris_fs::MountOptions::new(),
            )
            .await
            .unwrap();
            let node = udf
                .resolve(b"/f.bin", hadris_fs::Resolve::Lexical)
                .await
                .unwrap();
            let mut out = vec![0; 4096];
            assert_eq!(udf.read(node, 0, &mut out).await.unwrap(), 4096);
            assert_eq!(out, expected);
            assert_eq!(udf.extents(node, 0, &mut extents).await.unwrap(), count);
            let mut tail = [0; 32];
            assert_eq!(udf.read(node, 2032, &mut tail).await.unwrap(), 32);
            assert_eq!(&tail, &expected[2032..2064]);
        });
    }
}

#[test]
fn extended_allocations_validate_recorded_lengths() {
    let (base, icb, data, _) = volume();
    for (recorded, information, kind, error) in [
        (4097, 2048, 0, hadris_fs::ErrorKind::Corrupt),
        (1 << 30, 2048, 0, hadris_fs::ErrorKind::Corrupt),
        (1024, 2048, 0, hadris_fs::ErrorKind::Unsupported),
        (2048, 1024, 0, hadris_fs::ErrorKind::Unsupported),
        (1, 2048, 1, hadris_fs::ErrorKind::Corrupt),
        (0, 4097, 2, hadris_fs::ErrorKind::Corrupt),
    ] {
        let mut bytes = base.clone();
        set_ads(
            &mut bytes,
            icb,
            2,
            2048,
            &ext_ad(4096, recorded, information, kind, data),
        );
        let mut udf = open(bytes.clone());
        assert_eq!(udf.read_to_vec("/f.bin").unwrap_err().kind(), error);
        let node = udf.resolve_path("/f.bin").unwrap();
        let mut extents = [hadris_fs::Extent::new(0, 0); 2];
        assert_eq!(
            udf.extents(node, 0, &mut extents).unwrap_err().kind(),
            error
        );
        #[cfg(feature = "async")]
        common::block_on(async {
            let mut udf = hadris_udf::async_::UdfFs::mount(
                hadris_storage::MemDevice::new(bytes, common::SECTOR),
                hadris_fs::MountOptions::new(),
            )
            .await
            .unwrap();
            let node = udf
                .resolve(b"/f.bin", hadris_fs::Resolve::Lexical)
                .await
                .unwrap();
            assert_eq!(
                udf.read(node, 0, &mut [0; 2048]).await.unwrap_err().kind(),
                error
            );
            assert_eq!(
                udf.extents(node, 0, &mut extents).await.unwrap_err().kind(),
                error
            );
        });
    }
}

#[test]
fn extended_allocations_follow_continuations_and_skip_empty_information() {
    let (mut bytes, icb, data, free) = volume();
    let descriptors = [
        ext_ad(2048, 0, 0, 0, free + 1),
        ext_ad(2048, 2048, 2048, 0, data),
    ]
    .concat();
    let block = sector(&mut bytes, free);
    block.fill(0);
    block[20..24].copy_from_slice(&(descriptors.len() as u32).to_le_bytes());
    block[24..24 + descriptors.len()].copy_from_slice(&descriptors);
    Tag::seal(
        block,
        tag::ALLOCATION_EXTENT,
        2,
        (free - PARTITION) as u32,
        8 + descriptors.len(),
    );
    set_ads(&mut bytes, icb, 2, 2048, &ext_ad(2048, 0, 0, 3, free));
    let expected = pattern(5000, 7);
    assert_eq!(
        open(bytes.clone()).read_to_vec("/f.bin").unwrap(),
        &expected[..2048]
    );
    #[cfg(feature = "async")]
    common::block_on(async {
        let mut udf = hadris_udf::async_::UdfFs::mount(
            hadris_storage::MemDevice::new(bytes, common::SECTOR),
            hadris_fs::MountOptions::new(),
        )
        .await
        .unwrap();
        let node = udf
            .resolve(b"/f.bin", hadris_fs::Resolve::Lexical)
            .await
            .unwrap();
        let mut out = vec![0; 2048];
        assert_eq!(udf.read(node, 0, &mut out).await.unwrap(), 2048);
        assert_eq!(out, &expected[..2048]);
    });
}

#[test]
fn transformed_icbs_reject_reads_and_extents() {
    use hadris_fs::sync::FileSystem;
    use hadris_fs::{ErrorKind, Extent};
    use hadris_udf_raw::IcbFlags;

    let (base, icb, data, _) = volume();
    let mut long = [0u8; 16];
    long[..8].copy_from_slice(&ad(2048, 0, data));
    for (kind, ads) in [
        (0, ad(2048, 0, data).to_vec()),
        (1, long.to_vec()),
        (2, ext_ad(2048, 2048, 2048, 0, data).to_vec()),
        (3, vec![0x77; 32]),
    ] {
        let mut bytes = base.clone();
        set_ads(
            &mut bytes,
            icb,
            kind,
            if kind == 3 { 32 } else { 2048 },
            &ads,
        );
        let fe = sector(&mut bytes, icb);
        let flags = u16::from_le_bytes([fe[34], fe[35]]) | IcbFlags::TRANSFORMED.bits();
        fe[34..36].copy_from_slice(&flags.to_le_bytes());
        reseal(&mut bytes, icb, 160 + ads.len());
        let mut udf = open(bytes.clone());
        let node = udf.resolve_path("/f.bin").unwrap();
        let mut out = [0xa5; 32];
        let sentinel = Extent::new(123, 456);
        let mut extents = [sentinel; 2];
        assert_eq!(
            udf.read(node, 0, &mut out).unwrap_err().kind(),
            ErrorKind::Unsupported
        );
        assert_eq!(out, [0xa5; 32]);
        assert_eq!(
            udf.extents(node, 0, &mut extents).unwrap_err().kind(),
            ErrorKind::Unsupported
        );
        assert_eq!(extents, [sentinel; 2]);
        #[cfg(feature = "async")]
        common::block_on(async {
            let mut udf = hadris_udf::async_::UdfFs::mount(
                hadris_storage::MemDevice::new(bytes, common::SECTOR),
                hadris_fs::MountOptions::new(),
            )
            .await
            .unwrap();
            let node = udf
                .resolve(b"/f.bin", hadris_fs::Resolve::Lexical)
                .await
                .unwrap();
            assert_eq!(
                udf.read(node, 0, &mut out).await.unwrap_err().kind(),
                ErrorKind::Unsupported
            );
            assert_eq!(out, [0xa5; 32]);
            assert_eq!(
                udf.extents(node, 0, &mut extents).await.unwrap_err().kind(),
                ErrorKind::Unsupported
            );
            assert_eq!(extents, [sentinel; 2]);
        });
    }
}

#[test]
fn identifier_names_reuse_crc_bytes_across_chunks() {
    use hadris_fs::sync::FileSystem;
    use hadris_udf_raw::FileIdentifierDescriptor;

    let name = "λ".repeat(120);
    let mut tree = Tree::new();
    tree.insert(&name, Node::file(Content::bytes("contents")))
        .unwrap();
    let base = image(&tree, &UdfOptions::default());
    let udf = open(base.clone());
    let icb = PARTITION + udf.root().get() - 1;
    let mut bytes = base.clone();
    let fe = sector(&mut bytes, icb);
    let data = PARTITION + u64::from(u32::from_le_bytes(fe[180..184].try_into().unwrap()));
    let parent: FileIdentifierDescriptor =
        bytemuck::pod_read_unaligned(&sector(&mut bytes, data)[..38]);
    let at = parent.total_len();
    let original = sector(&mut bytes, data)[at..].to_vec();
    let fid: FileIdentifierDescriptor = bytemuck::pod_read_unaligned(&original[..38]);
    let original_name = 38 + usize::from(fid.implementation_use_length.get());
    let raw_name = &original[original_name..original_name + usize::from(fid.identifier_length)];
    for implementation in [0, 480, 1000] {
        for covered in [0, 1, 22, 23, 38 + implementation + raw_name.len() - 16] {
            let mut bytes = base.clone();
            let len = (38 + implementation + raw_name.len() + 3) & !3;
            let block = sector(&mut bytes, data);
            let record = &mut block[at..at + len];
            record.fill(0);
            record[..38].copy_from_slice(&original[..38]);
            record[36..38].copy_from_slice(&(implementation as u16).to_le_bytes());
            record[38..38 + implementation].fill(0x55);
            record[38 + implementation..38 + implementation + raw_name.len()]
                .copy_from_slice(raw_name);
            Tag::seal(
                record,
                tag::FILE_IDENTIFIER,
                fid.tag.version.get(),
                fid.tag.location.get(),
                covered,
            );
            set_ads(
                &mut bytes,
                icb,
                0,
                (at + len) as u64,
                &ad((at + len) as u32, 0, data),
            );
            if covered <= 22 {
                let dev = Counting {
                    inner: hadris_storage::MemDevice::new(bytes.clone(), common::SECTOR),
                    reads: 0,
                };
                let mut udf =
                    hadris_udf::sync::UdfFs::mount(dev, hadris_fs::MountOptions::new()).unwrap();
                let before = udf.device().reads;
                udf.lookup(udf.root(), hadris_fs::Name::new(&name)).unwrap();
                let reads = udf.device().reads - before;
                assert!(
                    reads <= 5,
                    "{reads} reads with {implementation} bytes outside CRC coverage"
                );
            }
            let mut udf = open(bytes.clone());
            assert_eq!(udf.names("/").unwrap(), std::slice::from_ref(&name));
            assert_eq!(udf.read_to_vec(&format!("/{name}")).unwrap(), b"contents");
            #[cfg(feature = "async")]
            common::block_on(async {
                let mut udf = hadris_udf::async_::UdfFs::mount(
                    hadris_storage::MemDevice::new(bytes.clone(), common::SECTOR),
                    hadris_fs::MountOptions::new(),
                )
                .await
                .unwrap();
                let node = udf
                    .lookup(udf.root(), hadris_fs::Name::new(&name))
                    .await
                    .unwrap();
                let mut out = [0; 8];
                assert_eq!(udf.read(node, 0, &mut out).await.unwrap(), 8);
                assert_eq!(&out, b"contents");
            });
            if covered == 38 + implementation + raw_name.len() - 16 {
                sector(&mut bytes, data)[at + 38 + implementation + raw_name.len() - 1] ^= 1;
                assert_eq!(
                    open(bytes).names("/").unwrap_err().kind(),
                    hadris_fs::ErrorKind::Corrupt
                );
            }
        }
    }
}

#[test]
fn directory_identifiers_avoid_duplicate_name_reads() {
    let mut tree = Tree::new();
    for i in 0..1000 {
        tree.insert(format!("entry-{i:04}"), Node::file(Content::empty()))
            .unwrap();
    }
    let dev = Counting {
        inner: hadris_storage::MemDevice::new(image(&tree, &UdfOptions::default()), common::SECTOR),
        reads: 0,
    };
    let mut udf = hadris_udf::sync::UdfFs::mount(dev, hadris_fs::MountOptions::new()).unwrap();
    let before = udf.device().reads;
    assert_eq!(udf.names("/").unwrap().len(), 1000);
    let listed = udf.device().reads - before;
    assert!(listed < 2100, "{listed} reads for 1000 entries");
    let before = udf.device().reads;
    assert!(udf.exists("/entry-0999").unwrap());
    let looked_up = udf.device().reads - before;
    assert!(looked_up < 40, "{looked_up} reads to find the last entry");
}

#[test]
fn bounded_storage_cache_preserves_udf_reads() {
    use hadris_fs::sync::FileSystem;
    let tree = common::sample();
    let bytes = image(&tree, &UdfOptions::default());
    let expected = pattern(70_000, 1);
    for block in [512, 2048] {
        for capacity in [1, 8, 32] {
            let dev = hadris_storage::MemDevice::new(
                bytes.clone(),
                hadris_storage::BlockSize::new(block).unwrap(),
            );
            let mut udf = hadris_udf::sync::UdfFs::mount(
                hadris_storage::sync::Cache::new(dev, capacity),
                hadris_fs::MountOptions::new(),
            )
            .unwrap();
            assert_eq!(udf.names("/many").unwrap().len(), 80);
            assert_eq!(udf.read_to_vec("/docs/big.bin").unwrap(), expected);
            let node = udf.resolve_path("/docs/big.bin").unwrap();
            let mut out = [0; 4096];
            for offset in [60_000, 1, 30_003, 0] {
                assert_eq!(udf.read(node, offset, &mut out).unwrap(), out.len());
                assert_eq!(
                    &out,
                    &expected[offset as usize..offset as usize + out.len()]
                );
            }
            assert_eq!(udf.names("/many").unwrap().len(), 80);
            let link = udf.resolve_path("/docs/rel").unwrap();
            assert_eq!(udf.readlink(link, &mut out).unwrap(), b"../readme.txt");
            assert!(!udf.device().is_dirty());
            #[cfg(feature = "async")]
            common::block_on(async {
                let dev = hadris_storage::MemDevice::new(
                    bytes.clone(),
                    hadris_storage::BlockSize::new(block).unwrap(),
                );
                let mut udf = hadris_udf::async_::UdfFs::mount(
                    hadris_storage::async_::Cache::new(dev, capacity),
                    hadris_fs::MountOptions::new(),
                )
                .await
                .unwrap();
                let node = udf
                    .resolve(b"/docs/big.bin", hadris_fs::Resolve::Lexical)
                    .await
                    .unwrap();
                for offset in [60_000, 1, 30_003, 0] {
                    assert_eq!(udf.read(node, offset, &mut out).await.unwrap(), out.len());
                    assert_eq!(
                        &out,
                        &expected[offset as usize..offset as usize + out.len()]
                    );
                }
                let dir = udf
                    .resolve(b"/many", hadris_fs::Resolve::Lexical)
                    .await
                    .unwrap();
                let mut cursor = hadris_fs::DirCursor::START;
                let mut entries = 0;
                while let Some(entry) = udf.readdir(dir, cursor).await.unwrap() {
                    cursor = entry.next_cursor();
                    entries += 1;
                }
                assert_eq!(entries, 80);
                assert!(!udf.device().is_dirty());
            });
        }
    }
}

#[test]
fn bounded_storage_cache_reduces_udf_metadata_reads() {
    use hadris_fs::sync::FileSystem;
    let mut tree = Tree::new();
    for i in 0..1000 {
        tree.insert(format!("entry-{i:04}"), Node::file(Content::empty()))
            .unwrap();
    }
    let dev = Counting {
        inner: hadris_storage::MemDevice::new(image(&tree, &UdfOptions::default()), common::SECTOR),
        reads: 0,
    };
    let mut udf = hadris_udf::sync::UdfFs::mount(
        hadris_storage::sync::Cache::new(dev, 8),
        hadris_fs::MountOptions::new(),
    )
    .unwrap();
    let before = udf.device().get_ref().reads;
    assert_eq!(udf.names("/").unwrap().len(), 1000);
    let listed = udf.device().get_ref().reads - before;
    assert!(listed < 1100, "{listed} reads for 1000 cached entries");
    let node = udf.resolve_path("/entry-0999").unwrap();
    let before = udf.device().get_ref().reads;
    for _ in 0..100 {
        udf.stat(node).unwrap();
    }
    assert!(udf.device().get_ref().reads - before <= 1);
}

#[test]
fn resumed_continuations_preserve_backward_and_cross_file_reads() {
    use hadris_fs::sync::FileSystem;
    let (mut bytes, icb, data, free) = volume();
    let expected = pattern(5000, 7);
    for (aed, previous, size, block, next) in [
        (free, 0, 2048, data + 1, Some(free + 1)),
        (free + 1, (free - PARTITION) as u32, 904, data + 2, None),
    ] {
        let mut descriptors = ad(size, 0, block).to_vec();
        if let Some(next) = next {
            descriptors.extend_from_slice(&ad(2048, 3, next));
        }
        let buf = sector(&mut bytes, aed);
        buf.fill(0);
        buf[16..20].copy_from_slice(&previous.to_le_bytes());
        buf[20..24].copy_from_slice(&(descriptors.len() as u32).to_le_bytes());
        buf[24..24 + descriptors.len()].copy_from_slice(&descriptors);
        Tag::seal(
            buf,
            tag::ALLOCATION_EXTENT,
            2,
            (aed - PARTITION) as u32,
            8 + descriptors.len(),
        );
    }
    set_ads(
        &mut bytes,
        icb,
        0,
        5000,
        &[ad(2048, 0, data), ad(2048, 3, free)].concat(),
    );
    let dev = Counting {
        inner: hadris_storage::MemDevice::new(bytes.clone(), common::SECTOR),
        reads: 0,
    };
    let mut udf = hadris_udf::sync::UdfFs::mount(dev, hadris_fs::MountOptions::new()).unwrap();
    let file = udf.resolve_path("/f.bin").unwrap();
    let other = udf.resolve_path("/many/file-000.txt").unwrap();
    let mut out = [0; 300];
    for offset in [2050, 2300, 4090, 4500, 0, 2500] {
        assert_eq!(udf.read(file, offset, &mut out).unwrap(), out.len());
        assert_eq!(
            &out,
            &expected[offset as usize..offset as usize + out.len()]
        );
        assert_eq!(udf.read(other, 0, &mut out).unwrap(), 6);
        assert_eq!(&out[..6], b"file 0");
        assert_eq!(udf.read(file, offset, &mut out).unwrap(), out.len());
        assert_eq!(
            &out,
            &expected[offset as usize..offset as usize + out.len()]
        );
    }
    assert_eq!(udf.read(file, 4500, &mut out).unwrap(), out.len());
    assert_eq!(udf.read(other, 0, &mut out).unwrap(), 6);
    let before = udf.device().reads;
    assert_eq!(udf.read(file, 2300, &mut out).unwrap(), out.len());
    assert_eq!(
        udf.device().reads - before,
        2,
        "the first continuation and payload"
    );
    let before = udf.device().reads;
    assert_eq!(udf.read(file, 4500, &mut out).unwrap(), out.len());
    assert_eq!(
        udf.device().reads - before,
        2,
        "the second continuation and payload"
    );
    assert_eq!(udf.read(file, 5000, &mut out).unwrap(), 0);
    #[cfg(feature = "async")]
    common::block_on(async {
        let pending = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX));
        let dev = PausingDevice {
            inner: hadris_storage::MemDevice::new(bytes, common::SECTOR),
            pending: pending.clone(),
        };
        let mut udf = hadris_udf::async_::UdfFs::mount(dev, hadris_fs::MountOptions::new())
            .await
            .unwrap();
        let file = udf
            .resolve(b"/f.bin", hadris_fs::Resolve::Lexical)
            .await
            .unwrap();
        let other = udf
            .resolve(b"/many/file-000.txt", hadris_fs::Resolve::Lexical)
            .await
            .unwrap();
        for offset in [2050, 2300, 4090, 4500, 0, 2500] {
            assert_eq!(udf.read(file, offset, &mut out).await.unwrap(), out.len());
            assert_eq!(
                &out,
                &expected[offset as usize..offset as usize + out.len()]
            );
            assert_eq!(udf.read(other, 0, &mut out).await.unwrap(), 6);
            assert_eq!(&out[..6], b"file 0");
            assert_eq!(udf.read(file, offset, &mut out).await.unwrap(), out.len());
            assert_eq!(
                &out,
                &expected[offset as usize..offset as usize + out.len()]
            );
        }
        assert_eq!(udf.read(file, 5000, &mut out).await.unwrap(), 0);
        for (blocked, offset) in [(free, 2300), (free + 1, 4500)] {
            assert_eq!(udf.read(file, offset, &mut out).await.unwrap(), out.len());
            pending.store(blocked, std::sync::atomic::Ordering::Relaxed);
            {
                use core::future::Future;
                use core::task::{Context, Poll, Waker};
                let mut read = core::pin::pin!(udf.read(file, offset + 100, &mut out));
                let mut cx = Context::from_waker(Waker::noop());
                assert!(matches!(read.as_mut().poll(&mut cx), Poll::Pending));
            }
            pending.store(u64::MAX, std::sync::atomic::Ordering::Relaxed);
            assert_eq!(
                udf.read(file, offset + 100, &mut out).await.unwrap(),
                out.len()
            );
            assert_eq!(
                &out,
                &expected[offset as usize + 100..offset as usize + 400]
            );
        }
    });
}

#[cfg(feature = "async")]
struct PausingDevice {
    inner: hadris_storage::MemDevice<Vec<u8>>,
    pending: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

#[cfg(feature = "async")]
impl hadris_io::ErrorType for PausingDevice {
    type Error = core::convert::Infallible;
}

#[cfg(feature = "async")]
impl hadris_storage::async_::BlockDevice for PausingDevice {
    type State = ();
    fn cancel(&mut self, _: &mut ()) {}
    fn block_size(&self) -> hadris_storage::BlockSize {
        common::SECTOR
    }
    fn block_count(&self) -> u64 {
        hadris_storage::sync::BlockDevice::block_count(&self.inner)
    }
    fn poll_read_blocks(
        &mut self,
        _: &mut (),
        _: &mut core::task::Context<'_>,
        first: hadris_storage::BlockIndex,
        buf: &mut [u8],
    ) -> core::task::Poll<Result<(), hadris_io::Error<Self::Error>>> {
        let at = self.pending.load(std::sync::atomic::Ordering::Relaxed);
        if first.get() <= at && at - first.get() < (buf.len() / 2048) as u64 {
            buf.fill(0xEE);
            return core::task::Poll::Pending;
        }
        core::task::Poll::Ready(hadris_storage::sync::BlockDevice::read_blocks(
            &mut self.inner,
            first,
            buf,
        ))
    }
}

#[test]
fn embedded_directory_tags_use_the_icb_location() {
    use hadris_fs::sync::FileSystem;
    let mut tree = Tree::new();
    tree.insert("child", Node::file(Content::bytes("contents")))
        .unwrap();
    let mut bytes = image(&tree, &UdfOptions::default());
    let root = open(bytes.clone()).root();
    let icb = PARTITION + root.get() - 1;
    let fe = sector(&mut bytes, icb).to_vec();
    let len = u32::from_le_bytes(fe[176..180].try_into().unwrap()) as usize;
    let start = PARTITION + u64::from(u32::from_le_bytes(fe[180..184].try_into().unwrap()));
    let mut identifiers = bytes[start as usize * 2048..start as usize * 2048 + len].to_vec();
    let mut pos = 0;
    while pos < identifiers.len() {
        let fid: hadris_udf_raw::FileIdentifierDescriptor =
            bytemuck::pod_read_unaligned(&identifiers[pos..pos + 38]);
        Tag::seal(
            &mut identifiers[pos..pos + fid.total_len()],
            tag::FILE_IDENTIFIER,
            fid.tag.version.get(),
            (icb - PARTITION) as u32,
            usize::from(fid.tag.crc_length.get()),
        );
        pos += fid.total_len();
    }
    set_ads(&mut bytes, icb, 3, len as u64, &identifiers);
    assert_eq!(open(bytes).read_to_vec("/child").unwrap(), b"contents");
}

#[test]
fn directory_window_handles_device_sizes_and_directory_switches() {
    use hadris_fs::sync::FileSystem;
    let tree = common::sample();
    let mut bytes = image(&tree, &UdfOptions::default());
    bytes.resize(bytes.len().div_ceil(4096) * 4096, 0);
    for size in [512, 1024, 2048, 4096] {
        let mut udf = hadris_udf::sync::UdfFs::mount(
            hadris_storage::MemDevice::new(
                bytes.clone(),
                hadris_storage::BlockSize::new(size).unwrap(),
            ),
            hadris_fs::MountOptions::new(),
        )
        .unwrap();
        let root = udf.root();
        for _ in 0..3 {
            let many = udf.lookup(root, hadris_fs::Name::new("many")).unwrap();
            let last = udf
                .lookup(many, hadris_fs::Name::new("file-079.txt"))
                .unwrap();
            let mut out = [0; 7];
            assert_eq!(udf.read(last, 0, &mut out).unwrap(), 7);
            assert_eq!(&out, b"file 79");
            udf.lookup(root, hadris_fs::Name::new("readme.txt"))
                .unwrap();
            udf.lookup(many, hadris_fs::Name::new("file-000.txt"))
                .unwrap();
            assert_eq!(
                udf.lookup(many, hadris_fs::Name::new("missing"))
                    .unwrap_err()
                    .kind(),
                hadris_fs::ErrorKind::NotFound
            );
        }
        #[cfg(feature = "async")]
        common::block_on(async {
            let mut udf = hadris_udf::async_::UdfFs::mount(
                hadris_storage::MemDevice::new(
                    bytes.clone(),
                    hadris_storage::BlockSize::new(size).unwrap(),
                ),
                hadris_fs::MountOptions::new(),
            )
            .await
            .unwrap();
            let root = udf.root();
            let many = udf
                .lookup(root, hadris_fs::Name::new("many"))
                .await
                .unwrap();
            udf.lookup(many, hadris_fs::Name::new("file-079.txt"))
                .await
                .unwrap();
            udf.lookup(root, hadris_fs::Name::new("readme.txt"))
                .await
                .unwrap();
            udf.lookup(many, hadris_fs::Name::new("file-000.txt"))
                .await
                .unwrap();
        });
    }
}

#[cfg(feature = "async")]
#[test]
fn cancelled_directory_fill_invalidates_the_previous_sector() {
    let bytes = image(&common::sample(), &UdfOptions::default());
    let mut sync = open(bytes.clone());
    let many = sync.resolve_path("/many").unwrap();
    let icb = PARTITION + many.get() - 1;
    let fe = &bytes[icb as usize * 2048..];
    let data = PARTITION + u64::from(u32::from_le_bytes(fe[180..184].try_into().unwrap()));
    common::block_on(async {
        use core::future::Future;
        use core::task::{Context, Poll, Waker};

        let pending = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX));
        let mut udf = hadris_udf::async_::UdfFs::mount(
            PausingDevice {
                inner: hadris_storage::MemDevice::new(bytes, common::SECTOR),
                pending: pending.clone(),
            },
            hadris_fs::MountOptions::new(),
        )
        .await
        .unwrap();
        let root = udf.root();
        udf.lookup(root, hadris_fs::Name::new("readme.txt"))
            .await
            .unwrap();
        pending.store(data, std::sync::atomic::Ordering::Relaxed);
        {
            let mut lookup =
                core::pin::pin!(udf.lookup(many, hadris_fs::Name::new("file-000.txt")));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(matches!(lookup.as_mut().poll(&mut cx), Poll::Pending));
        }
        pending.store(u64::MAX, std::sync::atomic::Ordering::Relaxed);
        udf.lookup(root, hadris_fs::Name::new("readme.txt"))
            .await
            .unwrap();
        udf.lookup(many, hadris_fs::Name::new("file-000.txt"))
            .await
            .unwrap();
    });
}

#[test]
fn probe_skips_vat_scans_and_mount_bounds_oversized_vats_and_sparing_tables() {
    let (base, file, _, free) = volume();

    // Physical volume probes cleanly, and a damaged FSD fails probe.
    hadris_udf::sync::UdfFs::probe(hadris_storage::MemDevice::new(
        base.as_slice(),
        common::SECTOR,
    ))
    .unwrap();
    let mut bad_fsd = base.clone();
    sector(&mut bad_fsd, PARTITION)[4] ^= 1;
    assert_eq!(
        hadris_udf::sync::UdfFs::probe(hadris_storage::MemDevice::new(
            bad_fsd.as_slice(),
            common::SECTOR
        ))
        .unwrap_err()
        .kind(),
        hadris_fs::ErrorKind::Corrupt
    );

    // Oversized VATs (16 GiB unallocated) pass allocation-free probe without
    // reading the VAT, and fail full mount immediately with LimitExceeded.
    for (revision, kind, header) in [(0x0150, 0u8, false), (0x0201, 0xF8u8, true)] {
        let mut bytes = base.clone();
        let map = type2_map(b"*UDF Virtual Partition", revision);
        set_partition_map(&mut bytes, &map, true);
        set_partition_end(&mut bytes, free + 3);
        remap_root(&mut bytes);
        let mut ads = Vec::new();
        if header {
            let hdr_block = free + 1;
            sector(&mut bytes, hdr_block).fill(0);
            sector(&mut bytes, hdr_block)[..2].copy_from_slice(&152u16.to_le_bytes());
            ads.extend_from_slice(&ad(2048, 0, hdr_block));
        }
        // Unallocated extents totaling > 4 GiB (zero disk space needed).
        for _ in 0..8 {
            ads.extend_from_slice(&ad(0x3FFF_F800, 2, PARTITION));
        }
        let vat_size = 8 * 0x3FFF_F800u64 + if header { 2048 } else { 0 };
        write_special(&mut bytes, free + 2, file, kind, 0, vat_size, &ads);
        let end = (free + 3) as usize * 2048;
        let slice = &bytes[..end];

        hadris_udf::sync::UdfFs::probe(hadris_storage::MemDevice::new(slice, common::SECTOR))
            .unwrap();
        #[cfg(feature = "async")]
        common::block_on(async {
            hadris_udf::async_::UdfFs::probe(hadris_storage::MemDevice::new(slice, common::SECTOR))
                .await
                .unwrap();
        });

        let err = hadris_udf::sync::UdfFs::mount(
            hadris_storage::MemDevice::new(slice, common::SECTOR),
            hadris_fs::MountOptions::new(),
        )
        .unwrap_err();
        assert_eq!(
            err.kind(),
            hadris_fs::ErrorKind::LimitExceeded,
            "UDF {revision:x} oversized VAT"
        );
    }

    // Sparable partition with out-of-bounds sparing tables fails before allocating.
    let mut sparable = base;
    let mut map = type2_map(b"*UDF Sparable Partition", 0x0150);
    map[40..42].copy_from_slice(&1u16.to_le_bytes());
    map[42] = 1;
    map[44..48].copy_from_slice(&u32::MAX.to_le_bytes());
    map[48..52].copy_from_slice(&0x0100_0000u32.to_le_bytes());
    set_partition_map(&mut sparable, &map, false);
    let err = hadris_udf::sync::UdfFs::mount(
        hadris_storage::MemDevice::new(sparable, common::SECTOR),
        hadris_fs::MountOptions::new(),
    )
    .unwrap_err();
    assert_eq!(err.kind(), hadris_fs::ErrorKind::Corrupt);
    assert_eq!(
        hadris_udf::Detail::of(err.error()),
        Some(hadris_udf::Detail::OutsideImage)
    );
}
