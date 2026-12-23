use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::time::Duration;

pub fn project_root() -> PathBuf {
    if let Some(root) = std::env::var_os("ASTRAL_HUB_ROOT") {
        return PathBuf::from(root);
    }
    if let Ok(exe) = std::env::current_exe() {
        // shipped layouts put the exe beside `data/` or bin/, so scan ancestors.
        for ancestor in exe.ancestors().skip(1).take(4) {
            if ancestor.join("data/config.json").is_file() {
                return ancestor.to_path_buf();
            }
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

#[cfg(unix)]
fn read_pid(root: &Path) -> Option<i32> {
    let value = std::fs::read_to_string(root.join("data/run/astrald.pid")).ok()?;
    value.trim().parse().ok().filter(|pid| *pid > 1)
}

#[cfg(unix)]
fn alive(pid: i32) -> bool {
    Path::new("/proc").join(pid.to_string()).is_dir()
}

/// run the project launcher so the tray starts/stops the gateway like the shortcut.
/// on windows the exe owns the gateway, so start is a no-op and stop only tears down.
pub fn launcher(root: &Path, args: &[&str]) -> String {
    #[cfg(unix)]
    {
        let script = root.join("scripts/astral-hub");
        if script.is_file() {
            let output = std::process::Command::new("bash")
                .arg(&script)
                .args(args)
                .env("ASTRAL_HUB_ROOT", root)
                .output();
            return match output {
                Ok(output) if output.status.success() => {
                    let text = String::from_utf8_lossy(&output.stdout);
                    text.lines()
                        .rev()
                        .find(|line| line.trim_start().starts_with("[ ok ]"))
                        .map(|line| line.trim().to_string())
                        .unwrap_or_else(|| "done".to_string())
                }
                Ok(output) => {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    stderr
                        .lines()
                        .rev()
                        .find(|line| !line.trim().is_empty())
                        .map(|line| line.trim().to_string())
                        .or_else(|| {
                            let stdout = String::from_utf8_lossy(&output.stdout);
                            stdout
                                .lines()
                                .rev()
                                .find(|line| !line.trim().is_empty())
                                .map(|line| line.trim().to_string())
                        })
                        .unwrap_or_else(|| format!("exit {}", output.status))
                }
                Err(error) => format!("could not run launcher: {error}"),
            };
        }
        // appimage/standalone: the running app owns the gateway, so stop tears it down.
        if args.contains(&"--stop-daemon") {
            shutdown(root);
            return "daemon stopped".to_string();
        }
        "the running app owns the gateway".to_string()
    }
    #[cfg(not(unix))]
    {
        if args.contains(&"--stop-daemon") {
            shutdown(root);
            "daemon stopped".to_string()
        } else {
            "the running app owns the gateway on windows".to_string()
        }
    }
}

/// stops the daemon, its bridge child and the warp containers.
pub fn shutdown(root: &Path) {
    #[cfg(unix)]
    if let Some(pid) = read_pid(root) {
        let _ = std::process::Command::new("kill")
            .arg("-TERM")
            .arg(pid.to_string())
            .status();
        for _ in 0..50 {
            if !alive(pid) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if alive(pid) {
            let _ = std::process::Command::new("kill")
                .arg("-KILL")
                .arg(pid.to_string())
                .status();
        }
    }
    let _ = std::fs::remove_file(root.join("data/run/astrald.pid"));
}
