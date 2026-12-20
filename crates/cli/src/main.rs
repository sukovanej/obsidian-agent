use std::io::Write as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use obsidian_agent_client::{ClientConfig, update};
use obsidian_agent_core::content_hash;
use obsidian_agent_core::ignore::IgnoreConfig;
use obsidian_agent_server::{ApiKey, ServerConfig};

mod telemetry;

/// Sync Obsidian vaults through your own server and give Claude MCP access to them.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the sync hub and MCP endpoint (on the droplet).
    Server(ServerArgs),
    /// Keep a local vault in step with the server (on each computer).
    Client(ClientArgs),
    /// Print a new random API key.
    GenKey,
}

#[derive(Args)]
struct ServerArgs {
    /// Address to listen on. Put Caddy or another TLS proxy in front.
    #[arg(long, env = "OA_LISTEN", default_value = "127.0.0.1:8787")]
    listen: SocketAddr,
    /// Index database and version history.
    #[arg(long, env = "OA_DATA_DIR")]
    data_dir: PathBuf,
    /// The vault as plain files. Defaults to `<data-dir>/vault`.
    #[arg(long, env = "OA_VAULT")]
    vault: Option<PathBuf>,
    /// API key the client daemons send. At least 32 characters.
    #[arg(long, env = "OA_SYNC_API_KEY", hide_env_values = true)]
    sync_api_key: String,
    /// API key Claude sends to /mcp, as `Authorization: Bearer <key>` or
    /// `X-API-Key: <key>`. At least 32 characters.
    #[arg(long, env = "OA_MCP_API_KEY", hide_env_values = true)]
    mcp_api_key: String,
    /// Public host name the MCP endpoint is reached at. Repeat for several.
    #[arg(long = "public-host", env = "OA_PUBLIC_HOSTS", value_delimiter = ',')]
    public_hosts: Vec<String>,
    /// Seconds between scans for edits made directly in the vault folder.
    #[arg(long, env = "OA_RESCAN_SECS", default_value_t = 10)]
    rescan_secs: u64,
}

#[derive(Args)]
struct ClientArgs {
    /// Local vault folder, for example the one in iCloud Drive.
    #[arg(long, env = "OA_VAULT")]
    vault: PathBuf,
    /// Server base URL, for example <https://vault.example.com>
    #[arg(long, env = "OA_SERVER")]
    server: String,
    /// The server's sync API key.
    #[arg(long, env = "OA_SYNC_API_KEY", hide_env_values = true)]
    api_key: String,
    /// Name of this device in the change log and conflict file names.
    /// Defaults to the host name.
    #[arg(long, env = "OA_DEVICE")]
    device: Option<String>,
    /// Sync state folder. Defaults to a per-vault folder in the OS data dir.
    #[arg(long, env = "OA_STATE_DIR")]
    state_dir: Option<PathBuf>,
    /// Also sync .obsidian/ (plugins, themes, settings).
    #[arg(long, env = "OA_SYNC_CONFIG")]
    sync_obsidian_config: bool,
    /// Only sync these folders. Repeat for several.
    #[arg(long = "only", env = "OA_ONLY", value_delimiter = ',')]
    only_folders: Vec<String>,
    /// Extra glob patterns to ignore. Repeat for several.
    #[arg(long = "ignore", env = "OA_IGNORE", value_delimiter = ',')]
    ignore: Vec<String>,
    /// Sync once and exit instead of running as a daemon.
    #[arg(long)]
    once: bool,
    /// Don't install new releases from GitHub. The daemon otherwise checks
    /// every 6 hours and restarts into a newer version.
    #[arg(long, env = "OA_NO_AUTO_UPDATE")]
    no_auto_update: bool,
}

/// Repository whose releases the daemon updates from.
const UPDATE_REPO: &str = "sukovanej/obsidian-agent";
/// Target triple the release workflow built this binary for. Unset in a
/// build from source, which then never replaces itself.
const RELEASE_TARGET: Option<&str> = option_env!("OA_RELEASE_TARGET");
const UPDATE_EVERY: Duration = Duration::from_hours(6);
/// How long a fresh update has to run before it is confirmed. Until then a
/// crash, or [`update::MAX_STARTS`] starts, rolls it back.
const TRIAL_PERIOD: Duration = Duration::from_mins(2);

