use std::io::Write as _;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use obsidian_agent_client::ClientConfig;
use obsidian_agent_core::content_hash;
use obsidian_agent_core::ignore::IgnoreConfig;
use obsidian_agent_server::{ApiKey, ServerConfig};
use tracing_subscriber::EnvFilter;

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
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    match Cli::parse().command {
        Command::Server(args) => server(args).await,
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
        let mut syncer = config.syncer()?;
        let stats = obsidian_agent_client::sync_once(&mut syncer).await?;
        tracing::info!(?stats, "done");
        return Ok(());
    }
    obsidian_agent_client::run(config, shutdown_signal()).await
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
