// release windows is gui; logs go to a file.
#![cfg_attr(all(not(debug_assertions), windows), windows_subsystem = "windows")]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use anyhow::{Context, Result};
use astral_core::config::{HubConfig, ProviderId};
use astral_egress::bridge::{BridgeConfig, BridgeSupervisor};
use astral_egress::client::EgressClient;
use astral_providers::registry::ModelCatalog;
use astral_runtime::{LogStore, Runtime};
use astral_server::{AppState, GatewayServer};
use astral_store::{load_config, migrate_file, ConfigStore};
use astral_warp::{WarpStatus, WarpSupervisor};
use clap::{Parser, Subcommand};
use tokio::time::{sleep, Duration};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(name = "astral-hub", version, about = "Astral Hub Rust runtime")]
struct Cli {
    #[arg(
        long,
        global = true,
        env = "ASTRAL_CONFIG",
        default_value = "data/config.json"
    )]
    config: PathBuf,
    #[arg(long, global = true, default_value = ".")]
    root: PathBuf,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    Run(RunArgs),
    Check(CheckArgs),
    Migrate(MigrateArgs),
    Config(ConfigArgs),
    Warp(WarpArgs),
    Version,
}

#[derive(Debug, clap::Args)]
struct RunArgs {
    #[arg(long, alias = "health-addr")]
    bind: Option<SocketAddr>,
    #[arg(long)]
    bridge: bool,
    #[arg(long)]
    ensure_warp: bool,
    #[arg(long)]
    ui: bool,
}

#[derive(Debug, clap::Args)]
struct CheckArgs {
    #[arg(long)]
    json: bool,
}

#[derive(Debug, clap::Args)]
struct MigrateArgs {
    #[arg(long)]
    no_backup: bool,
}

#[derive(Debug, clap::Args)]
struct ConfigArgs {
    #[command(subcommand)]
    command: ConfigCommand,
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// print the redacted config.
    Print,
    /// print the resolved config path.
    Path,
}

#[derive(Debug, clap::Args)]
struct WarpArgs {
    #[command(subcommand)]
    command: WarpCommand,
}

#[derive(Debug, Subcommand)]
enum WarpCommand {
    List {
        #[arg(long)]
        json: bool,
    },
    Up {
        #[arg(default_value = "warp-1")]
        id: String,
    },
    Down {
        #[arg(default_value = "warp-1")]
        id: String,
    },
    Restart {
        #[arg(default_value = "warp-1")]
        id: String,
    },
    Ensure {
        #[arg(default_value = "warp-1")]
        id: String,
    },
    Probe {
        #[arg(default_value = "warp-1")]
        id: String,
    },
    Verify,
    NativeProbe {
        #[arg(default_value = "warp-1")]
        id: String,
    },
    MasqueProbe {
        #[arg(default_value = "warp-1")]
        id: String,
    },
    Account {
        #[arg(default_value = "warp-1")]
        id: String,
    },
}

fn main() {
    let mut cli = Cli::parse();
    // double-click starts daemon, bridge, window.
    if cli.command.is_none() {
        cli.command = Some(Command::Run(RunArgs {
            bind: None,
            bridge: true,
            ensure_warp: false,
            ui: true,
        }));
    }
    let root = normalize_root(cli.root.clone());
    init_tracing(&root);
    install_panic_hook(&root);
    let ui = matches!(&cli.command, Some(Command::Run(args)) if args.ui);
    if ui {
        if let Err(error) = run_combined(cli) {
            record_fatal(&root, &format!("astral-hub: {error:#}"));
            std::process::exit(1);
        }
        return;
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            record_fatal(&root, &format!("astral-hub: tokio runtime: {error}"));
            std::process::exit(1);
        }
    };
    if let Err(error) = runtime.block_on(run(cli)) {
        record_fatal(&root, &format!("astral-hub: {error:#}"));
        std::process::exit(1);
    }
}

/// append fatal message to data/logs/crash.log (gui windows has no console).
fn record_fatal(root: &Path, message: &str) {
    eprintln!("{message}");
    let dir = root.join("data/logs");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("crash.log"))
    {
        use std::io::Write;
        let _ = writeln!(file, "{message}");
    }
}

