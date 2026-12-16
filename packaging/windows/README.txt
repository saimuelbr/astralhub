Astral Hub — Windows distribution
=================================

A single executable: AstralHub.exe (daemon + Bun bridge + Slint UI).

Build
-----
  powershell -ExecutionPolicy Bypass -File scripts\build.ps1 -Os windows
  powershell -ExecutionPolicy Bypass -File scripts\build.ps1 -Os linux

Everything builds on the generic x86-64 baseline, so the same binary runs on any
x86-64 cpu.

Output: dist\windows-standard\AstralHub.exe

Installer
---------
  scripts/make-installer.sh        # invoked by build.sh --os windows

produces dist\windows-standard\AstralHub.exe

The setup is a single self-extracting executable (gui). It installs per-user to
%LOCALAPPDATA%\Programs\AstralHub with no admin rights, creates Start Menu and
Desktop shortcuts, registers an entry in Add/Remove Programs, and ships an
uninstaller. The payload (AstralHub.exe) is appended to the setup binary.

Run
---
  AstralHub.exe                         starts daemon + bridge + window
  AstralHub.exe run --bridge            headless gateway on 127.0.0.1:4319
  AstralHub.exe run --bridge --ui       gateway + window
  AstralHub.exe version                 print version
  AstralHub.exe check --json            validate config

Data lives under the current directory: data\config.json, data\logs, data\run.
The default config is written on first run.

Notes
-----
- The C runtime is linked statically; no Visual C++ redistributable needed.
- The Bun runtime is embedded, so no external Bun install is required.
- WARP routing runs natively in-process.
- The tray icon is provided by the Slint Win32 backend.
- The executable includes a monochrome app icon (packaging/astral.ico).
