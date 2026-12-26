use dynon_usb_updater::{drive, job, scan};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc;

fn fixture(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dynon-job-{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn make_zip(path: &Path, names: &[&str]) {
    let mut zip = zip::ZipWriter::new(File::create(path).unwrap());
    let opts: zip::write::FileOptions<()> = zip::write::FileOptions::default();
    for name in names {
        zip.start_file(*name, opts).unwrap();
        zip.write_all(&vec![b'p'; 4096]).unwrap();
    }
    zip.finish().unwrap();
}

struct Env {
    plan_drive: drive::Drive,
    aviation: PathBuf,
    obstacle: PathBuf,
    archive: scan::Archive,
    root: PathBuf,
}

fn setup(name: &str) -> Env {
    let base = fixture(name);
    let src = base.join("downloads");
    fs::create_dir_all(&src).unwrap();
    let aviation = src.join("airmate_av_data_us_2608_013712.dup");
    let obstacle = src.join("airmate_obstacle_data_us_2608_013712.dup");
    File::create(&aviation)
        .unwrap()
        .write_all(&vec![7u8; 300_000])
        .unwrap();
    File::create(&obstacle)
        .unwrap()
        .write_all(&vec![9u8; 120_000])
        .unwrap();

    let zip_path = src.join("US-Plates-2608.zip");
    make_zip(
        &zip_path,
        &[
            "ChartData/Plates/US/a.png",
            "ChartData/Plates/US/b.png",
            "ChartData/.DS_Store",
        ],
    );

    // A fake drive carrying last cycle's data, plus a file we must not touch.
    let root = base.join("FAKEUSB");
    fs::create_dir_all(root.join("ChartData/Plates/US")).unwrap();
    File::create(root.join("ChartData/Plates/US/old.png"))
        .unwrap()
        .write_all(b"old")
        .unwrap();
    File::create(root.join("airmate_av_data_us_2607_013712.dup"))
        .unwrap()
        .write_all(b"old")
        .unwrap();
    File::create(root.join("CHARTS-013712.key"))
        .unwrap()
        .write_all(b"key")
        .unwrap();
    File::create(root.join("pilot-notes.txt"))
        .unwrap()
        .write_all(b"keep me")
        .unwrap();

    Env {
        plan_drive: drive::folder_target(&root),
        aviation,
        obstacle,
        archive: scan::read_archive(&zip_path).unwrap(),
        root,
    }
}

fn plan(env: &Env) -> job::Plan {
    job::Plan {
        drives: vec![env.plan_drive.clone()],
        aviation: Some(env.aviation.clone()),
        obstacle: Some(env.obstacle.clone()),
        package: None,
        archive: Some(env.archive.clone()),
        strip_wrapper: false,
        verify: true,
        replace_old: true,
        cycle: scan::parse_cycle("US-Plates-2608.zip"),
        full_rebuild: false,
    }
}

#[test]
fn a_full_run_replaces_data_and_leaves_everything_else_alone() {
    let env = setup("full");
    let (tx, rx) = mpsc::channel();
    job::run(plan(&env), tx, job::Cancel::new());

    let mut outcomes = Vec::new();
    let mut saw_no_return = false;
    for event in rx {
        match event {
            job::Event::PointOfNoReturn => saw_no_return = true,
            job::Event::Finished(o) => outcomes = o,
            _ => {}
        }
    }
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].result, job::Outcome::Updated);
    assert_eq!(outcomes[0].plates_written, 2);
    assert!(
        saw_no_return,
        "erasing plates must announce the point of no return"
    );

    // New databases present, previous cycle gone, unrelated file untouched.
    assert!(env.root.join("airmate_av_data_us_2608_013712.dup").exists());
    assert!(!env.root.join("airmate_av_data_us_2607_013712.dup").exists());
    assert_eq!(
        fs::read_to_string(env.root.join("pilot-notes.txt")).unwrap(),
        "keep me"
    );
    assert!(env.root.join("CHARTS-013712.key").exists());

    // Plates replaced, not merged: the stale file is gone.
    assert!(env.root.join("ChartData/Plates/US/a.png").exists());
    assert!(!env.root.join("ChartData/Plates/US/old.png").exists());
    // No .part files survive a successful run.
    assert!(fs::read_dir(&env.root)
        .unwrap()
        .flatten()
        .all(|e| !e.file_name().to_string_lossy().ends_with(".part")));
}

#[test]
fn cancelling_before_the_erase_changes_nothing() {
    let env = setup("cancel-early");
    let cancel = job::Cancel::new();
    cancel.request(); // already cancelled: the run must not touch the drive
    let (tx, rx) = mpsc::channel();
    job::run(plan(&env), tx, cancel);

    let outcomes: Vec<_> = rx
        .iter()
        .filter_map(|e| match e {
            job::Event::Finished(o) => Some(o),
            _ => None,
        })
        .next()
        .unwrap();
    assert_eq!(outcomes[0].result, job::Outcome::Skipped);
    assert!(
        env.root.join("ChartData/Plates/US/old.png").exists(),
        "nothing may be erased"
    );
    assert!(env.root.join("airmate_av_data_us_2607_013712.dup").exists());
}

#[test]
fn a_databases_only_run_leaves_plates_untouched() {
    let env = setup("dbs-only");
    let mut p = plan(&env);
    p.archive = None;
    let (tx, rx) = mpsc::channel();
    job::run(p, tx, job::Cancel::new());

    let saw_no_return = rx.iter().any(|e| matches!(e, job::Event::PointOfNoReturn));
    assert!(
        !saw_no_return,
        "a databases-only run never reaches the point of no return"
    );
    assert!(env.root.join("ChartData/Plates/US/old.png").exists());
    assert!(env.root.join("airmate_av_data_us_2608_013712.dup").exists());
}

