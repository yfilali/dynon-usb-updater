//! What a drive actually needs free, as opposed to what the files add up to.
//!
//! Databases are the case where the gross figure (Σ sizes of everything
//! written) is wrong in the generous direction: `replace-old-databases`
//! deletes a superseded file before copying its replacement, so that copy
//! only needs the difference, not its full size.
//!
//! Plates are trickier, and this file pins both halves of the real incident:
//!
//! - `job::update_drive` writes every new or changed plate *before* deleting
//!   anything the new cycle has no use for (so an interruption never drops a
//!   plate the new cycle still needs), which means nothing already in
//!   `ChartData/Plates` is freed in time to offset the write pass. Crediting
//!   it anyway — assuming the net figure (`archive_total − existing`) is
//!   what the write pass needs — is the bug that shipped and failed two real,
//!   nearly-full drives (`a_nearly_full_drive_does_not_fit_a_similarly_sized_cycle`).
//! - But assuming the *whole* archive is net-new overcorrects just as badly:
//!   on a real cycle, most plates share their name with one already on the
//!   drive, and overwriting one of those in place costs only its growth, not
//!   its full size again. Without that name-matched accounting, the same two
//!   real drives were then refused an update that actually fit
//!   (`a_name_matched_cycle_needs_only_its_real_growth_not_the_full_archive`).

use dynon_usb_updater::drive::RootDatabase;
use dynon_usb_updater::scan::DupKind;
use dynon_usb_updater::space::{assess, plates_write_growth, Payload, PayloadFile, Supersedes};
use std::collections::HashMap;
use std::path::PathBuf;

const MB: u64 = 1024 * 1024;
const GB: u64 = 1024 * MB;

fn dup(name: &str, size: u64, kind: DupKind) -> RootDatabase {
    RootDatabase {
        name: name.into(),
        size,
        dup_kind: Some(kind),
        package: false,
    }
}

fn duc(name: &str, size: u64, is_database: bool) -> RootDatabase {
    RootDatabase {
        name: name.into(),
        size,
        dup_kind: None,
        package: is_database,
    }
}

fn copying(name: &str, size: u64, kind: DupKind) -> PayloadFile {
    PayloadFile {
        name: name.into(),
        bytes: size,
        supersedes: Supersedes::Dup(kind),
    }
}

fn databases(files: Vec<PayloadFile>) -> Payload {
    Payload {
        databases: files,
        archive_total: None,
        archive_members: None,
        replace_old: true,
    }
}

/// A plates payload with no name-matched data — the pessimistic fallback
/// path, used by every test in this file that is not specifically about
/// `plates_write_growth` itself.
fn plates(total: u64) -> Payload {
    Payload {
        databases: Vec::new(),
        archive_total: Some(total),
        archive_members: None,
        replace_old: true,
    }
}

/// The reported bug, at its simplest: a 300 MB database replacing last
/// cycle's 300 MB database needs no room of its own, but the gross figure
/// asked for the full 300 MB and refused drives that had plenty of space.
#[test]
fn replacing_a_database_costs_only_the_difference() {
    let payload = databases(vec![copying(
        "airmate_av_data_us_2608_013712.dup",
        300 * MB,
        DupKind::Aviation,
    )]);
    let root = [dup(
        "airmate_av_data_us_2607_013712.dup",
        300 * MB,
        DupKind::Aviation,
    )];

    let room = assess(&payload, &root, None, None);
    assert!(
        room.fits(60 * MB),
        "a same-size replacement should fit in a sliver of free space, needed {}",
        room.peak
    );
    assert_eq!(room.net, 0, "the drive ends up no fuller than it started");
    assert_eq!(room.freed, 300 * MB);
    assert!(
        !room.fits(0),
        "there is still a margin: nothing fits on a drive with nothing free"
    );
}

/// Half of the real incident: two real drives, 29 GB each, ~14 GB of last
/// cycle's plates, ~5.5 GB free. A 7.3 GB archive replacing a similar amount
/// of existing plates looks, net, like it should cost almost nothing — and an
/// earlier version of this function said exactly that (with no name-matched
/// data to say otherwise), so the pre-flight check said "fits" and both
/// drives ran out of space mid-write. Without a precise figure to fall back
/// on, the *pessimistic* answer must refuse this, not accept it.
#[test]
fn a_nearly_full_drive_does_not_fit_a_similarly_sized_cycle() {
    let payload = plates(7 * GB + 300 * MB);

    // As measured on the real drives: 14 GB of plates, 5.5 GB free — the
    // other ~9.5 GB of the 29 GB stick is root `.dup`/`.duc` files from past
    // cycles, irrelevant to this check.
    let existing_plates = 14 * GB;
    let free = 5 * GB + 500 * MB;
    let room = assess(&payload, &[], Some(existing_plates), None);

    assert!(
        !room.fits(free),
        "the real drives failed with exactly this shape of input; this must refuse it, not accept it"
    );
    // The eventual state is fine — plenty of room once the old plates are
    // gone — but that is `net`, not what the fits check may use.
    assert!(
        room.net < 0,
        "the cycle is smaller, so it ends up net negative"
    );
}

