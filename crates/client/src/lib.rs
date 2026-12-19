//! Client mode: a daemon that keeps a local vault folder (usually the one
//! iCloud also syncs) in step with the server.
//!
//! One task owns the [`Syncer`] and works through commands one at a time, so
//! the watcher, the server's event stream and the periodic scan never race
//! each other.

pub mod remote;
pub mod state;
pub mod sync;
pub mod update;

use std::collections::BTreeSet;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use futures_util::StreamExt;
use notify::RecursiveMode;
use notify_debouncer_full::{DebounceEventResult, Debouncer, RecommendedCache, new_debouncer};
use obsidian_agent_core::IgnoreRules;
use obsidian_agent_core::ignore::IgnoreConfig;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::time::{Instant, MissedTickBehavior, interval, sleep};

pub use remote::Remote;
pub use state::LocalState;
pub use sync::{Stats, Syncer};

#[derive(Clone)]
pub struct ClientConfig {
    pub vault_dir: PathBuf,
    /// Where the sync state lives. Keep it outside the vault so iCloud
    /// doesn't copy one device's state to another.
    pub state_dir: PathBuf,
    pub server_url: String,
    /// The server's sync API key.
    pub api_key: String,
    /// Shown in the server's change log and in conflict file names.
    pub device: String,
    pub ignore: IgnoreConfig,
    /// Safety net for missed watcher events.
    pub full_scan_interval: Duration,
    /// Safety net for a silently dead event stream.
    pub pull_interval: Duration,
}

impl fmt::Debug for ClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientConfig")
            .field("vault_dir", &self.vault_dir)
            .field("state_dir", &self.state_dir)
            .field("server_url", &self.server_url)
            .field("api_key", &"***")
            .field("device", &self.device)
            .field("ignore", &self.ignore)
            .field("full_scan_interval", &self.full_scan_interval)
            .field("pull_interval", &self.pull_interval)
            .finish()
    }
}

impl ClientConfig {
    pub fn remote(&self) -> Result<Remote> {
        Remote::new(&self.server_url, &self.api_key, &self.device)
    }

    pub fn syncer(&self) -> Result<Syncer> {
        let state = LocalState::open(&self.state_dir)?;
        let ignore = IgnoreRules::new(&self.ignore)?;
        Syncer::new(&self.vault_dir, &self.device, self.remote()?, state, ignore)
    }
}

/// Held while a daemon or a one-off sync uses a state folder, so two never
/// work on the same state at once. Released when dropped, or when the process
/// exits or execs.
#[derive(Debug)]
pub struct StateLock {
    _file: std::fs::File,
}

/// Take the lock on `state_dir`, waiting up to `wait` for another process to
/// let go of it. A daemon that restarts into a new binary on Windows starts
/// the new process before the old one has exited, hence the wait.
pub async fn lock_state(state_dir: &std::path::Path, wait: Duration) -> Result<StateLock> {
    std::fs::create_dir_all(state_dir)?;
    let path = state_dir.join("lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)?;
    let deadline = Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(StateLock { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                sleep(Duration::from_millis(200)).await;
            }
            Err(std::fs::TryLockError::WouldBlock) => anyhow::bail!(
                "another obsidian-agent client is using {}",
                state_dir.display()
            ),
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("locking {}", path.display()));
            }
        }
    }
}

/// One pull and one full scan, then return. For `--once` and tests.
pub async fn sync_once(syncer: &mut Syncer) -> Result<Stats> {
    let mut stats = syncer.pull().await?;
    stats.add(&syncer.scan().await?);
    Ok(stats)
}

enum Command {
    Pull,
    Paths(BTreeSet<PathBuf>),
    FullScan,
}

/// Commands that queued up together, merged into one unit of work.
#[derive(Default)]
struct Batch {
    pull: bool,
    scan: bool,
    paths: BTreeSet<PathBuf>,
}

impl Batch {
    fn absorb(&mut self, command: Command) {
        match command {
            Command::Pull => self.pull = true,
            Command::FullScan => self.scan = true,
            Command::Paths(paths) => self.paths.extend(paths),
        }
    }
}