#[test]
fn a_drive_that_cannot_fit_fails_before_erasing() {
    let env = setup("no-space");
    let mut p = plan(&env);
    // Claim the drive is nearly full; the check must fire before the erase.
    p.drives[0].free = 1;
    p.drives[0].plates = Some(drive::PlatesInventory::default());
    let (tx, rx) = mpsc::channel();
    job::run(p, tx, job::Cancel::new());

    let mut outcomes = Vec::new();
    let mut saw_no_return = false;
    for event in rx {
        match event {
            job::Event::PointOfNoReturn => saw_no_return = true,
            job::Event::Finished(o) => outcomes = o,
            _ => {}
        }
    }
    match &outcomes[0].result {
        job::Outcome::Failed(reason) => assert!(reason.contains("space"), "got: {reason}"),
        other => panic!("expected a space failure, got {other:?}"),
    }
    assert!(!saw_no_return);
    assert!(
        env.root.join("ChartData/Plates/US/old.png").exists(),
        "nothing erased on a failed pre-flight"
    );
}

#[test]
fn one_failing_drive_does_not_stop_the_others() {
    let env = setup("isolation");
    let mut p = plan(&env);
    let mut broken = p.drives[0].clone();
    broken.name = "BROKEN".into();
    broken.path = PathBuf::from("/nonexistent/never");
    broken.writable = false;
    p.drives.insert(0, broken);

    let (tx, rx) = mpsc::channel();
    job::run(p, tx, job::Cancel::new());
    let outcomes: Vec<_> = rx
        .iter()
        .filter_map(|e| match e {
            job::Event::Finished(o) => Some(o),
            _ => None,
        })
        .next()
        .unwrap();
    assert!(matches!(outcomes[0].result, job::Outcome::Failed(_)));
    assert_eq!(outcomes[1].result, job::Outcome::Updated);
}

#[test]
fn the_sync_rewrites_only_what_changed_and_deletes_what_is_gone() {
    let env = setup("sync");
    let plates = env.root.join("ChartData/Plates");

    // Pre-seed the drive so each case is represented:
    //  a.png identical to the archive, b.png present but different,
    //  old.png absent from the archive entirely.
    fs::create_dir_all(plates.join("US")).unwrap();
    {
        let mut zip = zip::ZipArchive::new(File::open(&env.archive.path).unwrap()).unwrap();
        for member in &env.archive.members {
            if member.dest.to_str() == Some("US/a.png") {
                let mut entry = zip.by_index(member.index).unwrap();
                let mut bytes = Vec::new();
                std::io::copy(&mut entry, &mut bytes).unwrap();
                fs::write(plates.join("US/a.png"), &bytes).unwrap();
            }
        }
    }
    fs::write(plates.join("US/b.png"), b"stale contents").unwrap();
    fs::write(plates.join("US/old.png"), b"no longer in the archive").unwrap();

    let identical_before = fs::metadata(plates.join("US/a.png"))
        .unwrap()
        .modified()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1100)); // filesystem mtime resolution

    let (tx, rx) = mpsc::channel();
    job::run(plan(&env), tx, job::Cancel::new());
    let mut log = Vec::new();
    let mut outcomes = Vec::new();
    for event in rx {
        match event {
            job::Event::Log { message, .. } => log.push(message),
            job::Event::Finished(o) => outcomes = o,
            _ => {}
        }
    }
    assert_eq!(outcomes[0].result, job::Outcome::Updated);

    // The identical file must not have been rewritten.
    let identical_after = fs::metadata(plates.join("US/a.png"))
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(
        identical_before, identical_after,
        "an unchanged plate was rewritten"
    );

    // The differing file must have been replaced with the archive's version.
    assert_ne!(
        fs::read(plates.join("US/b.png")).unwrap(),
        b"stale contents"
    );
    // The plate missing from the archive must be gone.
    assert!(
        !plates.join("US/old.png").exists(),
        "a plate not in the archive survived"
    );

    let summary = log
        .iter()
        .find(|m| m.contains("unchanged"))
        .expect("no sync summary logged");
    assert!(summary.contains("1 plates unchanged"), "got: {summary}");
}

// A directory the sync could not fully read (an I/O hiccup, a permissions
// error, a drive hiccup mid-listing) must never be treated as a complete
// picture of what is on the drive: any file the scan missed looks — from the
// sync's point of view — indistinguishable from a file the new cycle no
// longer contains, and would otherwise be deleted even though it is still
// sitting right there.
#[cfg(unix)]
#[test]
fn an_unreadable_plates_subdirectory_stops_the_sync_instead_of_deleting_around_it() {
    use std::os::unix::fs::PermissionsExt;

    let env = setup("unreadable-subdir");
    let plates = env.root.join("ChartData/Plates");
    let blocked = plates.join("US/blocked");
    fs::create_dir_all(&blocked).unwrap();
    fs::write(blocked.join("c.png"), b"unreadable").unwrap();
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(&blocked).is_ok() {
        // Root (a CI container) can read it anyway, so there is nothing to test.
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o755)).unwrap();
        eprintln!("skipping: running as root");
        return;
    }

    let result = std::panic::catch_unwind(|| {
        let (tx, rx) = mpsc::channel();
        job::run(plan(&env), tx, job::Cancel::new());
        let mut outcomes = Vec::new();
        for event in rx {
            if let job::Event::Finished(o) = event {
                outcomes = o;
            }
        }
        outcomes
    });

    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o755)).unwrap();

    let outcomes = result.unwrap();
    assert!(
        matches!(&outcomes[0].result, job::Outcome::Failed(m) if m.contains("could not fully read")),
        "got: {:?}",
        outcomes[0].result
    );
    // Nothing the incomplete scan could not vouch for should have been deleted.
    assert!(
        plates.join("US/old.png").exists(),
        "old.png was deleted despite an incomplete scan"
    );
}

