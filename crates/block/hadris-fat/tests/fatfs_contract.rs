//! `FatFs` passes the driver contract on every FAT width in sync mode
//! and on FAT32 in async mode.

#[path = "common/fatfs.rs"]
mod common;

use common::{CASES, block_on, fsck};
use hadris_fs::MountOptions;

#[test]
fn sync_contract_on_every_fat_width() {
    for case in CASES {
        let mut fs = hadris_fat::sync::FatFs::mount(
            common::device(case, common::blank(case)),
            MountOptions::new(),
        )
        .unwrap();
        hadris_fs::sync::contract::check(&mut fs)
            .unwrap_or_else(|err| panic!("{}: {err}", case.name));
        assert_eq!(fs.open_nodes(), 1, "{}", case.name);
        fsck(&fs.into_inner().into_inner(), case.name);
    }
}

#[test]
fn async_fat32_contract() {
    let case = CASES[2];
    block_on(async {
        let mut fs = hadris_fat::async_::FatFs::mount(
            common::device(case, common::blank(case)),
            MountOptions::new(),
        )
        .await
        .unwrap();
        hadris_fs::async_::contract::check(&mut fs).await.unwrap();
    });
}
