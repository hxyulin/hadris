#![no_main]

use hadris_fs::{sync::FileSystem, MountOptions, Name};
use hadris_hfsplus::sync::HfsPlusFs;
use hadris_storage::{BlockSize, MemDevice};
use libfuzzer_sys::fuzz_target;
use miniz_oxide::deflate::compress_to_vec_zlib;

#[path = "../../crates/block/hadris-hfsplus/tests/common/mod.rs"]
mod hfsplus;

fuzz_target!(|input: &[u8]| {
    let input = &input[..input.len().min(2048)];
    let split = input.len() / 2;
    let (data, resource) = input.split_at(split);
    let encoded = compress_to_vec_zlib(data, 1);
    let image = hfsplus::compressed(3, data.len() as u64, &encoded, resource);
    let dev = MemDevice::new(&image[..], BlockSize::new(512).unwrap());
    let mut fs = HfsPlusFs::mount(dev, MountOptions::new()).unwrap();
    let file = fs.lookup(fs.root(), Name::new("file")).unwrap();
    let mut out = [0; 1024];
    let at = usize::from(input.first().copied().unwrap_or(0)) % (data.len() + 1);
    let n = fs.read(file, at as u64, &mut out).unwrap();
    assert_eq!(&out[..n], &data[at..]);
    let n = fs.read_resource_fork(file, 0, &mut out).unwrap();
    assert_eq!(&out[..n], resource);
});
