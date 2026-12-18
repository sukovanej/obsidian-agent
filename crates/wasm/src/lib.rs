//! JavaScript bindings for the parts of `obsidian-agent-core` the Obsidian
//! plugin needs, so the plugin hashes, normalizes paths, ignores files and
//! merges text exactly like the Rust client.

use obsidian_agent_core::ignore::IgnoreConfig;
use obsidian_agent_core::merge;
use obsidian_agent_core::{IgnoreRules, VaultPath};
use wasm_bindgen::prelude::*;

/// Hex BLAKE3 hash of a file's bytes, the file's identity in the protocol.
#[wasm_bindgen(js_name = contentHash)]
pub fn content_hash(bytes: &[u8]) -> String {
    obsidian_agent_core::content_hash(bytes)
}

/// The protocol form of a vault path: relative, `/`-separated, NFC.
/// Throws for empty, absolute or `..` paths.
#[wasm_bindgen(js_name = normalizePath)]
pub fn normalize_path(raw: &str) -> Result<String, JsError> {
    Ok(VaultPath::new(raw)?.into())
}

/// Whether the file is text that can be merged line by line.
#[wasm_bindgen(js_name = isText)]
pub fn is_text(path: &str) -> bool {
    VaultPath::new(path).is_ok_and(|p| p.is_text())
}

/// Three-way merge of text. Returns `undefined` when both sides changed the
/// same lines.
#[wasm_bindgen(js_name = mergeText)]
pub fn merge_text(base: &str, ours: &str, theirs: &str) -> Option<String> {
    merge::merge_text(base, ours, theirs).ok()
}

/// Where a losing local copy goes:
/// `Folder/Note (conflict iphone 2026-12-18 0930).md`.
#[wasm_bindgen(js_name = conflictPath)]
pub fn conflict_path(path: &str, device: &str, stamp: &str) -> Result<String, JsError> {
    Ok(merge::conflict_path(&VaultPath::new(path)?, device, stamp).into())
}

/// Which vault paths this device syncs.
#[wasm_bindgen]
#[derive(Debug)]
pub struct Ignore(IgnoreRules);

#[wasm_bindgen]
impl Ignore {
    #[wasm_bindgen(constructor)]
    pub fn new(
        include_obsidian_config: bool,
        extra_patterns: Vec<String>,
        only_folders: Vec<String>,
    ) -> Result<Ignore, JsError> {
        let config = IgnoreConfig {
            include_obsidian_config,
            extra_patterns,
            only_folders,
        };
        Ok(Self(IgnoreRules::new(&config)?))
    }

    /// Identifies these rules; see `IgnoreRules::fingerprint`.
    #[wasm_bindgen(getter)]
    pub fn fingerprint(&self) -> String {
        self.0.fingerprint().to_string()
    }

    /// Takes a path already in protocol form.
    #[wasm_bindgen(js_name = isIgnored)]
    pub fn is_ignored(&self, path: &str) -> bool {
        VaultPath::new(path).map_or(true, |p| self.0.is_ignored(&p))
    }
}
