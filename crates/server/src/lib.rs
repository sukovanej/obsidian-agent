//! Server mode: holds the canonical vault, serves the sync API to client
//! daemons and exposes the vault to Claude over MCP (streamable HTTP).

pub mod api;
pub mod auth;
pub mod mcp;
pub mod store;
pub mod telemetry;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::middleware;
use axum::routing::get;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use tokio::net::TcpListener;
use tokio::sync::broadcast;

pub use auth::{ApiKey, generate_key};
pub use store::{Store, WriteOutcome};
pub use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub listen: SocketAddr,
    /// Index database and blob store.
    pub data_dir: PathBuf,
    /// The vault as plain files.
    pub vault_dir: PathBuf,
    /// API key the client daemons send.
    pub sync_api_key: ApiKey,
    /// API key MCP clients (Claude) send. Kept apart from the sync key so a
    /// leaked MCP config can't be used against the sync API, and the other
    /// way round.
    pub mcp_api_key: ApiKey,
    /// Host names the MCP endpoint accepts in the `Host` header, besides
    /// loopback. Set this to the public name Caddy serves.
    pub public_hosts: Vec<String>,
    /// How often to look for edits made directly in the vault folder.
    pub rescan_interval: Duration,
}

/// Shared by every request handler.
#[derive(Debug, Clone)]
pub struct AppState {
    store: Arc<Mutex<Store>>,
    events: broadcast::Sender<u64>,
    /// Ends the long-lived event streams when the server stops.
    shutdown: CancellationToken,
    metrics: telemetry::Metrics,
}

impl AppState {
    pub fn new(store: Store, shutdown: CancellationToken) -> Self {
        let (events, _) = broadcast::channel(256);
        Self {
            store: Arc::new(Mutex::new(store)),
            events,
            shutdown,
            metrics: telemetry::Metrics::from_global(),
        }
    }

    /// Run a store operation on the blocking pool, under the store lock.
    pub async fn with_store<T, F>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&mut Store) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = store
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            f(&mut guard)
        })
        .await
        .context("store task panicked")?
    }

    /// Tell connected daemons there is a new revision.
    pub fn notify(&self, rev: u64) {
        // No subscribers is fine.
        let _ = self.events.send(rev);
    }
}

/// Build the HTTP app: `/health`, `/api/*` for daemons and `/mcp` for Claude.
pub fn app(state: &AppState, config: &ServerConfig, shutdown: &CancellationToken) -> Router {
    let sync = Router::new()
        .route("/api/changes", get(api::changes))
        .route(
            "/api/files/{*path}",
            get(api::get_file)
                .put(api::put_file)
                .delete(api::delete_file),
        )
        .route("/api/events", get(api::events))
        .layer(DefaultBodyLimit::max(512 * 1024 * 1024))
        .route_layer(middleware::from_fn_with_state(
            config.sync_api_key.clone(),
            auth::require_api_key,
        ))
        .with_state(state.clone());

    let mut hosts = vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
    ];
    hosts.extend(config.public_hosts.iter().cloned());
    let mcp_state = state.clone();
    let mcp_service: StreamableHttpService<mcp::VaultTools, LocalSessionManager> =
        StreamableHttpService::new(
            move || Ok(mcp::VaultTools::new(mcp_state.clone())),
            Arc::default(),
            StreamableHttpServerConfig::default()
                .with_allowed_hosts(hosts)
                .with_cancellation_token(shutdown.child_token()),
        );
    let mcp = Router::new()
        .route_service("/mcp", mcp_service)
        .route_layer(middleware::from_fn_with_state(
            config.mcp_api_key.clone(),
            auth::require_api_key,
        ));

    Router::new()
        .route("/health", get(|| async { "ok" }))
        .merge(sync)
        .merge(mcp)
        .layer(middleware::from_fn_with_state(
            state.metrics.clone(),
            telemetry::http,
        ))
}

/// Open the store, pick up offline edits, and serve until `shutdown` fires.
pub async fn serve(config: ServerConfig, shutdown: CancellationToken) -> Result<()> {
    let listener = TcpListener::bind(config.listen)
        .await
        .with_context(|| format!("binding {}", config.listen))?;
    serve_on(listener, config, shutdown).await
}

/// Like [`serve`], on a listener the caller already bound (tests bind port 0).
pub async fn serve_on(
    listener: TcpListener,
    config: ServerConfig,
    shutdown: CancellationToken,
) -> Result<()> {
    if config.sync_api_key == config.mcp_api_key {
        tracing::warn!("the sync and MCP API keys are the same; use two different keys");
    }
    let store = Store::open(&config.data_dir, &config.vault_dir)?;
    let state = AppState::new(store, shutdown.clone());

    let initial = state.with_store(Store::reconcile).await?;
    if !initial.is_empty() {
        tracing::info!(
            count = initial.len(),
            "imported changes found in the vault folder"
        );
    }
    tokio::spawn(rescan_loop(
        state.clone(),
        config.rescan_interval,
        shutdown.clone(),
    ));

    tracing::info!(addr = %listener.local_addr()?, vault = %config.vault_dir.display(), "serving");
    let app = app(&state, &config, &shutdown);
    let server = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown.clone().cancelled_owned())
        .into_future();
    // Event streams and MCP sessions end on shutdown. Anything else still
    // open, such as a large upload, gets a short grace period, so a restart
    // never waits for systemd to kill the process.
    let deadline = async {
        shutdown.cancelled().await;
        tokio::time::sleep(SHUTDOWN_GRACE).await;
    };
    tokio::select! {
        result = server => result?,
        () = deadline => tracing::warn!(
            "requests still open {}s after shutdown began; stopping anyway",
            SHUTDOWN_GRACE.as_secs()
        ),
    }
    Ok(())
}

/// How long requests still in flight get to finish once shutdown begins.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

async fn rescan_loop(state: AppState, every: Duration, shutdown: CancellationToken) {
    let mut ticker = tokio::time::interval(every);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            _ = ticker.tick() => {}
        }
        match state.with_store(Store::reconcile).await {
            Ok(changed) => {
                if let Some(last) = changed.last() {
                    state.metrics.rescan_changes(changed.len());
                    tracing::info!(
                        count = changed.len(),
                        "picked up direct edits in the vault folder"
                    );
                    state.notify(last.rev);
                }
            }
            Err(e) => tracing::warn!("rescan failed: {e:#}"),
        }
    }
}
