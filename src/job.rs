//! The update engine: copy, verify, erase, extract — off the main thread,
//! cancellable, with every failure isolated to the drive it happened on.

use crate::drive::{self, Drive, TargetKind};
use crate::manifest::{self, mtime_secs};
use crate::scan::{self, Archive, Cycle};
use crate::space::{self, Payload, PayloadFile, Supersedes};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const CHUNK: usize = 1 << 20;
/// What one deletion is "worth" in progress units. Deleting a file costs a
/// directory write, not its size, so charging it as bytes would make the bar
/// leap; this keeps it moving honestly during a long delete pass.
const DELETE_UNIT: u64 = 48 * 1024;
/// `errno` for "no space left on device" — the only reason
/// `create_with_room` ever reaches for an emergency eviction.
const ENOSPC: i32 = 28;
/// `errno` for "read-only file system". On a drive that started out writable
/// this is the kernel's verdict that the file system is damaged: FAT and exFAT
/// are mounted `errors=remount-ro`, so the first inconsistency they trip over
/// mid-run flips the whole volume read-only.
const EROFS: i32 = 30;
/// `errno` for an I/O error — the stick itself, or its file system, failing.
const EIO: i32 = 5;

/// Whether an error means the drive (not the archive, not this app) is broken
/// and nothing more should be attempted on it until it has been repaired.
fn drive_fault(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(EROFS) | Some(EIO))
}

/// What to tell the user about a drive that has stopped accepting writes.
fn fault_reason(e: &std::io::Error) -> String {
    if e.raw_os_error() == Some(EROFS) {
        "the drive switched itself to read-only — its file system has errors and needs repairing"
            .into()
    } else {
        format!(
            "the drive reported an input/output error — its file system may need repairing ({e})"
        )
    }
}