#[test]
fn a_databases_only_run_never_reaches_the_point_of_no_return() {
    let env = setup("no-return");
    let mut p = plan(&env);
    p.archive = None;
    let (tx, rx) = mpsc::channel();
    let cancel = job::Cancel::new();
    job::run(p, tx, cancel.clone());
    assert!(!rx.iter().any(|e| matches!(e, job::Event::PointOfNoReturn)));
    assert!(!cancel.past_point_of_no_return());
}

#[test]
fn drives_are_updated_concurrently_not_one_after_another() {
    let env = setup("parallel");
    let mut p = plan(&env);
    // Three copies of the same fixture drive, each a separate directory.
    for n in 0..2 {
        let extra = env.root.parent().unwrap().join(format!("EXTRA{n}"));
        fs::create_dir_all(extra.join("ChartData/Plates")).unwrap();
        let mut drive = drive::folder_target(&extra);
        drive.name = format!("EXTRA{n}");
        p.drives.push(drive);
    }
    let names: Vec<String> = p.drives.iter().map(|d| d.name.clone()).collect();

    let (tx, rx) = mpsc::channel();
    job::run(p, tx, job::Cancel::new());

    // Interleaved per-drive events prove the drives ran at the same time
    // rather than strictly in sequence.
    let mut order = Vec::new();
    let mut outcomes = Vec::new();
    for event in rx {
        match event {
            job::Event::DriveState { drive, .. } => {
                if order.last() != Some(&drive) {
                    order.push(drive);
                }
            }
            job::Event::Finished(o) => outcomes = o,
            _ => {}
        }
    }
    assert_eq!(outcomes.len(), 3, "every drive must report an outcome");
    assert!(outcomes.iter().all(|o| o.result == job::Outcome::Updated));
    // Outcomes come back in the order the drives were listed, whatever order
    // the threads finished in.
    assert_eq!(
        outcomes.iter().map(|o| o.name.clone()).collect::<Vec<_>>(),
        names
    );
    assert!(
        order.len() > outcomes.len(),
        "drive states never interleaved, so the drives ran sequentially: {order:?}"
    );
}

fn write_duc(path: &Path, names: &[&str]) {
    let mut zip = zip::ZipWriter::new(File::create(path).unwrap());
    let opts: zip::write::FileOptions<()> = zip::write::FileOptions::default();
    for name in names {
        zip.start_file(*name, opts).unwrap();
        zip.write_all(&vec![b'd'; 2048]).unwrap();
    }
    zip.finish().unwrap();
}

#[test]
fn a_duc_package_is_copied_whole_and_verified() {
    let base = fixture("duc-copy");
    let src = base.join("downloads");
    fs::create_dir_all(&src).unwrap();
    let package = src.join("FAA_av2608_ob2604.duc");
    write_duc(&package, &["av_data_FAA_2608.dup", "ob_data_FAA_2604.dup"]);

    let root = base.join("FAKEUSB");
    fs::create_dir_all(&root).unwrap();

    let plan = job::Plan {
        drives: vec![drive::folder_target(&root)],
        aviation: None,
        obstacle: None,
        package: Some(package.clone()),
        archive: None,
        strip_wrapper: false,
        verify: true,
        replace_old: true,
        cycle: scan::read_package(&package).unwrap().aviation,
        full_rebuild: false,
    };

    let (tx, rx) = mpsc::channel();
    job::run(plan, tx, job::Cancel::new());
    let outcomes: Vec<_> = rx
        .iter()
        .filter_map(|e| match e {
            job::Event::Finished(o) => Some(o),
            _ => None,
        })
        .next()
        .unwrap();
    assert_eq!(outcomes[0].result, job::Outcome::Updated);

    // The package landed on the drive as-is — not unpacked.
    let dest = root.join("FAA_av2608_ob2604.duc");
    assert!(dest.is_file());
    assert_eq!(fs::read(&dest).unwrap(), fs::read(&package).unwrap());
    assert!(
        scan::read_package(&dest).is_some(),
        "the copy must still parse as the same database package"
    );
    // No .part file survives a successful copy.
    assert!(fs::read_dir(&root)
        .unwrap()
        .flatten()
        .all(|e| !e.file_name().to_string_lossy().ends_with(".part")));
}

