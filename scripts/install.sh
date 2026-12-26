#!/bin/bash
# Build and install the app for the current user, no sudo required.
#
# Puts the binary under ~/.local/bin and the desktop file, icon, appstream
# metadata and compiled GSettings schema under ~/.local/share — the same
# layout `meson install` produces with --prefix=$HOME/.local, which is what
# gets picked up by GNOME/KDE app launchers via the XDG user dirs.
#
# Safe to re-run: reuses build/ if it's already configured, otherwise sets
# it up first.
#
#   scripts/install.sh
set -euo pipefail
cd "$(dirname "$0")/.."

if [ ! -f build/build.ninja ]; then
  meson setup build --prefix="$HOME/.local" -Dbuildtype=release
fi

meson install -C build
