//! FAT and exFAT over a plain writable stream.

use hadris_fat::FatOptions;
use hadris_fat::exfat::ExFatOptions;
use hadris_fs::MountOptions;
use hadris_fs::sync::Volume;
use hadris_io::StdIo;
use hadris_storage::BlockSize;
use hadris_storage::sync::StreamDevice;
use std::io::Cursor;

fn stream() -> StreamDevice<StdIo<Cursor<Vec<u8>>>> {
    let stream = StdIo::new(Cursor::new(vec![0; 8 << 20]));
    StreamDevice::new(stream, BlockSize::new(512).unwrap()).unwrap()
}

#[test]
fn plain_streams_can_be_formatted_and_written() {
    let mut dev = stream();
    hadris_fat::sync::format(&mut dev, &FatOptions::default()).unwrap();
    let vol = Volume::new(hadris_fat::sync::FatFs::mount(dev, MountOptions::new()).unwrap());
    vol.write("/a.txt", b"hello").unwrap();
    vol.lock().unwrap().sync().unwrap();
    assert_eq!(vol.read("/a.txt").unwrap(), b"hello");

    let mut dev = stream();
    hadris_fat::exfat::sync::format(&mut dev, &ExFatOptions::default()).unwrap();
    let vol =
        Volume::new(hadris_fat::exfat::sync::ExFatFs::mount(dev, MountOptions::new()).unwrap());
    vol.write("/a.txt", b"hello").unwrap();
    vol.lock().unwrap().sync().unwrap();
    assert_eq!(vol.read("/a.txt").unwrap(), b"hello");
}
