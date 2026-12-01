//! Qualify retained APFS images captured from disposable macOS volumes.
//!
//! Record the snapshot name and transaction ID with
//! `diskutil apfs listSnapshots <volume> -plist` before capturing the image.
//! Run the test against a detached raw image file using the recorded identifiers.
//!
//! ```text
//! HADRIS_APFS_SNAPSHOT_IMAGE=/path/to/capture.dmg \
//! HADRIS_APFS_SNAPSHOT_STATE=pending-revert \
//! HADRIS_APFS_SNAPSHOT_NAME=snapshot-name \
//! HADRIS_APFS_SNAPSHOT_XID=123 \
//! cargo test -p hadris-apfs --lib retained_macos_snapshot -- --ignored
//! ```
//!
//! The image must contain a single volume. Supported states are `encrypted`,
//! `pending-deletion`, and `pending-revert`. The test fails if the capture has
//! already completed cleanup and the relevant pending metadata is gone.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::ops::RangeInclusive;
use std::path::PathBuf;

use hadris_fs::{ErrorKind, MountOptions};
use hadris_storage::host::FileDevice;

use crate::SnapshotSelector;
use crate::sync::{ApfsFs, Container};
use crate::types::object_map::OMAP_VAL_DELETED;
use crate::types::{ObjectMapBlock, ObjectMapValue, VolumeSuperblock, le_u32, le_u64};

#[test]
#[ignore = "requires a retained macOS image and recorded snapshot identifiers"]
fn retained_macos_snapshot() {
    let path = PathBuf::from(
        env::var_os("HADRIS_APFS_SNAPSHOT_IMAGE").expect("set HADRIS_APFS_SNAPSHOT_IMAGE"),
    );
    assert!(
        fs::metadata(&path).unwrap().is_file(),
        "expected a detached image file"
    );
    let name = env::var("HADRIS_APFS_SNAPSHOT_NAME").expect("set HADRIS_APFS_SNAPSHOT_NAME");
    let xid: u64 = env::var("HADRIS_APFS_SNAPSHOT_XID")
        .expect("set HADRIS_APFS_SNAPSHOT_XID")
        .parse()
        .expect("expected a decimal transaction ID");
    assert!(xid > 0, "expected a nonzero snapshot transaction ID");
    let state = env::var("HADRIS_APFS_SNAPSHOT_STATE").expect("set HADRIS_APFS_SNAPSHOT_STATE");
    let device = || FileDevice::open(&path).unwrap();

    let mut container = Container::open(device()).unwrap();
    let checkpoint = container.latest_superblock().unwrap();
    let volumes = container.volume_superblocks(&checkpoint).unwrap();
    let [volume] = volumes.as_slice() else {
        panic!("expected exactly one APFS volume")
    };
    assert!(
        xid <= volume.object.transaction_identifier,
        "snapshot XID is newer than the volume"
    );
    let map = container.object_map_at(volume.object_map_oid).unwrap();

    let expected = match state.as_str() {
        "encrypted" => ErrorKind::Unsupported,
        "pending-deletion" => {
            assert_pending_deletion(&mut container, map, xid);
            ErrorKind::NotFound
        }
        "pending-revert" => {
            let pending =
                map.pending_revert_minimum_identifier..=map.pending_revert_maximum_identifier;
            assert!(
                map.pending_revert_minimum_identifier != 0 && pending.contains(&xid),
                "snapshot XID {xid} is not covered by the captured pending-revert range {pending:?}"
            );
            assert_revert_mapping_parity(&mut container, volume, map, pending);
            ErrorKind::NotFound
        }
        _ => panic!("unknown snapshot state {state:?}"),
    };

    for selector in [SnapshotSelector::Name(&name), SnapshotSelector::Xid(xid)] {
        let err = container.snapshot_superblock(volume, selector).unwrap_err();
        assert_eq!(err.kind(), expected, "{selector:?}: {err}");
        if state == "encrypted" {
            // An encrypted live volume may fail during credential selection. Check the
            // specific snapshot rejection before testing the public mount result.
            assert_eq!(err.message(), "encrypted APFS snapshot", "{selector:?}");
        }
        let Err(err) = ApfsFs::mount_snapshot(device(), MountOptions::new(), None, selector) else {
            panic!("unavailable snapshot {selector:?} mounted");
        };
        assert_eq!(err.error().kind(), expected, "{selector:?}: {err}");
    }
}

fn assert_pending_deletion(container: &mut Container<FileDevice>, map: ObjectMapBlock, xid: u64) {
    assert_ne!(
        map.snapshot_tree_oid, 0,
        "capture has no object-map snapshot tree"
    );
    let entries = container.btree_leaf_entries(map.snapshot_tree_oid).unwrap();
    let key = xid.to_le_bytes();
    let mut matches = entries.iter().filter(|entry| entry.key == key);
    let entry = matches
        .next()
        .expect("capture no longer contains the snapshot object-map record");
    assert!(
        matches.next().is_none(),
        "duplicate snapshot object-map records"
    );
    let flags = le_u32(&entry.value, 0).unwrap();
    assert_eq!(
        flags & 3,
        1,
        "snapshot object-map record is not pending deletion"
    );
}

#[derive(Default)]
struct Versions {
    newest: u64,
    eligible: Option<(u64, ObjectMapValue)>,
}

fn assert_revert_mapping_parity(
    container: &mut Container<FileDevice>,
    volume: &VolumeSuperblock,
    map: ObjectMapBlock,
    pending: RangeInclusive<u64>,
) {
    let leaves = container.btree_leaf_entries(map.tree_oid).unwrap();
    let mut by_oid = BTreeMap::<u64, Versions>::new();
    for entry in &leaves {
        let oid = le_u64(&entry.key, 0).unwrap();
        let xid = le_u64(&entry.key, 8).unwrap();
        if xid > volume.object.transaction_identifier {
            continue;
        }
        let versions = by_oid.entry(oid).or_default();
        versions.newest = versions.newest.max(xid);
        if !pending.contains(&xid)
            && versions
                .eligible
                .as_ref()
                .is_none_or(|(earlier, _)| xid > *earlier)
        {
            versions.eligible = Some((xid, ObjectMapValue::parse(&entry.value).unwrap()));
        }
    }

    let materialized = container.volume_object_map(volume).unwrap();
    let mut checked = 0;
    for (oid, versions) in by_oid {
        if !pending.contains(&versions.newest) {
            continue;
        }
        let expected = versions
            .eligible
            .map(|(_, value)| value)
            .filter(|value| value.flags & OMAP_VAL_DELETED == 0);
        assert_eq!(
            materialized.resolve(oid),
            expected,
            "materialized object {oid}"
        );
        assert_eq!(
            container.resolve_volume_object(volume, oid).unwrap(),
            expected,
            "keyed object {oid}"
        );
        checked += 1;
    }
    assert!(
        checked > 0,
        "capture has no live-view mappings affected by the pending revert"
    );
}
