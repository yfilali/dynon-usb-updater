//! Repairing a drive's file system without leaving the app.
//!
//! A stick pulled from the aircraft without being ejected comes back with its
//! FAT "dirty" flag set, and the first inconsistency the kernel trips over
//! during an update flips the whole volume read-only (`errors=remount-ro`) —
//! which is how a real run failed part-way through. The fix is the system's
//! own `fsck`, and the standard way for a desktop app to reach it is UDisks2,
//! the same service GNOME Disks and KDE's Partition Manager use: it unmounts
//! the volume, runs the right checker for its file system, and asks for the
//! user's password through polkit when the system's policy wants one.
//!
//! Nothing here is specific to one machine: whether UDisks2 is reachable (a
//! desktop without it, or a sandbox not allowed to talk to it) and whether it
//! has a checker for this file system are both asked at run time, and the
//! answer is turned into instructions the user can follow instead.

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use std::path::{Path, PathBuf};

const BUS_NAME: &str = "org.freedesktop.UDisks2";
const FILESYSTEM: &str = "org.freedesktop.UDisks2.Filesystem";
const BLOCK: &str = "org.freedesktop.UDisks2.Block";

/// How a repair attempt ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Errors were found and fixed, or none were found. `mount` is where the
    /// drive is mounted again, when that worked.
    Repaired { mount: Option<PathBuf> },
    /// The checker ran but could not fix everything — the drive should be
    /// reformatted or replaced.
    NotFixed { mount: Option<PathBuf> },
    /// The repair could not be attempted; the message says why and what to
    /// do instead.
    Unavailable(String),
    /// The repair started but failed; the message says why.
    Failed(String),
}

/// Unmount, repair and remount the volume mounted at `mount_path`. Blocks
/// for as long as the repair takes (a minute or so on a 32 GB stick); call it
/// on a worker thread.
pub fn repair(mount_path: &Path) -> Outcome {
    let bus = match gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE) {
        Ok(bus) => bus,
        Err(_) => return Outcome::Unavailable(manual_steps("the system bus is not reachable")),
    };
    let (object, fs_type) = match find_filesystem(&bus, mount_path) {
        Ok(Some(found)) => found,
        Ok(None) => {
            return Outcome::Unavailable(manual_steps(
                "the system does not list this drive as a disk it manages",
            ))
        }
        Err(e) => return Outcome::Unavailable(manual_steps(&describe(&e))),
    };

    // Older UDisks2 releases do not have CanRepair; only a definite "no" stops us.
    if let Ok(reply) = call(
        &bus,
        "/org/freedesktop/UDisks2/Manager",
        "org.freedesktop.UDisks2.Manager",
        "CanRepair",
        Some(&(fs_type.as_str(),).to_variant()),
    ) {
        let answer = reply.child_value(0);
        let available = answer.child_value(0).get::<bool>().unwrap_or(true);
        if !available {
            let missing = answer.child_value(1).get::<String>().unwrap_or_default();
            return Outcome::Unavailable(if missing.is_empty() {
                manual_steps(&format!(
                    "this computer has no repair tool for {fs_type} drives"
                ))
            } else {
                format!(
                    "This computer has no repair tool for {fs_type} drives. Install the package that provides “{missing}” (usually dosfstools for FAT drives, exfatprogs for exFAT), then try again."
                )
            });
        }
    }

    if let Err(e) = call(&bus, &object, FILESYSTEM, "Unmount", Some(&no_options())) {
        let text = describe(&e);
        return if is_busy(&e) {
            Outcome::Failed(
                "the drive is in use — close any windows or programs showing files on it, then try again"
                    .into(),
            )
        } else {
            Outcome::Failed(format!(
                "the drive could not be unmounted for repair: {text}"
            ))
        };
    }

    let repaired = call(&bus, &object, FILESYSTEM, "Repair", Some(&no_options()));

    // Mount it again whatever happened, so the drive is never left
    // unmounted behind the user's back.
    let mount = call(&bus, &object, FILESYSTEM, "Mount", Some(&no_options()))
        .ok()
        .and_then(|reply| reply.child_value(0).get::<String>())
        .map(PathBuf::from);

    match repaired {
        Ok(reply) if reply.child_value(0).get::<bool>().unwrap_or(false) => {
            Outcome::Repaired { mount }
        }
        Ok(_) => Outcome::NotFixed { mount },
        Err(e) if is_refused(&e) => {
            Outcome::Failed("permission to repair the drive was refused".into())
        }
        Err(e) => Outcome::Failed(format!("the repair did not finish: {}", describe(&e))),
    }
}

