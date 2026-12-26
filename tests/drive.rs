use dynon_usb_updater::drive;
use std::fs::{self, File};
use std::io::Write;

fn tmpdir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("dynon-drive-{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_duc(path: &std::path::Path, names: &[&str]) {
    let mut zip = zip::ZipWriter::new(File::create(path).unwrap());
    let opts: zip::write::FileOptions<()> = zip::write::FileOptions::default();
    for name in names {
        zip.start_file(*name, opts).unwrap();
        zip.write_all(b"payload").unwrap();
    }
    zip.finish().unwrap();
}

/// A drive updated from Dynon's own combined `.duc` package (no root `.dup`
/// files at all) must still report its installed cycle correctly.
#[test]
fn installed_cycle_is_read_from_a_duc_package_when_no_dup_files_are_present() {
    let root = tmpdir("duc-cycle");
    fs::create_dir_all(root.join("ChartData")).unwrap();
    write_duc(
        &root.join("FAA_av2608_ob2604.duc"),
        &["av_data_FAA_2608.dup", "ob_data_FAA_2604.dup"],
    );

    let found = drive::recognise(&root, "DYNON");
    let (score, cycle) = (found.score, found.cycle);
    assert!(
        score >= 2,
        "a ChartData folder plus a .duc should recognise"
    );
    assert_eq!(
        cycle.map(|c| c.label()),
        Some("2608".to_string()),
        "the installed cycle must come from the package, not a root .dup"
    );
}

/// A firmware `.duc` must never be mistaken for a database cycle.
#[test]
fn a_firmware_duc_does_not_produce_a_bogus_installed_cycle() {
    let root = tmpdir("duc-firmware-cycle");
    fs::create_dir_all(root.join("ChartData")).unwrap();
    write_duc(&root.join("SkyView_16.4.4.duc"), &["firmware.bin"]);

    let found = drive::recognise(&root, "DYNON");
    assert_eq!(
        found.cycle, None,
        "firmware packages carry no database cycle"
    );
    assert!(
        found.databases.iter().all(|d| !d.package),
        "a firmware package must never be offered up as something a database copy can replace"
    );
}

#[test]
fn recognises_real_skyview_drives_when_present() {
    let drives = drive::enumerate();
    if drives.is_empty() {
        eprintln!("skipping: no removable drives mounted");
        return;
    }
    for d in &drives {
        eprintln!(
            "{:8} score={} recognised={} cycle={:?} key={:?} free={} writable={} uuid={:?}",
            d.name,
            d.score,
            d.recognised(),
            d.installed_cycle.map(|c| c.label()),
            d.entitlement,
            d.free,
            d.writable,
            d.uuid
        );
    }
    // Both real sticks carry ChartData, root .dup files and a CHARTS key.
    if let Some(d) = drives.iter().find(|d| d.name == "DYNON") {
        // The mount can be listed while its contents are unreadable — that is
        // exactly the case under scripts/no-drives.sh, where the drives are
        // masked on purpose. Nothing to assert about a drive we cannot read.
        let readable = std::fs::read_dir(&d.path)
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(false);
        if !readable {
            eprintln!("skipping: {} is mounted but not readable here", d.name);
            return;
        }
        assert!(d.recognised(), "DYNON must be recognised");
        assert_eq!(d.entitlement.as_deref(), Some("013712"));
        assert!(d.writable);
        // Deliberately not asserting a specific cycle: the point of this app is
        // that the number changes, so pinning it fails the moment the drive is
        // legitimately updated — which is exactly what happened here.
        assert!(
            d.installed_cycle.is_some(),
            "a SkyView drive carries a cycle"
        );
    }
}

#[test]
fn sandbox_detection_reports_the_host_correctly() {
    let sandbox = drive::Sandbox::detect();
    eprintln!(
        "sandboxed={} grants_media={} roots_visible={} hardware={} -> {:?}",
        sandbox.sandboxed,
        sandbox.grants_media,
        sandbox.media_roots_visible,
        sandbox.hardware_present,
        sandbox.classify()
    );
    assert!(
        !sandbox.sandboxed,
        "the test suite does not run in a sandbox"
    );
    // Detected separately from the scan, so check they agree when a drive is in.
    if drive::enumerate().is_empty() {
        eprintln!("skipping the hardware check: no USB drive attached");
        return;
    }
    assert!(sandbox.hardware_present, "a USB drive is attached");
}

