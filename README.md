<p align="center">
  <img src="docs/astralhub-banner.svg" alt="Astral Hub — Your AI Gateway" width="100%">
</p>

<p align="center">
  <strong>Your Lightweight AI Gateway · +30 Models Free</strong>
</p>

<p align="center">
  <a href="LICENSE">
    <img src="https://img.shields.io/badge/license-PolyForm_Noncommercial_1.0.0-000000?style=flat-square" alt="License">
  </a>
  <a href="https://github.com/saimuelbr/astralhub">
    <img src="https://img.shields.io/github/languages/top/saimuelbr/astralhub?style=flat-square" alt="Language">
  </a>
  <a href="https://github.com/saimuelbr/astral-hub">
    <img src="https://img.shields.io/badge/platform-Linux%20%7C%20Windows-000000?style=flat-square" alt="Platform">
  </a>
</p>

---

- Some Models: **DeepSeek V4.1 1214 Flash**, **Muse Ember 1.1**, **Kimi K3.1 Pro** and more.

Astral Hub is a native AI gateway and desktop control panel. It routes requests from OpenAI-compatible clients to upstream providers, manages account pools with intelligent fallback and round-robin strategies, and enforces request-size limits through an adaptive payload guard.

The runtime is Rust — HTTP, configuration, account pool, and WARP routing live in a single binary. The desktop is native Slint: no Electron, no WebView, no HTML/CSS/JS.

---

## Features

- **Centralized AI gateway** — OpenAI-compatible `/v1/chat/completions`, `/v1/models`, and provider-specific endpoints.
- **Upstream request dispatch** — routes requests to the correct provider, normalizes Responses API bodies to Chat Completions, and applies token transforms.
- **Native WARP integration** — multiple isolated sandboxed connections to the WARP network, each with its own egress IP (not external application need).
- **Account pool with smart routing** — fallback and round-robin strategies, automatic suspension on 401/403/429, per-provider and per-account request-size budgets.
- **Model combos** — virtual models that expand to ordered lists of real models, with fallback or round-robin member selection.
- **Native desktop** — Slint UI, system tray, native notifications, adaptive layout.
- **Payload size guard** — exact serialized byte measurement; adaptive Lean-CTX recovery when requests exceed provider budgets.
- **Admin API** — config, accounts, combos, models, WARP, logs, and state management over loopback.

---

<details>
<summary><h2>Why Rust and Slint?</h2></summary>

Performance and efficiency were priorities from the beginning of Astral Hub. I wanted to build an application that delivers high performance while keeping resource consumption as low as possible, without compromising code quality or maintainability.

Rust provides the performance, memory safety and control needed for the core, while Slint offers a lightweight native UI framework that aligns with these goals. Together, they provide a solid foundation for a stable, efficient and maintainable application.

---
</details>

</details>

## Screenshots

<table>
  <tr>
    <td align="center"><img src="docs/Overview.png" alt="Overview" width="100%"></td>
    <td align="center"><img src="docs/Accounts.png" alt="Accounts" width="100%"></td>
  </tr>
  <tr>
    <td align="center"><img src="docs/Models.png" alt="Models" width="100%"></td>
    <td align="center"><img src="docs/Playground.png" alt="Playground" width="100%"></td>
  </tr>
  <tr>
    <td align="center"><img src="docs/Requests.png" alt="Requests" width="100%"></td>
    <td align="center"><img src="docs/Routing.png" alt="Routing" width="100%"></td>
  </tr>
  <tr>
    <td align="center"><img src="docs/Combos.png" alt="Combos" width="100%"></td>
    <td align="center"><img src="docs/Token.png" alt="Token" width="100%"></td>
  </tr>
  <tr>
    <td align="center"><img src="docs/Console.png" alt="Console" width="100%"></td>
    <td align="center"><img src="docs/Settings.png" alt="Settings" width="100%"></td>
  </tr>
  <tr>
    <td align="center"><img src="docs/Donate.png" alt="Donate" width="100%"></td>
    <td align="center"><img src="docs/About.png" alt="About" width="100%"></td>
  </tr>
</table>

---

## Architecture

```mermaid
flowchart LR
  Desktop[Desktop App<br/>Slint UI]
  Gateway[Gateway<br/>HTTP + SSE]
  TokenSaver[Token Saver<br/>Lean-CTX]
  Shape[Shape & Normalize<br/>Responses → Chat]
  Guard[Payload Guard<br/>Lean-CTX recovery]
  Bridge[Bun Bridge<br/>OpenCode TLS]
  WARP[WARP Egress<br/>Native sandboxes]
  Providers[(Upstream Providers)]

  Desktop -->|Admin API| Gateway
  Gateway --> TokenSaver
  Gateway --> Shape
  Gateway --> Guard
  Gateway --> Bridge
  Gateway --> WARP
  Bridge --> Providers
  WARP --> Providers
```

