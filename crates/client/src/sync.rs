//! The sync engine: reconciles one path at a time between the local vault,
//! the last agreed state, and the server.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use obsidian_agent_core::fsutil::{remove_file_and_empty_parents, write_atomic};
use obsidian_agent_core::merge::{conflict_path, merge_text};
use obsidian_agent_core::{Base, FileEntry, IgnoreRules, VaultPath, content_hash};

use crate::remote::{PushResult, Remote};
use crate::state::LocalState;

/// How many times to retry a push that keeps losing races.
const MAX_ATTEMPTS: usize = 4;

#[derive(Debug)]
pub struct Syncer {
    vault: PathBuf,
    device: String,
    remote: Remote,
    state: LocalState,
    ignore: IgnoreRules,
}

/// Counts from one sync pass, for logs and tests.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Stats {
    pub pushed: usize,
    pub pulled: usize,
    pub merged: usize,
    pub conflicts: usize,
}

impl Stats {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn add(&mut self, other: &Stats) {
        self.pushed += other.pushed;
        self.pulled += other.pulled;
        self.merged += other.merged;
        self.conflicts += other.conflicts;
    }
}

impl Syncer {
    pub fn new(
        vault: &Path,
        device: &str,
        remote: Remote,
        state: LocalState,
        ignore: IgnoreRules,
    ) -> Result<Self> {
        let vault = vault
            .canonicalize()
            .with_context(|| format!("vault folder {} not found", vault.display()))?;
        Ok(Self {
            vault,
            device: device.to_string(),
            remote,
            state,
            ignore,
        })
    }

    pub fn vault(&self) -> &Path {
        &self.vault
    }

    /// Apply every server change since the stored cursor. After the ignore
    /// rules change, start from revision 0 instead, so files the old rules
    /// skipped come down too.
    pub async fn pull(&mut self) -> Result<Stats> {
        let mut stats = Stats::default();
        let catch_up = self.state.rules()?.as_deref() != Some(self.ignore.fingerprint());
        let since = if catch_up { 0 } else { self.state.cursor()? };
        let changes = self.remote.changes(since).await?;
        for entry in &changes.entries {
            if self.ignore.is_ignored(&entry.path) {
                continue;
            }
            if catch_up && self.state.get(&entry.path)?.map(|k| k.hash) == entry.hash {
                // Already agreed on; a catch-up only needs what was skipped.
                continue;
            }
            match self.apply_remote(entry).await {
                Ok(s) => stats.add(&s),
                Err(e) => {
                    // Don't advance the cursor past a change we failed to
                    // apply; the next pull retries it.
                    tracing::warn!(path = %entry.path, "pull failed: {e:#}");
                    return Err(e);
                }
            }
        }
        self.state.set_cursor(changes.cursor)?;
        if catch_up {
            self.state.set_rules(self.ignore.fingerprint())?;
        }
        Ok(stats)
    }

    /// Compare the whole local vault with the last agreed state and push
    /// whatever changed while the daemon wasn't watching.
    pub async fn scan(&mut self) -> Result<Stats> {
        let mut stats = Stats::default();
        let mut seen = HashSet::new();
        for path in self.walk(&self.vault.clone()) {
            seen.insert(path.clone());
            stats.add(&self.sync_path(&path).await?);
        }
        for path in self.state.paths()? {
            if !seen.contains(&path) && !self.ignore.is_ignored(&path) {
                stats.add(&self.sync_path(&path).await?);
            }
        }
        Ok(stats)
    }

    /// React to a file system event at `fs_path`, which may be a file, a
    /// folder, or something that no longer exists.
    pub async fn sync_fs_path(&mut self, fs_path: &Path) -> Result<Stats> {
        let mut stats = Stats::default();
        let Ok(path) = VaultPath::from_fs(&self.vault, fs_path) else {
            return Ok(stats);
        };
        if fs_path.is_dir() {
            if self.ignore.skip_dir(&path) {
                return Ok(stats);
            }
            for child in self.walk(fs_path) {
                stats.add(&self.sync_path(&child).await?);
            }
        } else {
            stats.add(&self.sync_path(&path).await?);
        }
        // A deleted or renamed folder only reports itself, not its files.
        for child in self.state.paths_under(&path)? {
            if !child.to_fs(&self.vault).exists() {
                stats.add(&self.sync_path(&child).await?);
            }
        }
        Ok(stats)
    }

