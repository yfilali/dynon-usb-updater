//! Target discovery: mounted removable drives, folder targets, and the
//! evidence needed to tell "nothing plugged in" from "not allowed to look".

use crate::scan::{self, Cycle, DupKind};
use crate::space::Supersedes;
use gtk::gio;
use gtk::prelude::*;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetKind {
    /// A volume the system mounted for us.
    Mounted,
    /// A folder the user picked, which also covers the portal fallback.
    Folder,
}

#[derive(Debug, Clone)]
pub struct Drive {
    pub path: PathBuf,
    pub name: String,
    pub kind: TargetKind,
    pub uuid: Option<String>,
    pub total: u64,
    pub free: u64,
    pub writable: bool,
    /// SkyView recognition score; recognised at >= 2.
    pub score: u8,
    pub installed_cycle: Option<Cycle>,
    /// Entitlement id from `CHARTS-nnnnnn.key`.
    pub entitlement: Option<String>,
    /// What is under ChartData/Plates, filled in asynchronously — not just a
    /// byte count, so the space check can tell a genuinely new plate from
    /// one merely revised in place (see `space::plates_write_growth`).
    pub plates: Option<PlatesInventory>,
    /// The database files sitting in the drive root, with their sizes — what
    /// a new copy can reclaim by retiring them (see `space`).
    pub root_databases: Vec<RootDatabase>,
    pub reachable: bool,
}

/// A database file already in a drive's root.
#[derive(Debug, Clone)]
pub struct RootDatabase {
    pub name: String,
    pub size: u64,
    /// What a `.dup` holds. `None` for a `.duc`.
    pub dup_kind: Option<DupKind>,
    /// True for a `.duc` that really carries databases rather than firmware —
    /// the only kind a new package is allowed to replace.
    pub package: bool,
}

impl RootDatabase {
    /// Whether a payload file of this sort retires this file. Mirrors what
    /// `job::remove_old_databases` and `job::remove_old_packages` actually
    /// delete, so the space check and the run cannot drift apart.
    pub fn superseded_by(&self, by: Supersedes) -> bool {
        match by {
            Supersedes::Dup(kind) => self.dup_kind == Some(kind),
            Supersedes::Package => self.package,
        }
    }
}

impl Drive {
    pub fn recognised(&self) -> bool {
        self.score >= 2
    }

    pub fn plates_dir(&self) -> PathBuf {
        self.path.join("ChartData").join("Plates")
    }

    pub fn key(&self) -> String {
        match &self.uuid {
            Some(u) => format!("{u}|{}", self.name),
            None => format!("|{}", self.name),
        }
    }
}

/// What one look at a drive root tells us.
#[derive(Debug, Clone, Default)]
pub struct Recognition {
    pub score: u8,
    pub cycle: Option<Cycle>,
    pub entitlement: Option<String>,
    pub databases: Vec<RootDatabase>,
}

/// Score a drive root against the signals a real SkyView stick carries, and
/// inventory the database files it is already holding.
pub fn recognise(root: &Path, label: &str) -> Recognition {
    let mut score = 0u8;
    let mut cycle: Option<Cycle> = None;
    let mut entitlement: Option<String> = None;
    let mut databases: Vec<RootDatabase> = Vec::new();
    let mut has_dup = false;
    let mut has_key = false;
    let mut has_duc = false;
    let mut has_support_dir = false;

    if root.join("ChartData").is_dir() {
        score += 2;
    }
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let lower = name.to_ascii_lowercase();
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if is_dir {
                if matches!(
                    name.as_str(),
                    "FACTORY" | "User Settings" | "settings_archive"
                ) {
                    has_support_dir = true;
                }
                continue;
            }
            if lower.ends_with(".dup") {
                has_dup = true;
                let kind = scan::classify(&name);
                databases.push(RootDatabase {
                    size: entry.metadata().map(|m| m.len()).unwrap_or(0),
                    name: name.clone(),
                    dup_kind: Some(kind),
                    package: false,
                });
                if kind == DupKind::Aviation {
                    let c = scan::parse_cycle(&name);
                    if c > cycle {
                        cycle = c;
                    }
                }
            } else if lower.ends_with(".duc") {
                has_duc = true;
                // A `.duc` may be a database package (Dynon's own combined
                // download) rather than a firmware update — when it is, its
                // aviation cycle counts toward the drive's installed cycle
                // exactly like a root `.dup` would, so a drive updated from a
                // package still reports correctly. Firmware `.duc` files parse
                // to `None` here and are silently ignored.
                let package = scan::read_package(&entry.path());
                databases.push(RootDatabase {
                    size: entry.metadata().map(|m| m.len()).unwrap_or(0),
                    name: name.clone(),
                    dup_kind: None,
                    package: package.is_some(),
                });
                if let Some(package) = package {
                    if package.aviation > cycle {
                        cycle = package.aviation;
                    }
                }
            } else if let Some(id) = scan::parse_key_entitlement(&name) {
                has_key = true;
                entitlement = Some(id);
            }
        }
    }
    if has_dup {
        score += 2;
    }
    if has_key {
        score += 2;
    }
    if has_support_dir {
        score += 1;
    }
    if has_duc {
        score += 1;
    }
    let l = label.to_ascii_lowercase();
    if l.contains("dynon") || l.contains("skyview") {
        score += 1;
    }
    Recognition {
        score,
        cycle,
        entitlement,
        databases,
    }
}