/// panic aborts release; log before exit.
fn install_panic_hook(root: &Path) {
    let dir = root.join("data/logs");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("crash.log");
    std::panic::set_hook(Box::new(move |info| {
        let backtrace = std::backtrace::Backtrace::force_capture();
        let message = format!("panic: {info}\n{backtrace}\n");
        eprint!("{message}");
        use std::io::Write;
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            let _ = file.write_all(message.as_bytes());
        }
    }));
}

/// drop windows verbatim prefix so the path is usable externally.
fn normalize_root(path: PathBuf) -> PathBuf {
    let path = path.canonicalize().unwrap_or(path);
    #[cfg(windows)]
    if let Some(text) = path.to_str() {
        if let Some(stripped) = text.strip_prefix(r"\\?\") {
            return PathBuf::from(stripped);
        }
    }
    path
}

/// single-binary: daemon on worker thread, window on main thread.
fn run_combined(cli: Cli) -> Result<()> {
    let root = normalize_root(cli.root);
    let args = match cli.command.expect("command defaulted in main") {
        Command::Run(args) => args,
        _ => unreachable!("run_combined is only reached for Run"),
    };
    let config_path = cli.config.clone();
    let ready = Arc::new((
        std::sync::Mutex::new(None::<SocketAddr>),
        std::sync::Condvar::new(),
    ));
    let ready_bg = ready.clone();
    let root_bg = root.clone();
    thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                eprintln!("astral-hub: tokio runtime: {error}");
                return;
            }
        };
        if let Err(error) =
            runtime.block_on(run_daemon(&root_bg, &config_path, args, Some(ready_bg)))
        {
            // without ready signal ui would wait forever; log and exit.
            record_fatal(&root_bg, &format!("astral-hub daemon: {error:#}"));
            std::process::exit(1);
        }
    });
    let addr = {
        let (lock, cv) = &*ready;
        let mut guard = lock.lock().unwrap();
        while guard.is_none() {
            guard = cv.wait(guard).unwrap();
        }
        guard.unwrap()
    };
    astral_desktop::run_ui(Some(addr), astral_server::donate::donate_enabled())
}

fn init_tracing(root: &Path) {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(
            "astrald=info,astral_server=info,astral_providers=info,astral_warp=info,astral_egress=info",
        ));
    // windows gui has no stdout/stderr; log to file; linux keeps stdout.
    #[cfg(windows)]
    {
        let dir = root.join("data/logs");
        let _ = std::fs::create_dir_all(&dir);
        if let Ok(file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("astral-hub.log"))
        {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_target(false)
                .with_ansi(false)
                .with_writer(move || {
                    file.try_clone().unwrap_or_else(|_| {
                        std::fs::File::create(std::env::temp_dir().join("astral-hub.log"))
                            .expect("log file")
                    })
                })
                .try_init();
            return;
        }
    }
    let _ = root;
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

