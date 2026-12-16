#!/usr/bin/env bash
# Astral Hub release builder.
#
# produces a single self-contained executable on the generic x86-64 baseline:
#   linux   -> dist/linux-standard/AstralHub
#   windows -> dist/windows-standard/AstralHub.exe   (self-extracting installer)
#
# usage:
#   scripts/build-public.sh --os linux
#   scripts/build-public.sh --os windows
#
# a user-local toolchain (rustup + cargo-xwin) is reused from
# $ASTRAL_BUILD_ENV (default: ~/astral-hub-buildenv) when present.
set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)"
DIST="$ROOT/dist"
ENV="${ASTRAL_BUILD_ENV:-$HOME/astral-hub-buildenv}"

# reuse an isolated toolchain when it exists, without touching the system one.
if [[ -x "$ENV/cargo/bin/cargo" ]]; then
  export CARGO_HOME="$ENV/cargo"
  export RUSTUP_HOME="$ENV/rustup"
  export PATH="$ENV/cargo/bin:$ENV/bin:$PATH"
  export XWIN_CACHE_DIR="$ENV/xwin"
fi

CARGO="$(command -v cargo)"
OS=""
DEBUG=0

# The donations API URL must be supplied by the build environment.
DONATE_URL="${ASTRAL_DONATIONS_API_URL:-${ASTRAL_DONATE_API_URL:-}}"

usage() {
  cat <<'EOF'
Astral Hub release builder.

  scripts/build-public.sh --os linux   -> dist/linux-standard/AstralHub
  scripts/build-public.sh --os windows -> dist/windows-standard/AstralHub.exe

env:
  ASTRAL_BUILD_ENV       toolchain dir (default ~/astral-hub-buildenv)
  ASTRAL_EMBED_BUN       bun binary to embed
  ASTRAL_DONATIONS_API_URL  donations API URL for release builds

pass --dev to build without the donations API URL.
EOF
  exit 0
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --os) OS="${2:-}"; shift 2 ;;
    --dev) DONATE_URL=""; shift ;;
    --debug) DEBUG=1; shift ;;
    -h|--help) usage ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done

case "${OS:-}" in
  linux|windows|"") ;;
  *) echo "os must be linux or windows" >&2; exit 2 ;;
esac

bun_for() {
  local os="$1"
  if [[ -n "${ASTRAL_EMBED_BUN:-}" ]]; then
    printf '%s' "$ASTRAL_EMBED_BUN"
  elif [[ "$os" == "windows" && -f "$ENV/bun/bun.exe" ]]; then
    printf '%s' "$ENV/bun/bun.exe"
  elif [[ -x "$HOME/.bun/bin/bun" ]]; then
    printf '%s' "$HOME/.bun/bin/bun"
  fi
}

build_one() {
  local os="$1"
  local rust_target out_name out_dir
  case "$os" in
    linux) rust_target="x86_64-unknown-linux-gnu"; out_name="AstralHub" ;;
    windows) rust_target="x86_64-pc-windows-msvc"; out_name="AstralHub.exe" ;;
  esac
  out_dir="$DIST/$os-standard"

  if [[ -z "$DONATE_URL" && "$DEBUG" != "1" ]]; then
    echo "[build] ERROR: donations API URL is not configured. Set ASTRAL_DONATIONS_API_URL or use --dev." >&2
    exit 1
  fi

  local bun embed_env=()
  bun="$(bun_for "$os")"
  if [[ -n "$bun" && -f "$bun" ]]; then
    embed_env=(ASTRAL_EMBEDDED_BUN="$bun")
    echo "[build] $os - embedding bun: $bun"
  else
    echo "[build] $os - no bun to embed (OpenCode bridge needs Bun on PATH)"
  fi

  local profile=(--release)
  [[ "$DEBUG" == "1" ]] && profile=()

  echo "[build] $os - rustflags: (baseline)"
  echo "[build] $os - donate url: ${DONATE_URL:-disabled}"
  local -a cmd
  if [[ "$os" == "windows" ]]; then
    if [[ -z "${CARGO_HOME:-}" || ! -x "$ENV/bin/cargo-xwin" ]]; then
      echo "[build] windows build needs the local env at $ENV (cargo-xwin)" >&2
      exit 3
    fi
    cmd=("$CARGO" xwin build "${profile[@]}" --target "$rust_target" -p astrald)
  else
    cmd=("$CARGO" build "${profile[@]}" --target "$rust_target" -p astrald)
  fi

  env ASTRAL_DONATE_API_URL="$DONATE_URL" "${embed_env[@]}" "${cmd[@]}"

  mkdir -p "$out_dir"
  local src
  if [[ "$DEBUG" == "1" ]]; then
    src="$ROOT/target/$rust_target/debug/astral-hub${out_name#AstralHub}"
  else
    src="$ROOT/target/$rust_target/release/astral-hub${out_name#AstralHub}"
  fi
  if [[ "$os" == "windows" && "$DEBUG" != "1" ]]; then
    # the shipped artifact is the self-extracting installer named AstralHub.exe;
    # the payload is a build input, removed after packaging.
    local payload="$out_dir/AstralHub.payload.exe"
    cp "$src" "$payload"
    echo "[build] $os - building self-extracting installer"
    "$ROOT/scripts/make-installer.sh"
    rm -f "$payload"
    echo "[build] -> $out_dir/AstralHub.exe"
  elif [[ "$os" == "linux" && "$DEBUG" != "1" ]]; then
    # the shipped artifact is a single-file AppImage; the raw binary is the input.
    cp "$src" "$out_dir/AstralHub"
    chmod +x "$out_dir/AstralHub"
    echo "[build] $os - building AppImage"
    "$ROOT/scripts/make-appimage.sh"
    echo "[build] -> $out_dir/AstralHub.AppImage"
  else
    cp "$src" "$out_dir/$out_name"
    chmod +x "$out_dir/$out_name" 2>/dev/null || true
    echo "[build] -> $out_dir/$out_name"
  fi
}

if [[ -z "$OS" ]]; then
  usage
else
  build_one "$OS"
fi