/// The drive root's database inventory on its own. The engine re-reads this
/// at run time instead of trusting what the scan saw, because minutes may
/// have passed and the user may have been moving files around.
pub fn root_databases(root: &Path) -> Vec<RootDatabase> {
    recognise(root, "").databases
}

/// Free bytes on the volume holding `path`, read now. `None` when the
/// system will not say.
pub fn free_space(path: &Path) -> Option<u64> {
    gio::File::for_path(path)
        .query_filesystem_info("filesystem::free", gio::Cancellable::NONE)
        .ok()
        .map(|info| info.attribute_uint64("filesystem::free"))
}

fn capacity(path: &Path) -> (u64, u64, bool) {
    let file = gio::File::for_path(path);
    let (mut total, mut free) = (0, 0);
    if let Ok(info) =
        file.query_filesystem_info("filesystem::size,filesystem::free", gio::Cancellable::NONE)
    {
        total = info.attribute_uint64("filesystem::size");
        free = info.attribute_uint64("filesystem::free");
    }
    let writable = file
        .query_info(
            "access::can-write",
            gio::FileQueryInfoFlags::NONE,
            gio::Cancellable::NONE,
        )
        .map(|i| i.boolean("access::can-write"))
        .unwrap_or(false);
    (total, free, writable)
}

fn drive_from_root(path: &Path, name: String, kind: TargetKind, uuid: Option<String>) -> Drive {
    let (total, free, writable) = capacity(path);
    let found = recognise(path, &name);
    Drive {
        path: path.to_path_buf(),
        name,
        kind,
        uuid,
        total,
        free,
        writable,
        score: found.score,
        installed_cycle: found.cycle,
        entitlement: found.entitlement,
        plates: None,
        root_databases: found.databases,
        reachable: true,
    }
}

/// Removable volumes the system has mounted for us.
///
/// For screenshots and manual testing (`screenshots/capture.sh`), setting
/// `DYNON_TEST_DRIVE_ROOTS` to a `:`-separated list of directories swaps in
/// those fixture directories as the drive list instead of the real
/// `GVolumeMonitor` mounts — so a run driving the UI never touches, and
/// never even sees, real hardware. Unset (the default, including under
/// `cargo test`), this is a no-op.
pub fn enumerate() -> Vec<Drive> {
    if let Ok(roots) = std::env::var("DYNON_TEST_DRIVE_ROOTS") {
        return roots
            .split(':')
            .filter(|s| !s.is_empty())
            .map(|s| {
                let path = PathBuf::from(s);
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                drive_from_root(&path, name, TargetKind::Mounted, None)
            })
            .collect();
    }

    let mut drives = Vec::new();
    for mount in gio::VolumeMonitor::get().mounts() {
        if mount.is_shadowed() {
            continue;
        }
        let Some(root) = mount.root().path() else {
            continue;
        };
        let removable = mount.can_eject()
            || mount
                .volume()
                .and_then(|v| v.drive())
                .map(|d| d.is_removable() || d.can_eject())
                .unwrap_or(false);
        if !removable {
            continue;
        }
        let uuid = mount
            .uuid()
            .map(|u| u.to_string())
            .or_else(|| mount.volume().and_then(|v| v.uuid()).map(|u| u.to_string()));
        let name = mount.name().to_string();
        drives.push(drive_from_root(&root, name, TargetKind::Mounted, uuid));
    }
    drives.sort_by(|a, b| a.path.cmp(&b.path));
    drives
}

/// A folder the user chose, scanned exactly like a mounted drive.
pub fn folder_target(path: &Path) -> Drive {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let mut drive = drive_from_root(path, name, TargetKind::Folder, None);
    drive.reachable = path.is_dir();
    drive
}

/// What a drive's plates folder holds right now, filed by relative path.
///
/// The per-file sizes exist for one reason: telling a plate the new cycle
/// merely revises (same name, needs only the size difference in free space)
/// from one it adds outright (new name, needs its full size) — see
/// `space::plates_write_growth`. Without that, the space check has to assume
/// every byte of a new archive is net-new, which is safe but badly
/// overstates the real requirement on a drive that already carries most of
/// the same plates under the same names.
#[derive(Debug, Clone, Default)]
pub struct PlatesInventory {
    pub total_bytes: u64,
    pub file_count: usize,
    pub sizes: HashMap<PathBuf, u64>,
    /// Folders or entries the walk could not read. On a drive that was
    /// readable before, that is usually file-system damage — the same thing
    /// that later stops an update — so the card says so up front.
    pub unreadable: usize,
}

