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

mkdir -p "$APPDIR/usr/bin" \
  "$APPDIR/usr/share/icons/hicolor/scalable/apps" \
  "$APPDIR/usr/share/icons/hicolor/256x256/apps"
install -m 755 "$BIN" "$APPDIR/usr/bin/AstralHub"
install -m 644 "$ROOT/packaging/astralhub.svg" \
  "$APPDIR/usr/share/icons/hicolor/scalable/apps/astralhub.svg"
cp "$APPDIR/usr/share/icons/hicolor/scalable/apps/astralhub.svg" "$APPDIR/astralhub.svg"

# appimagetool wants a square 256x256 PNG icon (Icon=astralhub in the .desktop
# file); a 1-bit or non-square PNG is rejected. render a proper RGBA icon at the
# hicolor 256x256 path and at the top level, then let appimagetool derive .DirIcon.
ICON_PNG="$APPDIR/usr/share/icons/hicolor/256x256/apps/astralhub.png"
render_png() {
  local out="$1"
  if command -v convert >/dev/null 2>&1; then
    convert -background none -density 512 "$ROOT/packaging/astralhub.svg" \
      -resize 256x256 -gravity center -background none -extent 256x256 \
      "PNG32:$out" 2>/dev/null && return 0
  fi
  if command -v magick >/dev/null 2>&1; then
    magick -background none -density 512 "$ROOT/packaging/astralhub.svg" \
      -resize 256x256 -gravity center -background none -extent 256x256 \
      "PNG32:$out" 2>/dev/null && return 0
  fi
  if command -v rsvg-convert >/dev/null 2>&1; then
    rsvg-convert -w 256 -h 256 -o "$out" "$ROOT/packaging/astralhub.svg" 2>/dev/null && return 0
  fi
  if command -v inkscape >/dev/null 2>&1; then
    inkscape -w 256 -h 256 -o "$out" "$ROOT/packaging/astralhub.svg" 2>/dev/null && return 0
  fi
  return 1
}
if render_png "$ICON_PNG"; then
  cp "$ICON_PNG" "$APPDIR/astralhub.png"
fi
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
