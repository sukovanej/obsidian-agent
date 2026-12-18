//! The server's copy of the vault.
//!
//! Three parts, kept in step under one lock:
//! - the vault folder, plain files that Obsidian, grep or Claude Code can read
//! - a content-addressed blob store holding every version ever written
//! - SQLite with the current state of each path (`files`) and an append-only
//!   change log (`log`) whose row id is the global revision number

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use obsidian_agent_core::fsutil::{mtime_millis, remove_file_and_empty_parents, write_atomic};
use obsidian_agent_core::ignore::IgnoreConfig;
use obsidian_agent_core::{Base, ChangesResponse, FileEntry, IgnoreRules, VaultPath, content_hash};
use rusqlite::{Connection, OptionalExtension, params};

/// Device name recorded for edits made directly in the server's vault folder.
pub const FS_DEVICE: &str = "server-fs";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteOutcome {
    /// The change was applied and logged.
    Written(FileEntry),
    /// The server already held exactly this state. Nothing was logged.
    Unchanged(FileEntry),
    /// The writer's base didn't match. Carries the server's current entry.
    Conflict(FileEntry),
}

impl WriteOutcome {
    pub fn entry(&self) -> &FileEntry {
        match self {
            Self::Written(e) | Self::Unchanged(e) | Self::Conflict(e) => e,
        }
    }
}

#[derive(Debug)]
pub struct Store {
    vault: PathBuf,
    blobs: PathBuf,
    db: Connection,
    ignore: IgnoreRules,
}

impl Store {
    pub fn open(data_dir: &Path, vault: &Path) -> Result<Self> {
        fs::create_dir_all(data_dir).with_context(|| format!("creating {}", data_dir.display()))?;
        fs::create_dir_all(vault).with_context(|| format!("creating {}", vault.display()))?;
        let blobs = data_dir.join("blobs");
        fs::create_dir_all(&blobs)?;
        let db = Connection::open(data_dir.join("index.db"))?;
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS log (
                 rev      INTEGER PRIMARY KEY AUTOINCREMENT,
                 path     TEXT NOT NULL,
                 hash     TEXT,
                 size     INTEGER NOT NULL,
                 device   TEXT NOT NULL,
                 modified INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS log_path ON log(path, rev);
             CREATE TABLE IF NOT EXISTS files (
                 path     TEXT PRIMARY KEY,
                 rev      INTEGER NOT NULL,
                 hash     TEXT,
                 size     INTEGER NOT NULL,
                 device   TEXT NOT NULL,
                 modified INTEGER NOT NULL,
                 fs_mtime INTEGER,
                 fs_size  INTEGER
             );
             CREATE INDEX IF NOT EXISTS files_rev ON files(rev);",
        )?;
        // The server stores whatever a client chooses to sync, including
        // `.obsidian/` for clients that opt in.
        let ignore = IgnoreRules::new(&IgnoreConfig {
            include_obsidian_config: true,
            ..Default::default()
        })?;
        Ok(Self {
            vault: vault.canonicalize()?,
            blobs,
            db,
            ignore,
        })
    }

    pub fn vault_dir(&self) -> &Path {
        &self.vault
    }

    pub fn is_ignored(&self, path: &VaultPath) -> bool {
        self.ignore.is_ignored(path)
    }

    /// Newest revision number, 0 for an empty store.
    pub fn head(&self) -> Result<u64> {
        Ok(self
            .db
            .query_row("SELECT COALESCE(MAX(rev), 0) FROM log", [], |r| {
                r.get::<_, u64>(0)
            })?)
    }

    /// Current entry for a path, tombstones included.
    pub fn entry(&self, path: &VaultPath) -> Result<Option<FileEntry>> {
        Ok(self
            .db
            .query_row(
                "SELECT path, hash, rev, size, device, modified FROM files WHERE path = ?1",
                [path.as_str()],
                row_to_entry,
            )
            .optional()?)
    }

    /// Current entry and bytes of a live file.
    pub fn read(&self, path: &VaultPath) -> Result<Option<(FileEntry, Vec<u8>)>> {
        let Some(entry) = self.entry(path)? else {
            return Ok(None);
        };
        let Some(hash) = &entry.hash else {
            return Ok(None);
        };
        let bytes = self.read_blob(hash)?;
        Ok(Some((entry, bytes)))
    }

    pub fn blob_path(&self, hash: &str) -> PathBuf {
        let prefix = hash.get(..2).unwrap_or("xx");
        self.blobs.join(prefix).join(hash)
    }