async fn run(cli: Cli) -> Result<()> {
    let root = normalize_root(cli.root);
    match cli.command.expect("command defaulted in main") {
        Command::Version => {
            println!("astral-hub {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Command::Check(args) => check(&cli.config, args.json).await,
        Command::Migrate(args) => migrate(&cli.config, !args.no_backup).await,
        Command::Config(args) => match args.command {
            ConfigCommand::Print => print_config(&cli.config).await,
            ConfigCommand::Path => {
                println!("{}", cli.config.display());
                Ok(())
            }
        },
        Command::Run(args) => run_daemon(&root, &cli.config, args, None).await,
        Command::Warp(args) => warp_command(&root, &cli.config, args.command).await,
    }
}

async fn check(path: &Path, json: bool) -> Result<()> {
    let (config, source_version, changed) =
        load_config(path).with_context(|| format!("loading {}", path.display()))?;
    if json {
        let summary = serde_json::json!({
            "ok": true,
            "path": path,
            "sourceVersion": source_version,
            "targetVersion": config.version,
            "migrationPending": changed,
            "accounts": config.accounts.len(),
            "enabledAccounts": config.accounts.iter().filter(|account| account.enabled).count(),
            "warpInstances": config.warp.instances.iter().map(|instance| {
                serde_json::json!({ "id": instance.id, "port": instance.port, "enabled": instance.enabled })
            }).collect::<Vec<_>>(),
            "bridge": "bun",
        });
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else {
        println!("config ok: {}", path.display());
        println!(
            "source v{source_version} -> target v{} ({})",
            config.version,
            if changed {
                "migration pending"
            } else {
                "already v2"
            }
        );
        println!(
            "accounts: {} ({} enabled), aliases: {}, warp: {}",
            config.accounts.len(),
            config
                .accounts
                .iter()
                .filter(|account| account.enabled)
                .count(),
            config.aliases.len(),
            config
                .warp
                .instances
                .iter()
                .map(|instance| format!("{}@{}:{}", instance.id, instance.host, instance.port))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(())
}

async fn migrate(path: &Path, backup: bool) -> Result<()> {
    let outcome =
        migrate_file(path, backup).with_context(|| format!("migrating {}", path.display()))?;
    println!(
        "migrate: v{} -> v{} changed={} backup={}",
        outcome.from_version,
        outcome.to_version,
        outcome.changed,
        outcome
            .backup
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "none".to_string())
    );
    Ok(())
}

async fn print_config(path: &Path) -> Result<()> {
    let (config, _, _) = load_config(path)?;
    println!("{}", serde_json::to_string_pretty(&config.redacted())?);
    Ok(())
}

#[cfg(unix)]
async fn shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let mut interrupt = match signal(SignalKind::interrupt()) {
        Ok(signal) => signal,
        Err(_) => return,
    };
    let mut terminate = match signal(SignalKind::terminate()) {
        Ok(signal) => signal,
        Err(_) => return,
    };
    tokio::select! {
        _ = interrupt.recv() => {}
        _ = terminate.recv() => {}
    }
}

#[cfg(not(unix))]
async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

async fn run_daemon(
    root: &Path,
    path: &Path,
    args: RunArgs,
    ready: Option<Arc<(std::sync::Mutex<Option<SocketAddr>>, std::sync::Condvar)>>,
) -> Result<()> {
    let store = ConfigStore::open(path)
        .await
        .with_context(|| format!("opening {}", path.display()))?;
    // cooldowns persist in config; restart keeps remaining wait.
    match store
        .resume_expired(astral_runtime::rate_limit::now())
        .await
    {
        Ok(0) => {}
        Ok(accounts) => tracing::info!(accounts, "resumed expired account suspensions"),
        Err(error) => tracing::warn!(%error, "could not resume expired suspensions"),
    }
    // a rate-limit or quota suspension must never lock an account out for a day;
    // lift any such persisted state so requests reach the upstream and fail honestly.
    match store
        .resume_rate_limited(astral_runtime::rate_limit::now())
        .await
    {
        Ok(0) => {}
        Ok(accounts) => tracing::info!(accounts, "lifted persisted rate-limit suspensions"),
        Err(error) => tracing::warn!(%error, "could not lift rate-limit suspensions"),
    }
    let config: Arc<HubConfig> = store.current();
    tracing::info!(
        path = %store.path().display(),
        accounts = config.accounts.len(),
        version = config.version,
        "config loaded"
    );

    let bridge = if args.bridge {
        let supervisor = Arc::new(BridgeSupervisor::new(BridgeConfig::from_root(root)));
        supervisor.start().await.context("starting Bun bridge")?;
        supervisor.spawn_health_loop();
        tracing::info!("Bun bridge ready");
        Some(supervisor)
    } else {
        None
    };

    if args.ensure_warp {
        let warp = WarpSupervisor::new(root, config.warp.clone())?;
        for instance in &config.warp.instances {
            if instance.enabled && instance.manage && instance.auto_start {
                let status = warp.ensure(&instance.id).await?;
                tracing::info!(id = %status.id, health = %status.health, "WARP ready");
            }
        }
    }

    let warp = WarpSupervisor::new(root, config.warp.clone())
        .map(Arc::new)
        .ok();
    let egress = Arc::new(EgressClient::from_hub(&config)?);
    // --bind overrides; else use persisted gateway.bind.
    let initial_bind = args
        .bind
        .or_else(|| config.gateway.bind.parse().ok())
        .unwrap_or_else(|| "127.0.0.1:4319".parse().unwrap());
    let state = Arc::new(AppState {
        store,
        runtime: Arc::new(Runtime::new()),
        catalog: Arc::new(ModelCatalog::new()),
        logs: Arc::new(LogStore::new()),
        egress,
        bridge,
        warp,
        logins: Arc::new(astral_server::login::LoginManager::default()),
        started: Instant::now(),
        service: "astral-hub",
        version: env!("CARGO_PKG_VERSION"),
        bind: Arc::new(tokio::sync::RwLock::new(initial_bind)),
        loopback: initial_bind.ip().is_loopback(),
        rebind: Arc::new(tokio::sync::Notify::new()),
        ccode_usage: Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
    });

    warm_catalog(state.clone());
    start_warp_instances(state.clone());
    resume_suspended(state.clone());
    warm_ccode_usage(state.clone());
    start_egress_checker(state.clone());

    loop {
        let bind = *state.bind.read().await;
        let server = match GatewayServer::bind(bind, state.clone()).await {
            Ok(server) => server,
            Err(error) => {
                tracing::error!(%bind, %error, "gateway bind failed");
                tokio::select! {
                    _ = state.rebind.notified() => continue,
                    _ = shutdown_signal() => break,
                }
            }
        };
        let addr = server.local_addr()?;
        tracing::info!(%addr, "gateway ready");
        if let Some(ready) = &ready {
            let (lock, cv) = &**ready;
            *lock.lock().unwrap() = Some(addr);
            cv.notify_all();
        }
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let mut task = tokio::spawn(async move { server.serve(shutdown_rx).await });

        tokio::select! {
            result = &mut task => {
                result.context("gateway server task")??;
                break;
            }
            _ = state.rebind.notified() => {
                let _ = shutdown_tx.send(());
                let _ = task.await;
                tracing::info!("rebinding gateway");
                continue;
            }
            _ = shutdown_signal() => {
                tracing::info!("shutdown requested");
                let _ = shutdown_tx.send(());
                let _ = task.await;
                break;
            }
        }
    }

    if let Some(bridge) = &state.bridge {
        bridge.shutdown().await;
    }
    Ok(())
}

/// cooldowns in config; this loop lifts expired and reports ongoing via sse.
fn resume_suspended(state: Arc<AppState>) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(5));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut announced: std::collections::HashSet<String> = std::collections::HashSet::new();
        loop {
            ticker.tick().await;
            let now = astral_runtime::rate_limit::now();
            let config = state.config();
            let pending: Vec<(String, i64)> = config
                .accounts
                .iter()
                .filter(|account| {
                    account.auto_disabled == Some(true)
                        && account.rate_limited_until.is_some_and(|until| until > now)
                })
                .map(|account| {
                    let until = account.rate_limited_until.unwrap_or(0);
                    state.runtime.cool_down(&account.id, until, "rate limited");
                    (account.id.clone(), until)
                })
                .collect();
            for (id, until) in pending {
                if announced.insert(format!("{id}:{until}")) {
                    state.logs.publish(
                        "account",
                        serde_json::json!({"id": id, "suspendedUntil": until}),
                    );
                }
            }
            announced.retain(|entry| {
                entry
                    .rsplit_once(':')
                    .and_then(|(_, until)| until.parse::<i64>().ok())
                    .is_some_and(|until| until > now)
            });
            match state.store.resume_expired(now).await {
                Ok(0) => {}
                Ok(accounts) => {
                    tracing::info!(accounts, "resumed expired account suspensions");
                    state
                        .logs
                        .publish("account", serde_json::json!({"resumed": accounts}));
                }
                Err(error) => tracing::warn!(%error, "could not resume expired suspensions"),
            }
        }
    });
}

