#!/usr/bin/env bash
# package the linux build as a single-file AppImage.
#
# layout:
#   dist/linux-standard/AstralHub.AppImage
#
# the app keeps its user data under $XDG_DATA_HOME/astral-hub/data (default
# ~/.local/share/astral-hub/data), so an AppImage install reads the same files
# a previous install left behind.
set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)"
DIST="$ROOT/dist/linux-standard"
BIN="$DIST/AstralHub"
OUT="$DIST/AstralHub.AppImage"
ENV="${ASTRAL_BUILD_ENV:-$HOME/astral-hub-buildenv}"
APPIMAGETOOL="${APPIMAGETOOL:-$ENV/bin/appimagetool}"

[[ -f "$BIN" ]] || { echo "missing binary: $BIN (build linux first)" >&2; exit 1; }
[[ -x "$APPIMAGETOOL" ]] || { echo "missing appimagetool: $APPIMAGETOOL" >&2; exit 1; }

APPDIR="$(mktemp -d /tmp/opencode/appdir.XXXXXX)"
trap 'rm -rf "$APPDIR"' EXIT

mkdir -p "$APPDIR/usr/bin" "$APPDIR/usr/share/icons/hicolor/scalable/apps"
install -m 755 "$BIN" "$APPDIR/usr/bin/AstralHub"
install -m 644 "$ROOT/packaging/astralhub.svg" \
  "$APPDIR/usr/share/icons/hicolor/scalable/apps/astralhub.svg"
cp "$APPDIR/usr/share/icons/hicolor/scalable/apps/astralhub.svg" "$APPDIR/astralhub.svg"
cp "$APPDIR/usr/share/icons/hicolor/scalable/apps/astralhub.svg" "$APPDIR/.DirIcon"
chmod -R a+rX "$APPDIR"

cat >"$APPDIR/AppRun" <<'EOF'
#!/bin/sh
# resolve the install root, then hand control to the daemon and window.
self="$(readlink -f "$0")"
here="$(dirname "$self")"
root="${ASTRAL_HUB_ROOT:-${XDG_DATA_HOME:-$HOME/.local/share}/astral-hub}"
mkdir -p "$root/data"
export ASTRAL_HUB_ROOT="$root"
if [ "$#" -eq 0 ]; then
  exec "$here/usr/bin/AstralHub" --root "$root" --config "$root/data/config.json" \
    run --bind "${ASTRAL_HUB_BIND:-127.0.0.1:4319}" --bridge --ui
fi
exec "$here/usr/bin/AstralHub" --root "$root" --config "$root/data/config.json" "$@"
EOF
chmod 755 "$APPDIR/AppRun"

cat >"$APPDIR/astral-hub.desktop" <<'EOF'
[Desktop Entry]
Type=Application
Name=Astral Hub
GenericName=AI gateway
Comment=Your AI Gateway
Exec=AstralHub
Icon=astralhub
Terminal=false
Categories=Network;
StartupNotify=true
StartupWMClass=astral-desktop
EOF

ARCH=x86_64 "$APPIMAGETOOL" --no-appstream "$APPDIR" "$OUT"
chmod 755 "$OUT"
echo "[appimage] -> $OUT"