/// Walk a drive's plates folder once and record what is there.
pub fn measure_plates(dir: &Path) -> PlatesInventory {
    measure_plates_until(dir, &AtomicBool::new(false)).unwrap_or_default()
}

/// `measure_plates`, abandoned (returning `None`) as soon as `stop` is set —
/// so an update that starts while the window is still measuring does not
/// have to share the USB stick with a walk whose answer nobody needs any more.
pub fn measure_plates_until(dir: &Path, stop: &AtomicBool) -> Option<PlatesInventory> {
    let mut inventory = PlatesInventory::default();
    collect_plate_sizes(dir, dir, &mut inventory, stop);
    (!stop.load(Ordering::Relaxed)).then_some(inventory)
}

fn collect_plate_sizes(
    root: &Path,
    dir: &Path,
    inventory: &mut PlatesInventory,
    stop: &AtomicBool,
) {
    if stop.load(Ordering::Relaxed) {
        return;
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        // A plates folder that does not exist yet is simply empty.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(_) => {
            inventory.unreadable += 1;
            return;
        }
    };
    for entry in entries {
        let Ok(entry) = entry else {
            inventory.unreadable += 1;
            continue;
        };
        let path = entry.path();
        match entry.file_type() {
            Ok(t) if t.is_dir() => collect_plate_sizes(root, &path, inventory, stop),
            Ok(t) if t.is_file() => {
                let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                inventory.file_count += 1;
                inventory.total_bytes += size;
                if let Ok(relative) = path.strip_prefix(root) {
                    inventory.sizes.insert(relative.to_path_buf(), size);
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Why is the drive list empty?
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmptyReason {
    /// Nothing is plugged in.
    NothingConnected,
    /// Sandboxed and not allowed to see the mounts.
    SandboxBlocked,
    /// Hardware is attached but nothing mounted it.
    NotMounted,
}

pub struct Sandbox {
    pub sandboxed: bool,
    pub grants_media: bool,
    pub media_roots_visible: bool,
    pub hardware_present: bool,
}

impl Sandbox {
    pub fn detect() -> Self {
        let info = fs::read_to_string("/.flatpak-info").ok();
        let sandboxed = info.is_some();
        let grants_media = info
            .as_deref()
            .map(|text| {
                text.lines()
                    .find(|l| l.starts_with("filesystems="))
                    .map(|l| {
                        l.split('=')
                            .nth(1)
                            .unwrap_or("")
                            .split(';')
                            .any(|f| f == "/run/media" || f == "host" || f == "host-os")
                    })
                    .unwrap_or(false)
            })
            .unwrap_or(true);

        let user = std::env::var("USER").unwrap_or_default();
        let media_roots_visible = [
            format!("/run/media/{user}"),
            "/run/media".into(),
            format!("/media/{user}"),
            "/media".into(),
            "/mnt".into(),
        ]
        .iter()
        .any(|p| fs::read_dir(p).is_ok());

        Self {
            sandboxed,
            grants_media,
            media_roots_visible,
            hardware_present: removable_hardware_present(),
        }
    }

    pub fn classify(&self) -> EmptyReason {
        if self.sandboxed
            && (!self.grants_media || !self.media_roots_visible || self.hardware_present)
        {
            EmptyReason::SandboxBlocked
        } else if self.hardware_present {
            EmptyReason::NotMounted
        } else {
            EmptyReason::NothingConnected
        }
    }
}

/// `/sys` is mounted read-only even inside the sandbox, so it can prove a USB
/// mass-storage device is attached when its mount point is invisible.
fn removable_hardware_present() -> bool {
    let Ok(entries) = fs::read_dir("/sys/class/block") else {
        return false;
    };
    for entry in entries.flatten() {
        let base = entry.path();
        let removable = fs::read_to_string(base.join("removable"))
            .map(|s| s.trim() == "1")
            .unwrap_or(false);
        let via_usb = fs::canonicalize(base.join("device"))
            .map(|p| p.to_string_lossy().contains("/usb"))
            .unwrap_or(false);
        if !(removable || via_usb) {
            continue;
        }
        // Require a partition with a non-zero size, so empty card readers
        // do not masquerade as an attached drive.
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Ok(children) = fs::read_dir(&base) {
            for child in children.flatten() {
                if !child.file_name().to_string_lossy().starts_with(&name) {
                    continue;
                }
                if fs::read_to_string(child.path().join("size"))
                    .map(|s| s.trim() != "0")
                    .unwrap_or(false)
                {
                    return true;
                }
            }
        }
    }
    false
}