/// Map a write-side I/O error: a drive fault stops the drive outright, any
/// other error is an ordinary failure described by `what`.
fn write_error(e: std::io::Error, what: &str) -> StepError {
    if drive_fault(&e) {
        StepError::Damaged(fault_reason(&e))
    } else {
        StepError::Failed(format!("{what}: {e}"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Info,
    Success,
    Warning,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveState {
    Waiting,
    CopyingDatabases,
    CheckingCopies,
    /// Comparing the plates already on the drive against the archive.
    ComparingPlates,
    /// Removing plates the new cycle no longer contains.
    ErasingPlates,
    /// Writing plates that are new or have changed.
    ExtractingPlates,
    Finishing,
    Done,
    Failed,
    Skipped,
    Stopped,
}

#[derive(Debug, Clone)]
pub enum Event {
    /// Headline step and its detail line, for the running page.
    Step {
        step: String,
        detail: String,
    },
    /// Bytes written so far, against the planned total.
    Progress {
        done: u64,
        total: u64,
    },
    DriveState {
        drive: String,
        state: DriveState,
    },
    /// Per-drive detail line ("8,421 of 23,104 files"). With drives running
    /// concurrently there is no single global step, so each drive reports its
    /// own and the window composes the headline.
    DriveDetail {
        drive: String,
        detail: String,
    },
    Log {
        severity: Severity,
        message: String,
    },
    /// The first plate has been deleted: stopping now leaves the drive broken.
    PointOfNoReturn,
    Finished(Vec<DriveOutcome>),
}

#[derive(Debug, Clone)]
pub struct DriveOutcome {
    pub name: String,
    pub path: PathBuf,
    pub kind: TargetKind,
    pub result: Outcome,
    pub elapsed: Duration,
    pub plates_written: usize,
    pub cycle: Option<Cycle>,
    /// The drive's file system went read-only or reported I/O errors: the
    /// failure is the drive's, and repairing it is the way forward.
    pub needs_repair: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Updated,
    /// A plain-language sentence, ready to show.
    Failed(String),
    /// Never started, because the run was stopped first.
    Skipped,
    /// Stopped after the plates folder was already erased.
    Interrupted,
}

pub struct Plan {
    pub drives: Vec<Drive>,
    pub aviation: Option<PathBuf>,
    pub obstacle: Option<PathBuf>,
    /// A combined `.duc` database package, copied to the drive root as-is —
    /// that is Dynon's documented procedure, not something this app unpacks.
    pub package: Option<PathBuf>,
    pub archive: Option<Archive>,
    pub strip_wrapper: bool,
    pub verify: bool,
    pub replace_old: bool,
    pub cycle: Option<Cycle>,
    /// Rewrite every plate instead of syncing only what changed. Off by
    /// default; useful when a drive is suspected of holding corrupt files.
    pub full_rebuild: bool,
}

impl Plan {
    /// What this run writes to a single drive, in the form the space check
    /// wants. Sizes are read fresh: the files may have changed since the
    /// window last looked at them.
    pub fn payload(&self) -> Payload {
        let mut databases = Vec::new();
        for (source, supersedes) in [
            (&self.aviation, Supersedes::Dup(scan::DupKind::Aviation)),
            (&self.obstacle, Supersedes::Dup(scan::DupKind::Obstacle)),
            (&self.package, Supersedes::Package),
        ] {
            let Some(source) = source else { continue };
            databases.push(PayloadFile {
                name: source
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
                bytes: fs::metadata(source).map(|m| m.len()).unwrap_or(0),
                supersedes,
            });
        }
        Payload {
            databases,
            archive_total: self.archive.as_ref().map(|a| a.total_bytes),
            archive_members: self.archive.as_ref().map(|a| {
                a.members_stripped(self.strip_wrapper)
                    .iter()
                    .map(|m| (m.dest.clone(), m.size))
                    .collect()
            }),
            replace_old: self.replace_old,
        }
    }

    /// A first estimate of the work ahead, in arbitrary units that happen to be
    /// bytes. It is deliberately pessimistic — it assumes every plate has to be
    /// rewritten — and each drive corrects its own share downwards once it has
    /// compared what is already there.
    fn estimated_work(&self) -> u64 {
        let dbs: u64 = self.payload().databases.iter().map(|f| f.bytes).sum();
        let verify = if self.verify { dbs } else { 0 };
        let archive = self.archive.as_ref().map(|a| a.total_bytes).unwrap_or(0);
        let per_drive: u64 = self
            .drives
            .iter()
            .map(|d| dbs + verify + self.estimated_compare(d) + archive)
            .sum();
        per_drive.max(1)
    }

    /// Bytes the initial estimate assumes the compare pass reads off this
    /// drive. The pass usually reads far less than that — most plates are
    /// settled from the drive's index without being opened — so each drive
    /// hands the difference back once it knows (see `update_drive`).
    fn estimated_compare(&self, drive: &Drive) -> u64 {
        if self.archive.is_some() && !self.full_rebuild {
            drive.plates.as_ref().map(|p| p.total_bytes).unwrap_or(0)
        } else {
            0
        }
    }
}

/// Cancellation shared with the UI. `past_no_return` tells the window whether
/// stopping still costs the user anything.
#[derive(Clone, Default)]
pub struct Cancel {
    flag: Arc<AtomicBool>,
    past_no_return: Arc<AtomicBool>,
}

impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn request(&self) {
        self.flag.store(true, Ordering::SeqCst);
    }
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
    pub fn past_point_of_no_return(&self) -> bool {
        self.past_no_return.load(Ordering::SeqCst)
    }
    fn mark_no_return(&self) {
        self.past_no_return.store(true, Ordering::SeqCst);
    }
}

/// Progress shared by every drive thread. `total` is an estimate that firms up
/// once each drive has compared its plates, so it is adjustable rather than fixed.
#[derive(Default)]
struct Shared {
    done: AtomicU64,
    total: AtomicU64,
}

impl Shared {
    fn adjust_total(&self, delta: i64) {
        let current = self.total.load(Ordering::Relaxed) as i64;
        self.total
            .store((current + delta).max(1) as u64, Ordering::Relaxed);
    }
}

struct Ctx {
    tx: Sender<Event>,
    cancel: Cancel,
    shared: Arc<Shared>,
    drive: String,
    last_sent: Instant,
}

impl Ctx {
    fn send(&self, event: Event) {
        let _ = self.tx.send(event);
    }

    fn detail(&self, detail: impl Into<String>) {
        self.send(Event::DriveDetail {
            drive: self.drive.clone(),
            detail: detail.into(),
        });
    }

    fn state(&self, state: DriveState) {
        self.send(Event::DriveState {
            drive: self.drive.clone(),
            state,
        });
    }
    fn log(&self, severity: Severity, message: impl Into<String>) {
        self.send(Event::Log {
            severity,
            message: message.into(),
        });
    }
    fn bump(&mut self, units: u64) {
        let done = self.shared.done.fetch_add(units, Ordering::Relaxed) + units;
        if self.last_sent.elapsed() >= Duration::from_millis(100) {
            self.last_sent = Instant::now();
            self.send(Event::Progress {
                done,
                total: self.shared.total.load(Ordering::Relaxed),
            });
        }
    }

    fn flush_progress(&mut self) {
        self.last_sent = Instant::now() - Duration::from_secs(1);
        self.bump(0);
    }
    fn cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }
}

struct Stopped;

type Step<T> = Result<T, StepError>;

enum StepError {
    Stopped,
    Failed(String),
    /// The drive itself is failing (read-only remount, I/O errors). Stops the
    /// drive at once instead of trying the next plate, and asks for a repair.
    Damaged(String),
}

impl From<Stopped> for StepError {
    fn from(_: Stopped) -> Self {
        StepError::Stopped
    }
}

/// Run the plan. Blocks until every drive has finished; call it on a worker
/// thread. Drives are updated concurrently — they are independent devices, and
/// doing them one at a time doubled the wall time for no benefit.
pub fn run(plan: Plan, tx: Sender<Event>, cancel: Cancel) {
    let shared = Arc::new(Shared::default());
    shared.total.store(plan.estimated_work(), Ordering::Relaxed);

    let _ = tx.send(Event::Step {
        step: "Preparing…".into(),
        detail: format!("Checking {} drives", plan.drives.len()),
    });

    let plan = Arc::new(plan);
    let outcomes: Arc<Mutex<Vec<(usize, DriveOutcome)>>> = Arc::new(Mutex::new(Vec::new()));
    let mut handles = Vec::new();

    for (index, drive) in plan.drives.iter().cloned().enumerate() {
        let (tx, cancel, shared, plan, outcomes) = (
            tx.clone(),
            cancel.clone(),
            Arc::clone(&shared),
            Arc::clone(&plan),
            Arc::clone(&outcomes),
        );
        handles.push(std::thread::spawn(move || {
            let mut ctx = Ctx {
                tx,
                cancel,
                shared,
                drive: drive.name.clone(),
                last_sent: Instant::now() - Duration::from_secs(1),
            };
            let outcome = run_one_drive(&plan, &drive, &mut ctx);
            if let Ok(mut list) = outcomes.lock() {
                list.push((index, outcome));
            }
        }));
    }

    for handle in handles {
        let _ = handle.join();
    }

    let mut collected = outcomes.lock().map(|l| l.clone()).unwrap_or_default();
    collected.sort_by_key(|(index, _)| *index);
    let _ = tx.send(Event::Finished(
        collected.into_iter().map(|(_, outcome)| outcome).collect(),
    ));
}

fn run_one_drive(plan: &Plan, drive: &Drive, ctx: &mut Ctx) -> DriveOutcome {
    if ctx.cancelled() {
        ctx.state(DriveState::Skipped);
        return DriveOutcome {
            name: drive.name.clone(),
            path: drive.path.clone(),
            kind: drive.kind,
            result: Outcome::Skipped,
            elapsed: Duration::ZERO,
            plates_written: 0,
            cycle: None,
            needs_repair: false,
        };
    }

    let started = Instant::now();
    let mut plates_written = 0usize;
    let mut erased = false;
    let result = update_drive(plan, drive, ctx, &mut plates_written, &mut erased);

    let mut needs_repair = false;
    let (outcome, state) = match result {
        Ok(()) => {
            ctx.log(
                Severity::Success,
                format!(
                    "{}: {} plates written, Cycle {} installed",
                    drive.name,
                    group(plates_written as u64),
                    plan.cycle.map(|c| c.label()).unwrap_or_default()
                ),
            );
            (Outcome::Updated, DriveState::Done)
        }
        Err(StepError::Stopped) if erased => {
            ctx.log(
                Severity::Error,
                format!("{}: stopped — plates folder is incomplete", drive.name),
            );
            (Outcome::Interrupted, DriveState::Stopped)
        }
        Err(StepError::Stopped) => {
            ctx.log(
                Severity::Warning,
                format!("{}: stopped before anything was changed", drive.name),
            );
            (Outcome::Skipped, DriveState::Stopped)
        }
        Err(StepError::Failed(reason)) => {
            ctx.log(Severity::Error, format!("{}: {reason}", drive.name));
            (Outcome::Failed(reason), DriveState::Failed)
        }
        Err(StepError::Damaged(reason)) => {
            needs_repair = true;
            let reason = if erased {
                format!("{reason}. Its plates folder is incomplete — repair the drive, then run the update again")
            } else {
                format!("{reason}. Nothing on it was changed")
            };
            ctx.log(Severity::Error, format!("{}: {reason}", drive.name));
            (Outcome::Failed(reason), DriveState::Failed)
        }
    };

    ctx.state(state);
    ctx.flush_progress();
    DriveOutcome {
        name: drive.name.clone(),
        path: drive.path.clone(),
        kind: drive.kind,
        result: outcome,
        elapsed: started.elapsed(),
        plates_written,
        cycle: plan.cycle,
        needs_repair,
    }
}

fn update_drive(
    plan: &Plan,
    drive: &Drive,
    ctx: &mut Ctx,
    plates_written: &mut usize,
    erased: &mut bool,
) -> Step<()> {
    ctx.send(Event::DriveState {
        drive: drive.name.clone(),
        state: DriveState::CopyingDatabases,
    });

    // Allocated once and reused for every file this drive touches — a plates
    // archive can hold 23,000+ tiny members, and a fresh `vec![0u8; CHUNK]`
    // per member (a 1 MiB allocation each time) was measured to make
    // extraction pathologically slow under sandboxed/containerized syscall
    // interception, where each mmap/munmap round-trip carries real overhead.
    let mut buffer = vec![0u8; CHUNK];

    // The space check, re-done here against what the drive holds *now* rather
    // than what it held when the window last scanned it — and precisely,
    // not pessimistically: a plate archive member with no same-named file
    // already on the drive needs its full size, but one that does only needs
    // its growth, which is normally most of the archive on a real cycle (see
    // `space` for why assuming every byte is net-new both under- and
    // over-reacts to the wrong things).
    //
    // The plates folder is walked exactly once per run, here, and the same
    // listing feeds both this check and the compare pass below: walking
    // 23,000 files on a USB stick takes real time, and doing it twice (once
    // to size, once to compare) doubled that wait for nothing. Nothing in the
    // plates folder changes between here and the compare — the database
    // phase in between only touches the drive root. A listing that could not
    // be completed stops the drive now, before anything at all is written.
    if !drive.writable {
        return Err(StepError::Failed(
            "the drive stopped accepting writes".into(),
        ));
    }
    probe_writable(&drive.path)?;

    let payload = plan.payload();
    let plates_dir = drive.plates_dir();
    let mut existing: Vec<OnDrive> = Vec::new();
    if plan.archive.is_some() {
        ctx.detail("Reading the plates already on the drive");
        if !collect_files(&plates_dir, &plates_dir, &mut existing) {
            return Err(StepError::Failed(
                "could not fully read the plates already on the drive — nothing was changed".into(),
            ));
        }
    }
    let inventory: Option<HashMap<PathBuf, u64>> = plan.archive.as_ref().map(|_| {
        existing
            .iter()
            .map(|f| (f.relative.clone(), f.size))
            .collect()
    });
    let plates_bytes = plan
        .archive
        .as_ref()
        .map(|_| existing.iter().map(|f| f.size).sum::<u64>());
    let plates_write_bytes = match (&payload.archive_members, &inventory) {
        (Some(members), Some(sizes)) => Some(space::plates_write_growth(members, sizes)),
        _ => None,
    };
    let required = space::assess(
        &payload,
        &drive::root_databases(&drive.path),
        plates_bytes,
        plates_write_bytes,
    );
    // Free space as it is now, not as it was when the window scanned the
    // drive — but never more than the scan saw, so a stale figure can only
    // make this check stricter, never let through a run that cannot fit.
    let free = drive::free_space(&drive.path)
        .map(|now| now.min(drive.free))
        .unwrap_or(drive.free);
    if !required.fits(free) {
        return Err(StepError::Failed(format!(
            "ran out of space — needs {} free, and after replacing what is already there only {} is available",
            size(required.peak),
            size(free)
        )));
    }
    ctx.log(
        Severity::Info,
        format!(
            "{}: writing {}, of which {} replaces what is already there — needs {} of the {} free",
            drive.name,
            size(payload.bytes_written()),
            size(required.freed),
            size(required.peak),
            size(free)
        ),
    );

    // 1. databases
    for (kind, source) in [
        (scan::DupKind::Aviation, &plan.aviation),
        (scan::DupKind::Obstacle, &plan.obstacle),
    ] {
        let Some(source) = source else { continue };
        let file_name = source
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let label = if kind == scan::DupKind::Aviation {
            "aviation"
        } else {
            "obstacle"
        };

        if plan.replace_old {
            remove_old_databases(drive, kind, &file_name, ctx);
        }

        ctx.detail(format!("Copying the {label} database"));
        let dest = drive.path.join(&file_name);
        copy_verified(source, &dest, ctx, &mut buffer)?;
        ctx.log(
            Severity::Success,
            format!("{}: copied {file_name}", drive.name),
        );

        if plan.verify {
            ctx.send(Event::DriveState {
                drive: drive.name.clone(),
                state: DriveState::CheckingCopies,
            });
            ctx.detail("Comparing checksums");
            let want = digest(source, ctx, &mut buffer)?;
            let got = digest(&dest, ctx, &mut buffer)?;
            ctx.bump(fs::metadata(source).map(|m| m.len()).unwrap_or(0));
            if want != got {
                let _ = fs::remove_file(&dest);
                return Err(StepError::Failed(format!(
                    "the copy of {file_name} did not match the original. Nothing was left half-written"
                )));
            }
            ctx.log(
                Severity::Success,
                format!("{}: checksum matches", drive.name),
            );
        }
    }

    // 1b. the combined `.duc` database package, copied whole — Dynon's own
    // documented procedure is to place the package on the drive as-is, not
    // to unpack it.
    if let Some(package) = &plan.package {
        let file_name = package
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();

        if plan.replace_old {
            remove_old_packages(drive, &file_name, ctx);
        }

        ctx.detail("Copying the database package");
        let dest = drive.path.join(&file_name);
        copy_verified(package, &dest, ctx, &mut buffer)?;
        ctx.log(
            Severity::Success,
            format!("{}: copied {file_name}", drive.name),
        );

        if plan.verify {
            ctx.send(Event::DriveState {
                drive: drive.name.clone(),
                state: DriveState::CheckingCopies,
            });
            ctx.detail("Comparing checksums");
            let want = digest(package, ctx, &mut buffer)?;
            let got = digest(&dest, ctx, &mut buffer)?;
            ctx.bump(fs::metadata(package).map(|m| m.len()).unwrap_or(0));
            if want != got {
                let _ = fs::remove_file(&dest);
                return Err(StepError::Failed(format!(
                    "the copy of {file_name} did not match the original. Nothing was left half-written"
                )));
            }
            ctx.log(
                Severity::Success,
                format!("{}: checksum matches", drive.name),
            );
        }
    }

    // 2. plates — a sync, not a wipe.
    //
    // The old approach erased ChartData/Plates and unpacked the whole archive.
    // On a real cycle that is 27,000 deletes and 23,000 writes of which the
    // overwhelming majority are byte-identical to what was already there. It
    // also meant that stopping part-way left the drive with no plates at all.
    //
    // Instead: compare what is on the drive against the archive's central
    // directory, then write only what is new or changed and delete only what
    // the new cycle no longer contains.
    //
    // The comparison itself has to be cheap, or it just moves the cost: a
    // size mismatch (free, from the directory entry we already read) settles
    // most changed plates, and a CRC-32 against the one the archive already
    // stores settles the rest — but that means reading the file off the
    // drive, and reading 10 GB off a USB stick before writing anything is
    // most of a cycle's wall time. So each sync leaves an index behind
    // (`manifest`) recording the size, timestamp and CRC of every plate it
    // left on the drive; a plate whose size and timestamp still match is
    // settled from its directory entry alone. First run on a drive, or one
    // whose index is missing or stale, falls back to reading.
    if let Some(archive) = &plan.archive {
        let members = archive.members_stripped(plan.strip_wrapper);

        let wanted: HashMap<PathBuf, (usize, u64, u32)> = members
            .iter()
            .map(|m| (m.dest.clone(), (m.index, m.size, m.crc32)))
            .collect();

        let mut to_write: Vec<&crate::scan::Member> = Vec::new();
        let mut to_delete: VecDeque<PathBuf> = VecDeque::new();
        let mut unchanged = 0usize;
        // Plates settled without opening them, and bytes actually read back.
        let mut settled_from_index = 0usize;
        let mut compare_read = 0u64;
        // Size and timestamp of each plate the compare pass found already
        // correct, so the new index does not have to stat them again.
        let mut known: HashMap<PathBuf, (u64, u64)> = HashMap::new();
        // Plates already on the drive under a name that does not hold them
        // in the new cycle, whose bytes are known (from the index, or read
        // during the compare) — candidates to be moved instead of rewritten.
        let mut movable: HashMap<(u64, u32), Vec<(PathBuf, u64)>> = HashMap::new();
        let mut moves: Vec<(PathBuf, &crate::scan::Member)> = Vec::new();

        if plan.full_rebuild {
            // Every plate is rewritten, so the only deletions are the ones the
            // new cycle has no home for; the rest are overwritten in place.
            to_write.extend(members.iter());
            to_delete.extend(
                existing
                    .into_iter()
                    .map(|f| f.relative)
                    .filter(|relative| !wanted.contains_key(relative)),
            );
        } else {
            ctx.state(DriveState::ComparingPlates);
            ctx.detail("Checking plates already on the drive");

            let index = manifest::load(&manifest::path(&plates_dir));
            let existing_total = existing.len();
            let mut up_to_date: HashMap<PathBuf, bool> = HashMap::new();

            for (n, file) in existing.iter().enumerate() {
                if ctx.cancelled() {
                    return Err(StepError::Stopped);
                }
                if n % 256 == 0 {
                    ctx.detail(format!(
                        "Checked {} of {} plates",
                        group(n as u64),
                        group(existing_total as u64)
                    ));
                }
                let recorded = index.crc32_if_untouched(&file.relative, file.size, file.mtime);
                // What this file's bytes are, when that is known without
                // having to read it purely to find out.
                let mut content: Option<u32> = recorded;
                match wanted.get(&file.relative) {
                    // The new cycle does not have this plate at all.
                    None => to_delete.push_back(file.relative.clone()),
                    Some(&(_, size, crc)) => {
                        let identical = if file.size != size {
                            false
                        } else if let Some(recorded) = recorded {
                            settled_from_index += 1;
                            recorded == crc
                        } else {
                            compare_read += file.size;
                            content =
                                file_crc32(&plates_dir.join(&file.relative), ctx, &mut buffer);
                            content == Some(crc)
                        };
                        up_to_date.insert(file.relative.clone(), identical);
                        if identical {
                            unchanged += 1;
                            // Already verified this run, so the new index can
                            // reuse what the directory entry said.
                            known.insert(file.relative.clone(), (file.size, file.mtime));
                            continue;
                        }
                    }
                }
                // Not needed under its own name: its bytes may still be
                // wanted under another one.
                if let Some(crc) = content {
                    movable
                        .entry((file.size, crc))
                        .or_default()
                        .push((file.relative.clone(), file.mtime));
                }
            }

            // Anything the drive does not already have byte-for-byte under
            // its new name: moved from another name when the same bytes are
            // already on the drive, written otherwise.
            //
            // Plate names are not stable across cycles — they carry the
            // airport's row number in Dynon's database, which shifts whenever
            // an airport is added or dropped ahead of it, and page numbers
            // that shift as the Chart Supplement reflows. Measured across one
            // real two-cycle step, about 15% of the new cycle's plates were
            // byte-identical to a plate already on the drive under another
            // name; a rename costs a directory entry instead of a full write.
            for member in members
                .iter()
                .filter(|m| !up_to_date.get(&m.dest).copied().unwrap_or(false))
            {
                let source = movable
                    .get_mut(&(member.size, member.crc32))
                    .and_then(|sources| sources.pop());
                match source {
                    Some((relative, mtime)) => {
                        known.insert(member.dest.clone(), (member.size, mtime));
                        moves.push((relative, member));
                    }
                    None => to_write.push(member),
                }
            }
            // A moved plate no longer exists under its old name, so it is no
            // longer something to delete — or to evict for room.
            let moved_from: std::collections::HashSet<&PathBuf> =
                moves.iter().map(|(from, _)| from).collect();
            to_delete.retain(|relative| !moved_from.contains(relative));
        }

        // Now that the real work is known, correct this drive's share of the
        // estimate. It assumed every plate would be rewritten, and that the
        // compare pass would have to read every plate already on the drive.
        let write_bytes: u64 = to_write.iter().map(|m| m.size).sum();
        let delete_units = (to_delete.len() + moves.len()) as u64 * DELETE_UNIT;
        ctx.shared.adjust_total(
            (write_bytes + delete_units + compare_read) as i64
                - (archive.total_bytes + plan.estimated_compare(drive)) as i64,
        );
        ctx.log(
            Severity::Info,
            format!(
                "{}: {} plates unchanged, {} moved from another name, {} to write, {} to remove{}",
                drive.name,
                group(unchanged as u64),
                group(moves.len() as u64),
                group(to_write.len() as u64),
                group(to_delete.len() as u64),
                if settled_from_index > 0 {
                    format!(
                        " ({} checked from the drive's index, {} read back)",
                        group(settled_from_index as u64),
                        size(compare_read)
                    )
                } else {
                    String::new()
                }
            ),
        );

        // Moves first: they are directory operations, nearly free, and
        // every one of them is a plate the write pass no longer has to write.
        // Each source is staged under a temporary name before any is moved
        // into place, because names chain — this cycle's A is last cycle's B,
        // whose own new name is last cycle's C — and moving straight into a
        // name could overwrite bytes another move still needs.
        if !moves.is_empty() {
            ctx.state(DriveState::ExtractingPlates);
            if !*erased {
                *erased = true;
                ctx.cancel.mark_no_return();
                ctx.send(Event::PointOfNoReturn);
            }
            ctx.detail(format!(
                "Moving {} plates to their new names",
                group(moves.len() as u64)
            ));
            let placed = apply_moves(&plates_dir, &moves)?;
            ctx.bump(moves.len() as u64 * DELETE_UNIT);
            for (index, (from, member)) in moves.iter().enumerate() {
                if placed[index] {
                    *plates_written += 1;
                } else {
                    // Could not be moved (an ordinary error, not a failing
                    // drive): fall back to writing it, and if the source is
                    // still sitting under its old name, delete it as before.
                    known.remove(&member.dest);
                    to_write.push(*member);
                    if plates_dir.join(from).exists() {
                        to_delete.push_back(from.clone());
                    }
                }
            }
        }

        // Written before anything is deleted. Plate names shift every cycle
        // (they carry the airport's row number, see above), so a chart that
        // was merely revised — not discontinued — usually lands under a
        // different filename: on a real AIRAC cycle roughly half of
        // `to_delete` is charts like that, not genuine drops. Deleting first would mean an interruption could
        // leave the drive missing plates the new cycle still needs, for as
        // long as it takes the write pass — which hasn't even started yet —
        // to catch up. Writing first means the worst an interruption leaves
        // behind is some already-superseded junk still sitting there, which
        // is exactly what the next run's compare pass cleans up anyway.
        if !to_write.is_empty() {
            ctx.state(DriveState::ExtractingPlates);
            // The first plate write is the point of no return: once any file
            // under Plates has been added or overwritten, the folder no
            // longer matches what was last fully installed.
            if !*erased {
                *erased = true;
                ctx.cancel.mark_no_return();
                ctx.send(Event::PointOfNoReturn);
            }
            let file = File::open(&archive.path).map_err(|_| {
                StepError::Failed(
                    "the plates archive was changed while the update was running".into(),
                )
            })?;
            let mut zip = zip::ZipArchive::new(file).map_err(|_| {
                StepError::Failed(
                    "the plates archive was changed while the update was running".into(),
                )
            })?;

            let total = to_write.len();
            let mut unreadable = 0usize;
            // How many `to_delete` entries got removed early to make room
            // for a new file, rather than in the normal cleanup pass below.
            let mut evicted_early = 0usize;
            // The real reason, kept rather than discarded: "unreadable
            // archive member" (the zip is damaged or changed underneath us)
            // and "the drive reported a write error" (the USB stick is the
            // problem, not the archive) look identical from the outside —
            // a bare failure count — but need very different responses from
            // whoever reads the log.
            let mut first_failure: Option<(PathBuf, String)> = None;
            for (n, member) in to_write.iter().enumerate() {
                if ctx.cancelled() {
                    return Err(StepError::Stopped);
                }
                if n % 64 == 0 {
                    ctx.detail(format!(
                        "Wrote {} of {} plates",
                        group(n as u64),
                        group(total as u64)
                    ));
                }
                let target = plates_dir.join(&member.dest);
                if let Some(parent) = target.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let before = evicted_early;
                let result = match create_with_room(
                    &target,
                    &plates_dir,
                    &mut to_delete,
                    &mut evicted_early,
                ) {
                    Ok(mut output) => {
                        extract_one(&mut zip, member.index, &mut output, ctx, &mut buffer)
                    }
                    Err(e) => Err(write_error(e, "the drive reported a write error")),
                };
                if evicted_early > before {
                    ctx.log(
                        Severity::Warning,
                        format!(
                            "{}: {} plate{} removed early to make room — {}'s folder has no space left in its directory table, independent of free bytes on the drive",
                            drive.name,
                            evicted_early - before,
                            if evicted_early - before == 1 { "" } else { "s" },
                            member.dest.display(),
                        ),
                    );
                }
                match result {
                    Ok(()) => *plates_written += 1,
                    Err(StepError::Stopped) => return Err(StepError::Stopped),
                    // The drive itself has failed: every later plate would
                    // fail the same way, so stop here rather than grind
                    // through thousands of doomed writes.
                    Err(StepError::Damaged(reason)) => return Err(StepError::Damaged(reason)),
                    Err(StepError::Failed(reason)) => {
                        if unreadable < 5 {
                            ctx.log(
                                Severity::Warning,
                                format!("{}: {}: {reason}", drive.name, member.dest.display()),
                            );
                        }
                        if first_failure.is_none() {
                            first_failure = Some((member.dest.clone(), reason));
                        }
                        unreadable += 1;
                        if unreadable * 100 > total {
                            let (path, reason) = first_failure.expect("just set above");
                            return Err(StepError::Failed(format!(
                                "{unreadable} plates failed to write — {}: {reason}",
                                path.display()
                            )));
                        }
                    }
                }
            }
            if evicted_early > 0 {
                ctx.log(
                    Severity::Warning,
                    format!(
                        "{}: {} plate{} the new cycle has no use for under any name were removed early, \
                         to make room for new ones — its plates folder has been carrying more cycles' \
                         worth of files than it should for a while",
                        drive.name,
                        group(evicted_early as u64),
                        if evicted_early == 1 { "" } else { "s" },
                    ),
                );
            }
            if unreadable > 0 {
                let (path, reason) = first_failure.expect("unreadable > 0 implies it was set");
                ctx.log(
                    Severity::Warning,
                    format!(
                        "{}: {unreadable} plates failed to write{} — first was {}: {reason}",
                        drive.name,
                        if unreadable > 5 {
                            format!(" ({} more not shown above)", unreadable - 5)
                        } else {
                            String::new()
                        },
                        path.display(),
                    ),
                );
            }
        }

        // Only now: every plate the new cycle needs is already on the drive,
        // so what is left in `to_delete` is genuinely surplus — either a
        // chart this cycle dropped outright, or the stale, now-superseded
        // name of one that was revised. Nothing the new cycle depends on is
        // at risk if this gets interrupted.
        if !to_delete.is_empty() {
            ctx.state(DriveState::ErasingPlates);
            // Normally already set by the write pass above; only a run with
            // nothing to write (everything unchanged, purely cleaning up
            // discontinued plates) reaches here with it still unset.
            if !*erased {
                *erased = true;
                ctx.cancel.mark_no_return();
                ctx.send(Event::PointOfNoReturn);
            }
            let total = to_delete.len();
            for (n, relative) in to_delete.iter().enumerate() {
                if ctx.cancelled() {
                    return Err(StepError::Stopped);
                }
                let _ = fs::remove_file(plates_dir.join(relative));
                ctx.bump(DELETE_UNIT);
                if n % 128 == 0 {
                    ctx.detail(format!(
                        "Removed {} of {} old plates",
                        group(n as u64),
                        group(total as u64)
                    ));
                }
            }
            ctx.log(
                Severity::Warning,
                format!(
                    "{}: removed {} plates the new cycle does not contain",
                    drive.name,
                    group(total as u64)
                ),
            );
        }

        prune_empty_dirs(&plates_dir);
        *plates_written += unchanged;

        // Leave an index of what the folder now holds, so the next cycle can
        // settle most of these plates from their directory entries instead of
        // reading every one of them back off the drive. Only reached when the
        // sync ran to completion: a stopped or failed run leaves the previous
        // index alone, which is safe because an entry is trusted only while
        // both the size and the timestamp still match it, and anything this
        // run rewrote now carries a newer timestamp.
        write_index(&plates_dir, &members, &known, ctx, &drive.name);
    }

    ctx.send(Event::DriveState {
        drive: drive.name.clone(),
        state: DriveState::Finishing,
    });
    ctx.detail("Finishing — do not unplug the drive");
    sync_dir(&drive.path);
    Ok(())
}

fn remove_old_databases(drive: &Drive, kind: scan::DupKind, keep: &str, ctx: &Ctx) {
    let Ok(entries) = fs::read_dir(&drive.path) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.to_ascii_lowercase().ends_with(".dup") || name == keep {
            continue;
        }
        if scan::classify(&name) != kind {
            continue;
        }
        if fs::remove_file(entry.path()).is_ok() {
            ctx.log(Severity::Info, format!("{}: removed {name}", drive.name));
        }
    }
}

/// Retire `.duc` database packages the new one supersedes. Only a package
/// that itself parses as a database package (via `scan::read_package`) is
/// touched — an unrelated `.duc`, such as a firmware update, never is.
fn remove_old_packages(drive: &Drive, keep: &str, ctx: &Ctx) {
    let Ok(entries) = fs::read_dir(&drive.path) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.to_ascii_lowercase().ends_with(".duc") || name == keep {
            continue;
        }
        if scan::read_package(&entry.path()).is_none() {
            continue;
        }
        if fs::remove_file(entry.path()).is_ok() {
            ctx.log(Severity::Info, format!("{}: removed {name}", drive.name));
        }
    }
}