    fn walk(&self, dir: &Path) -> Vec<VaultPath> {
        let root = self.vault.clone();
        let ignore = self.ignore.clone();
        let mut out = Vec::new();
        let walker = walkdir::WalkDir::new(dir)
            .into_iter()
            .filter_entry(move |e| {
                e.path() == root
                    || !e.file_type().is_dir()
                    || VaultPath::from_fs(&root, e.path()).is_ok_and(|p| !ignore.skip_dir(&p))
            });
        for item in walker {
            let item = match item {
                Ok(item) => item,
                Err(e) => {
                    tracing::warn!("skipping unreadable entry: {e}");
                    continue;
                }
            };
            if !item.file_type().is_file() {
                continue;
            }
            if let Ok(path) = VaultPath::from_fs(&self.vault, item.path())
                && !self.ignore.is_ignored(&path)
            {
                out.push(path);
            }
        }
        out
    }

    fn read_local(&self, path: &VaultPath) -> Result<Option<Vec<u8>>> {
        let fs_path = path.to_fs(&self.vault);
        match fs::metadata(&fs_path) {
            Ok(meta) if meta.is_file() => Ok(Some(fs::read(&fs_path)?)),
            Ok(_) => Ok(None),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// iCloud on macOS can evict a file and leave `.Name.md.icloud` in its
    /// place. The note still exists, so this must not count as a delete.
    fn is_evicted(&self, path: &VaultPath) -> bool {
        let fs_path = path.to_fs(&self.vault);
        let stub = fs_path.with_file_name(format!(".{}.icloud", path.file_name()));
        stub.exists()
    }

    fn write_local(&self, path: &VaultPath, bytes: &[u8]) -> Result<()> {
        let fs_path = path.to_fs(&self.vault);
        write_atomic(&fs_path, bytes).with_context(|| format!("writing {}", fs_path.display()))
    }

    fn remove_local(&self, path: &VaultPath) -> Result<()> {
        remove_file_and_empty_parents(&self.vault, &path.to_fs(&self.vault))?;
        Ok(())
    }

    fn agree(
        &self,
        path: &VaultPath,
        hash: Option<&str>,
        rev: u64,
        content: Option<&[u8]>,
    ) -> Result<()> {
        self.state.set(path, hash, rev, content)
    }

    /// Bring a server change down, unless the local copy has its own edits,
    /// in which case push those and let conflict handling sort it out.
    async fn apply_remote(&mut self, entry: &FileEntry) -> Result<Stats> {
        let path = &entry.path;
        let local = self.read_local(path)?;
        let local_hash = local.as_deref().map(content_hash);
        let known = self.state.get(path)?;
        let known_hash = known.as_ref().map(|k| k.hash.clone());

        if local_hash == entry.hash {
            self.agree(path, entry.hash.as_deref(), entry.rev, local.as_deref())?;
            return Ok(Stats::default());
        }
        let evicted = local.is_none() && self.is_evicted(path);
        if local_hash != known_hash && !evicted {
            return self.sync_path(path).await;
        }
        match &entry.hash {
            None => {
                if !evicted {
                    self.remove_local(path)?;
                }
                self.agree(path, None, entry.rev, None)?;
                tracing::info!(%path, "deleted (from server)");
            }
            Some(_) => match self.remote.fetch(path).await? {
                Some(fetched) => {
                    self.write_local(path, &fetched.bytes)?;
                    self.agree(path, Some(&fetched.hash), fetched.rev, Some(&fetched.bytes))?;
                    tracing::info!(%path, "updated (from server)");
                }
                // Deleted again since the change list was built; a later
                // entry in the same pull covers it.
                None => return Ok(Stats::default()),
            },
        }
        Ok(Stats {
            pulled: 1,
            ..Default::default()
        })
    }

    /// Push local edits to `path`, if it has any, and resolve conflicts.
    pub async fn sync_path(&mut self, path: &VaultPath) -> Result<Stats> {
        let mut stats = Stats::default();
        if self.ignore.is_ignored(path) {
            return Ok(stats);
        }
        for _ in 0..MAX_ATTEMPTS {
            let local = self.read_local(path)?;
            if local.is_none() && self.is_evicted(path) {
                return Ok(stats);
            }
            let local_hash = local.as_deref().map(content_hash);
            let known_hash = self.state.get(path)?.map(|k| k.hash);
            if local_hash == known_hash {
                return Ok(stats);
            }
            let base = Base::from_hash(known_hash.as_deref());
            let result = match &local {
                Some(bytes) => self.remote.put(path, bytes.clone(), &base).await?,
                None => self.remote.delete(path, &base).await?,
            };
            match result {
                PushResult::Accepted(entry) => {
                    self.agree(path, entry.hash.as_deref(), entry.rev, local.as_deref())?;
                    tracing::info!(%path, rev = entry.rev, "{}", if local.is_some() { "pushed" } else { "deleted (pushed)" });
                    stats.pushed += 1;
                    return Ok(stats);
                }
                PushResult::Conflict(current) => {
                    if self
                        .resolve(path, local, known_hash, &current, &mut stats)
                        .await?
                    {
                        return Ok(stats);
                    }
                }
            }
        }
        anyhow::bail!("{path} kept changing on the server; will retry later")
    }

    /// Handle a push the server refused. Returns true when `path` is settled,
    /// false to retry the push.
    async fn resolve(
        &mut self,
        path: &VaultPath,
        local: Option<Vec<u8>>,
        known_hash: Option<String>,
        current: &FileEntry,
        stats: &mut Stats,
    ) -> Result<bool> {
        let Some(ours) = local else {
            // We deleted, the server changed it. Keep the newer content.
            if current.hash.is_some()
                && let Some(theirs) = self.remote.fetch(path).await?
            {
                self.write_local(path, &theirs.bytes)?;
                self.agree(path, Some(&theirs.hash), theirs.rev, Some(&theirs.bytes))?;
                tracing::info!(%path, "restored: changed on the server after a local delete");
                stats.pulled += 1;
            } else {
                self.agree(path, None, current.rev, None)?;
            }
            return Ok(true);
        };

        let theirs = match current.hash {
            Some(_) => self.remote.fetch(path).await?,
            None => None,
        };
        let Some(theirs) = theirs else {
            // Server deleted it, we edited it. Treat our copy as new.
            self.agree(path, None, current.rev, None)?;
            return Ok(false);
        };

        // Try a three-way merge against the version both sides last agreed on.
        let base = known_hash.as_deref().and_then(|h| self.state.base(h));
        if path.is_text()
            && let Some(base) = base
            && let (Ok(base), Ok(ours_s), Ok(theirs_s)) = (
                String::from_utf8(base),
                std::str::from_utf8(&ours),
                std::str::from_utf8(&theirs.bytes),
            )
            && let Ok(merged) = merge_text(&base, ours_s, theirs_s)
        {
            // Record the server's version as agreed, then write the merge
            // locally; the retry pushes it on top of theirs.
            self.agree(path, Some(&theirs.hash), theirs.rev, Some(&theirs.bytes))?;
            self.write_local(path, merged.as_bytes())?;
            tracing::info!(%path, "merged local and server edits");
            stats.merged += 1;
            return Ok(false);
        }

        // No clean merge: keep both. The server's copy wins the original
        // path and ours moves to a conflict file, which then syncs as new.
        let stamp = chrono::Local::now().format("%Y-%m-%d %H%M").to_string();
        let parked = conflict_path(path, &self.device, &stamp);
        self.write_local(&parked, &ours)?;
        self.write_local(path, &theirs.bytes)?;
        self.agree(path, Some(&theirs.hash), theirs.rev, Some(&theirs.bytes))?;
        tracing::warn!(%path, conflict = %parked, "conflicting edits; kept both");
        stats.conflicts += 1;
        let parked_stats = Box::pin(self.sync_path(&parked)).await?;
        stats.add(&parked_stats);
        Ok(true)
    }
}