#[tokio::main]
async fn main() -> Result<()> {
    let command = Cli::parse().command;
    // Only the server exports traces and metrics, when the OTEL_* variables
    // ask for it.
    let telemetry = telemetry::init(
        matches!(command, Command::Server(_)),
        "obsidian-agent-server",
    )?;
    match command {
        Command::Server(args) => {
            let result = server(args).await;
            telemetry.shutdown().await;
            result
        }
        Command::Client(args) => client(args).await,
        Command::GenKey => {
            let mut stdout = std::io::stdout().lock();
            writeln!(stdout, "{}", obsidian_agent_server::generate_key())?;
            Ok(())
        }
    }
}

async fn server(args: ServerArgs) -> Result<()> {
    let config = ServerConfig {
        listen: args.listen,
        vault_dir: args.vault.unwrap_or_else(|| args.data_dir.join("vault")),
        data_dir: args.data_dir,
        sync_api_key: ApiKey::new(&args.sync_api_key).context("sync API key")?,
        mcp_api_key: ApiKey::new(&args.mcp_api_key).context("MCP API key")?,
        public_hosts: args.public_hosts,
        rescan_interval: Duration::from_secs(args.rescan_secs.max(1)),
    };
    let shutdown = tokio_util_shutdown();
    obsidian_agent_server::serve(config, shutdown).await
}

async fn client(args: ClientArgs) -> Result<()> {
    let vault = args
        .vault
        .canonicalize()
        .with_context(|| format!("vault folder {} not found", args.vault.display()))?;
    let state_dir = if let Some(dir) = args.state_dir {
        dir
    } else {
        let base = dirs::data_local_dir().context("no data folder on this OS; pass --state-dir")?;
        let id = &content_hash(vault.to_string_lossy().as_bytes())[..12];
        base.join("obsidian-agent").join(id)
    };
    let config = ClientConfig {
        vault_dir: vault,
        state_dir,
        server_url: args.server,
        api_key: args.api_key,
        device: args.device.unwrap_or_else(default_device),
        ignore: IgnoreConfig {
            include_obsidian_config: args.sync_obsidian_config,
            extra_patterns: args.ignore,
            only_folders: args.only_folders,
        },
        full_scan_interval: Duration::from_secs(300),
        pull_interval: Duration::from_secs(60),
    };
    tracing::info!(vault = %config.vault_dir.display(), state = %config.state_dir.display(), device = %config.device, "starting client");
    if args.once {
        let _lock = obsidian_agent_client::lock_state(&config.state_dir, Duration::ZERO).await?;
        let mut syncer = config.syncer()?;
        let stats = obsidian_agent_client::sync_once(&mut syncer).await?;
        tracing::info!(?stats, "done");
        return Ok(());
    }
    let Some(target) = RELEASE_TARGET else {
        tracing::info!("auto-update is off: this binary was not built by the release workflow");
        return obsidian_agent_client::run(config, shutdown_signal()).await;
    };
    daemon(config, target, args.no_auto_update).await
}

