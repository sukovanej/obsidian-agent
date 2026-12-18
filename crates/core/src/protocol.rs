//! Wire types for the sync API.
//!
//! - `GET    /api/changes?since=<rev>` returns [`ChangesResponse`]
//! - `GET    /api/files/<path>` returns the bytes, with `x-oa-hash` and `x-oa-rev`
//! - `PUT    /api/files/<path>` uploads bytes, guarded by `x-oa-base`
//! - `DELETE /api/files/<path>` deletes, guarded by `x-oa-base`
//! - `GET    /api/events` is an SSE stream; each event's data is the newest rev
//!
//! PUT and DELETE answer 200 with the new [`FileEntry`], or 409 with the
//! server's current entry when `x-oa-base` doesn't match it.

use serde::{Deserialize, Serialize};

use crate::VaultPath;

pub const HEADER_BASE: &str = "x-oa-base";
pub const HEADER_DEVICE: &str = "x-oa-device";
pub const HEADER_HASH: &str = "x-oa-hash";
pub const HEADER_REV: &str = "x-oa-rev";

/// The server's view of one path at one revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub path: VaultPath,
    /// `None` means the file is deleted (a tombstone).
    pub hash: Option<String>,
    /// Global revision number of the change that produced this state.
    /// Zero for a path the server has never seen.
    pub rev: u64,
    pub size: u64,
    /// Device that made the change.
    pub device: String,
    /// Unix time of the change, in milliseconds.
    pub modified: i64,
}

impl FileEntry {
    pub fn is_deleted(&self) -> bool {
        self.hash.is_none()
    }

    /// Placeholder for a path the server has no record of.
    pub fn unknown(path: VaultPath) -> Self {
        Self {
            path,
            hash: None,
            rev: 0,
            size: 0,
            device: String::new(),
            modified: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangesResponse {
    /// Latest state of every path changed after `since`, oldest first.
    pub entries: Vec<FileEntry>,
    /// Pass this as `since` next time.
    pub cursor: u64,
}

/// What the writer believes the server currently holds. The server refuses
/// the write if it believes wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Base {
    /// Overwrite whatever is there.
    Any,
    /// The path should not exist (or be deleted).
    Absent,
    /// The path should currently have this hash.
    Hash(String),
}

impl Base {
    pub fn from_hash(hash: Option<&str>) -> Self {
        match hash {
            Some(h) => Self::Hash(h.to_string()),
            None => Self::Absent,
        }
    }

    pub fn to_header(&self) -> String {
        match self {
            Self::Any => "*".into(),
            Self::Absent => "absent".into(),
            Self::Hash(h) => h.clone(),
        }
    }

    pub fn from_header(value: Option<&str>) -> Self {
        match value.map(str::trim) {
            None | Some("*" | "") => Self::Any,
            Some("absent") => Self::Absent,
            Some(h) => Self::Hash(h.to_string()),
        }
    }

    /// Whether a server holding `current` satisfies this base.
    pub fn matches(&self, current: Option<&str>) -> bool {
        match self {
            Self::Any => true,
            Self::Absent => current.is_none(),
            Self::Hash(h) => current == Some(h.as_str()),
        }
    }
}
