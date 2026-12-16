#!/usr/bin/env bash
# build the self-extracting windows installer (AstralHub.exe) by appending the
# built AstralHub payload to the astral-installer gui.
set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)"
ENV="${ASTRAL_BUILD_ENV:-$HOME/astral-hub-buildenv}"
OUT_DIR="$ROOT/dist/windows-standard"
PAYLOAD="$OUT_DIR/AstralHub.payload.exe"
OUT="$OUT_DIR/AstralHub.exe"

if [[ ! -f "$PAYLOAD" ]]; then
  echo "missing payload: $PAYLOAD (build windows first)" >&2
  exit 1
fi

# reuse the isolated windows toolchain when present.
if [[ -x "$ENV/cargo/bin/cargo" ]]; then
  export CARGO_HOME="$ENV/cargo"
  export RUSTUP_HOME="$ENV/rustup"
  export PATH="$ENV/cargo/bin:$ENV/bin:$PATH"
  export XWIN_CACHE_DIR="$ENV/xwin"
fi

if [[ -n "${ASTRAL_EMBED_BUN:-}" ]]; then
  export ASTRAL_EMBEDDED_BUN="$ASTRAL_EMBED_BUN"
elif [[ -f "$ENV/bun/bun.exe" ]]; then
  export ASTRAL_EMBEDDED_BUN="$ENV/bun/bun.exe"
fi

echo "[installer] building astral-installer (baseline, crt-static) for windows-msvc"
RUSTFLAGS="-C target-feature=+crt-static" \
  cargo xwin build --release --target x86_64-pc-windows-msvc -p astral-installer

INST="$ROOT/target/x86_64-pc-windows-msvc/release/astral-installer.exe"
[[ -f "$INST" ]] || { echo "installer build missing: $INST" >&2; exit 1; }

python3 - "$INST" "$PAYLOAD" "$OUT" <<'PY'
import os
import struct
import sys

inst, payload, out = sys.argv[1], sys.argv[2], sys.argv[3]
MAGIC = b"ASTRAHUBPKG00001"
data = open(payload, "rb").read()
with open(out, "wb") as handle:
    handle.write(open(inst, "rb").read())
    handle.write(data)
    handle.write(struct.pack("<Q", len(data)))
    handle.write(MAGIC)
print(f"[installer] -> {out} ({os.path.getsize(out)} bytes; payload {len(data)} bytes)")
PY