/// The other half of the real incident, and the reason a bare pessimistic
/// fallback is not the end of the story: on the same two drives, once the
/// archive's members are matched by name against what is actually on the
/// drive, the true additional space needed is far smaller than the archive's
/// gross size — because most plates share their name with one already there,
/// and overwriting one of those in place costs only its growth. This is the
/// exact shape of the drives once the precise accounting shipped: they do
/// fit, because most of the archive was never net-new to begin with.
#[test]
fn a_name_matched_cycle_needs_only_its_real_growth_not_the_full_archive() {
    // 17,714 plates already on the drive under the same name (real count,
    // from matching the actual archive against the actual drive), 5,356
    // genuinely new names. Modelled at a uniform per-plate size for clarity;
    // the real file sizes vary, but the growth arithmetic is per-byte,
    // so a uniform stand-in proves the same thing.
    const PLATE: u64 = 300 * 1024; // ~300 KiB, in the ballpark of a real plate
    let matched_names = 17_714u64;
    let new_names = 5_356u64;

    let mut existing = HashMap::new();
    let mut members = Vec::new();
    for i in 0..matched_names {
        let name = PathBuf::from(format!("US/matched_{i}.png"));
        existing.insert(name.clone(), PLATE);
        members.push((name, PLATE)); // same size: zero growth
    }
    for i in 0..new_names {
        members.push((PathBuf::from(format!("US/new_{i}.png")), PLATE));
    }

    let archive_total: u64 = members.iter().map(|(_, s)| s).sum();
    let growth = plates_write_growth(&members, &existing);

    assert_eq!(
        growth,
        new_names * PLATE,
        "matched names at the same size contribute nothing; only the new names do"
    );
    assert!(
        growth < archive_total / 2,
        "the whole point: growth ({growth}) should be far below the gross archive size ({archive_total})"
    );

    let payload = Payload {
        databases: Vec::new(),
        archive_total: Some(archive_total),
        archive_members: Some(members),
        replace_old: true,
    };
    let existing_total = matched_names * PLATE;
    let free = 5 * GB + 500 * MB;
    let room = assess(&payload, &[], Some(existing_total), Some(growth));

    assert!(
        room.fits(free),
        "needed {} but only ~1.6 GB of real growth should be required, well inside {free}",
        room.peak
    );
}

/// A plate whose new size is *smaller* than the one it replaces is not a
/// cost — `plates_write_growth` must floor at zero per member, not let a
/// shrink offset a different member's growth (that bookkeeping belongs to
/// `net`, computed separately, not to the peak).
#[test]
fn plates_write_growth_never_goes_negative_per_member() {
    let mut existing = HashMap::new();
    existing.insert(PathBuf::from("US/a.png"), 500 * 1024);
    existing.insert(PathBuf::from("US/b.png"), 100 * 1024);

    let members = vec![
        (PathBuf::from("US/a.png"), 100 * 1024), // shrank by 400 KiB
        (PathBuf::from("US/b.png"), 100 * 1024), // unchanged
        (PathBuf::from("US/c.png"), 50 * 1024),  // new
    ];

    let growth = plates_write_growth(&members, &existing);
    assert_eq!(
        growth,
        50 * 1024,
        "only the genuinely new member should count; the shrink must not go negative and offset it"
    );
}

/// An 11 GB plates archive onto a stick already holding a nearly identical
/// 11 GB of plates needs the full 11 GB free during the write pass — in the
/// absence of name-matched data — even though the drive will end up almost
/// exactly as full as it started; those are two different questions, and
/// only one of them is "does it fit".
#[test]
fn a_plates_archive_during_the_write_pass_costs_its_full_size_not_the_difference() {
    let payload = plates(11 * GB);

    let room = assess(&payload, &[], Some(10 * GB + 800 * MB), None);
    assert!(
        !room.fits(500 * MB),
        "500 MB free cannot hold an 11 GB write pass, however little it nets to afterward"
    );
    assert!(room.fits(11 * GB + 200 * MB));
    assert_eq!(
        room.net,
        224 * MB as i64,
        "the eventual difference is still small — just not what decides whether it fits"
    );
    assert!(!room.provisional);
}

/// A smaller new cycle ends up freeing space — but only after its own write
/// pass has already needed room for its full size, since nothing is deleted
/// until that finishes.
#[test]
fn a_smaller_cycle_still_needs_its_own_full_size_up_front() {
    let payload = plates(9 * GB);

    let room = assess(&payload, &[], Some(11 * GB), None);
    assert_eq!(room.net, -(2 * GB as i64));
    assert!(
        !room.fits(0),
        "the write pass alone needs 9 GB before anything is freed"
    );
    assert!(room.fits(9 * GB + 100 * MB));
}