/// Run until `shutdown` resolves.
pub async fn run(config: ClientConfig, shutdown: impl Future<Output = ()>) -> Result<()> {
    let _lock = lock_state(&config.state_dir, Duration::from_secs(30)).await?;
    let mut syncer = config.syncer()?;
    let (tx, rx) = mpsc::unbounded_channel::<Command>();

    let watcher = watch_vault(&syncer, tx.clone())?;
    tokio::spawn(listen_for_server_events(config.remote()?, tx.clone()));
    tokio::spawn(run_timers(
        config.full_scan_interval,
        config.pull_interval,
        tx,
    ));

    match sync_once(&mut syncer).await {
        Ok(stats) => tracing::info!(?stats, "initial sync done"),
        Err(e) => tracing::warn!("initial sync failed, will retry: {e:#}"),
    }
    process_commands(&mut syncer, rx, shutdown).await;
    drop(watcher);
    Ok(())
}

/// Watch the vault folder. Debounced so a save that touches a file several
/// times becomes one event. The watcher stops when the result is dropped.
fn watch_vault(
    syncer: &Syncer,
    tx: UnboundedSender<Command>,
) -> Result<Debouncer<notify::RecommendedWatcher, RecommendedCache>> {
    let mut debouncer = new_debouncer(
        Duration::from_millis(750),
        None,
        move |result: DebounceEventResult| match result {
            Ok(events) => {
                let paths: BTreeSet<PathBuf> =
                    events.into_iter().flat_map(|e| e.event.paths).collect();
                if !paths.is_empty() {
                    let _ = tx.send(Command::Paths(paths));
                }
            }
            Err(errors) => {
                for e in errors {
                    tracing::warn!("watcher error: {e}");
                }
                // Events may have been lost.
                let _ = tx.send(Command::FullScan);
            }
        },
    )?;
    debouncer.watch(syncer.vault(), RecursiveMode::Recursive)?;
    Ok(debouncer)
}

/// Follow the server's event stream, reconnecting with backoff, and ask for
/// a pull on every new revision.
async fn listen_for_server_events(remote: Remote, tx: UnboundedSender<Command>) {
    let mut delay = Duration::from_secs(1);
    let mut was_down = false;
    loop {
        match remote.events().await {
            Ok(stream) => {
                tracing::info!("connected to server event stream");
                if was_down {
                    // Local edits made while offline failed to push.
                    let _ = tx.send(Command::FullScan);
                }
                delay = Duration::from_secs(1);
                let connected_at = Instant::now();
                let mut stream = std::pin::pin!(stream);
                while let Some(item) = stream.next().await {
                    match item {
                        Ok(_rev) => {
                            if tx.send(Command::Pull).is_err() {
                                return;
                            }
                        }
                        Err(e) => {
                            tracing::warn!("event stream error: {e:#}");
                            break;
                        }
                    }
                }
                if connected_at.elapsed() > Duration::from_secs(60) {
                    delay = Duration::from_secs(1);
                }
            }
            Err(e) => tracing::warn!("cannot reach server: {e:#}"),
        }
        was_down = true;
        sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(60));
    }
}

/// Periodic safety nets: a full scan for missed watcher events, a pull for a
/// silently dead event stream.
async fn run_timers(scan_every: Duration, pull_every: Duration, tx: UnboundedSender<Command>) {
    let mut scan = interval(scan_every);
    let mut pull = interval(pull_every);
    scan.set_missed_tick_behavior(MissedTickBehavior::Delay);
    pull.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // Skip the immediate first ticks; startup does both.
    scan.tick().await;
    pull.tick().await;
    loop {
        let command = tokio::select! {
            _ = scan.tick() => Command::FullScan,
            _ = pull.tick() => Command::Pull,
        };
        if tx.send(command).is_err() {
            return;
        }
    }
}

/// Work through commands until `shutdown` resolves or every sender is gone.
async fn process_commands(
    syncer: &mut Syncer,
    mut rx: UnboundedReceiver<Command>,
    shutdown: impl Future<Output = ()>,
) {
    let mut shutdown = std::pin::pin!(shutdown);
    loop {
        let first = tokio::select! {
            () = &mut shutdown => return,
            command = rx.recv() => match command {
                Some(command) => command,
                None => return,
            },
        };
        let mut batch = Batch::default();
        batch.absorb(first);
        while let Ok(command) = rx.try_recv() {
            batch.absorb(command);
        }

        // Push local edits first so a pull sees them as conflicts with an
        // older server state no more often than it has to.
        if batch.scan {
            if let Err(e) = syncer.scan().await {
                tracing::warn!("scan failed: {e:#}");
            }
        } else {
            for path in &batch.paths {
                if let Err(e) = syncer.sync_fs_path(path).await {
                    tracing::warn!(path = %path.display(), "sync failed: {e:#}");
                }
            }
        }
        if batch.pull
            && let Err(e) = syncer.pull().await
        {
            tracing::warn!("pull failed: {e:#}");
        }
    }
}