#[test]
fn replacing_older_packages_retires_only_the_same_family() {
    let base = fixture("duc-retire");
    let src = base.join("downloads");
    fs::create_dir_all(&src).unwrap();
    let package = src.join("FAA_av2608_ob2604.duc");
    write_duc(&package, &["av_data_FAA_2608.dup", "ob_data_FAA_2604.dup"]);

    let root = base.join("FAKEUSB");
    fs::create_dir_all(&root).unwrap();
    // An older database package of the same family: must be retired.
    write_duc(
        &root.join("FAA_av2607_ob2604.duc"),
        &["av_data_FAA_2607.dup", "ob_data_FAA_2604.dup"],
    );
    // A firmware package: must never be touched, even though it is a .duc.
    write_duc(&root.join("SkyView_16.4.4.duc"), &["firmware.bin"]);

    let plan = job::Plan {
        drives: vec![drive::folder_target(&root)],
        aviation: None,
        obstacle: None,
        package: Some(package.clone()),
        archive: None,
        strip_wrapper: false,
        verify: false,
        replace_old: true,
        cycle: scan::read_package(&package).unwrap().aviation,
        full_rebuild: false,
    };

    let (tx, rx) = mpsc::channel();
    job::run(plan, tx, job::Cancel::new());
    let outcomes: Vec<_> = rx
        .iter()
        .filter_map(|e| match e {
            job::Event::Finished(o) => Some(o),
            _ => None,
        })
        .next()
        .unwrap();
    assert_eq!(outcomes[0].result, job::Outcome::Updated);

    assert!(root.join("FAA_av2608_ob2604.duc").exists());
    assert!(
        !root.join("FAA_av2607_ob2604.duc").exists(),
        "the superseded database package must be retired"
    );
    assert!(
        root.join("SkyView_16.4.4.duc").exists(),
        "an unrelated .duc (firmware) must never be deleted"
    );
}

/// Not run by default: builds a 20,000-plate archive to show what the sync
/// saves on a realistic cycle. Run with `cargo test --release -- --ignored --nocapture`.
#[test]
#[ignore]
fn sync_scale_benchmark() {
    let base = fixture("scale-bench");
    let src = base.join("dl");
    fs::create_dir_all(&src).unwrap();
    let aviation = src.join("airmate_av_data_us_2608_013712.dup");
    let obstacle = src.join("airmate_obstacle_data_us_2608_013712.dup");
    File::create(&aviation)
        .unwrap()
        .write_all(&vec![7u8; 8_600_000])
        .unwrap();
    File::create(&obstacle)
        .unwrap()
        .write_all(&vec![9u8; 2_000_000])
        .unwrap();

    let zip_path = src.join("US-Plates-2608.zip");
    {
        let mut zip = zip::ZipWriter::new(File::create(&zip_path).unwrap());
        let opts: zip::write::FileOptions<()> =
            zip::write::FileOptions::default().compression_method(zip::CompressionMethod::Stored);
        let payload = vec![0xABu8; 16 * 1024];
        for i in 0..20_000 {
            zip.start_file(format!("ChartData/Plates/US/P{i:06}.png"), opts)
                .unwrap();
            zip.write_all(&payload).unwrap();
        }
        zip.finish().unwrap();
    }
    let archive = scan::read_archive(&zip_path).unwrap();

    let root = base.join("DRIVE");
    fs::create_dir_all(root.join("ChartData/Plates")).unwrap();
    let make_plan = |archive: &scan::Archive| job::Plan {
        drives: vec![drive::folder_target(&root)],
        aviation: Some(aviation.clone()),
        obstacle: Some(obstacle.clone()),
        package: None,
        archive: Some(archive.clone()),
        strip_wrapper: false,
        verify: true,
        replace_old: true,
        cycle: scan::parse_cycle("US-Plates-2608.zip"),
        full_rebuild: false,
    };

    let run_once = |label: &str, plan: job::Plan| -> std::time::Duration {
        let started = std::time::Instant::now();
        let (tx, rx) = mpsc::channel();
        job::run(plan, tx, job::Cancel::new());
        let mut summary = String::new();
        for event in rx {
            if let job::Event::Log { message, .. } = event {
                if message.contains("unchanged") {
                    summary = message;
                }
            }
        }
        let elapsed = started.elapsed();
        println!("{label}: {:?}  {summary}", elapsed);
        elapsed
    };

    let first = run_once("first install (nothing on the drive)", make_plan(&archive));
    let second = run_once("re-run, settled from the index", make_plan(&archive));

    // The same re-run with the index taken away, which is what every re-run
    // cost before it existed: 20,000 files read back off the drive just to
    // discover that none of them changed.
    fs::remove_file(root.join("ChartData/.dynon-plates-index")).unwrap();
    let unindexed = run_once("re-run, reading every plate back", make_plan(&archive));

    println!(
        "re-run took {:.0}% of the first install, and {:.0}% of the same re-run without an index",
        second.as_secs_f64() / first.as_secs_f64() * 100.0,
        second.as_secs_f64() / unindexed.as_secs_f64() * 100.0
    );
    assert!(
        second < first,
        "a re-run must be cheaper than the first install"
    );
    assert!(
        second < unindexed,
        "the index must make a re-run cheaper than reading every plate back"
    );
}

// ---------------------------------------------------------------------------
// The plate index
//
// Comparing a cycle used to mean CRC-32'ing every plate already on the drive:
// gigabytes read off a USB stick before a single byte is written. The index
// records size, timestamp and CRC for what the last sync left behind, so a
// plate whose size and timestamp still match is settled from its directory
// entry alone.
//
// "Was it read?" is not directly observable, so these tests prove it the only
// way that counts: corrupt a plate's *contents* while leaving its size and
// timestamp alone. A run that reads the file notices and repairs it; a run
// that trusted the index leaves the corruption in place. That asymmetry is
// exactly the trade the index makes, so the tests pin both halves of it.
// ---------------------------------------------------------------------------

/// Rewrite a file's bytes, putting its timestamp back to what it was — the
/// one change the index is documented not to catch.
fn corrupt_invisibly(path: &Path, bytes: &[u8]) {
    let before = fs::metadata(path).unwrap().modified().unwrap();
    fs::write(path, bytes).unwrap();
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(before))
        .unwrap();
}

