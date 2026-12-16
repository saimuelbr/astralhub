use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rand::RngCore;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, RwLock};
use tokio::time::timeout;

use super::client::{BridgeClient, BridgeError};

// bundled at build time so a single binary can start the bridge without the repo.
const EMBEDDED_BRIDGE_SCRIPT: &str = include_str!("../../../../sidecar/opencode-bridge.ts");

fn materialize_embedded_script() -> Option<PathBuf> {
    let dir = std::env::temp_dir().join("astral-hub");
    if std::fs::create_dir_all(&dir).is_err() {
        return None;
    }
    let path = dir.join(format!("opencode-bridge-{}.ts", std::process::id()));
    if std::fs::write(&path, EMBEDDED_BRIDGE_SCRIPT).is_err() {
        return None;
    }
    Some(path)
}

// the runtime baked at build time; only present when the build embedded bun.
#[cfg(astral_embedded_bun)]
const EMBEDDED_BUN: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/embedded-bun"));

// extract the embedded bun runtime to a stable cache path; none when not embedded.
fn materialize_embedded_bun() -> Option<PathBuf> {
    #[cfg(astral_embedded_bun)]
    {
        let dir = std::env::temp_dir().join("astral-hub");
        std::fs::create_dir_all(&dir).ok()?;
        let path = dir.join(format!("bun-embedded{}", std::env::consts::EXE_SUFFIX));
        let current = std::fs::read(&path).ok();
        if current.as_deref() != Some(EMBEDDED_BUN) {
            std::fs::write(&path, EMBEDDED_BUN).ok()?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755));
            }
        }
        Some(path)
    }
    #[cfg(not(astral_embedded_bun))]
    {
        None
    }
}

#[derive(Debug, Clone)]
pub struct BridgeConfig {
    pub binary: Option<PathBuf>,
    pub bun: PathBuf,
    pub script: Option<PathBuf>,
    pub workdir: PathBuf,
    pub ready_timeout: Duration,
}

impl BridgeConfig {
    pub fn from_root(root: impl AsRef<Path>) -> Self {
        let root = root.as_ref().to_path_buf();
        let binary = std::env::var_os("ASTRAL_BRIDGE_BIN")
            .map(PathBuf::from)
            .or_else(|| {
                ["target/release/astral-bridge", "target/debug/astral-bridge"]
                    .iter()
                    .map(|path| root.join(path))
                    .find(|path| path.exists())
            });
        let bun = std::env::var_os("ASTRAL_BUN")
            .map(PathBuf::from)
            .or_else(materialize_embedded_bun)
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .map(|home| home.join(".bun/bin/bun"))
                    .filter(|path| path.exists())
            })
            .or_else(|| {
                // windows installs bun as an exe under the user profile.
                std::env::var_os("USERPROFILE")
                    .map(PathBuf::from)
                    .map(|home| home.join(".bun/bin/bun.exe"))
                    .filter(|path| path.exists())
            })
            .unwrap_or_else(|| PathBuf::from(format!("bun{}", std::env::consts::EXE_SUFFIX)));
        let script = std::env::var_os("ASTRAL_BRIDGE_SCRIPT")
            .map(PathBuf::from)
            .or_else(|| {
                let path = root.join("sidecar/opencode-bridge.ts");
                if path.exists() {
                    Some(path)
                } else {
                    None
                }
            })
            .or_else(materialize_embedded_script);
        Self {
            binary,
            bun,
            script,
            workdir: root,
            ready_timeout: Duration::from_secs(10),
        }
    }
}

