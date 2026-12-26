# Dynon USB Updater

Prepare the USB drives you carry to the aircraft: this app copies each AIRAC
cycle's aviation and obstacle databases onto them and replaces their approach
plates, for one drive or several at once. It can also check Dynon's own site
for a new cycle and download it for you — it only ever downloads; installing
a database to a drive still always takes you pressing Update.

[![CI](https://github.com/yfilali/dynon-usb-updater/actions/workflows/ci.yml/badge.svg)](https://github.com/yfilali/dynon-usb-updater/actions/workflows/ci.yml)
[![License: GPL v3](https://img.shields.io/badge/License-GPLv3-blue.svg)](COPYING)

![The app ready to update two drives](screenshots/ready.png)

## What it does

Every cycle you download three things from your chart provider: an aviation
database, an obstacle database, and a plates archive. Some providers (Airmate)
ship the two databases as separate `.dup` files; Dynon ships its own free US
data as one combined `.duc` package containing both. Either way, for each USB
drive you select, this app:

1. copies the newest **aviation and obstacle databases** to the drive —
   two `.dup` files, or one `.duc` package, whichever you're using,
2. **erases `ChartData/Plates` and rebuilds it** from the plates archive.

It works out which files are newest by their cycle number, recognises which of
your USB drives are SkyView drives, checks each one has room before it starts,
and verifies every database it writes by reading it back.

## Installing

Install it from source, for just your user (no sudo):

```sh
git clone https://github.com/yfilali/dynon-usb-updater.git
cd dynon-usb-updater
scripts/install.sh
```

See [Building](#building) for what it needs. Run the same script again after
`git pull` to update.

## Using it

Plug in your drives and open the app. It reads your Downloads folder, picks
this cycle's files, and pre-selects the SkyView drives it recognises — usually
there is nothing to do but press the button.

![The prepare page](screenshots/ready.png)

Each drive card tells you what is on that drive now, what it will become, and
whether the update fits. A drive is selected for you only when it is a
recognised SkyView drive, is writable, has room, and is not already on the
cycle you are installing; anything else you must select yourself, deliberately.

Press **Update** and confirm, and the app shows you exactly where it is:

![The running page](screenshots/running.png)

When it finishes, it stays on the result and tells you what happened to each
drive. Nothing disappears on a timer.

![The result page](screenshots/result.png)

## Checking for updates automatically

The first time you run the app, it asks two questions it will never guess for
you: whether your aircraft is **certified** (an STC'd install in a
type-certificated aircraft) or **Experimental/LSA**, and which provider your
database comes from. Both are changeable later in **Preferences → Aircraft**.

| Provider | Automatic download |
| --- | --- |
| Dynon | Yes — Dynon publishes its US aviation/obstacle data free, and the app checks its site directly |
| Airmate | No — [airmate.aero](https://www.airmate.aero) requires a subscription and its own download step |
| Seattle Avionics | No — [seattleavionics.com](https://www.seattleavionics.com) |
| Other | No |

Only Dynon is wired up: for anyone else, Preferences says plainly that
automatic download isn't available and links to that provider's own site.

For Dynon, **Preferences → Checking for Updates** lets you set how often it
checks (manual, daily, or weekly) and where it saves what it finds (your
Downloads folder by default). When it's due, it fetches Dynon's page for your
aircraft type — the certified page lists a current package and an upcoming
one with separate validity dates, and the app picks whichever one is actually
valid today, not just whichever the page happens to label "current" — and
downloads a new cycle the moment one becomes valid, notifying you when it
does. **It never installs anything to a drive on its own**; a downloaded
package shows up as a source next time you open the app, exactly like a file
sitting in your Downloads folder, and from there it's the same Update button
as always.

With a check interval set, closing the window doesn't quit the app — it
keeps running in the background so it can keep checking, and shows up in
GNOME's Quick Settings → Background Apps. **Quit**, in the app menu or
`Ctrl+Q`, is the deliberate way to actually exit.

## What it will and will not touch on your drives

This matters more than anything else in this README, so it is explicit:

**It writes:**

- the two `.dup` database files, or one combined `.duc` package, at the top
  level of the drive
- everything inside `ChartData/Plates`

**It deletes:**

- older aviation and obstacle `.dup` files, or older `.duc` database
  packages, and only those — a `.duc` is only ever deleted when it parses as
  a database package itself, never a firmware update sitting next to it —
  and only when *Replace Older Databases* is on (it is by default)
- plates in `ChartData/Plates` that the new cycle no longer contains, and only
  when you have selected a plates archive. Plates the new cycle still has are
  left alone when they are already identical, and overwritten when they are not

**It never touches anything else** — your `CHARTS-*.key`, `FACTORY`, logbooks,
settings archives, manuals, flight logs, or any other file or folder on the
drive is left exactly as it was.

Other safety behaviour worth knowing:

- Every database is written to a temporary file, flushed, and only then renamed
  into place, so an interrupted copy can never leave a half-written file under
  the real name.
- *Verify Copies* (on by default) re-reads each database from the drive and
  compares SHA-256 against the source. A mismatch fails that drive and deletes
  the bad copy rather than leaving it.
- Space is checked per drive before anything is written. Replacing a
  same-kind database gets credit for the one it retires — *Replace Older
  Databases* deletes that file before copying the new one, so the copy only
  needs the difference. Plates are trickier: new and changed plates are
  written *before* anything is deleted (see below), so nothing currently in
  `ChartData/Plates` is freed in time to offset the write pass — crediting it
  as if it were already gone is how an earlier version of this check failed
  two real drives that were nearly full. But the check also doesn't assume
  the whole archive is new: it matches the archive's plates against what's
  actually on the drive by name, and a plate that's just being revised in
  place only costs its growth, not its full size again — which is normally
  most of a cycle, since Dynon only gives a plate a new name when the chart
  itself changed enough to need one. Until that match has run (right when a
  drive is first plugged in), the figure falls back to the archive's full
  size: cautious, never wrong in the direction of starting a run that can't
  finish. The two stages don't pool space either: the databases are copied
  before the plates folder frees anything, so they have to fit as things
  stand when the run starts.
- Plates are written before anything is deleted — new and changed ones go
  down first, and only plates the new cycle genuinely has no use for are
  removed afterward. Once the first plate has been written, stopping leaves
  the folder incomplete. The app says so plainly, asks you to confirm, and
  refuses to close silently while a run is in progress. It also prevents your
  computer from suspending mid-run.
- If one drive fails, the others still finish, and the result page tells you
  which failed and why.

## How it decides

**Which file is newest.** Dynon names files by AIRAC cycle —
`airmate_av_data_us_2608_013712.dup` is cycle 2608. The app ranks by that cycle,
falling back to a date in the filename and then the file's timestamp. The
trailing `013712` is the chart entitlement id, not a cycle, and is not mistaken
for one.

**Which drives are yours.** A drive is recognised as a SkyView drive by
evidence, not by its name: a `ChartData` folder, `.dup` files at the root, a
`CHARTS-*.key`, a `FACTORY` or settings folder, `.duc` packages, or a matching
volume label. It also compares the drive's chart key against the entitlement id
of the files you are installing, and warns you if the drive belongs to a
different SkyView.

**Which plates actually get rewritten.** A new cycle changes a few thousand
plates out of twenty-odd thousand, so the app syncs rather than wipes: it
compares what is on the drive against the archive and writes only what is new
or different. The comparison has to be cheap or it just moves the cost, since
reading ten gigabytes off a USB stick takes most of the time a full rewrite
would. So each run leaves a small index beside the plates folder
(`ChartData/.dynon-plates-index`) recording the size, timestamp and checksum of
every plate it left there. On the next run, a plate whose size and timestamp
still match is settled from the directory listing alone; only the ones that
moved are read back and checksummed. The first run on a drive, or one whose
index is missing, does the full read — exactly as before.

**Starting right away.** You can press Update while a drive still says
*Checking space…*: the update measures each drive again before writing
anything to it, and leaves a drive untouched if the cycle doesn't fit.

**A drive with file-system errors.** A stick pulled from the aircraft without
being ejected can carry errors that make Linux switch it to read-only partway
through an update. The app tests each drive with a small write before changing
anything, stops a drive at the first sign of this, and offers **Repair
Drive…** — on the drive's card menu, on the warning banner, and on the result
page. Repair goes through the system's disk service (UDisks, as GNOME Disks
does); your computer may ask for your password. After a repair, the next
update re-checks every plate on that drive, so it takes longer once.

What that cannot catch is a drive that corrupts a file *afterwards* without
changing its size or timestamp. If you suspect a drive of that, turn on
**Rewrite Every Plate** in Preferences: it ignores the index and rewrites the
folder from scratch.

**Plates that only changed name are moved, not rewritten.** A plate's
filename carries its airport's row number in Dynon's chart database, and those
numbers shift whenever an airport is added or dropped — so most charts change
name every cycle, and the same name usually holds a different airport next
time. When a plate the new cycle wants is already on the drive, byte for byte,
under another name, the update moves it instead of writing it again. Most
other plates genuinely differ: the FAA prints each cycle's effective dates in
the margin of every plate, and that date is how you confirm a plate is
current, so those are always rewritten.

**Why "write" comes before "delete."** Because names shift, roughly half of
what looks like "removed" on a real cycle is really just a rename: the chart
is still part of the new cycle, under a new name. Deleting those old names before writing the
new ones would mean an interruption partway through could leave your SkyView
without approach plates it is supposed to still have, for as long as it takes
the write pass to catch up. So every new or changed plate lands first; only
once that is done does anything get removed — which means the worst an
interruption can leave behind is some already-superseded plates still taking
up space, not missing ones.

Writing first has one real cost: a plates folder that's gone several cycles
without ever being fully cleaned up can hit FAT32's own cap on a directory's
size — 65,536 entries, 2 MiB — regardless of how much free space the drive
reports. When that happens, not one more file can be created in that folder
until something is removed, no matter how roomy the drive looks. If a plate
write hits exactly that wall, the app clears just enough already-confirmed
obsolete plates to make room and carries on — it never deletes more than it
has to, and it only ever touches plates with no use under any name in the
new cycle.

**How the archive is unpacked.** A wrapping `ChartData/` and `Plates/` folder is
removed so plates land in the right place, archive litter (`.DS_Store`,
`Thumbs.db`, `__MACOSX`, …) is skipped, and any entry with an absolute path or
`..` in it causes the archive to be rejected outright.

## Running in the background

With a check interval set, closing the window leaves the app running so it can
keep watching for a new cycle. It stays reachable in two ways:

- **A system tray icon**, published as a StatusNotifierItem — the freedesktop
  standard. KDE Plasma, XFCE, Cinnamon, Budgie and LXQt host it out of the box;
  GNOME needs the AppIndicator extension. The icon's menu offers *Show Window*,
  *Check for Updates Now* and *Quit*. Turn it off under Preferences → Checking.
- **A background app entry.** Where no tray host is running, the app registers
  through the XDG Background portal instead and appears in GNOME's Quick
  Settings under *Background Apps*, with its own Quit entry.

Either way *Quit* is the only thing that stops it — closing the window never
leaves an unreachable process behind.

## Troubleshooting

**My drive doesn't appear.** If you run the Flatpak build, the sandbox may not
have permission to see removable media. The app detects this and tells you; the
fix is either to choose the drive's folder manually (which always works), or to
grant permission once:

```sh
flatpak override --user --filesystem=/run/media io.github.yfilali.DynonUSBUpdater
```

**It says the drive doesn't have room.** The figure counts the space that
erasing the current plates will free. If it still does not fit, the archive is
genuinely larger than the drive.

**I stopped the update part-way.** If it had started replacing plates, that
drive's plates folder is incomplete — run the update again before you fly with
it. Databases are unaffected: they are written whole or not at all.

**Where are the logs?** Every run writes one to
`~/.local/share/io.github.yfilali.DynonUSBUpdater/logs/`, and the last 20 are
kept. The **Details** section shows the current run, with buttons to copy or
save it.

**The window closed but the app is still running.** That's expected once a
check interval is set — it's checking for updates in the background, and
will show up in GNOME's Quick Settings → Background Apps. Reopen it by
launching the app again, or use **Quit** (app menu, or `Ctrl+Q`) to actually
exit.

## Building

Requires Rust 1.92+, Meson, GTK 4.20+, and libadwaita 1.7+.

```sh
meson setup build
meson install -C build
```

To install for just your user (no sudo, under `~/.local`) and pick it up in
your app launcher, use `scripts/install.sh` — it sets up `build/` with
`--prefix=$HOME/.local` if needed and re-runs `meson install -C build`
otherwise, so it's safe to re-run after every change.

For development, plain Cargo works too — but the app needs its GSettings schema
to be findable:

```sh
cargo build
glib-compile-schemas data/
GSETTINGS_SCHEMA_DIR=data ./target/debug/dynon-usb-updater
```

Run the tests with `cargo test`. The suite covers cycle parsing, archive
handling (including path-traversal rejection), drive recognition, the
provider-page parser (against saved HTML fixtures — no test touches the
network), and full update runs against fixture directories. A few tests check
against real hardware and real cycle files and skip themselves when those are
absent.

| Path | What it is |
| --- | --- |
| `src/scan.rs` | Cycle parsing, database and `.duc` package discovery, archive inspection |
| `src/drive.rs` | Drive discovery, SkyView recognition, sandbox detection |
| `src/job.rs` | The update engine — copy, verify, erase, extract |
| `src/checker.rs` | Parses Dynon's pages and downloads a new cycle — never installs one |
| `src/application.rs` | App lifecycle: background hold, the checker's schedule, notifications |
| `src/background.rs` | The XDG Background portal request |
| `src/window.rs`, `src/ui/` | The interface |
| `docs/UX-SPEC.md` | The design this implements, and its acceptance criteria |
| `docs/PUBLISHING.md` | Packaging and release process |
| `screenshots/capture.sh` | Regenerates every screenshot below from fixtures |

## Screenshots

Every image below is generated by `screenshots/capture.sh` against fixture
data — never against real avionics drives.

### Ready to update

The prepare page: this cycle's files at the top, the drives that will receive
them below, and a single button that says exactly what it is about to do.

![Ready to update](screenshots/ready.png)

### Updating

One percentage for the whole job, the current step, a per-drive breakdown, and
a time estimate. The window title carries the progress too, so it is readable
from the overview.

![Updating](screenshots/running.png)

### Finished

The result stays until dismissed, names every drive, and offers to eject.

![Finished](screenshots/result.png)

### No drives connected

The app distinguishes "nothing is plugged in" from "this sandbox is not allowed
to see your drives", and offers a way forward in both cases.

![No drives connected](screenshots/drives-empty.png)

## License and credits

GPL-3.0-or-later. Built by Yacine Filali.

Not affiliated with, endorsed by, or supported by Dynon Avionics. "Dynon" and
"SkyView" are trademarks of Dynon Avionics, Inc.
