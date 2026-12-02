//! UDF volumes pass the read-only driver contract in both modes.

mod common;

use common::{SECTOR, image, sample};
use hadris_fs::MountOptions;
use hadris_storage::MemDevice;
use hadris_udf::{UdfOptions, UdfRevision};

#[test]
fn sync_contract_on_early_and_late_revisions() {
    for revision in [UdfRevision::V1_02, UdfRevision::V2_01] {
        let bytes = image(&sample(), &UdfOptions::default().with_revision(revision));
        let mut udf =
            hadris_udf::sync::UdfFs::mount(MemDevice::new(bytes, SECTOR), MountOptions::new())
                .unwrap();
        hadris_fs::sync::contract::check_read_only(&mut udf).unwrap();
    }
}

#[cfg(feature = "async")]
#[test]
fn async_contract() {
    let bytes = image(&sample(), &UdfOptions::default());
    common::block_on(async {
        let mut udf =
            hadris_udf::async_::UdfFs::mount(MemDevice::new(bytes, SECTOR), MountOptions::new())
                .await
                .unwrap();
        hadris_fs::async_::contract::check_read_only(&mut udf)
            .await
            .unwrap();
    });
}
