// self-extracting windows setup. the payload is appended by make-installer.sh and
// installed per-user under %localappdata% with shortcuts and an uninstaller.
#![cfg_attr(all(not(debug_assertions), windows), windows_subsystem = "windows")]
#![allow(deprecated)]

// declared for every target; only the install logic is windows-only.
slint::slint! {
    export component SetupWindow inherits Window {
        title: root.window-title;
        icon: @image-url("../../../packaging/astralhub.svg");
        width: 440px;
        height: 300px;
        background: #0a0a0c;
        in-out property <string> window-title: "AstralHub - Install";
        in-out property <string> subtitle: "Your AI Gateway — per-user installer";
        in-out property <int> progress: 0;
        in-out property <string> status: "Ready to install Astral Hub.";
        in-out property <bool> done: false;
        in-out property <bool> busy: false;
        in-out property <bool> can-launch: true;
        in-out property <string> version: "";
        in-out property <string> action-label: "Install";
        in-out property <string> busy-label: "Installing…";
        callback start-install();
        callback launch-app();
        callback quit();

        VerticalLayout {
            padding: 28px;
            spacing: 14px;
            alignment: space-between;
            VerticalLayout {
                spacing: 8px;
                Text { text: "Astral Hub"; color: #f7f7f8; font-size: 26px; font-weight: 600; }
                Text { text: root.subtitle; color: #9d9da6; font-size: 13px; }
                Text { text: "version"; color: #61616b; font-size: 11px; font-family: "monospace"; }
                Text { text: root.version; color: #61616b; font-size: 11px; font-family: "monospace"; }
            }
            VerticalLayout {
                spacing: 10px;
                Rectangle {
                    height: 8px;
                    border-radius: 4px;
                    background: #1a1a1e;
                    Rectangle {
                        width: parent.width * (root.progress / 100.0);
                        height: 100%;
                        border-radius: 4px;
                        background: #ffffff;
                        animate width { duration: 120ms; }
                    }
                }
                Text { text: root.status; color: #9d9da6; font-size: 12px; }
            }
            HorizontalLayout {
                spacing: 10px;
                alignment: end;
                VerticalLayout { horizontal-stretch: 1; }
                if !root.done : Rectangle {
                    height: 38px; width: 130px; border-radius: 9px;
                    background: root.busy ? #2c2c32 : #ffffff;
                    Text {
                        text: root.busy ? root.busy-label : root.action-label;
                        color: root.busy ? #9d9da6 : #000000;
                        font-size: 13px; font-weight: 600;
                        horizontal-alignment: center; vertical-alignment: center;
                    }
                    TouchArea { clicked => { if (!root.busy) { root.start-install(); } } }
                }
                if root.done && root.can-launch : Rectangle {
                    height: 38px; width: 130px; border-radius: 9px; background: #ffffff;
                    Text { text: "Launch Astral Hub"; color: #000000; font-size: 13px; font-weight: 600; horizontal-alignment: center; vertical-alignment: center; }
                    TouchArea { clicked => { root.launch-app(); } }
                }
                Rectangle {
                    height: 38px; width: 92px; border-radius: 9px;
                    background: transparent; border-width: 1px; border-color: #202024;
                    Text { text: root.done ? "Finish" : "Cancel"; color: #9d9da6; font-size: 13px; horizontal-alignment: center; vertical-alignment: center; }
                    TouchArea { clicked => { root.quit(); } }
                }
            }
        }
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("astral-installer targets windows; run AstralHub.exe on windows.");
}

#[cfg(windows)]
fn main() {
    app::run();
}

#[cfg(windows)]
mod app {
    use std::fs::File;
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use slint::ComponentHandle;

    use crate::SetupWindow;

    const MAGIC: &[u8; 16] = b"ASTRAHUBPKG00001";
    const TRAILER: u64 = 24;
    // the app icon, written next to the install so every shortcut points at a
    // stable file instead of the exe resource (which windows icon-caches).
    const ICON_BYTES: &[u8] = include_bytes!("../../../packaging/astral.ico");

    pub fn run() {
        let uninstall = uninstall_mode();
        let ui = SetupWindow::new().expect("setup window");
        ui.set_version(env!("CARGO_PKG_VERSION").into());
        if uninstall {
            ui.set_window_title("AstralHub - Our Time Was Good".into());
            ui.set_subtitle("Your AI Gateway — uninstaller".into());
            ui.set_action_label("Uninstall".into());
            ui.set_busy_label("Uninstalling…".into());
            ui.set_can_launch(false);
            ui.set_status("Remove Astral Hub from this PC? Your data stays.".into());
        } else if existing_install() {
            ui.set_action_label("Update".into());
            ui.set_status("Astral Hub is already installed. Click Update to upgrade.".into());
        } else {
            ui.set_subtitle("Your AI Gateway — per-user installer".into());
            ui.set_action_label("Install".into());
            ui.set_busy_label("Installing…".into());
        }
        let weak = ui.as_weak();

        ui.on_start_install({
            let weak = weak.clone();
            move || {
                let Some(ui) = weak.upgrade() else { return };
                ui.set_busy(true);
                ui.set_status(if uninstall {
                    "Removing…".into()
                } else {
                    "Installing…".into()
                });
                let weak = weak.clone();
                std::thread::spawn(move || {
                    let result = if uninstall {
                        remove(|percent, status| {
                            let weak = weak.clone();
                            let status = status.to_string();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak.upgrade() {
                                    ui.set_progress(percent as i32);
                                    ui.set_status(status.into());
                                }
                            });
                        })
                        .map(|_| PathBuf::new())
                    } else {
                        install(|percent, status| {
                            let weak = weak.clone();
                            let status = status.to_string();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak.upgrade() {
                                    ui.set_progress(percent as i32);
                                    ui.set_status(status.into());
                                }
                            });
                        })
                    };
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak.upgrade() {
                            ui.set_busy(false);
                            match result {
                                Ok(_) => {
                                    ui.set_progress(100);
                                    ui.set_done(true);
                                    ui.set_status(if uninstall {
                                        "Removed. You can close this window.".into()
                                    } else {
                                        "Installed. Launch it from the Start Menu anytime.".into()
                                    });
                                }
                                Err(error) => {
                                    let verb = if uninstall { "Remove" } else { "Install" };
                                    ui.set_status(format!("{verb} failed: {error}").into())
                                }
                            }
                        }
                    });
                });
            }
        });

        ui.on_launch_app({
            let weak = weak.clone();
            move || {
                if let Ok(dir) = install_dir() {
                    let _ = Command::new(dir.join("AstralHub.exe"))
                        .current_dir(&dir)
                        .spawn();
                }
                if let Some(ui) = weak.upgrade() {
                    let _ = ui.hide();
                }
                std::process::exit(0);
            }
        });

        ui.on_quit(move || std::process::exit(0));

        ui.run().expect("event loop");
    }

    fn install(mut progress: impl FnMut(u32, &'static str)) -> Result<PathBuf, String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let (offset, len) = payload_range(&exe)?;
        let dir = install_dir()?;
        std::fs::create_dir_all(&dir).map_err(|e| format!("create install dir: {e}"))?;
        let target = dir.join("AstralHub.exe");
        // a running instance holds the exe open; stop it before overwriting.
        progress(2, "Stopping Astral Hub…");
        stop_running();
        progress(3, "Extracting Astral Hub…");
        copy_payload(&exe, offset, len, &target, |pct| {
            progress((3 + (pct * 82 / 100)) as u32, "Extracting Astral Hub…");
        })?;
        progress(88, "Creating shortcuts…");
        let icon = dir.join("AstralHub.ico");
        std::fs::write(&icon, ICON_BYTES).map_err(|e| format!("write icon: {e}"))?;
        write_uninstaller_stub(&exe, offset, &dir)?;
        configure(&dir, &target)?;
        progress(100, "Done");
        Ok(target)
    }

    /// whether astral hub is already installed for this user.
    fn existing_install() -> bool {
        install_dir()
            .map(|dir| dir.join("AstralHub.exe").exists())
            .unwrap_or(false)
    }

    /// force-stop the installed app before replacing its exe. the setup is named
    /// `AstralHub.exe` too, so skip this process by pid.
    fn stop_running() {
        let script = format!(
            "Get-Process AstralHub -ErrorAction SilentlyContinue | Where-Object {{ $_.Id -ne {} }} | Stop-Process -Force",
            std::process::id()
        );
        let _ = run_hidden(
            "powershell",
            &[
                "-NoProfile",
                "-WindowStyle",
                "Hidden",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                &script,
            ],
        );
        std::thread::sleep(std::time::Duration::from_millis(700));
    }

    fn install_dir() -> Result<PathBuf, String> {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("USERPROFILE")
                    .map(|home| PathBuf::from(home).join("AppData").join("Local"))
            })
            .ok_or_else(|| "cannot locate LOCALAPPDATA".to_string())?;
        Ok(base.join("Programs").join("AstralHub"))
    }

    fn payload_range(exe: &Path) -> Result<(u64, u64), String> {
        let mut file = File::open(exe).map_err(|e| e.to_string())?;
        let size = file.metadata().map_err(|e| e.to_string())?.len();
        if size < TRAILER {
            return Err("this installer has no embedded payload".to_string());
        }
        file.seek(SeekFrom::End(-(TRAILER as i64)))
            .map_err(|e| e.to_string())?;
        let mut trailer = [0u8; TRAILER as usize];
        file.read_exact(&mut trailer).map_err(|e| e.to_string())?;
        if &trailer[8..24] != MAGIC {
            return Err("installer payload marker is missing".to_string());
        }
        let len = u64::from_le_bytes(trailer[0..8].try_into().expect("8 bytes"));
        if len == 0 || len + TRAILER > size {
            return Err("installer payload size is invalid".to_string());
        }
        Ok((size - TRAILER - len, len))
    }

    fn copy_payload(
        exe: &Path,
        offset: u64,
        len: u64,
        dest: &Path,
        mut progress: impl FnMut(u64),
    ) -> Result<(), String> {
        let mut src = File::open(exe).map_err(|e| e.to_string())?;
        src.seek(SeekFrom::Start(offset))
            .map_err(|e| e.to_string())?;
        let mut out = File::create(dest).map_err(|e| format!("write {}: {e}", dest.display()))?;
        let mut buffer = vec![0u8; 64 * 1024];
        let mut remaining = len;
        let mut written = 0u64;
        while remaining > 0 {
            let want = remaining.min(buffer.len() as u64) as usize;
            let read = src.read(&mut buffer[..want]).map_err(|e| e.to_string())?;
            if read == 0 {
                break;
            }
            out.write_all(&buffer[..read]).map_err(|e| e.to_string())?;
            remaining -= read as u64;
            written += read as u64;
            progress(written.saturating_mul(100) / len.max(1));
        }
        out.flush().map_err(|e| e.to_string())?;
        Ok(())
    }

    /// whether this run is the uninstaller: a file named like the uninstaller or
    /// an explicit --uninstall flag.
    fn uninstall_mode() -> bool {
        if std::env::args().any(|a| a.eq_ignore_ascii_case("--uninstall")) {
            return true;
        }
        std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()))
            .map(|n| n.contains("uninstall"))
            .unwrap_or(false)
    }

    /// copy the installer stub (everything before the payload) so the installed
    /// uninstaller is a small exe of the same kind, not a copy of the payload.
    fn copy_prefix(exe: &Path, offset: u64, dest: &Path) -> Result<(), String> {
        let mut src = File::open(exe).map_err(|e| e.to_string())?;
        let mut out = File::create(dest).map_err(|e| format!("write {}: {e}", dest.display()))?;
        let mut remaining = offset;
        let mut buffer = vec![0u8; 64 * 1024];
        while remaining > 0 {
            let want = remaining.min(buffer.len() as u64) as usize;
            let read = src.read(&mut buffer[..want]).map_err(|e| e.to_string())?;
            if read == 0 {
                break;
            }
            out.write_all(&buffer[..read]).map_err(|e| e.to_string())?;
            remaining -= read as u64;
        }
        out.flush().map_err(|e| e.to_string())?;
        Ok(())
    }

    fn write_uninstaller_stub(exe: &Path, offset: u64, dir: &Path) -> Result<(), String> {
        copy_prefix(exe, offset, &dir.join("Astral Hub - Uninstall.exe"))
    }

    /// remove astral hub: stop it, drop shortcuts + registry, then let a detached
    /// shell delete the install dir once this process exits (its own exe is inside
    /// that dir and would otherwise stay locked).
    fn remove(mut progress: impl FnMut(u32, &'static str)) -> Result<(), String> {
        use std::os::windows::process::CommandExt;
        let dir = install_dir()?;
        progress(30, "Stopping Astral Hub…");
        stop_running();
        progress(70, "Removing shortcuts and files…");
        let script = REMOVE_PS
            .replace("{DIR}", &ps_quote(&dir))
            .replace("{PID}", &std::process::id().to_string());
        let path = std::env::temp_dir().join("astral-uninstall.ps1");
        std::fs::write(&path, script).map_err(|e| e.to_string())?;
        let _ = Command::new("powershell")
            .args([
                "-NoProfile",
                "-WindowStyle",
                "Hidden",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
                &path.to_string_lossy(),
            ])
            .creation_flags(0x0800_0000)
            .spawn();
        progress(100, "Done");
        Ok(())
    }

    fn configure(dir: &Path, exe: &Path) -> Result<(), String> {
        let script = INSTALL_PS
            .replace("{EXE}", &ps_quote(exe))
            .replace("{DIR}", &ps_quote(dir))
            .replace("{VERSION}", env!("CARGO_PKG_VERSION"))
            .replace("{ICON}", &ps_quote(&dir.join("AstralHub.ico")));
        let path = dir.join("setup.ps1");
        std::fs::write(&path, script).map_err(|e| e.to_string())?;
        let res = run_hidden(
            "powershell",
            &[
                "-NoProfile",
                "-WindowStyle",
                "Hidden",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
                &path.to_string_lossy(),
            ],
        );
        let _ = std::fs::remove_file(&path); // transient setup script, not a user resource
        res
    }

    fn ps_quote(path: &Path) -> String {
        path.to_string_lossy().replace('\'', "''")
    }

    fn run_hidden(program: &str, args: &[&str]) -> Result<(), String> {
        use std::os::windows::process::CommandExt;
        let status = Command::new(program)
            .args(args)
            .creation_flags(0x0800_0000)
            .status()
            .map_err(|e| e.to_string())?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("{program} exited with {status}"))
        }
    }

    const INSTALL_PS: &str = r#"$ErrorActionPreference = 'SilentlyContinue'