#[derive(Debug, Error)]
pub enum SupervisorError {
    #[error("bridge spawn failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("bridge did not become ready: {0}")]
    NotReady(String),
    #[error("bridge handshake failed: {0}")]
    Bridge(#[from] BridgeError),
    #[error("bridge is not running")]
    NotRunning,
}

pub struct BridgeSupervisor {
    config: BridgeConfig,
    token: String,
    child: Mutex<Option<Child>>,
    client: RwLock<Option<BridgeClient>>,
    restart_lock: Mutex<()>,
    shutdown: AtomicBool,
}

impl std::fmt::Debug for BridgeSupervisor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BridgeSupervisor")
            .field("config", &self.config)
            .field("shutdown", &self.shutdown.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl BridgeSupervisor {
    pub fn new(config: BridgeConfig) -> Self {
        let mut random = [0u8; 32];
        rand::rng().fill_bytes(&mut random);
        Self {
            config,
            token: hex::encode(random),
            child: Mutex::new(None),
            client: RwLock::new(None),
            restart_lock: Mutex::new(()),
            shutdown: AtomicBool::new(false),
        }
    }

    pub async fn start(&self) -> Result<BridgeClient, SupervisorError> {
        self.shutdown.store(false, Ordering::Relaxed);
        let mut command = if let Some(binary) = &self.config.binary {
            let mut command = Command::new(binary);
            command.current_dir(&self.config.workdir);
            command
        } else {
            let script = self
                .config
                .script
                .as_ref()
                .filter(|path| path.exists())
                .ok_or_else(|| {
                    SupervisorError::NotReady("bridge script missing and none embedded".to_string())
                })?;
            let mut command = Command::new(&self.config.bun);
            command
                .arg("run")
                .arg(script)
                .current_dir(&self.config.workdir);
            command
        };
        command
            .env("ASTRAL_BRIDGE_TOKEN", &self.token)
            .env("ASTRAL_BRIDGE_PARENT", std::process::id().to_string())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        // a windows gui build has no console; hide the one bun would spawn.
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);
        let mut child = command.spawn()?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| SupervisorError::NotReady("bridge stdout missing".to_string()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| SupervisorError::NotReady("bridge stderr missing".to_string()))?;

        let mut lines = BufReader::new(stdout).lines();
        let mut port = None;
        let deadline = tokio::time::Instant::now() + self.config.ready_timeout;
        while tokio::time::Instant::now() < deadline {
            match timeout(Duration::from_millis(250), lines.next_line()).await {
                Ok(Ok(Some(line))) => {
                    if let Some(value) = line.strip_prefix("ASTRAL_BRIDGE_READY ") {
                        port = Some(value.trim().parse::<u16>().map_err(|error| {
                            SupervisorError::NotReady(format!("invalid ready port: {error}"))
                        })?);
                        break;
                    }
                    tracing::debug!(line = %line, "bridge stdout");
                }
                Ok(Ok(None)) => {
                    return Err(SupervisorError::NotReady(
                        "bridge exited before ready".to_string(),
                    ));
                }
                Ok(Err(error)) => return Err(SupervisorError::Io(error)),
                Err(_) => {}
            }
        }
        let port = port.ok_or_else(|| {
            SupervisorError::NotReady("ASTRAL_BRIDGE_READY was not printed".to_string())
        })?;

        tokio::spawn(async move {
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::debug!(line = %line, "bridge stdout");
            }
        });
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::warn!(line = %line, "bridge stderr");
            }
        });

        let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let client = match BridgeClient::connect(address, self.token.clone()).await {
            Ok(client) => client,
            Err(error) => {
                let _ = child.kill().await;
                return Err(SupervisorError::Bridge(error));
            }
        };
        *self.client.write().await = Some(client.clone());
        *self.child.lock().await = Some(child);
        Ok(client)
    }

    pub async fn client(&self) -> Option<BridgeClient> {
        self.client.read().await.clone()
    }

    pub async fn is_up(&self) -> bool {
        self.client
            .read()
            .await
            .as_ref()
            .is_some_and(|client| !client.is_closed())
    }

    pub async fn health(&self) -> Result<(), BridgeError> {
        let client = self.client().await.ok_or(BridgeError::Closed)?;
        client.ping(Duration::from_secs(2)).await
    }

    pub async fn restart(&self) -> Result<BridgeClient, SupervisorError> {
        let _guard = self.restart_lock.lock().await;
        self.stop().await;
        self.start().await
    }

    pub async fn stop(&self) {
        *self.client.write().await = None;
        let mut child = self.child.lock().await.take();
        if let Some(child) = child.as_mut() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }

    pub async fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Relaxed);
        self.stop().await;
    }

    /// optional watchdog: 3 failed pings trigger one restart with capped backoff.
    pub fn spawn_health_loop(self: &Arc<Self>) {
        let supervisor = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(5));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut failures = 0u8;
            let mut recent: Vec<tokio::time::Instant> = Vec::new();
            loop {
                interval.tick().await;
                if supervisor.shutdown.load(Ordering::Relaxed) {
                    break;
                }
                if supervisor.health().await.is_ok() {
                    failures = 0;
                    recent.retain(|at| at.elapsed() < Duration::from_secs(60));
                    continue;
                }
                failures += 1;
                if failures < 3 {
                    continue;
                }
                failures = 0;
                recent.retain(|at| at.elapsed() < Duration::from_secs(60));
                let backoff = match recent.len() {
                    0 => Duration::from_millis(250),
                    1 => Duration::from_millis(500),
                    2 => Duration::from_secs(1),
                    3 => Duration::from_secs(2),
                    _ => Duration::from_secs(5),
                };
                tracing::warn!(?backoff, "restarting Bun bridge");
                tokio::time::sleep(backoff).await;
                recent.push(tokio::time::Instant::now());
                if supervisor.shutdown.load(Ordering::Relaxed) {
                    break;
                }
                if let Err(error) = supervisor.restart().await {
                    tracing::error!(error = %error, "bridge restart failed");
                }
            }
        });
    }
}