/// Carry out `moves` (old relative path → member whose destination it
/// becomes) in two passes through temporary names, so a chain or cycle of
/// renames never overwrites a file another move has yet to take. Returns,
/// per move, whether the plate is now in place; a move that hit an ordinary
/// error is reported as not placed, for the caller to write instead. A drive
/// fault stops everything.
fn apply_moves(plates_dir: &Path, moves: &[(PathBuf, &crate::scan::Member)]) -> Step<Vec<bool>> {
    let staged_name = |i: usize| plates_dir.join(format!(".dynon-move-{i}.tmp"));
    let mut staged = vec![false; moves.len()];
    for (i, (from, _)) in moves.iter().enumerate() {
        match fs::rename(plates_dir.join(from), staged_name(i)) {
            Ok(()) => staged[i] = true,
            Err(e) if drive_fault(&e) => return Err(StepError::Damaged(fault_reason(&e))),
            Err(_) => {}
        }
    }
    let mut placed = vec![false; moves.len()];
    for (i, (_, member)) in moves.iter().enumerate() {
        if !staged[i] {
            continue;
        }
        let target = plates_dir.join(&member.dest);
        if let Some(parent) = target.parent() {
            let _ = fs::create_dir_all(parent);
        }
        match fs::rename(staged_name(i), &target) {
            Ok(()) => placed[i] = true,
            Err(e) if drive_fault(&e) => return Err(StepError::Damaged(fault_reason(&e))),
            Err(_) => {
                let _ = fs::remove_file(staged_name(i));
            }
        }
    }
    Ok(placed)
}