fn warm_ccode_usage(state: Arc<AppState>) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(60));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            let config = state.config();
            let ccode_accounts: Vec<astral_core::config::Account> = config
                .accounts
                .iter()
                .filter(|account| account.provider == ProviderId::Ccode)
                .cloned()
                .collect();
            if ccode_accounts.is_empty() {
                continue;
            }
            // summary is per account: the ui badges the account it belongs to, and
            // an exhausted window benches only that account until its reset.
            let now = astral_runtime::rate_limit::now();
            let mut lines = std::collections::HashMap::new();
            for account in &ccode_accounts {
                match astral_server::gateway::ccode_limits_for(&state, account).await {
                    Ok(value) => {
                        lines.insert(
                            account.id.clone(),
                            astral_server::gateway::ccode_usage_line(&value),
                        );
                        if let Some(until) = astral_server::gateway::ccode_limit_until(&value) {
                            if until > now {
                                state.runtime.cool_down(
                                    &account.id,
                                    until,
                                    "ccode allowance exhausted",
                                );
                            }
                        }
                    }
                    Err(error) => {
                        tracing::debug!(account = %account.id, %error, "ccode limits fetch failed")
                    }
                }
            }
            if !lines.is_empty() {
                *state.ccode_usage.write().await = lines;
            }
        }
    });
}

