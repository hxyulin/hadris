mod common;
#[path = "common/failing_device.rs"]
mod failing_device;

use failing_device::FailingDevice;

use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};

use common::*;
use hadris_apfs::async_::Container;
use hadris_storage::{BlockSize, MemDevice};

struct ThreadWaker(std::thread::Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

fn block_on<F: Future>(future: F) -> F::Output {
    let waker = Waker::from(Arc::new(ThreadWaker(std::thread::current())));
    let mut context = Context::from_waker(&waker);
    let mut future = pin!(future);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(value) => return value,
            Poll::Pending => std::thread::park(),
        }
    }
}

#[test]
fn multi_level_filesystem_tree_resolves_virtual_children() {
    let image = build_image();
    block_on(async {
        let device = MemDevice::new(image.as_slice(), BlockSize::new(BLOCK as u32).unwrap());
        let mut container = Container::open(device).await.unwrap();
        let superblock = container.superblock().clone();
        let volumes = container.volume_superblocks(&superblock).await.unwrap();
        let volume = &volumes[0];
        let entries = container
            .root_directory_owned_entries(volume)
            .await
            .unwrap();
        assert_eq!(entries.len() as u64, FILE_COUNT);
        assert!(
            container
                .resolve_path(volume, "/file0.txt/")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            container
                .resolve_path(volume, "/file0.txt/..")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            container
                .resolve_path(volume, "/./file0.txt")
                .await
                .unwrap()
                .unwrap()
                .file_id,
            container
                .resolve_path(volume, "/file0.txt")
                .await
                .unwrap()
                .unwrap()
                .file_id
        );
        for path in ["", "/", "/.", "/../../"] {
            let root = container.resolve_path(volume, path).await.unwrap().unwrap();
            assert_eq!(
                root.file_id,
                hadris_apfs::types::filesystem::INODE_ROOT_DIRECTORY
            );
            assert_eq!(root.file_type(), hadris_apfs::types::filesystem::DT_DIR);
            assert_eq!(root.name, "/");
        }
        for index in 0..FILE_COUNT {
            let entry = container
                .resolve_path(volume, &file_name(index))
                .await
                .unwrap()
                .expect("file present");
            let bytes = container
                .read_file(volume, entry.file_id, usize::MAX)
                .await
                .unwrap();
            assert_eq!(bytes, file_contents(index));
        }
    });
}

#[test]
fn async_storage_errors_keep_their_portable_kind() {
    assert!(matches!(
        block_on(Container::open(FailingDevice)),
        Err(error) if error.kind() == hadris_io::ErrorKind::InvalidInput
    ));
}