/// The file-system type (`vfat`, `exfat`, …) UDisks2 reports for the
/// volume mounted at `mount_path`, or `None` when UDisks2 is unreachable or
/// does not manage it. Read-only: changes nothing.
pub fn filesystem_type(mount_path: &Path) -> Option<String> {
    let bus = gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE).ok()?;
    find_filesystem(&bus, mount_path)
        .ok()
        .flatten()
        .map(|(_, t)| t)
}

/// The UDisks2 object for the file system mounted at `mount_path`, and its
/// type (`vfat`, `exfat`, …).
fn find_filesystem(
    bus: &gio::DBusConnection,
    mount_path: &Path,
) -> Result<Option<(String, String)>, glib::Error> {
    let reply = bus.call_sync(
        Some(BUS_NAME),
        "/org/freedesktop/UDisks2",
        "org.freedesktop.DBus.ObjectManager",
        "GetManagedObjects",
        None,
        None,
        gio::DBusCallFlags::NONE,
        10_000,
        gio::Cancellable::NONE,
    )?;
    let wanted = mount_path.as_os_str().as_encoded_bytes();
    let objects = reply.child_value(0);
    for entry in objects.iter() {
        let path = entry.child_value(0);
        let interfaces = entry.child_value(1);
        let Some(filesystem) = lookup(&interfaces, FILESYSTEM) else {
            continue;
        };
        let Some(mount_points) = lookup(&filesystem, "MountPoints") else {
            continue;
        };
        let mounted_here = mount_points.iter().any(|point| {
            let bytes = point.fixed_array::<u8>().unwrap_or(&[]);
            let bytes = bytes.strip_suffix(&[0]).unwrap_or(bytes);
            bytes == wanted
        });
        if !mounted_here {
            continue;
        }
        let fs_type = lookup(&interfaces, BLOCK)
            .and_then(|block| lookup(&block, "IdType"))
            .and_then(|t| t.get::<String>())
            .unwrap_or_default();
        let object = path.str().unwrap_or_default().to_string();
        return Ok(Some((object, fs_type)));
    }
    Ok(None)
}

/// The value under `key` in a string-keyed dictionary (`a{s*}`), unboxing
/// a `v` value.
fn lookup(dict: &glib::Variant, key: &str) -> Option<glib::Variant> {
    dict.iter().find_map(|entry| {
        (entry.child_value(0).str() == Some(key)).then(|| {
            let value = entry.child_value(1);
            if value.is_type(glib::VariantTy::VARIANT) {
                value.as_variant().unwrap_or(value)
            } else {
                value
            }
        })
    })
}

fn call(
    bus: &gio::DBusConnection,
    object: &str,
    interface: &str,
    method: &str,
    parameters: Option<&glib::Variant>,
) -> Result<glib::Variant, glib::Error> {
    bus.call_sync(
        Some(BUS_NAME),
        object,
        interface,
        method,
        parameters,
        None,
        // Lets polkit ask for a password instead of refusing outright.
        gio::DBusCallFlags::ALLOW_INTERACTIVE_AUTHORIZATION,
        // A repair takes as long as it takes; never time it out.
        i32::MAX,
        gio::Cancellable::NONE,
    )
}

/// `(a{sv})` with no options.
fn no_options() -> glib::Variant {
    glib::Variant::tuple_from_iter([glib::VariantDict::new(None).end()])
}

fn remote_name(e: &glib::Error) -> String {
    gio::DBusError::remote_error(e)
        .map(|s| s.to_string())
        .unwrap_or_default()
}

fn is_busy(e: &glib::Error) -> bool {
    remote_name(e).ends_with("DeviceBusy") || e.message().contains("busy")
}

fn is_refused(e: &glib::Error) -> bool {
    let name = remote_name(e);
    name.ends_with("NotAuthorized")
        || name.ends_with("NotAuthorizedCanObtain")
        || name.ends_with("NotAuthorizedDismissed")
        || name.ends_with("AccessDenied")
}

/// The error's message without D-Bus's "GDBus.Error:org.foo.Bar: " prefix.
fn describe(e: &glib::Error) -> String {
    let message = e.message();
    match message.strip_prefix("GDBus.Error:") {
        Some(rest) => rest
            .split_once(": ")
            .map(|(_, m)| m)
            .unwrap_or(rest)
            .to_string(),
        None => message.to_string(),
    }
}

/// What to do by hand when the app cannot do it.
fn manual_steps(why: &str) -> String {
    format!(
        "This app can't repair drives on this computer ({why}). Open Disks (or your system's disk utility), select the drive, and choose “Repair Filesystem”. On the command line: unmount it, then run “sudo fsck.vfat -a” on its partition."
    )
}