fn warm_catalog(state: Arc<AppState>) {
    tokio::spawn(async move {
        for attempt in 0..4u64 {
            let config = state.config();
            for id in astral_providers::registry::PROVIDER_ORDER {
                if state.catalog.get(id).is_empty() {
                    let _ = astral_server::gateway::refresh_models(&state, &config, id).await;
                }
            }
            // custom endpoints are a dynamic set outside the builtin order.
            if !config.custom_providers.is_empty()
                && state.catalog.get(ProviderId::Custom).is_empty()
            {
                let _ = astral_server::gateway::refresh_models(&state, &config, ProviderId::Custom)
                    .await;
            }
            let ready = astral_providers::registry::PROVIDER_ORDER
                .into_iter()
                .all(|id| !state.catalog.get(id).is_empty());
            if ready {
                break;
            }
            sleep(Duration::from_secs(5 * (attempt + 1))).await;
        }
    });
}

/// keep native warp egress in sync: auto-start instances get sandbox + loopback proxy.
fn start_warp_instances(state: Arc<AppState>) {
    tokio::spawn(async move {
        if std::env::var("ASTRAL_HUB_SKIP_WARP").as_deref() == Ok("1") {
            return;
        }
        let Some(warp) = state.warp.clone() else {
            return;
        };
        // back off to avoid api rate limit (429/1015).
        let mut backoff = 20u64;
        loop {
            let statuses = warp.ensure_all_auto().await;
            let all_up = statuses.iter().all(|s| s.running);
            if all_up {
                backoff = 20;
            } else {
                // bounded recovery so dead sessions rebuild quickly.
                backoff = (backoff * 2).min(60);
            }
            sleep(Duration::from_secs(backoff)).await;
        }
    });
}

/// run one egress health check 15s after startup, once WARP sessions had time to
/// connect. results land in the log/event bus so the UI reflects the real exits.
fn start_egress_checker(state: Arc<AppState>) {
    tokio::spawn(async move {
        sleep(Duration::from_secs(15)).await;
        let Some(warp) = state.warp.clone() else {
            return;
        };
        let ids: Vec<String> = state
            .config()
            .warp
            .instances
            .iter()
            .filter(|instance| instance.enabled && instance.manage)
            .map(|instance| instance.id.clone())
            .collect();
        for id in ids {
            match warp.probe(&id, true).await {
                Ok(probe) => {
                    state.logs.publish(
                        "warp",
                        serde_json::json!({
                            "id": id,
                            "action": "check",
                            "ok": true,
                            "ip": probe.ip,
                        }),
                    );
                    tracing::info!(id = %id, ip = %probe.ip, warp = %probe.warp, "startup egress check ok");
                }
                Err(error) => {
                    state.logs.publish(
                        "warp",
                        serde_json::json!({"id": id, "action": "check", "ok": false}),
                    );
                    tracing::warn!(id = %id, %error, "startup egress check failed");
                }
            }
        }
    });
}