$exe = '{EXE}'
$dir = '{DIR}'
$icon = '{ICON}'
$ws = New-Object -ComObject WScript.Shell
$startMenu = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\Astral Hub.lnk'
$lnk = $ws.CreateShortcut($startMenu)
$lnk.TargetPath = $exe
$lnk.WorkingDirectory = $dir
$lnk.IconLocation = $icon
$lnk.Description = 'Astral Hub'
$lnk.Save()
$desktop = Join-Path ([Environment]::GetFolderPath('Desktop')) 'Astral Hub.lnk'
$lnk2 = $ws.CreateShortcut($desktop)
$lnk2.TargetPath = $exe
$lnk2.WorkingDirectory = $dir
$lnk2.IconLocation = $icon
$lnk2.Description = 'Astral Hub'
$lnk2.Save()
$un = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\Astral Hub - Uninstall.lnk'
$unlnk = $ws.CreateShortcut($un)
$unlnk.TargetPath = (Join-Path $dir 'Astral Hub - Uninstall.exe')
$unlnk.WorkingDirectory = $dir
$unlnk.IconLocation = $icon
$unlnk.Description = 'Uninstall Astral Hub'
$unlnk.Save()
$key = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\AstralHub'
New-Item -Path $key -Force | Out-Null
New-ItemProperty -Path $key -Name DisplayName -Value 'Astral Hub' -PropertyType String -Force | Out-Null
New-ItemProperty -Path $key -Name DisplayVersion -Value '{VERSION}' -PropertyType String -Force | Out-Null
New-ItemProperty -Path $key -Name Publisher -Value 'Astral Hub' -PropertyType String -Force | Out-Null
New-ItemProperty -Path $key -Name InstallLocation -Value $dir -PropertyType String -Force | Out-Null
New-ItemProperty -Path $key -Name DisplayIcon -Value $icon -PropertyType String -Force | Out-Null
New-ItemProperty -Path $key -Name NoModify -Value 1 -PropertyType DWord -Force | Out-Null
New-ItemProperty -Path $key -Name NoRepair -Value 1 -PropertyType DWord -Force | Out-Null
$uninstall = '"' + (Join-Path $dir 'Astral Hub - Uninstall.exe') + '"'
New-ItemProperty -Path $key -Name UninstallString -Value $uninstall -PropertyType String -Force | Out-Null
"#;

    const REMOVE_PS: &str = r#"$ErrorActionPreference = 'SilentlyContinue'
$dir = '{DIR}'
Get-Process AstralHub -ErrorAction SilentlyContinue | Where-Object { $_.Id -ne {PID} } | Stop-Process -Force
Remove-Item (Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\Astral Hub.lnk') -Force
Remove-Item (Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\Astral Hub - Uninstall.lnk') -Force
Remove-Item (Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\Astral Hub Uninstall.lnk') -Force
Remove-Item (Join-Path ([Environment]::GetFolderPath('Desktop')) 'Astral Hub.lnk') -Force
Remove-Item 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\AstralHub' -Recurse -Force
$pidToWait = {PID}
try { Wait-Process -Id $pidToWait -Timeout 15 -ErrorAction SilentlyContinue } catch {}
# poll briefly until the locks on this process's own files are released
for ($i = 0; $i -lt 20; $i++) {
    try {
        if (Test-Path $dir) { Remove-Item $dir -Recurse -Force }
        if (-not (Test-Path $dir)) { break }
    } catch {}
    Start-Sleep -Milliseconds 500
}
if (Test-Path $dir) { Remove-Item $dir -Recurse -Force }
Remove-Item $PSCommandPath -Force
"#;
}
