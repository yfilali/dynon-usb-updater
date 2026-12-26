use dynon_usb_updater::repair;
use std::path::Path;

/// Asks UDisks2 about a real mounted drive — read-only, nothing is
/// unmounted. Set DYNON_PROBE_MOUNT to a mount point to run it.
#[test]
fn finds_a_real_mounted_drive_through_udisks() {
    let Ok(mount) = std::env::var("DYNON_PROBE_MOUNT") else {
        eprintln!("skipping: DYNON_PROBE_MOUNT not set");
        return;
    };
    let found = repair::filesystem_type(Path::new(&mount));
    eprintln!("{mount}: {found:?}");
    assert!(found.is_some());
}

#[test]
fn a_folder_that_is_not_a_mount_is_not_found() {
    assert_eq!(
        repair::filesystem_type(Path::new("/nonexistent-dynon-mount")),
        None
    );
}