/// The space check runs off what a drive scan actually recorded, so the
/// inventory has to come back with real names and real sizes — not just the
/// recognition score. This goes through `folder_target`, the same path the
/// window uses, rather than calling `recognise` directly.
#[test]
fn a_scanned_drive_carries_the_sizes_the_space_check_needs() {
    use dynon_usb_updater::scan::DupKind;
    use dynon_usb_updater::space::{self, Payload, PayloadFile, Supersedes};

    let root = tmpdir("root-inventory");
    fs::create_dir_all(root.join("ChartData/Plates")).unwrap();
    File::create(root.join("airmate_av_data_us_2607_013712.dup"))
        .unwrap()
        .write_all(&vec![7u8; 400_000])
        .unwrap();
    File::create(root.join("airmate_obstacle_data_us_2607_013712.dup"))
        .unwrap()
        .write_all(&vec![9u8; 150_000])
        .unwrap();
    write_duc(&root.join("SkyView_16.4.4.duc"), &["firmware.bin"]);
    File::create(root.join("pilot-notes.txt"))
        .unwrap()
        .write_all(b"keep me")
        .unwrap();

    let drive = drive::folder_target(&root);
    let found = |name: &str| drive.root_databases.iter().find(|d| d.name == name);

    assert_eq!(
        found("airmate_av_data_us_2607_013712.dup").map(|d| d.size),
        Some(400_000),
        "the aviation database's size never reached the space check"
    );
    assert_eq!(
        found("airmate_obstacle_data_us_2607_013712.dup").map(|d| d.size),
        Some(150_000)
    );
    assert!(
        found("pilot-notes.txt").is_none(),
        "an unrelated file must never look like something a copy can replace"
    );
    assert!(
        !found("SkyView_16.4.4.duc").unwrap().package,
        "firmware is not a database package"
    );

    // And the arithmetic sees it: replacing the aviation database with one the
    // same size costs nothing but the margin.
    let payload = Payload {
        databases: vec![PayloadFile {
            name: "airmate_av_data_us_2608_013712.dup".into(),
            bytes: 400_000,
            supersedes: Supersedes::Dup(DupKind::Aviation),
        }],
        archive_total: None,
        archive_members: None,
        replace_old: true,
    };
    let room = space::needed(&payload, &drive);
    assert_eq!(room.net, 0);
    assert_eq!(room.freed, 400_000);
}

#[test]
fn measuring_plates_stops_when_asked_and_counts_unreadable_folders() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::AtomicBool;

    let dir = std::env::temp_dir().join("dynon-drive-measure-stop");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("US/blocked")).unwrap();
    std::fs::write(dir.join("US/a.png"), b"aaaa").unwrap();
    std::fs::write(dir.join("US/blocked/b.png"), b"b").unwrap();

    // Asked to stop before it starts: no answer, rather than a partial one.
    assert!(drive::measure_plates_until(&dir, &AtomicBool::new(true)).is_none());

    std::fs::set_permissions(
        dir.join("US/blocked"),
        std::fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    // Root (a CI container) can read it anyway, so nothing is unreadable there.
    let blocked = std::fs::read_dir(dir.join("US/blocked")).is_err();
    let measured = drive::measure_plates_until(&dir, &AtomicBool::new(false));
    std::fs::set_permissions(
        dir.join("US/blocked"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let measured = measured.unwrap();
    if blocked {
        assert_eq!(measured.file_count, 1);
        assert_eq!(
            measured.unreadable, 1,
            "an unreadable folder must be reported, not skipped silently"
        );
    } else {
        eprintln!("skipping the unreadable-folder check: running as root");
    }

    // A drive with no plates folder at all is simply empty, not damaged.
    let empty = drive::measure_plates(&dir.join("missing"));
    assert_eq!(empty.unreadable, 0);
}