    pub fn read_blob(&self, hash: &str) -> Result<Vec<u8>> {
        let path = self.blob_path(hash);
        fs::read(&path).with_context(|| format!("reading blob {}", path.display()))
    }

    fn store_blob(&self, hash: &str, bytes: &[u8]) -> Result<()> {
        let path = self.blob_path(hash);
        if !path.exists() {
            write_atomic(&path, bytes)?;
        }
        Ok(())
    }

    /// Write a file if `base` matches what the server holds.
    pub fn write(
        &mut self,
        path: &VaultPath,
        bytes: &[u8],
        base: &Base,
        device: &str,
    ) -> Result<WriteOutcome> {
        if self.is_ignored(path) {
            bail!("path is ignored by the server: {path}");
        }
        let current = self.entry(path)?;
        let current_hash = current.as_ref().and_then(|e| e.hash.as_deref());
        let hash = content_hash(bytes);
        if current_hash == Some(hash.as_str()) {
            // Covers the iCloud echo: two devices pushing the same bytes.
            return Ok(WriteOutcome::Unchanged(current.expect("hash came from it")));
        }
        if !base.matches(current_hash) {
            return Ok(WriteOutcome::Conflict(
                current.unwrap_or_else(|| FileEntry::unknown(path.clone())),
            ));
        }
        self.store_blob(&hash, bytes)?;
        let fs_path = path.to_fs(&self.vault);
        write_atomic(&fs_path, bytes).with_context(|| format!("writing {}", fs_path.display()))?;
        let meta = fs::metadata(&fs_path)?;
        let entry = self.record(
            path,
            Some(&hash),
            u64::try_from(bytes.len())?,
            device,
            Some(&meta),
        )?;
        Ok(WriteOutcome::Written(entry))
    }

    /// Delete a file if `base` matches what the server holds.
    pub fn delete(&mut self, path: &VaultPath, base: &Base, device: &str) -> Result<WriteOutcome> {
        let current = self.entry(path)?;
        let current_hash = current.as_ref().and_then(|e| e.hash.as_deref());
        if current_hash.is_none() {
            return Ok(WriteOutcome::Unchanged(
                current.unwrap_or_else(|| FileEntry::unknown(path.clone())),
            ));
        }
        if !base.matches(current_hash) {
            return Ok(WriteOutcome::Conflict(current.expect("has a hash")));
        }
        remove_file_and_empty_parents(&self.vault, &path.to_fs(&self.vault))?;
        let entry = self.record(path, None, 0, device, None)?;
        Ok(WriteOutcome::Written(entry))
    }

    /// Restore a path to the state it had at `rev`.
    pub fn revert(&mut self, path: &VaultPath, rev: u64, device: &str) -> Result<WriteOutcome> {
        let hash: Option<Option<String>> = self
            .db
            .query_row(
                "SELECT hash FROM log WHERE path = ?1 AND rev = ?2",
                params![path.as_str(), rev],
                |r| r.get(0),
            )
            .optional()?;
        match hash {
            None => bail!("{path} has no revision {rev}"),
            Some(Some(hash)) => {
                let bytes = self.read_blob(&hash)?;
                self.write(path, &bytes, &Base::Any, device)
            }
            Some(None) => self.delete(path, &Base::Any, device),
        }
    }

