#!/bin/bash
# Installs what scripts/build.sh made, for you only: in ~/.local.
#
#   scripts/install.sh              install
#   scripts/install.sh --uninstall  remove. Your messages and files stay in ~/.local/share/sharething.
#
# PREFIX   installs somewhere else, such as /usr/local.
# DESTDIR  goes in front of PREFIX, to make a package.
set -euo pipefail
cd "$(dirname "$0")/.."
id=com.spatial_workshops.ShareThing
prefix=${PREFIX:-$HOME/.local}
root=${DESTDIR:-}$prefix
binary=$root/bin/sharething
desktop=$root/share/applications/$id.desktop
icon=$root/share/icons/hicolor/scalable/apps/$id.svg
symbolic=$root/share/icons/hicolor/symbolic/apps/$id-symbolic.svg
metainfo=$root/share/metainfo/$id.metainfo.xml

case "${1:-}" in
  "")
    if [ ! -x target/release/sharething ]; then
      echo "Run scripts/build.sh first." >&2
      exit 1
    fi
    install -Dm755 target/release/sharething "$binary"
    install -Dm644 "data/$id.desktop" "$desktop"
    install -Dm644 "data/$id.svg" "$icon"
    install -Dm644 "data/$id-symbolic.svg" "$symbolic"
    install -Dm644 "data/$id.metainfo.xml" "$metainfo"
    # The desktop doesn't always look in ~/.local/bin.
    [ "$prefix" = /usr ] || sed -i "s|^Exec=.*|Exec=\"$prefix/bin/sharething\"|" "$desktop"
    ;;
  --uninstall) rm -f "$binary" "$desktop" "$icon" "$symbolic" "$metainfo" ;;
  *) echo "Usage: scripts/install.sh [--uninstall]" >&2; exit 2 ;;
esac

if [ -z "${DESTDIR:-}" ]; then
  # Makes the desktop notice. It also looks by itself, just later.
  touch "$root/share/icons/hicolor"
  update-desktop-database -q "$root/share/applications" 2>/dev/null || true
  gtk4-update-icon-cache -qtf "$root/share/icons/hicolor" 2>/dev/null || true
fi
