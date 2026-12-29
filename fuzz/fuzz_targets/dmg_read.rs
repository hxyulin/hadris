#![no_main]

use hadris_storage::{sync::BlockDevice, BlockIndex, BlockSize, MemDevice};
use libfuzzer_sys::fuzz_target;
use miniz_oxide::deflate::compress_to_vec_zlib;

#[path = "../../crates/block/hadris-dmg/tests/common/mod.rs"]
mod dmg;

fuzz_target!(|input: &[u8]| {
    let mut data = input[..input.len().min(16384)].to_vec();
    data.resize(data.len().max(1).div_ceil(512) * 512, 0);
    let payload = compress_to_vec_zlib(&data, 1);
    let n = data.len() as u64 / 512;
    let len = payload.len() as u64;
    let image = dmg::wrap(
        &payload,
        n,
        &[(0x8000_0005, 0, n, 0, len), (u32::MAX, n, 0, len, 0)],
        |_| {},
    );
    let source = MemDevice::new(&image[..], BlockSize::new(1).unwrap());
    let mut disk = hadris_dmg::sync::open(source).unwrap();
    let sector = u64::from(data[0]) % n;
    let mut out = vec![0; data.len()];
    disk.read_blocks(BlockIndex::new(sector), &mut out[..512])
        .unwrap();
    let at = sector as usize * 512;
    assert_eq!(&out[..512], &data[at..at + 512]);
    disk.read_blocks(BlockIndex::new(0), &mut out).unwrap();
    assert_eq!(out, data);
});