/// Prove the drive takes writes before anything on it is changed: a drive
/// whose file system was already flagged by the kernel can be mounted
/// read-write and still refuse its first write, and finding that out here
/// costs nothing, while finding it out mid-sync leaves a half-updated drive.
fn probe_writable(root: &Path) -> Step<()> {
    let probe = root.join(".dynon-write-test");
    let result = (|| -> std::io::Result<()> {
        let mut file = File::create(&probe)?;
        file.write_all(&[0u8; 4096])?;
        file.sync_all()?;
        drop(file);
        fs::remove_file(&probe)
    })();
    match result {
        Ok(()) => Ok(()),
        // A full drive is not a broken one: whether the run fits is the
        // space check's question, and the sync can make room as it goes.
        Err(e) if e.raw_os_error() == Some(ENOSPC) => {
            let _ = fs::remove_file(&probe);
            Ok(())
        }
        Err(e) => {
            let _ = fs::remove_file(&probe);
            Err(write_error(e, "the drive could not be written to"))
        }
    }
}

/// Write through a `.part` file and rename, so an interrupted copy never
/// leaves a half-written file under the real name.
fn copy_verified(source: &Path, dest: &Path, ctx: &mut Ctx, buffer: &mut [u8]) -> Step<()> {
    let part = dest.with_extension("part");
    let mut input = File::open(source)
        .map_err(|e| StepError::Failed(format!("could not read {}: {e}", source.display())))?;
    let mut output =
        File::create(&part).map_err(|e| write_error(e, "could not write to the drive"))?;
    loop {
        if ctx.cancelled() {
            let _ = fs::remove_file(&part);
            return Err(StepError::Stopped);
        }
        let read = input
            .read(buffer)
            .map_err(|e| StepError::Failed(format!("read error: {e}")))?;
        if read == 0 {
            break;
        }
        output
            .write_all(&buffer[..read])
            .map_err(|e| write_error(e, "the drive reported a write error"))?;
        ctx.bump(read as u64);
    }
    output.flush().ok();
    output
        .sync_all()
        .map_err(|e| write_error(e, "the drive reported a write error"))?;
    drop(output);
    fs::rename(&part, dest).map_err(|e| write_error(e, "could not finish writing"))?;
    Ok(())
}

