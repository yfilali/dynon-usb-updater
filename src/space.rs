//! What an update actually costs a drive in free space.
//!
//! It is computed per drive from what that drive is holding right now:
//!
//! * A database is copied through a `.part` file and renamed over the old one,
//!   so a same-named file's bytes come back only at the very end — the copy
//!   needs its full size free. Differently-named databases of the same kind
//!   are deleted *before* the copy (when `replace_old` is set), so their bytes
//!   are available to it.
//! * Plates are different: `job::update_drive` writes every new or changed
//!   plate *before* deleting anything the new cycle has no use for,
//!   specifically so an interrupted run never drops a plate the new cycle
//!   still needs (see that module for why). That means nothing currently in
//!   `ChartData/Plates` is freed until the write pass has already finished —
//!   crediting it against the write pass's requirement is exactly the bug
//!   that shipped once already and failed two real drives.
//!
//!   But assuming the *whole* archive is net-new overcorrects just as badly
//!   in the other direction: on a real cycle, most plates share their name
//!   with one already on the drive (the chart didn't change enough to earn a
//!   new hash-name — see `job` for why Dynon's naming makes that the normal
//!   case, not the exception) and overwriting one of those in place costs
//!   only the difference in size, not its full size again. So the true
//!   figure — `plates_write_growth` — is computed by matching the archive's
//!   members against what is actually on the drive by name: a name with no
//!   match is a full addition, a name that matches costs only its growth
//!   (never negative; a shrink is not a cost). No checksums needed, because
//!   disk usage depends only on sizes, never on whether the bytes inside
//!   changed. Without a name-matched measurement at hand — the UI card
//!   before its background scan lands, say — the safe fallback is the full
//!   archive size: pessimistic, but never wrong in the direction that lets
//!   an update start that cannot finish.
//!
//!   The *difference* against what's there — `archive_total − existing` — is
//!   a separate, smaller question: where the drive ends up once the run,
//!   cleanup pass included, has finished. That is `net`, used only for the
//!   "after this update" bar; it must never be used for the fits check,
//!   which needs the peak, not the destination.
//!
//! The two phases do not pool their headroom: databases are copied first, and
//! space the plates sync will later free (there is none, until it is done)
//! is not available while that happens. The requirement is the peak across
//! the run, not the sum or the final state.

use crate::drive::{Drive, RootDatabase};
use crate::scan::DupKind;
use std::collections::HashMap;
use std::path::PathBuf;

/// Slack for things byte arithmetic cannot see: cluster rounding on FAT (a
/// 4 KB plate occupies a whole 32 KB cluster, and a cycle with more, smaller
/// files than the last one loses real space to that), directory entries for
/// new folders, and the filesystem's own bookkeeping. One percent of what the
/// phase writes, never less than 8 MiB, and nothing at all for a phase that
/// writes nothing.
fn margin(written: u64) -> u64 {
    if written == 0 {
        0
    } else {
        (written / 100).max(8 * 1024 * 1024)
    }
}

/// Which files already on the drive a payload file retires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Supersedes {
    /// Other root `.dup` files classified as this kind.
    Dup(DupKind),
    /// Other root `.duc` files that really are database packages.
    Package,
}

/// What a run writes to one drive, stated independently of where it came
/// from, so the interface's pre-flight check and the engine's own check are
/// the same arithmetic over the same inputs.
#[derive(Debug, Clone, Default)]
pub struct Payload {
    pub databases: Vec<PayloadFile>,
    /// Uncompressed bytes of the plates archive, when one is included.
    pub archive_total: Option<u64>,
    /// Destination path and size of every archive member actually being
    /// synced (after wrapper-stripping) — present whenever `archive_total`
    /// is, used to compute the exact bytes the write pass adds instead of
    /// assuming the whole archive is net-new. Absent only when there is no
    /// archive at all.
    pub archive_members: Option<Vec<(PathBuf, u64)>>,
    /// Whether superseded databases are removed — the `replace-old-databases`
    /// preference. With it off, nothing is reclaimed from the drive root.
    pub replace_old: bool,
}

#[derive(Debug, Clone)]
pub struct PayloadFile {
    /// The name this file lands under on the drive.
    pub name: String,
    pub bytes: u64,
    pub supersedes: Supersedes,
}

