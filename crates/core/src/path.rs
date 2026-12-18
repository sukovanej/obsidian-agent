use std::fmt;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

/// A file path inside a vault, as the protocol sees it.
///
/// Always relative, `/`-separated and NFC-normalized, with no `.` or `..`
/// segments. macOS and iCloud can hand out NFD file names while Windows uses
/// NFC, so the same note would otherwise appear under two different paths.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct VaultPath(String);

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PathError {
    #[error("path is empty")]
    Empty,
    #[error("path must be relative: {0}")]
    Absolute(String),
    #[error("path may not contain '.' or '..' segments: {0}")]
    Traversal(String),
    #[error("path contains an invalid character: {0}")]
    InvalidChar(String),
    #[error("path is not valid UTF-8")]
    NotUtf8,
    #[error("path is outside the vault")]
    OutsideVault,
}

impl VaultPath {
    pub fn new(raw: &str) -> Result<Self, PathError> {
        let normalized: String = raw.replace('\\', "/").nfc().collect();
        if normalized.starts_with('/') || is_drive_path(&normalized) {
            return Err(PathError::Absolute(raw.to_string()));
        }
        let mut segments = Vec::new();
        for segment in normalized.split('/') {
            match segment {
                "" => {}
                "." | ".." => return Err(PathError::Traversal(raw.to_string())),
                s if s.chars().any(|c| c == '\0' || c.is_control()) => {
                    return Err(PathError::InvalidChar(raw.to_string()));
                }
                s => segments.push(s),
            }
        }
        if segments.is_empty() {
            return Err(PathError::Empty);
        }
        Ok(Self(segments.join("/")))
    }

    /// Build a vault path from a file system path under `root`.
    pub fn from_fs(root: &Path, full: &Path) -> Result<Self, PathError> {
        let rel = full
            .strip_prefix(root)
            .map_err(|_| PathError::OutsideVault)?;
        let mut parts = Vec::new();
        for component in rel.components() {
            match component {
                Component::Normal(part) => parts.push(part.to_str().ok_or(PathError::NotUtf8)?),
                _ => return Err(PathError::Traversal(rel.display().to_string())),
            }
        }
        Self::new(&parts.join("/"))
    }

    /// The file system location of this path under `root`.
    pub fn to_fs(&self, root: &Path) -> PathBuf {
        let mut out = root.to_path_buf();
        for segment in self.0.split('/') {
            out.push(segment);
        }
        out
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn file_name(&self) -> &str {
        self.0.rsplit('/').next().unwrap_or(&self.0)
    }

    /// Lower-cased extension without the dot, if any.
    pub fn extension(&self) -> Option<String> {
        let name = self.file_name();
        let (stem, ext) = name.rsplit_once('.')?;
        (!stem.is_empty()).then(|| ext.to_ascii_lowercase())
    }

    /// Whether the file is text we can merge line by line.
    pub fn is_text(&self) -> bool {
        matches!(
            self.extension().as_deref(),
            Some("md" | "markdown" | "txt" | "canvas" | "json" | "css" | "csv" | "base")
        )
    }

    /// Whether the path is the given folder or inside it.
    pub fn is_within(&self, folder: &str) -> bool {
        let folder = folder.trim_matches('/');
        folder.is_empty()
            || self.0 == folder
            || (self.0.starts_with(folder) && self.0.as_bytes().get(folder.len()) == Some(&b'/'))
    }
}

fn is_drive_path(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

impl fmt::Display for VaultPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for VaultPath {
    type Error = PathError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(&value)
    }
}

impl From<VaultPath> for String {
    fn from(value: VaultPath) -> Self {
        value.0
    }
}

impl AsRef<str> for VaultPath {
    fn as_ref(&self) -> &str {
        &self.0
    }
}
