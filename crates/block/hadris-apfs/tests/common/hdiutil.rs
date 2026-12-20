//! Builds APFS images with `hdiutil` and lets a test fill them while mounted.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, PoisonError};

fn hdiutil(args: &[&str]) {
    let status = Command::new("hdiutil").args(args).status().unwrap();
    assert!(status.success(), "hdiutil {args:?} failed");
}

/// A temporary APFS image, deleted on drop.
pub struct Image {
    cleanup: Option<PathBuf>,
    pub path: PathBuf,
}

impl Drop for Image {
    fn drop(&mut self) {
        if let Some(dir) = &self.cleanup {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

fn detach(mount: &Path) -> Result<(), String> {
    for _ in 0..5 {
        let detached = Command::new("hdiutil")
            .args(["detach", "-quiet"])
            .arg(mount)
            .status()
            .is_ok_and(|status| status.success());
        if detached {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    let location = mount.display();
    let output = Command::new("hdiutil")
        .args(["detach", "-force"])
        .arg(mount)
        .output()
        .map_err(|error| format!("could not detach APFS fixture at {location}: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "could not detach APFS fixture at {location}: {}",
        String::from_utf8_lossy(&output.stderr)
    ))
}

pub fn build(name: &str, fs_type: &str, populate: impl FnOnce(&Path, &Path)) -> Image {
    let dir = std::env::temp_dir().join(format!("hadris-apfs-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let mount = dir.join("mnt");
    let scratch = dir.join("scratch");
    fs::create_dir_all(&mount).unwrap();
    fs::create_dir_all(&scratch).unwrap();
    let mut image = Image {
        path: dir.join("image.dmg"),
        cleanup: Some(dir),
    };
    let path = image.path.to_str().unwrap();
    {
        // Concurrent disk image operations can stall the macOS formatter.
        static DISK_IMAGES: Mutex<()> = Mutex::new(());
        let _disk_images = DISK_IMAGES.lock().unwrap_or_else(PoisonError::into_inner);
        hdiutil(&[
            "create", "-quiet", "-fs", fs_type, "-layout", "NONE", "-volname", name, "-size",
            "32m", path,
        ]);
        hdiutil(&[
            "attach",
            "-quiet",
            "-nobrowse",
            "-mountpoint",
            mount.to_str().unwrap(),
            path,
        ]);
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| populate(&mount, &scratch)));
        if let Err(error) = detach(&mount) {
            image.cleanup = None;
            if result.is_ok() {
                panic!("{error}");
            }
            eprintln!("{error}");
        }
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }
    let check = Command::new("/sbin/fsck_apfs")
        .arg("-n")
        .arg(&image.path)
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "fsck_apfs failed: {}{}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );
    image
}