fn run_and_log(plan: job::Plan) -> (Vec<job::DriveOutcome>, Vec<String>) {
    let (tx, rx) = mpsc::channel();
    job::run(plan, tx, job::Cancel::new());
    let (mut outcomes, mut log) = (Vec::new(), Vec::new());
    for event in rx {
        match event {
            job::Event::Log { message, .. } => log.push(message),
            job::Event::Finished(o) => outcomes = o,
            _ => {}
        }
    }
    (outcomes, log)
}

#[test]
fn a_second_run_settles_unchanged_plates_from_the_index_without_reading_them() {
    let env = setup("index-fast-path");
    let plates = env.root.join("ChartData/Plates");
    let (outcomes, _) = run_and_log(plan(&env));
    assert_eq!(outcomes[0].result, job::Outcome::Updated);

    let index = env.root.join("ChartData/.dynon-plates-index");
    assert!(index.exists(), "the first sync left no index behind");

    // Same size, same timestamp, different bytes.
    let plate = plates.join("US/a.png");
    corrupt_invisibly(&plate, &vec![b'x'; 4096]);

    let (outcomes, log) = run_and_log(plan(&env));
    assert_eq!(outcomes[0].result, job::Outcome::Updated);
    assert_eq!(
        fs::read(&plate).unwrap(),
        vec![b'x'; 4096],
        "the plate was read back off the drive even though the index vouched for it"
    );
    let summary = log
        .iter()
        .find(|m| m.contains("unchanged"))
        .expect("no sync summary logged");
    assert!(
        summary.contains("checked from the drive's index"),
        "got: {summary}"
    );
    assert!(summary.contains("2 plates unchanged"), "got: {summary}");
}

#[test]
fn a_plate_the_index_cannot_vouch_for_is_read_back_and_repaired() {
    let env = setup("index-stale-entry");
    let plates = env.root.join("ChartData/Plates");
    run_and_log(plan(&env));

    // Same size, but a timestamp the index never recorded — so the file has
    // to be read, and the mismatch found. The timestamp is set explicitly
    // rather than left to the clock: both runs happen inside the same second
    // here, and whole-second resolution is all a FAT drive records.
    let plate = plates.join("US/a.png");
    let recorded = fs::metadata(&plate).unwrap().modified().unwrap();
    fs::write(&plate, vec![b'x'; 4096]).unwrap();
    File::options()
        .write(true)
        .open(&plate)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(recorded + std::time::Duration::from_secs(30)))
        .unwrap();

    let (outcomes, _) = run_and_log(plan(&env));
    assert_eq!(outcomes[0].result, job::Outcome::Updated);
    assert_eq!(
        fs::read(&plate).unwrap(),
        vec![b'p'; 4096],
        "a plate the index could not vouch for was not repaired"
    );
}

#[test]
fn a_size_change_alone_replaces_a_plate_the_index_still_lists() {
    let env = setup("index-size-change");
    let plates = env.root.join("ChartData/Plates");
    run_and_log(plan(&env));

    // Truncating changes the size, which the directory entry alone settles —
    // no read, no index lookup, straight onto the write list.
    let plate = plates.join("US/a.png");
    corrupt_invisibly(&plate, b"short");

    let (outcomes, _) = run_and_log(plan(&env));
    assert_eq!(outcomes[0].result, job::Outcome::Updated);
    assert_eq!(fs::read(&plate).unwrap(), vec![b'p'; 4096]);
}

#[test]
fn without_an_index_every_plate_is_read_back_as_before() {
    let env = setup("index-missing");
    let plates = env.root.join("ChartData/Plates");
    run_and_log(plan(&env));
    fs::remove_file(env.root.join("ChartData/.dynon-plates-index")).unwrap();

    let plate = plates.join("US/a.png");
    corrupt_invisibly(&plate, &vec![b'x'; 4096]);

    let (outcomes, log) = run_and_log(plan(&env));
    assert_eq!(outcomes[0].result, job::Outcome::Updated);
    assert_eq!(
        fs::read(&plate).unwrap(),
        vec![b'p'; 4096],
        "with no index to trust, the plate should have been read and repaired"
    );
    let summary = log.iter().find(|m| m.contains("unchanged")).unwrap();
    assert!(
        !summary.contains("from the drive's index"),
        "claimed an index it did not have: {summary}"
    );
}

/// The escape hatch for a drive suspected of corrupting data: `full_rebuild`
/// must not consult the index at all, or it would trust the very thing the
/// user is doubting.
#[test]
fn a_full_rebuild_ignores_the_index() {
    let env = setup("index-full-rebuild");
    let plates = env.root.join("ChartData/Plates");
    run_and_log(plan(&env));

    let plate = plates.join("US/a.png");
    corrupt_invisibly(&plate, &vec![b'x'; 4096]);

    let mut p = plan(&env);
    p.full_rebuild = true;
    let (outcomes, _) = run_and_log(p);
    assert_eq!(outcomes[0].result, job::Outcome::Updated);
    assert_eq!(
        fs::read(&plate).unwrap(),
        vec![b'p'; 4096],
        "a full rebuild trusted the index instead of rewriting the plate"
    );
}

