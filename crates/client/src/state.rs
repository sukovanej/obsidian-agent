//! What this device last agreed on with the server.
//!
//! For each path: the hash and revision both sides held after the last
//! successful sync. A local file whose hash differs from this has unsynced
//! local edits. Text files also keep that agreed content in `bases/`, which
//! is the common ancestor for a three-way merge.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use obsidian_agent_core::VaultPath;
use obsidian_agent_core::fsutil::write_atomic;
use rusqlite::{Connection, OptionalExtension, params};

#[derive(Debug)]
pub struct LocalState {
    db: Connection,
    bases: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Known {
    pub hash: String,
    pub rev: u64,
}

impl LocalState {
    pub fn open(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let bases = dir.join("bases");
        fs::create_dir_all(&bases)?;
        let db = Connection::open(dir.join("state.db"))?;
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS files (
                 path TEXT PRIMARY KEY,
                 hash TEXT NOT NULL,
                 rev  INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS files_hash ON files(hash);
             CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )?;
        Ok(Self { db, bases })
    }

    pub fn cursor(&self) -> Result<u64> {
        let value: Option<String> = self
            .db
            .query_row("SELECT value FROM meta WHERE key = 'cursor'", [], |r| {
                r.get(0)
            })
            .optional()?;
        Ok(value.and_then(|v| v.parse().ok()).unwrap_or(0))
    }

    pub fn set_cursor(&self, cursor: u64) -> Result<()> {
        self.db.execute(
            "INSERT INTO meta (key, value) VALUES ('cursor', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [cursor.to_string()],
        )?;
        Ok(())
    }

    /// Fingerprint of the ignore rules at the last pull.
    pub fn rules(&self) -> Result<Option<String>> {
        Ok(self
            .db
            .query_row("SELECT value FROM meta WHERE key = 'rules'", [], |r| {
                r.get(0)
            })
            .optional()?)
    }

    pub fn set_rules(&self, fingerprint: &str) -> Result<()> {
        self.db.execute(
            "INSERT INTO meta (key, value) VALUES ('rules', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [fingerprint],
        )?;
        Ok(())
    }

    pub fn get(&self, path: &VaultPath) -> Result<Option<Known>> {
        Ok(self
            .db
            .query_row(
                "SELECT hash, rev FROM files WHERE path = ?1",
                [path.as_str()],
                |r| {
                    Ok(Known {
                        hash: r.get(0)?,
                        rev: r.get(1)?,
                    })
                },
            )
            .optional()?)
    }

    /// Record agreement on `path`. `hash: None` means both sides agree it is
    /// gone. `content` is kept as the merge base for text files.
    pub fn set(
        &self,
        path: &VaultPath,
        hash: Option<&str>,
        rev: u64,
        content: Option<&[u8]>,
    ) -> Result<()> {
        let old = self.get(path)?;
        match hash {
            Some(hash) => {
                self.db.execute(
                    "INSERT INTO files (path, hash, rev) VALUES (?1, ?2, ?3)
                     ON CONFLICT(path) DO UPDATE SET hash = excluded.hash, rev = excluded.rev",
                    params![path.as_str(), hash, rev],
                )?;
                if let Some(content) = content
                    && path.is_text()
                {
                    let base = self.bases.join(hash);
                    if !base.exists() {
                        write_atomic(&base, content)?;
                    }
                }
            }
            None => {
                self.db
                    .execute("DELETE FROM files WHERE path = ?1", [path.as_str()])?;
            }
        }
        if let Some(old) = old
            && Some(old.hash.as_str()) != hash
        {
            self.drop_base_if_unused(&old.hash)?;
        }
        Ok(())
    }

    pub fn base(&self, hash: &str) -> Option<Vec<u8>> {
        fs::read(self.bases.join(hash)).ok()
    }

    fn drop_base_if_unused(&self, hash: &str) -> Result<()> {
        let users: i64 =
            self.db
                .query_row("SELECT COUNT(*) FROM files WHERE hash = ?1", [hash], |r| {
                    r.get(0)
                })?;
        if users == 0 {
            let _ = fs::remove_file(self.bases.join(hash));
        }
        Ok(())
    }

    /// Every path this device has synced.
    pub fn paths(&self) -> Result<Vec<VaultPath>> {
        let mut stmt = self.db.prepare("SELECT path FROM files ORDER BY path")?;
        let paths = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .filter_map(std::result::Result::ok)
            .filter_map(|p| VaultPath::new(&p).ok())
            .collect();
        Ok(paths)
    }

    /// Synced paths inside `folder`.
    pub fn paths_under(&self, folder: &VaultPath) -> Result<Vec<VaultPath>> {
        Ok(self
            .paths()?
            .into_iter()
            .filter(|p| p != folder && p.is_within(folder.as_str()))
            .collect())
    }
}
