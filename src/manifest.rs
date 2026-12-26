//! A record, kept on the drive, of what the last sync left in its plates
//! folder — so the next run can tell an unchanged plate from a revised one
//! without reading every file back off the stick.
//!
//! Without it, comparing a cycle means CRC-32'ing the whole plates folder:
//! 10 GB across 27,000 files, at USB-stick read speeds, before a single byte
//! is written. With it, a plate whose size *and* timestamp still match what
//! the index recorded is settled from its directory entry alone, and only the
//! handful that moved are read.
//!
//! The trust model is deliberately the one rsync's quick-check uses: an entry
//! counts only when both size and modification time are exactly as recorded.
//! Anything else — a file touched by another tool, a timestamp that did not
//! survive a remount, a drive with no index yet — falls back to reading the
//! file. That makes a stale or half-written index safe rather than dangerous:
//! a file this app rewrote carries a new timestamp, so its old entry is
//! ignored, which is why an interrupted run can leave the index in place.
//!
//! What it cannot catch is a drive that corrupts a file *after* the sync wrote
//! it, without changing its size or timestamp. The `full-plate-rebuild`
//! preference exists for exactly that suspicion and ignores the index.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Component, Path, PathBuf};

/// Format marker. A line that is not exactly this means the file was written
/// by a different version, and the whole index is discarded rather than
/// guessed at.
const HEADER: &str = "dynon-plates-index 1";

/// What the last sync left at one path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub size: u64,
    /// Whole seconds since the epoch. FAT stores timestamps to 2-second
    /// resolution, so sub-second precision would only ever be noise.
    pub mtime: u64,
    pub crc32: u32,
}

#[derive(Debug, Default)]
pub struct Index {
    entries: HashMap<PathBuf, Entry>,
}

impl Index {
    /// The CRC-32 recorded for a plate that still has the size and timestamp
    /// the index saw. `None` means "read the file" — including when the
    /// timestamp is unknown (`0`), which is never trusted.
    pub fn crc32_if_untouched(&self, relative: &Path, size: u64, mtime: u64) -> Option<u32> {
        if mtime == 0 {
            return None;
        }
        let entry = self.entries.get(relative)?;
        (entry.size == size && entry.mtime == mtime).then_some(entry.crc32)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Where a drive's index lives: beside its plates folder, not inside it.
/// Inside, the sync would see a file the archive does not contain and delete
/// it on sight — and the avionics would see it while scanning for charts.
pub fn path(plates_dir: &Path) -> PathBuf {
    plates_dir
        .parent()
        .unwrap_or(plates_dir)
        .join(".dynon-plates-index")
}

/// Read an index. A missing, unreadable, or unrecognised file is simply an
/// empty index: the run then does what it did before this existed.
pub fn load(path: &Path) -> Index {
    let Ok(file) = File::open(path) else {
        return Index::default();
    };
    let mut lines = BufReader::new(file).lines();
    match lines.next() {
        Some(Ok(first)) if first.trim_end() == HEADER => {}
        _ => return Index::default(),
    }

    let mut entries = HashMap::new();
    for line in lines.map_while(Result::ok) {
        // `crc size mtime path` — the path goes last because it is the only
        // field that can contain a space.
        let mut fields = line.splitn(4, ' ');
        let (Some(crc), Some(size), Some(mtime), Some(relative)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let (Ok(crc32), Ok(size), Ok(mtime)) = (
            u32::from_str_radix(crc, 16),
            size.parse::<u64>(),
            mtime.parse::<u64>(),
        ) else {
            continue;
        };
        let Some(relative) = decode(relative) else {
            continue;
        };
        entries.insert(relative, Entry { size, mtime, crc32 });
    }
    Index { entries }
}

/// Write the index for what the drive now holds, through a temporary file so
/// an interrupted write never leaves a half-parsed index behind.
pub fn save(path: &Path, entries: &[(PathBuf, Entry)]) -> std::io::Result<()> {
    let part = path.with_extension("part");
    {
        let mut out = BufWriter::new(File::create(&part)?);
        writeln!(out, "{HEADER}")?;
        for (relative, entry) in entries {
            let Some(encoded) = encode(relative) else {
                continue;
            };
            // A timestamp we never learned would be written as 0 and then
            // never trusted on read, so there is no point storing the row.
            if entry.mtime == 0 {
                continue;
            }
            writeln!(
                out,
                "{:08x} {} {} {}",
                entry.crc32, entry.size, entry.mtime, encoded
            )?;
        }
        out.flush()?;
        out.into_inner()
            .map_err(|e| std::io::Error::other(e.to_string()))?
            .sync_all()?;
    }
    fs::rename(&part, path)
}

/// Remove the index, so the next run compares everything the slow way. Used
/// when it could not be written, rather than leaving a partial one in place.
pub fn discard(path: &Path) {
    let _ = fs::remove_file(path);
    let _ = fs::remove_file(path.with_extension("part"));
}

/// `/`-joined, so an index written on one platform still reads on another.
/// Returns `None` for anything that could not survive the round trip.
fn encode(relative: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => {
                let text = part.to_str()?;
                if text.contains('/') || text.contains(['\n', '\r']) {
                    return None;
                }
                parts.push(text);
            }
            // Only plain relative paths are ever recorded.
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

fn decode(text: &str) -> Option<PathBuf> {
    let mut relative = PathBuf::new();
    for part in text.trim_end_matches(['\r', '\n']).split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return None;
        }
        relative.push(part);
    }
    (relative.components().count() > 0).then_some(relative)
}

/// A file's modification time in whole seconds, or 0 when the filesystem did
/// not give one — which the index treats as "never trust this row".
pub fn mtime_secs(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