    fn record(
        &mut self,
        path: &VaultPath,
        hash: Option<&str>,
        size: u64,
        device: &str,
        meta: Option<&fs::Metadata>,
    ) -> Result<FileEntry> {
        let now = chrono::Utc::now().timestamp_millis();
        let tx = self.db.transaction()?;
        tx.execute(
            "INSERT INTO log (path, hash, size, device, modified) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![path.as_str(), hash, size, device, now],
        )?;
        let rev = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO files (path, rev, hash, size, device, modified, fs_mtime, fs_size)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(path) DO UPDATE SET
                 rev = excluded.rev, hash = excluded.hash, size = excluded.size,
                 device = excluded.device, modified = excluded.modified,
                 fs_mtime = excluded.fs_mtime, fs_size = excluded.fs_size",
            params![
                path.as_str(),
                rev,
                hash,
                size,
                device,
                now,
                meta.map(mtime_millis),
                meta.map(fs::Metadata::len),
            ],
        )?;
        tx.commit()?;
        Ok(FileEntry {
            path: path.clone(),
            hash: hash.map(str::to_string),
            rev: u64::try_from(rev)?,
            size,
            device: device.to_string(),
            modified: now,
        })
    }

    /// Latest state of every path changed after `since`.
    pub fn changes_since(&self, since: u64) -> Result<ChangesResponse> {
        let mut stmt = self.db.prepare(
            "SELECT path, hash, rev, size, device, modified FROM files WHERE rev > ?1 ORDER BY rev",
        )?;
        let entries = stmt
            .query_map([since], row_to_entry)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let cursor = entries.last().map_or(since, |e| e.rev).max(since);
        Ok(ChangesResponse { entries, cursor })
    }

    /// Live files, optionally only those inside `folder`.
    pub fn list(&self, folder: Option<&str>) -> Result<Vec<FileEntry>> {
        let mut stmt = self.db.prepare(
            "SELECT path, hash, rev, size, device, modified FROM files
             WHERE hash IS NOT NULL ORDER BY path",
        )?;
        let entries = stmt
            .query_map([], row_to_entry)?
            .filter_map(std::result::Result::ok)
            .filter(|e| folder.is_none_or(|f| e.path.is_within(f)))
            .collect();
        Ok(entries)
    }

    /// Newest log entries first. With a path, only that path's history.
    pub fn log(&self, path: Option<&VaultPath>, limit: usize) -> Result<Vec<FileEntry>> {
        let mut stmt = self.db.prepare(
            "SELECT path, hash, rev, size, device, modified FROM log
             WHERE ?1 IS NULL OR path = ?1 ORDER BY rev DESC LIMIT ?2",
        )?;
        let entries = stmt
            .query_map(params![path.map(VaultPath::as_str), limit], row_to_entry)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(entries)
    }

    /// Pick up edits made directly in the vault folder, for example by
    /// Claude Code running on the server. Returns the entries it logged.
    pub fn reconcile(&mut self) -> Result<Vec<FileEntry>> {
        if !self.vault.is_dir() {
            bail!("vault folder {} is missing", self.vault.display());
        }
        let mut seen = HashSet::new();
        let mut changed = Vec::new();
        let (root, ignore) = (self.vault.clone(), self.ignore.clone());
        let walker = walkdir::WalkDir::new(&root)
            .into_iter()
            .filter_entry(move |e| {
                e.depth() == 0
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
            let Ok(path) = VaultPath::from_fs(&self.vault, item.path()) else {
                continue;
            };
            if self.is_ignored(&path) {
                continue;
            }
            seen.insert(path.clone());
            let meta = item.metadata()?;
            let known = self
                .db
                .query_row(
                    "SELECT hash, fs_mtime, fs_size FROM files WHERE path = ?1",
                    [path.as_str()],
                    |r| {
                        Ok(Known {
                            hash: r.get(0)?,
                            fs_mtime: r.get(1)?,
                            fs_size: r.get(2)?,
                        })
                    },
                )
                .optional()?;
            let (mtime, size) = (mtime_millis(&meta), meta.len());
            if let Some(k) = &known
                && k.hash.is_some()
                && k.fs_mtime == Some(mtime)
                && k.fs_size == Some(size)
            {
                continue;
            }
            let bytes = fs::read(item.path())?;
            let hash = content_hash(&bytes);
            if known.as_ref().and_then(|k| k.hash.as_deref()) == Some(hash.as_str()) {
                self.db.execute(
                    "UPDATE files SET fs_mtime = ?2, fs_size = ?3 WHERE path = ?1",
                    params![path.as_str(), mtime, size],
                )?;
                continue;
            }
            self.store_blob(&hash, &bytes)?;
            changed.push(self.record(
                &path,
                Some(&hash),
                u64::try_from(bytes.len())?,
                FS_DEVICE,
                Some(&meta),
            )?);
        }

        let live = self.list(None)?;
        let missing: Vec<_> = live.iter().filter(|e| !seen.contains(&e.path)).collect();
        // An empty or unmounted folder should not wipe the vault everywhere.
        if seen.is_empty() && live.len() > 5 {
            bail!(
                "vault folder {} looks empty but the index has {} files; refusing to delete them",
                self.vault.display(),
                live.len()
            );
        }
        for entry in missing {
            changed.push(self.record(&entry.path, None, 0, FS_DEVICE, None)?);
        }
        Ok(changed)
    }
}

/// What the index knows about a file on disk, for spotting direct edits.
struct Known {
    hash: Option<String>,
    fs_mtime: Option<i64>,
    fs_size: Option<u64>,
}

fn row_to_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileEntry> {
    let path: String = row.get(0)?;
    Ok(FileEntry {
        path: VaultPath::new(&path).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
        })?,
        hash: row.get(1)?,
        rev: row.get(2)?,
        size: row.get(3)?,
        device: row.get(4)?,
        modified: row.get(5)?,
    })
}