/// The two phases do not share headroom. Databases are copied first, so
/// space the plates sync will later free (there is none yet — see above) is
/// not available to them — pooling the two lets a run pass the check and
/// then hit ENOSPC on the first copy.
#[test]
fn the_database_copy_cannot_spend_what_the_plates_sync_will_free() {
    let payload = Payload {
        databases: vec![copying(
            "airmate_av_data_us_2608_013712.dup",
            300 * MB,
            DupKind::Aviation,
        )],
        ..plates(6 * GB)
    };

    let room = assess(&payload, &[], Some(11 * GB), None);
    assert!(
        room.net < 0,
        "the run ends with the drive emptier: {}",
        room.net
    );
    assert!(
        !room.fits(6 * GB),
        "the database copy's 300 MB has to fit on top of the plates write pass's 6 GB"
    );
    assert!(room.fits(6 * GB + 400 * MB));
}

/// A database landing under a name the drive already uses is written to a
/// `.part` file and renamed over the old one, so both exist at once and the
/// copy needs its full size — the one case where the gross figure is right.
#[test]
fn a_database_replacing_its_own_name_still_needs_its_full_size() {
    let name = "airmate_av_data_us_2608_013712.dup";
    let payload = databases(vec![copying(name, 300 * MB, DupKind::Aviation)]);
    let room = assess(
        &payload,
        &[dup(name, 300 * MB, DupKind::Aviation)],
        None,
        None,
    );

    assert!(
        !room.fits(290 * MB),
        "the old copy is only freed by the rename at the end"
    );
    assert!(room.fits(320 * MB));
    assert_eq!(room.net, 0);
}

/// With `replace_old` off nothing is deleted, so nothing is reclaimed.
#[test]
fn nothing_is_reclaimed_when_old_databases_are_kept() {
    let payload = Payload {
        replace_old: false,
        ..databases(vec![copying(
            "airmate_av_data_us_2608_013712.dup",
            300 * MB,
            DupKind::Aviation,
        )])
    };
    let root = [dup(
        "airmate_av_data_us_2607_013712.dup",
        300 * MB,
        DupKind::Aviation,
    )];

    let room = assess(&payload, &root, None, None);
    assert!(!room.fits(290 * MB), "needed only {}", room.peak);
    assert_eq!(room.net, 300 * MB as i64);
    assert_eq!(room.freed, 0);
}

/// Credit is only given for what the run would really delete: an obstacle
/// database is not freed by copying an aviation one, and a firmware `.duc`
/// is never touched by a database package.
#[test]
fn only_the_files_the_run_would_delete_are_counted_as_reclaimable() {
    let payload = databases(vec![copying(
        "airmate_av_data_us_2608_013712.dup",
        300 * MB,
        DupKind::Aviation,
    )]);
    let root = [
        dup(
            "airmate_obstacle_data_us_2607_013712.dup",
            300 * MB,
            DupKind::Obstacle,
        ),
        duc("SkyView_16.4.4.duc", 300 * MB, false),
    ];

    let room = assess(&payload, &root, None, None);
    assert_eq!(room.freed, 0, "neither file is the aviation copy's to take");
    assert!(!room.fits(290 * MB));

    // A package copy, on the other hand, does retire a database package —
    // and still leaves the firmware alone.
    let package = Payload {
        databases: vec![PayloadFile {
            name: "FAA_av2608_ob2604.duc".into(),
            bytes: 300 * MB,
            supersedes: Supersedes::Package,
        }],
        archive_total: None,
        archive_members: None,
        replace_old: true,
    };
    let root = [
        duc("FAA_av2604_ob2601.duc", 300 * MB, true),
        duc("SkyView_16.4.4.duc", 500 * MB, false),
    ];
    let room = assess(&package, &root, None, None);
    assert_eq!(room.freed, 300 * MB, "only the old package is reclaimable");
    assert!(room.fits(60 * MB));
}

/// Until the plates folder has been measured there is no honest answer, so
/// the figure assumes the worst and the drive is marked unanswerable rather
/// than quietly reported as too small.
#[test]
fn an_unmeasured_plates_folder_is_provisional_and_pessimistic() {
    let payload = plates(11 * GB);

    let room = assess(&payload, &[], None, None);
    assert!(room.provisional);
    assert!(
        room.peak >= 11 * GB,
        "must not understate what it cannot see"
    );

    // Measuring only changes `net` (where the drive ends up); the peak
    // figure, absent name-matched data, never depended on it.
    let measured = assess(&payload, &[], Some(11 * GB), None);
    assert!(!measured.provisional);
    assert!(measured.peak >= 11 * GB);
}

/// An empty payload asks for nothing at all.
#[test]
fn nothing_to_copy_needs_no_room() {
    let room = assess(&Payload::default(), &[], Some(11 * GB), None);
    assert_eq!(room.peak, 0);
    assert_eq!(room.net, 0);
    assert!(room.fits(0));
}

/// The duration estimate is driven by bytes pushed through the drive, which
/// stays gross however little the net cost turns out to be.
#[test]
fn bytes_written_stays_gross() {
    let payload = Payload {
        databases: vec![copying("av.dup", 300 * MB, DupKind::Aviation)],
        ..plates(11 * GB)
    };
    assert_eq!(payload.bytes_written(), 300 * MB + 11 * GB);
}
