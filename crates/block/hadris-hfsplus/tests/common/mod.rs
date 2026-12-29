fn put16(buf: &mut [u8], offset: usize, value: u16) {
    buf[offset..offset + 2].copy_from_slice(&value.to_be_bytes());
}

fn put32(buf: &mut [u8], offset: usize, value: u32) {
    buf[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
}

fn fork(buf: &mut [u8], bytes: u64, blocks: u32, start: u32) {
    buf[..8].copy_from_slice(&bytes.to_be_bytes());
    put32(buf, 12, blocks);
    put32(buf, 16, start);
    put32(buf, 20, blocks);
}

fn header(buf: &mut [u8], size: u16, count: u32) {
    buf[8] = 1;
    put32(buf, 20, count);
    put32(buf, 24, 1);
    put32(buf, 28, 1);
    put16(buf, 32, size);
    put32(buf, 36, 2);
    buf[51] = 0xcf;
}

fn leaf(buf: &mut [u8], records: &[Vec<u8>]) {
    buf[8] = 0xff;
    buf[9] = 1;
    put16(buf, 10, records.len() as u16);
    let size = buf.len();
    let mut offset = 14;
    put16(buf, size - 2, offset as u16);
    for (i, record) in records.iter().enumerate() {
        buf[offset..offset + record.len()].copy_from_slice(record);
        offset += record.len();
        put16(buf, size - 4 - 2 * i, offset as u16);
    }
}

fn entry(parent: u32, id: u32, name: &str, mode: u16) -> Vec<u8> {
    let folder = mode == 0o40755;
    let mut record = vec![0; 8];
    for c in name.encode_utf16() {
        record.extend(c.to_be_bytes());
    }
    let start = record.len();
    put16(&mut record, 0, (start - 2) as u16);
    put32(&mut record, 2, parent);
    put16(&mut record, 6, (start - 8) as u16 / 2);
    record.resize(start + if folder { 88 } else { 248 }, 0);
    put16(&mut record, start, if folder { 1 } else { 2 });
    put32(&mut record, start + 8, id);
    put16(&mut record, start + 42, mode);
    record
}

pub fn image() -> Vec<u8> {
    labeled("Sample")
}

pub fn labeled(label: &str) -> Vec<u8> {
    let mut disk = vec![0; 128 * 512];
    let volume = &mut disk[1024..1536];
    volume[..4].copy_from_slice(b"H+\0\x04");
    put32(volume, 32, 2);
    put32(volume, 36, 1);
    put32(volume, 40, 512);
    put32(volume, 44, 128);
    put32(volume, 48, 40);
    fork(&mut volume[192..], 1024, 2, 4);
    fork(&mut volume[272..], 8192, 16, 8);
    header(&mut disk[2048..], 512, 1);
    let mut overflow = vec![0; 76];
    put16(&mut overflow, 0, 10);
    put32(&mut overflow, 4, 17);
    put32(&mut overflow, 8, 8);
    put32(&mut overflow, 12, 60);
    put32(&mut overflow, 16, 1);
    leaf(&mut disk[2560..3072], &[overflow]);
    let mut file = entry(16, 17, "Cafe\u{301}.txt", 0o100644);
    let data = &mut file[8 + 18 + 88..];
    fork(data, 4100, 9, 32);
    for i in 0..8 {
        put32(data, 16 + i * 8, 32 + 2 * i as u32);
        put32(data, 20 + i * 8, 1);
        disk[(32 + i * 2) * 512..(33 + i * 2) * 512].fill(b'a' + i as u8);
    }
    disk[60 * 512..60 * 512 + 4].copy_from_slice(b"tail");
    let mut link = entry(2, 18, "alias", 0o120777);
    fork(&mut link[8 + 10 + 88..], 4, 1, 61);
    disk[61 * 512..61 * 512 + 4].copy_from_slice(b"Docs");
    header(&mut disk[4096..], 4096, 4);
    leaf(
        &mut disk[8192..12288],
        &[
            entry(1, 2, label, 0o40755),
            link,
            entry(2, 16, "Docs", 0o40755),
            file,
        ],
    );
    disk
}

#[allow(dead_code)]
pub fn compressed(method: u32, len: u64, inline: &[u8], resource: &[u8]) -> Vec<u8> {
    let mut disk = image();
    let mut file = entry(2, 17, "file", 0o100644);
    let fields = &mut file[16..];
    fields[41] = 0x20;
    fork(
        &mut fields[168..],
        resource.len() as u64,
        resource.len().div_ceil(512) as u32,
        96,
    );
    disk[96 * 512..96 * 512 + resource.len()].copy_from_slice(resource);
    header(&mut disk[4096..], 4096, 2);
    leaf(
        &mut disk[8192..12288],
        &[entry(1, 2, "Sample", 0o40755), file],
    );
    fork(&mut disk[1024 + 352..], 8192, 16, 64);
    header(&mut disk[64 * 512..], 4096, 1);
    let mut attr = vec![0; 14];
    let name = "com.apple.decmpfs";
    put32(&mut attr, 4, 17);
    put16(&mut attr, 12, name.len() as u16);
    for c in name.encode_utf16() {
        attr.extend(c.to_be_bytes());
    }
    let start = attr.len();
    put16(&mut attr, 0, (start - 2) as u16);
    attr.resize(start + 16, 0);
    put32(&mut attr, start, 0x10);
    put32(&mut attr, start + 12, (inline.len() + 16) as u32);
    attr.extend(b"fpmc");
    attr.extend(method.to_le_bytes());
    attr.extend(len.to_le_bytes());
    attr.extend(inline);
    if attr.len() % 2 != 0 {
        attr.push(0);
    }
    leaf(&mut disk[72 * 512..80 * 512], &[attr]);
    disk
}