/// An interrupted run must not leave an index claiming the folder is complete.
#[test]
fn an_interrupted_run_leaves_no_index_vouching_for_a_half_written_folder() {
    let env = setup("index-interrupted");

    // The shared fixture's 2-plate archive can finish writing before a
    // cross-thread cancel signal lands, making the race this test wants to
    // force nondeterministic. A few hundred plates gives the watcher thread
    // many loop iterations — `ctx.cancelled()` is checked every one of them —
    // in which to actually land the cancellation before the write pass ends.
    let base = env.root.parent().unwrap().join("downloads");
    let big_zip = base.join("US-Plates-2608-big.zip");
    let names: Vec<String> = (0..500)
        .map(|i| format!("ChartData/Plates/US/p{i:04}.png"))
        .collect();
    make_zip(
        &big_zip,
        &names.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    let mut p = plan(&env);
    p.archive = Some(scan::read_archive(&big_zip).unwrap());

    let cancel = job::Cancel::new();
    let (tx, rx) = mpsc::channel();

    // Stop the run the moment it is past the point of no return, which is
    // where a half-written plates folder becomes possible.
    let watcher = {
        let cancel = cancel.clone();
        std::thread::spawn(move || {
            for event in rx {
                if matches!(event, job::Event::PointOfNoReturn) {
                    cancel.request();
                }
            }
        })
    };
    job::run(p, tx, cancel);
    watcher.join().unwrap();

    assert!(
        !env.root.join("ChartData/.dynon-plates-index").exists(),
        "a stopped run left an index behind"
    );
}

/// The order the sync executes in, not just the sets it computes, is what
/// keeps a cycle with heavy churn safe to interrupt. Dynon names a revised
/// plate with a brand-new filename, so a normal cycle update looks like
/// "half the plates were deleted, half were added" even though nothing was
/// actually dropped — and if the deletes ran first, stopping mid-run could
/// leave the drive missing plates the new cycle still needs, for as long as
/// it takes the (not-yet-started) write pass to catch up.
#[test]
fn deletes_never_run_before_the_writes_that_would_replace_their_target() {
    let env = setup("write-before-delete");
    let plates = env.root.join("ChartData/Plates");

    // A plate that is being renamed by this cycle: the old name must vanish
    // from `to_delete`'s target only after the replacement is confirmed
    // present — which this test checks by stopping right as deletion starts.
    let cancel = job::Cancel::new();
    let (tx, rx) = mpsc::channel();

    let watcher = {
        let cancel = cancel.clone();
        std::thread::spawn(move || {
            let mut log = Vec::new();
            for event in rx {
                match event {
                    job::Event::DriveState {
                        state: job::DriveState::ErasingPlates,
                        ..
                    } => cancel.request(),
                    job::Event::Log { message, .. } => log.push(message),
                    _ => {}
                }
            }
            log
        })
    };
    job::run(plan(&env), tx, cancel);
    let log = watcher.join().unwrap();

    // Both archive members must already be on the drive with their final
    // bytes: the write pass ran to completion before any deletion started.
    assert_eq!(fs::read(plates.join("US/a.png")).unwrap(), vec![b'p'; 4096]);
    assert_eq!(fs::read(plates.join("US/b.png")).unwrap(), vec![b'p'; 4096]);
    assert!(
        log.iter().any(|m| m.contains("to write")),
        "expected the plan summary to have been logged before the delete phase"
    );
}

/// Not run by default: exercises the real write pass against the actual
/// downloaded plates archive, writing to a disposable local folder rather
/// than a real USB drive. Reproduces "N plates failed to write" reports by
/// running the identical `extract_one` path against every member of a real
/// archive, so a failure here points at the archive or the local write path
/// rather than USB-specific flakiness. Run with
/// `cargo test --release --test job -- --ignored --nocapture real_archive`.
#[test]
#[ignore]
fn real_archive_extracts_every_member_without_error() {
    let home = std::env::var("HOME").unwrap_or_default();
    let candidates = [
        "US-Plates-2610.zip",
        "US-Plates-2609.zip",
        "US-Plates-2608.zip",
    ];
    let Some(zip_path) = candidates
        .iter()
        .map(|n| std::path::Path::new(&home).join("Downloads").join(n))
        .find(|p| p.exists())
    else {
        eprintln!("skipping: no real plates archive present under ~/Downloads");
        return;
    };
    println!("using {}", zip_path.display());

    let archive = scan::read_archive(&zip_path).unwrap();
    println!(
        "{} members, {} bytes",
        archive.members.len(),
        archive.total_bytes
    );

    let root = fixture("real-archive-extract");
    fs::create_dir_all(root.join("ChartData/Plates")).unwrap();

    let plan = job::Plan {
        drives: vec![drive::folder_target(&root)],
        aviation: None,
        obstacle: None,
        package: None,
        archive: Some(archive),
        strip_wrapper: false,
        verify: false,
        replace_old: false,
        cycle: None,
        full_rebuild: false,
    };

    let (tx, rx) = mpsc::channel();
    job::run(plan, tx, job::Cancel::new());
    let mut outcomes = Vec::new();
    for event in rx {
        match event {
            job::Event::Log { severity, message } if severity != job::Severity::Success => {
                println!("[{severity:?}] {message}")
            }
            job::Event::Finished(o) => outcomes = o,
            _ => {}
        }
    }
    match &outcomes[0].result {
        job::Outcome::Updated => println!("every member extracted cleanly"),
        other => panic!("extraction did not complete cleanly: {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// A structurally-full plates folder (FAT32's 65,536-entry directory cap,
// hit independently of how many free bytes the volume has)
// ---------------------------------------------------------------------------

/// A tmpfs mount with a tiny `nr_inodes` budget reproduces the real symptom
/// without needing a real FAT32 loop device: file creation fails with
/// `ENOSPC` while the byte budget (`size=`) is left enormous and untouched —
/// exactly what the real drives did. Requires passwordless `sudo mount`;
/// skipped, not failed, where that is not available.
struct TinyInodeMount {
    path: PathBuf,
    mounted: bool,
}

impl TinyInodeMount {
    fn new(name: &str, nr_inodes: u32) -> Option<Self> {
        if std::process::Command::new("sudo")
            .args(["-n", "true"])
            .status()
            .map(|s| !s.success())
            .unwrap_or(true)
        {
            return None;
        }
        let path = fixture(name);
        let status = std::process::Command::new("sudo")
            .args(["mount", "-t", "tmpfs", "-o"])
            .arg(format!(
                "size=256M,nr_inodes={nr_inodes},uid={},gid={},mode=0755",
                unsafe { libc_getuid() },
                unsafe { libc_getgid() },
            ))
            .arg("tmpfs")
            .arg(&path)
            .status()
            .ok()?;
        status.success().then_some(Self {
            path,
            mounted: true,
        })
    }
}

impl TinyInodeMount {
    /// What the kernel does to a FAT volume once it finds an inconsistency
    /// (`errors=remount-ro`).
    fn remount_read_only(&mut self) -> bool {
        std::process::Command::new("sudo")
            .args(["mount", "-o", "remount,ro"])
            .arg(&self.path)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
}

impl Drop for TinyInodeMount {
    fn drop(&mut self) {
        if self.mounted {
            let _ = std::process::Command::new("sudo")
                .args(["umount"])
                .arg(&self.path)
                .status();
        }
    }
}

extern "C" {
    #[link_name = "getuid"]
    fn libc_getuid() -> u32;
    #[link_name = "getgid"]
    fn libc_getgid() -> u32;
}

/// The real incident, reproduced on a real filesystem: a plates folder with
/// no free directory entries left at all (not a shortage of bytes — the
/// volume here has 256 MiB to spare) must still succeed, by evicting just
/// enough already-confirmed-obsolete plates (`to_delete`) to make room for
/// each new one as it's needed — never more, and never touching anything
/// that still has a use under its current name.
#[test]
fn a_structurally_full_plates_folder_still_completes_by_evicting_only_as_needed() {
    // 19 inodes total: root dir + ChartData + Plates + US leaves 15 for
    // files, so pre-fill it completely full with "old cycle" plates that
    // have no place in the new archive at all.
    let Some(mount) = TinyInodeMount::new("full-directory", 19) else {
        eprintln!("skipping: passwordless sudo mount not available");
        return;
    };
    let root = mount.path.join("DRIVE");
    let plates = root.join("ChartData/Plates/US");
    fs::create_dir_all(&plates).unwrap();

    let old_count =
        match (0..).find(|&i| fs::write(plates.join(format!("old_{i}.png")), b"x").is_err()) {
            Some(n) => n,
            None => panic!("expected the tiny inode budget to run out"),
        };
    assert!(
        old_count > 0,
        "the mount must start with room for at least one old plate to prove it's genuinely full, not empty"
    );

    // A couple of genuinely new names: these cannot be created without
    // evicting something first, since the directory has no free entries at
    // all (every inode is already an "old" plate). The archive itself lives
    // outside the constrained mount — it has already fully used up its tiny
    // inode budget on "old" plates by this point, so writing the zip there
    // would fail too.
    let zip_path = fixture("full-directory-archive").join("US-Plates-2608.zip");
    make_zip(
        &zip_path,
        &[
            "ChartData/Plates/US/new_a.png",
            "ChartData/Plates/US/new_b.png",
        ],
    );
    let archive = scan::read_archive(&zip_path).unwrap();

    let plan = job::Plan {
        drives: vec![drive::folder_target(&root)],
        aviation: None,
        obstacle: None,
        package: None,
        archive: Some(archive),
        strip_wrapper: false,
        verify: false,
        replace_old: false,
        cycle: None,
        full_rebuild: false,
    };

    let (outcomes, log) = run_and_log(plan);
    assert_eq!(
        outcomes[0].result,
        job::Outcome::Updated,
        "a structurally-full directory must not sink the whole run when safe room can be made"
    );
    assert!(plates.join("new_a.png").exists());
    assert!(plates.join("new_b.png").exists());
    assert!(
        log.iter().any(|m| m.contains("removed early to make room")),
        "no eviction was logged, but the folder could not have had room otherwise: {log:?}"
    );

    // Nothing that still matters was lost: the new cycle's own plates are
    // fully present, which is the actual safety property that matters here.
    let remaining = fs::read_dir(&plates).unwrap().count();
    assert!(
        remaining <= old_count + 2,
        "nothing beyond what was already there plus the two new plates should exist"
    );
}

// ---------------------------------------------------------------------------
// Plates that only changed name are moved, not rewritten
// ---------------------------------------------------------------------------

fn make_zip_with(path: &Path, members: &[(&str, &[u8])]) {
    let mut zip = zip::ZipWriter::new(File::create(path).unwrap());
    let opts: zip::write::FileOptions<()> = zip::write::FileOptions::default();
    for (name, bytes) in members {
        zip.start_file(*name, opts).unwrap();
        zip.write_all(bytes).unwrap();
    }
    zip.finish().unwrap();
}

/// Dynon's plate names carry the airport's row number, so between cycles
/// the same chart routinely turns up under another plate's old name — here
/// `a` and `b` trade places outright (a rename cycle, which a naive
/// in-place rename would corrupt), and `c` wants the same bytes as one of
/// them (only one plate can be moved into place; the other is written).
#[test]
fn plates_that_only_changed_name_are_moved_and_swaps_do_not_clobber_each_other() {
    let env = setup("moves");
    let plates = env.root.join("ChartData/Plates/US");
    let bytes_a = vec![b'A'; 5000];
    let bytes_b = vec![b'B'; 7000];

    let first = env.root.parent().unwrap().join("downloads/cycle1.zip");
    make_zip_with(
        &first,
        &[
            ("ChartData/Plates/US/a.png", &bytes_a),
            ("ChartData/Plates/US/b.png", &bytes_b),
        ],
    );
    let mut p = plan(&env);
    p.archive = Some(scan::read_archive(&first).unwrap());
    let (outcomes, _) = run_and_log(p);
    assert_eq!(outcomes[0].result, job::Outcome::Updated);

    let second = env.root.parent().unwrap().join("downloads/cycle2.zip");
    make_zip_with(
        &second,
        &[
            ("ChartData/Plates/US/a.png", &bytes_b),
            ("ChartData/Plates/US/b.png", &bytes_a),
            ("ChartData/Plates/US/c.png", &bytes_a),
        ],
    );
    let mut p = plan(&env);
    p.archive = Some(scan::read_archive(&second).unwrap());
    let (outcomes, log) = run_and_log(p);
    assert_eq!(outcomes[0].result, job::Outcome::Updated, "{log:?}");

    assert_eq!(fs::read(plates.join("a.png")).unwrap(), bytes_b);
    assert_eq!(fs::read(plates.join("b.png")).unwrap(), bytes_a);
    assert_eq!(fs::read(plates.join("c.png")).unwrap(), bytes_a);
    let summary = log
        .iter()
        .find(|m| m.contains("moved from another name"))
        .expect("no sync summary logged");
    assert!(
        summary.contains("2 moved from another name"),
        "got: {summary}"
    );
    assert!(summary.contains("1 to write"), "got: {summary}");
    let leftovers: Vec<_> = fs::read_dir(env.root.join("ChartData/Plates"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".dynon-move"))
        .collect();
    assert!(leftovers.is_empty(), "temporary move files left behind");

    // And the index still vouches for the moved plates: a third run with the
    // same archive finds everything unchanged without reading anything back.
    let mut p = plan(&env);
    p.archive = Some(scan::read_archive(&second).unwrap());
    let (_, log) = run_and_log(p);
    let summary = log.iter().find(|m| m.contains("unchanged")).unwrap();
    assert!(summary.contains("3 plates unchanged"), "got: {summary}");
    assert!(summary.contains("0 bytes read back"), "got: {summary}");
}

/// A full rebuild is for a drive suspected of corrupting what it holds, so
/// it never trusts the drive's existing bytes enough to move them.
#[test]
fn a_full_rebuild_never_moves_plates() {
    let env = setup("moves-full-rebuild");
    let bytes_a = vec![b'A'; 5000];
    let first = env.root.parent().unwrap().join("downloads/cycle1.zip");
    make_zip_with(&first, &[("ChartData/Plates/US/a.png", &bytes_a)]);
    let mut p = plan(&env);
    p.archive = Some(scan::read_archive(&first).unwrap());
    run_and_log(p);

    let second = env.root.parent().unwrap().join("downloads/cycle2.zip");
    make_zip_with(&second, &[("ChartData/Plates/US/z.png", &bytes_a)]);
    let mut p = plan(&env);
    p.archive = Some(scan::read_archive(&second).unwrap());
    p.full_rebuild = true;
    let (outcomes, log) = run_and_log(p);
    assert_eq!(outcomes[0].result, job::Outcome::Updated);
    let summary = log.iter().find(|m| m.contains("to write")).unwrap();
    assert!(summary.contains("0 moved"), "got: {summary}");
    assert!(summary.contains("1 to write"), "got: {summary}");
}

// ---------------------------------------------------------------------------
// A drive whose file system has gone read-only
// ---------------------------------------------------------------------------

/// What happened to a real stick: mounted read-write, then flipped to
/// read-only by the kernel after it found file-system errors. The run must
/// notice before changing anything, say the drive needs repairing, and not
/// treat it like an ordinary failure.
#[test]
fn a_drive_that_went_read_only_is_flagged_for_repair_before_anything_changes() {
    let Some(mut mount) = TinyInodeMount::new("went-read-only", 4096) else {
        eprintln!("skipping: passwordless sudo mount not available");
        return;
    };
    let root = mount.path.join("DRIVE");
    fs::create_dir_all(root.join("ChartData/Plates/US")).unwrap();
    fs::write(root.join("ChartData/Plates/US/old.png"), b"old").unwrap();
    let env = setup("went-read-only-src");
    let mut p = plan(&env);
    // Scanned while it was still writable…
    p.drives = vec![drive::folder_target(&root)];
    assert!(p.drives[0].writable);
    // …then the kernel remounts it read-only.
    assert!(mount.remount_read_only(), "could not remount read-only");

    let (outcomes, _) = run_and_log(p);
    assert!(outcomes[0].needs_repair, "got: {:?}", outcomes[0].result);
    match &outcomes[0].result {
        job::Outcome::Failed(reason) => {
            assert!(reason.contains("read-only"), "got: {reason}");
            assert!(
                reason.contains("Nothing on it was changed"),
                "got: {reason}"
            );
        }
        other => panic!("expected a failure, got {other:?}"),
    }
    assert!(root.join("ChartData/Plates/US/old.png").exists());
}