/// The daemon of a release build: rolls back a fresh update that fails, and
/// installs new releases unless `no_auto_update`.
async fn daemon(config: ClientConfig, target: &str, no_auto_update: bool) -> Result<()> {
    // Resolved once, before anything replaces the file: on Linux the path of
    // a replaced executable reads as "... (deleted)".
    let exe = match std::env::current_exe().and_then(std::fs::canonicalize) {
        Ok(exe) => exe,
        Err(e) => {
            tracing::warn!("auto-update is off: cannot find the running executable: {e}");
            return obsidian_agent_client::run(config, shutdown_signal()).await;
        }
    };
    update::remove_leftovers(&exe);
    let current: update::semver::Version = env!("CARGO_PKG_VERSION").parse()?;
    // Handled even with --no-auto-update, so a bad update still rolls back.
    let trial = match update::startup(&exe, &current) {
        update::Startup::Normal => None,
        update::Startup::Trial(trial) => {
            tracing::info!(version = %trial.version(), "running a fresh update on trial");
            Some(trial)
        }
        update::Startup::RollBack(bad) => {
            tracing::error!(version = %bad, "this version failed {} times after the update, going back to the previous one", update::MAX_STARTS);
            update::roll_back(&exe, &bad)?;
            return restart_into(&exe);
        }
    };
    let trial = Arc::new(Mutex::new(trial));
    let updated_rx = start_update_tasks(&exe, target, current, no_auto_update, &trial)?;
    let restart = Arc::new(AtomicBool::new(false));
    let shutdown = {
        let restart = Arc::clone(&restart);
        async move {
            tokio::select! {
                () = shutdown_signal() => {}
                Ok(version) = updated_rx => {
                    tracing::info!(%version, "updated, restarting");
                    restart.store(true, Ordering::SeqCst);
                }
            }
        }
    };
    // In a task of its own, so a panic comes back here as an error and a
    // version on trial can roll back.
    let result = match tokio::spawn(obsidian_agent_client::run(config, shutdown)).await {
        Ok(result) => result,
        Err(e) => Err(anyhow::anyhow!("the client crashed: {e}")),
    };
    let trial = trial.lock().ok().and_then(|mut t| t.take());
    match (result, trial) {
        (Err(e), Some(trial)) => {
            tracing::error!("{e:#}");
            tracing::error!(version = %trial.version(), "the fresh update failed, going back to the previous version");
            update::roll_back(&exe, trial.version())?;
            restart_into(&exe)
        }
        (Err(e), None) => Err(e),
        (Ok(()), trial) => {
            if let Some(trial) = trial {
                trial.stopped();
            }
            if restart.load(Ordering::SeqCst) {
                restart_into(&exe)?;
            }
            Ok(())
        }
    }
}

/// Confirm a version on trial once it has run [`TRIAL_PERIOD`], and look for
/// new releases unless `no_auto_update`. The receiver gets the version
/// installed.
fn start_update_tasks(
    exe: &Path,
    target: &str,
    current: update::semver::Version,
    no_auto_update: bool,
    trial: &Arc<Mutex<Option<update::Trial>>>,
) -> Result<tokio::sync::oneshot::Receiver<update::semver::Version>> {
    let on_trial = trial.lock().is_ok_and(|t| t.is_some());
    if on_trial {
        let trial = Arc::clone(trial);
        tokio::spawn(async move {
            tokio::time::sleep(TRIAL_PERIOD).await;
            if let Some(trial) = trial.lock().ok().and_then(|mut t| t.take()) {
                tracing::info!(version = %trial.version(), "update confirmed");
                trial.confirm();
            }
        });
    }

    let (updated_tx, updated_rx) = tokio::sync::oneshot::channel();
    if no_auto_update {
        tracing::info!("auto-update is off (--no-auto-update)");
    } else {
        let updater = update::Updater::new(update::UpdateConfig {
            api_url: "https://api.github.com".into(),
            repo: UPDATE_REPO.into(),
            asset: format!("obsidian-agent-{target}{}", std::env::consts::EXE_SUFFIX),
            current,
            skip: update::skipped_version(exe),
        })?;
        let exe = exe.to_path_buf();
        tokio::spawn(async move {
            // Let the initial sync go first, and a version on trial get
            // confirmed before it installs another.
            let delay = if on_trial {
                TRIAL_PERIOD
            } else {
                Duration::ZERO
            };
            tokio::time::sleep(delay + Duration::from_secs(60)).await;
            let version = updater.run(&exe, UPDATE_EVERY).await;
            let _ = updated_tx.send(version);
        });
    }
    Ok(updated_rx)
}

/// Start the new binary with the same arguments. On Unix it takes over this
/// process, so launchd and systemd see the same PID. On Windows it starts as
/// a new process and this one exits.
fn restart_into(exe: &Path) -> Result<()> {
    let mut command = std::process::Command::new(exe);
    command.args(std::env::args_os().skip(1));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        let e = command.exec();
        Err(e).with_context(|| format!("cannot restart into {}", exe.display()))
    }
    #[cfg(not(unix))]
    {
        command
            .spawn()
            .with_context(|| format!("cannot restart into {}", exe.display()))?;
        Ok(())
    }
}

fn default_device() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
        })
        .map(|s| s.trim().trim_end_matches(".local").to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "device".into())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {}
        () = term => {}
    }
    tracing::info!("shutting down");
}

fn tokio_util_shutdown() -> obsidian_agent_server::CancellationToken {
    let token = obsidian_agent_server::CancellationToken::new();
    let child = token.clone();
    tokio::spawn(async move {
        shutdown_signal().await;
        child.cancel();
    });
    token
}