impl Payload {
    /// Bytes written, regardless of what is freed. This is the figure a
    /// duration estimate wants — the drive has to push every one of them
    /// through, whatever the net effect on free space.
    pub fn bytes_written(&self) -> u64 {
        let databases: u64 = self.databases.iter().map(|f| f.bytes).sum();
        databases + self.archive_total.unwrap_or(0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Space {
    /// Free bytes the drive must have before the run starts: the high-water
    /// mark across the run, margin included.
    pub peak: u64,
    /// How much of the drive's used space this run adds — negative when the
    /// new cycle is smaller than the one being replaced. What the card's
    /// "after this update" bar should show.
    pub net: i64,
    /// Bytes the drive gets back by replacing what is already there. Purely
    /// for explaining a figure that would otherwise look impossible.
    pub freed: u64,
    /// True when the drive's plates folder has not been measured yet, so
    /// `peak` is the pessimistic figure that assumes nothing is reclaimable.
    /// The drive cannot be committed to in this state (UX spec §6.3).
    pub provisional: bool,
}

impl Space {
    pub fn fits(&self, free: u64) -> bool {
        self.peak <= free
    }
}

/// Exact bytes a write pass adds to a drive's plates folder: an archive
/// member with no same-named file already present costs its full size: one
/// that does have a match costs only its growth, which is never negative —
/// writing a smaller revision in place is not a cost, it is where part of
/// `net`'s eventual saving comes from.
pub fn plates_write_growth(members: &[(PathBuf, u64)], existing: &HashMap<PathBuf, u64>) -> u64 {
    members
        .iter()
        .map(|(name, size)| match existing.get(name) {
            Some(&old) => size.saturating_sub(old),
            None => *size,
        })
        .sum()
}

/// The space a payload needs on a drive. Precise when the payload carries
/// `archive_members` and the drive's plates folder has been measured;
/// otherwise falls back to assuming the whole archive is net-new, which is
/// always safe, just potentially pessimistic.
pub fn needed(payload: &Payload, drive: &Drive) -> Space {
    let plates_bytes = drive.plates.as_ref().map(|p| p.total_bytes);
    let plates_write_bytes = match (&payload.archive_members, &drive.plates) {
        (Some(members), Some(inventory)) => Some(plates_write_growth(members, &inventory.sizes)),
        _ => None,
    };
    assess(
        payload,
        &drive.root_databases,
        plates_bytes,
        plates_write_bytes,
    )
}

/// The arithmetic itself, over explicit inputs: the drive's root databases,
/// the measured size of its plates folder (`None` when it has not been
/// measured yet), and — when a caller has matched the archive's members
/// against what is on the drive — the exact bytes that match will add
/// (`None` falls back to the archive's full size). The engine re-reads all
/// of this at run time rather than trusting a measurement taken when the
/// drive was first scanned.
pub fn assess(
    payload: &Payload,
    root: &[RootDatabase],
    plates_bytes: Option<u64>,
    plates_write_bytes: Option<u64>,
) -> Space {
    let mut writing = 0i64;
    // Deleted before the copies, so the copies can use the space.
    let mut freed_early = 0i64;
    // Replaced by the rename that finishes a copy, so not available to it.
    let mut freed_late = 0i64;

    for file in &payload.databases {
        writing += file.bytes as i64;
        for existing in root {
            if existing.name == file.name {
                freed_late += existing.size as i64;
            } else if payload.replace_old && existing.superseded_by(file.supersedes) {
                freed_early += existing.size as i64;
            }
        }
    }

    let database_peak = writing - freed_early;
    let database_net = database_peak - freed_late;

    // `plates_peak` is what the write pass adds on top of whatever is
    // already in the plates folder — the archive's full size, full stop.
    // Nothing currently there is freed until the (later) delete pass, so it
    // is never available to offset this, regardless of how much of it the
    // new cycle is going to retire. `plates_net` is the different, smaller
    // question of where the drive ends up once the whole run — delete pass
    // included — has finished; it is for the "after this update" bar only
    // and must never feed into whether the run fits.
    let (plates_peak, plates_net, provisional) = match (payload.archive_total, plates_bytes) {
        (None, _) => (0i64, 0i64, false),
        (Some(archive), Some(on_drive)) => {
            // Precise when available; the archive's full size otherwise —
            // safe (never understates the requirement), just more
            // pessimistic than necessary until a name-matched figure lands.
            let peak = plates_write_bytes.unwrap_or(archive) as i64;
            (peak, archive as i64 - on_drive as i64, false)
        }
        // Not measured yet: the peak contribution falls back to the
        // archive's full size regardless (there is nothing to match it
        // against), but the *net* figure is pessimistic until it lands too —
        // assume the worst, which is that the folder is empty and every
        // plate is an addition.
        (Some(archive), None) => (archive as i64, archive as i64, true),
    };

    // Each phase carries its own slack, because slack is only consumed by the
    // phase that writes — charging a plates sync that deletes 2 GB more than
    // it writes for the margin of a database copy that is not happening would
    // refuse a drive that has room to spare.
    let database_slack = margin(payload.databases.iter().map(|f| f.bytes).sum()) as i64;
    let plates_slack = margin(payload.archive_total.unwrap_or(0)) as i64;

    // Phase one ends with `database_net` consumed, and phase two starts
    // there: the plates write pass adds `plates_peak` on top of that, and
    // only the later delete pass (not modelled here — it only ever reduces
    // usage from this point) brings the drive down to its final `net`.
    let peak = (database_peak + database_slack)
        .max(database_net + plates_peak + plates_slack)
        .max(0) as u64;
    let net = database_net + plates_net;
    let written = payload.bytes_written();

    Space {
        peak,
        net,
        freed: (written as i64 - net).max(0) as u64,
        provisional,
    }
}