fn extract_one(
    zip: &mut zip::ZipArchive<File>,
    index: usize,
    output: &mut File,
    ctx: &mut Ctx,
    buffer: &mut [u8],
) -> Step<()> {
    let mut entry = zip
        .by_index(index)
        .map_err(|e| StepError::Failed(format!("unreadable archive member: {e}")))?;
    loop {
        if ctx.cancelled() {
            return Err(StepError::Stopped);
        }
        let read = entry
            .read(buffer)
            .map_err(|e| StepError::Failed(format!("unreadable archive member: {e}")))?;
        if read == 0 {
            break;
        }
        output
            .write_all(&buffer[..read])
            .map_err(|e| write_error(e, "the drive reported a write error"))?;
        ctx.bump(read as u64);
    }
    Ok(())
}

/// Open (creating or truncating) a plates file, evicting already-confirmed
/// obsolete plates one at a time if creation keeps failing with `ENOSPC`.
///
/// FAT32 caps a non-root directory's own size at 2 MiB — 65,536 32-byte
/// entries — entirely separately from how much free space the volume has
/// left. A folder that has accumulated plates across several cycles without
/// ever being cleaned (exactly what the sync here is designed to fix) can
/// hit that ceiling outright: not one more file can be created in it, no
/// matter how much room is free elsewhere. The only entries ever known to be
/// safe to remove without risking a plate the new cycle still needs — under
/// *any* name — are the ones already in `to_delete`, so this reaches for
/// those, one at a time, only when creation has actually failed this way,
/// and never more than it takes to make room.
fn create_with_room(
    target: &Path,
    plates_dir: &Path,
    to_delete: &mut VecDeque<PathBuf>,
    evicted_early: &mut usize,
) -> std::io::Result<File> {
    loop {
        match File::create(target) {
            Ok(file) => return Ok(file),
            Err(e) if e.raw_os_error() == Some(ENOSPC) => {
                let Some(victim) = to_delete.pop_front() else {
                    return Err(e);
                };
                let _ = fs::remove_file(plates_dir.join(&victim));
                *evicted_early += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

fn digest(path: &Path, ctx: &Ctx, buffer: &mut [u8]) -> Step<[u8; 32]> {
    let mut file = File::open(path)
        .map_err(|e| StepError::Failed(format!("could not re-read {}: {e}", path.display())))?;
    let mut hasher = Sha256::new();
    loop {
        if ctx.cancelled() {
            return Err(StepError::Stopped);
        }
        let read = file
            .read(buffer)
            .map_err(|e| StepError::Failed(format!("read error: {e}")))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().into())
}

/// One file found on the drive, with the metadata the compare pass needs.
/// Gathered during the walk rather than looked up afterwards: a second `stat`
/// per file is tens of thousands of extra round trips to a USB stick.
struct OnDrive {
    relative: PathBuf,
    size: u64,
    /// Whole seconds, or 0 when the filesystem would not say — which the
    /// index refuses to trust.
    mtime: u64,
}

/// Every file below `dir`, relative to `root`. Returns `false` if any
/// directory along the way could not be fully read — a partial listing must
/// never stand in for the complete one, since a file the scan missed looks to
/// the sync like a file the new cycle no longer contains, and gets deleted
/// even though it is still sitting right there on the drive.
fn collect_files(root: &Path, dir: &Path, out: &mut Vec<OnDrive>) -> bool {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return false,
    };
    let mut complete = true;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                complete = false;
                continue;
            }
        };
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            complete = false;
            continue;
        };
        if meta.is_dir() {
            complete &= collect_files(root, &path, out);
        } else if meta.is_file() {
            if let Ok(relative) = path.strip_prefix(root) {
                out.push(OnDrive {
                    relative: relative.to_path_buf(),
                    size: meta.len(),
                    mtime: mtime_secs(&meta),
                });
            }
        }
    }
    complete
}

