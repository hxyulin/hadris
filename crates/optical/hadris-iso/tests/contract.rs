//! The ISO reader passes the read-only driver contract in both modes.

mod common;

use common::{image, sample};
use hadris_fs::MountOptions;
use hadris_iso::sync::IsoFs;
use hadris_iso::{IsoOptions, Namespace};

fn options() -> IsoOptions {
    IsoOptions::default()
        .with_joliet()
        .with_rock_ridge()
        .with_iso1999()
}

#[test]
fn sync_contract_in_every_namespace() {
    let tree = sample(true, true);
    let mut iso = image(&tree, &options());
    for ns in [
        Namespace::RockRidge,
        Namespace::Joliet,
        Namespace::Enhanced,
        Namespace::Primary,
    ] {
        let mut view = IsoFs::mount_namespace(&mut iso, MountOptions::new(), ns).unwrap();
        hadris_fs::sync::contract::check_read_only(&mut view)
            .unwrap_or_else(|err| panic!("{ns:?}: {err}"));
    }
}

#[cfg(feature = "async")]
#[test]
fn async_contract_with_rock_ridge() {
    let tree = sample(true, true);
    let bytes = image(&tree, &options());
    common::block_on(async {
        let mut view = hadris_iso::async_::IsoFs::mount_namespace(
            bytes,
            MountOptions::new(),
            Namespace::RockRidge,
        )
        .await
        .unwrap();
        hadris_fs::async_::contract::check_read_only(&mut view)
            .await
            .unwrap();
    });
}
