# Packaging

## User systemd unit

Adjust the paths if the checkout is not `~/astral-hub`.

```bash
mkdir -p ~/.config/systemd/user
cp packaging/systemd/astral-hub.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now astral-hub.service
journalctl --user -u astral-hub.service -f
```

The unit keeps `/` and `$HOME` read-only and grants write access only to
`data/`. The daemon runs WARP egress in-process.

## Launcher and shortcut

```bash
./scripts/install-astral-hub
```

The installer builds only what is missing, prepares `data/`, and creates
`~/.local/bin/astral-hub`, the application-menu entry and the desktop shortcut
(icon from `packaging/astral-hub.svg`). Re-run it after updating the source so
the `.desktop` entry and launcher pick up new flags.

```bash
astral-hub                 # WARP + gateway + bridge + desktop app
astral-hub --no-ui         # gateway only (no interface)
astral-hub --stop-daemon   # stop the gateway, keep WARP egress
astral-hub --restart       # restart the gateway, then open the app
astral-hub --status        # gateway, bridge, WARP and interface state
```

The launcher reuses a daemon or WARP egress that is already running, and it
starts the desktop only once: a second launch from the icon just reuses the
running instance (the window lives in the tray). Closing the window hides it;
the tray keeps the process alive and offers *Start gateway*, *Stop gateway*,
*Refresh* and *Quit*. Failures started from the icon are reported through
`notify-send` and logged in `data/logs/launcher.log`.

For always-on operation without the interface, prefer the systemd unit above;
with it enabled use `systemctl --user stop/restart astral-hub` instead of
`astral-hub --stop-daemon`.

## Release build

```bash
cargo build --release --workspace
~/.bun/bin/bun build --compile --minify sidecar/opencode-bridge.ts \
  --outfile target/release/astral-bridge
```

Keep `target/release/astral-bridge` next to the daemon or set
`ASTRAL_BRIDGE_BIN`; otherwise the daemon falls back to Bun plus
`sidecar/opencode-bridge.ts`.

Do not copy `data/config.json` into a package or image. Provision it on the
target machine with mode `0600`.