/// Record what the plates folder now holds. `known` carries the size and
/// timestamp of every plate the compare pass found already correct, so only
/// the ones this run actually wrote have to be looked up again.
fn write_index(
    plates_dir: &Path,
    members: &[crate::scan::Member],
    known: &HashMap<PathBuf, (u64, u64)>,
    ctx: &Ctx,
    drive_name: &str,
) {
    let path = manifest::path(plates_dir);
    let mut entries: Vec<(PathBuf, manifest::Entry)> = Vec::with_capacity(members.len());
    for member in members {
        let (size, mtime) = match known.get(&member.dest) {
            Some(&found) => found,
            None => match fs::metadata(plates_dir.join(&member.dest)) {
                Ok(meta) => (meta.len(), mtime_secs(&meta)),
                // A plate that could not be written at all: recording a CRC
                // for it would tell the next run not to bother.
                Err(_) => continue,
            },
        };
        if size != member.size {
            continue;
        }
        entries.push((
            member.dest.clone(),
            manifest::Entry {
                size,
                mtime,
                crc32: member.crc32,
            },
        ));
    }
    if manifest::save(&path, &entries).is_err() {
        // Half an index is worse than none: it would be trusted.
        manifest::discard(&path);
        ctx.log(
            Severity::Info,
            format!("{drive_name}: could not save the plate index — the next update will re-check every plate"),
        );
    }
}

/// CRC-32 of a file already on the drive, to compare against the archive's.
/// Counts toward progress: on a USB stick this read is real work.
fn file_crc32(path: &Path, ctx: &mut Ctx, buffer: &mut [u8]) -> Option<u32> {
    let mut file = File::open(path).ok()?;
    let mut hasher = crc32fast::Hasher::new();
    loop {
        let read = file.read(buffer).ok()?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        ctx.bump(read as u64);
    }
    Some(hasher.finalize())
}

/// Remove directories the sync emptied, deepest first.
fn prune_empty_dirs(root: &Path) {
    let mut dirs = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                stack.push(entry.path());
                dirs.push(entry.path());
            }
        }
    }
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    for dir in dirs {
        let _ = fs::remove_dir(&dir); // fails harmlessly when not empty
    }
}

#[allow(dead_code)]
fn clear_dir(dir: &Path) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// Flush directory metadata, which matters on FAT.
fn sync_dir(dir: &Path) {
    if let Ok(handle) = File::open(dir) {
        let _ = handle.sync_all();
    }
}

pub fn size(bytes: u64) -> String {
    gtk::glib::format_size(bytes).to_string()
}

pub fn group(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}