- **Desktop** → **Gateway** (loopback HTTP) for admin state.
- **Gateway** applies Token Saver, shapes Responses → Chat, validates payload size against provider budget.
- **WARP** runs native in-process sandboxes, each with its own egress IP.
- **Providers** receive plain HTTP/1.1 or SSE; gateway maps responses back to Chat Completions format.
- **Donations** — the donation system is powered by [ZPay](https://zpaysolution.com).

---

## Getting Started

### Prerequisites

- Linux (x86-64) or Windows (x86-64).
- Rust toolchain (`rust-toolchain.toml`, MSRV 1.85).
- Bun (embedded in release builds; `~/.bun/bin/bun` or `ASTRAL_BUN` at runtime otherwise).
- A graphical session for the desktop (X11/Wayland on Linux, DWM on Windows).
- [FULL-GUIDELINE.md](docs/FULL-GUIDELINE.md) — Complete provider configuration guide (account limits, strategies, WARP setup)

### Quick Start

Run the built binary from the repository root:

```bash
# Daemon + Bun bridge + desktop (default config data/config.json, bind 127.0.0.1:4319)
./target/release/astral-hub run --bridge --ui

# Headless server only (no window)
./target/release/astral-hub run --bridge
```

Closing the window hides it; the tray keeps the process alive and can restart or quit the daemon.

**Launcher (`scripts/astral-hub`)**

| Command | Description |
|---------|-------------|
| `scripts/astral-hub` | Start WARP + daemon + bridge + interface |
| `scripts/astral-hub --no-ui` | Daemon only (no interface) |
| `scripts/astral-hub --restart` | Restart daemon, then open interface |
| `scripts/astral-hub --status` | Show daemon, bridge, WARP, and UI state |
| `scripts/astral-hub --stop-daemon` | Stop daemon; WARP egress keeps running |
| `scripts/astral-hub --stop` | Stop daemon; WARP egress keeps running |

Useful env vars: `ASTRAL_HUB_SKIP_WARP=1`, `ASTRAL_HUB_SOFTWARE=1`, `ASTRAL_HUB_STOP_WITH_UI=1`, `ASTRAL_HUB_BIND`, `ASTRAL_HUB_URL`, `ASTRAL_CONFIG`.

---

## Local Development

```bash
git clone https://github.com/saimuelbr/astral-hub.git
cd astral-hub

# Fetch the Rust workspace dependencies
cargo fetch

# Debug build of the single binary (daemon + bridge + UI)
cargo build -p astrald

# Start: daemon + Bun bridge + desktop UI
./target/debug/astral-hub run --bridge --ui

# Headless server
./target/debug/astral-hub run --bridge

# Validate / migrate the config
./target/debug/astral-hub check
./target/debug/astral-hub migrate
```

`--bind <addr>` changes the listener, `ASTRAL_CONFIG` overrides the config path, and `ASTRAL_HUB_URL` points clients at another endpoint. Admin endpoints are loopback-only.

### Checks

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
slint-viewer --check ui/app.slint
```

---

## Building from Source

The release builder produces one self-contained executable per target on the generic x86-64 baseline.

```bash
# Linux -> dist/linux-standard/AstralHub (+ AstralHub.AppImage)
scripts/build-public.sh --os linux

# Windows -> dist/windows-standard/AstralHub.exe (self-extracting installer)
scripts/build-public.sh --os windows
```

On Windows with PowerShell:

```powershell
powershell -ExecutionPolicy Bypass -File scripts\build.ps1 -Os windows
```

The release profile uses fat LTO, one codegen unit, and symbol stripping. The Bun bridge script and runtime are embedded in the binary and extracted on first run; no separate Bun build step is required. Set `ASTRAL_EMBED_BUN` (or `ASTRAL_EMBEDDED_BUN`) to choose the Bun binary that is embedded.

Windows builds statically link the C runtime (`+crt-static`), so the executable runs without any Visual C++ redistributable. Cross-compiling Windows from Linux reuses a user-local toolchain (`rustup` + `cargo-xwin`) from `$ASTRAL_BUILD_ENV` (default `~/astral-hub-buildenv`) when present.

---

## Project Structure

```
astral-hub/
├── crates/
│   ├── astral-core/       # Shared config, types, provider registry
│   ├── astral-store/      # Config store, atomic writes, migrations
│   ├── astral-runtime/    # Account pools, cooldowns, logs, event bus
│   ├── astral-egress/     # HTTP/HTTPS client, WARP routing
│   ├── astral-providers/  # Provider-specific shaping, OpenCode, TokenHarbor, etc.
│   ├── astral-server/     # Gateway, admin API, routing, payload guard
│   ├── astral-warp/       # Native WARP supervisor, sandboxes, WireGuard
│   ├── astrald/           # Daemon binary (gateway + bridge + UI)
│   ├── astral-desktop/    # Native Slint desktop, tray, admin UI
│   └── astral-installer/  # Windows installer builder
├── sidecar/
│   └── opencode-bridge.ts # Bun sidecar (only TLS client for opencode.ai)
├── ui/                    # Slint sources (app.slint, components, theme)
├── scripts/               # Launcher, build scripts, installer
├── packaging/             # systemd unit, icons, packaging notes
├── docs/                  # Operator notes, FULL-GUIDELINE.md, screenshots
└── data/                  # Local config and backups (ignored by git)
```

---

## Resources

- [Issues](https://github.com/saimuelbr/astral-hub/issues) — Bug reports and feature requests
- [Releases](https://github.com/saimuelbr/astral-hub/releases) — Versioned binaries

---

## License

Astral Hub is licensed under the **PolyForm Noncommercial License 1.0.0** with additional terms.

- Non-commercial use only.
- No unauthorized resale or commercial redistribution.
- Mandatory attribution to Astral Hub.
- Forks and derivatives must preserve these terms.

See [LICENSE](LICENSE), [LICENSE-ADDITIONAL-TERMS.md](LICENSE-ADDITIONAL-TERMS.md), and [NOTICE](NOTICE) for the full terms.

---

<p align="center">
  <a href="https://discord.gg/HKKnBbEKej">
    <img src="https://img.shields.io/badge/Discord-CODENEXUS-5865F2?style=flat-square" alt="Discord">
  </a>
</p>