async fn warp_command(root: &Path, config_path: &Path, command: WarpCommand) -> Result<()> {
    let (config, _, _) = load_config(config_path)?;
    let supervisor = WarpSupervisor::new(root, config.warp.clone())?;
    match command {
        WarpCommand::List { json } => {
            let statuses = supervisor.status_all().await;
            if json {
                println!("{}", serde_json::to_string_pretty(&statuses)?);
            } else {
                print_statuses(&statuses);
            }
        }
        WarpCommand::Up { id } => {
            supervisor.up(&id).await?;
            println!("warp up: {id}");
        }
        WarpCommand::Down { id } => {
            supervisor.down(&id).await?;
            println!("warp down: {id}");
        }
        WarpCommand::Restart { id } => {
            supervisor.restart(&id).await?;
            println!("warp restart: {id}");
        }
        WarpCommand::Ensure { id } => {
            let status = supervisor.ensure(&id).await?;
            println!("{}", serde_json::to_string_pretty(&status)?);
        }
        WarpCommand::Probe { id } => {
            let probe = supervisor.probe(&id, true).await?;
            println!("{}", serde_json::to_string_pretty(&probe)?);
        }
        WarpCommand::Verify => {
            let ids: Vec<String> = config
                .warp
                .instances
                .iter()
                .filter(|instance| instance.enabled)
                .map(|instance| instance.id.clone())
                .collect();
            let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
            let probes = supervisor.verify_distinct(&refs).await?;
            for (id, probe) in ids.iter().zip(probes) {
                println!(
                    "{id}: ip={} colo={} loc={} warp={}",
                    probe.ip, probe.colo, probe.loc, probe.warp
                );
            }
        }
        WarpCommand::NativeProbe { id } => {
            let native = astral_warp::manager::NativeWarp::from_defaults()?;
            let exit = native
                .ensure(&id)
                .await
                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            println!(
                "{id}: native ip={} colo={} warp={}",
                exit.ip, exit.colo, exit.warp
            );
        }
        WarpCommand::MasqueProbe { id } => {
            use astral_warp::registration::{self, DeviceInfo};
            use std::time::Duration;
            let key = astral_warp::masque::MasqueKey::generate();
            let client = astral_warp::wireguard::direct_client()?;
            let payload = registration::registration_payload_secp256r1(
                &key.public_spki_base64()
                    .map_err(|error| anyhow::anyhow!(error.to_string()))?,
                &key.public_point_base64(),
                &DeviceInfo::for_platform(),
                &registration::now_rfc3339(),
            );
            let reg = registration::register(&client, registration::DEFAULT_API_BASE, &payload)
                .await
                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            let pkix_dir = root.join("data").join("warp");
            reg.pkix_config
                .persist(&pkix_dir)
                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            let peer = reg
                .endpoint_v4
                .split(':')
                .next()
                .and_then(|value| value.parse().ok())
                .ok_or_else(|| anyhow::anyhow!("registration had no endpoint ip"))?;
            let session = astral_warp::masque::connect(
                &key,
                peer,
                Duration::from_secs(20),
                reg.pkix_config.ca_bundle.as_deref(),
            )
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            println!(
                "{id}: masque established={} status={} ca_captured={} sni={}",
                session.established(),
                session.connect_status(),
                reg.pkix_config.is_captured(),
                reg.pkix_config.sni.as_deref().unwrap_or("-"),
            );
        }
        WarpCommand::Account { id } => {
            let client = astral_warp::wireguard::direct_client()?;
            let sandbox = astral_warp::sandbox::EgressSandbox::open(
                id.clone(),
                &client,
                astral_warp::registration::DEFAULT_API_BASE,
                None,
            )
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            let reg = sandbox.registration();
            let exit = sandbox
                .exit_info()
                .await
                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            println!(
                "{id}: account={} iface={} exit={} colo={} warp={}",
                reg.account_id, reg.interface_v4, exit.ip, exit.colo, exit.warp
            );
        }
    }
    Ok(())
}

fn print_statuses(statuses: &[WarpStatus]) {
    println!(
        "{:<8} {:<10} {:<10} {:<18} probe",
        "ID", "RUNNING", "HEALTH", "PROXY"
    );
    for status in statuses {
        let probe = status
            .probe
            .as_ref()
            .map(|probe| format!("{} {} {}", probe.ip, probe.colo, probe.warp))
            .unwrap_or_else(|| status.error.clone().unwrap_or_else(|| "-".to_string()));
        println!(
            "{:<8} {:<10} {:<10} {:<18} {}",
            status.id, status.running, status.health, status.proxy, probe
        );
    }
}
