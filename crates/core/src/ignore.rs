use globset::{Glob, GlobSet, GlobSetBuilder};

use crate::VaultPath;

/// Paths that never sync, whatever the device config says.
const ALWAYS_IGNORED: &[&str] = &[
    // OS clutter
    "**/.DS_Store",
    "**/Thumbs.db",
    "**/desktop.ini",
    "**/Icon\r",
    // Old-style iCloud placeholders for evicted files: `.Note.md.icloud`
    "**/*.icloud",
    // Editor and office temp files
    "**/*.tmp",
    "**/*.swp",
    "**/~$*",
    "**/.~lock.*",
    // Our own temp files and state
    "**/.oa-tmp-*",
    ".obsidian-agent/**",
    // Per-device Obsidian UI state that churns on every click
    ".obsidian/workspace*.json",
    // Local trash and version control
    ".trash/**",
    ".git/**",
];

/// Bump when the built-in rules start syncing paths they used to skip, so
/// devices pull files that are already on the server. See
/// [`IgnoreRules::fingerprint`].
const RULES_VERSION: u32 = 1;

/// Obsidian's config folder, as the protocol names it on every device.
const CONFIG_DIR: &str = ".obsidian";
/// CSS snippets, the one part of the config folder that always syncs, so a
/// snippet an agent writes on the server reaches every device.
const SNIPPETS_DIR: &str = ".obsidian/snippets";

/// Whether `path` is a CSS snippet: `.obsidian/snippets/<name>.css`.
pub fn is_snippet(path: &VaultPath) -> bool {
    path.as_str()
        .strip_prefix(SNIPPETS_DIR)
        .and_then(|rest| rest.strip_prefix('/'))
        .is_some_and(|name| !name.contains('/'))
        && path.extension().as_deref() == Some("css")
}

/// Decides which vault paths a device syncs.
#[derive(Debug, Clone)]
pub struct IgnoreRules {
    set: GlobSet,
    /// Skip `.obsidian/`, except CSS snippets.
    skip_config: bool,
    only: Vec<String>,
    fingerprint: String,
}

#[derive(Debug, Clone, Default)]
pub struct IgnoreConfig {
    /// Sync `.obsidian/` (plugins, themes, settings). Off by default because
    /// iCloud already carries it between personal devices. CSS snippets in
    /// `.obsidian/snippets/` sync either way; ignore them with an extra
    /// pattern if needed.
    pub include_obsidian_config: bool,
    /// Extra glob patterns to ignore, matched against the vault path.
    pub extra_patterns: Vec<String>,
    /// When non-empty, only paths inside these folders sync. Use it to keep
    /// personal notes off a work laptop.
    pub only_folders: Vec<String>,
}

impl IgnoreRules {
    pub fn new(config: &IgnoreConfig) -> Result<Self, globset::Error> {
        let mut builder = GlobSetBuilder::new();
        for pattern in ALWAYS_IGNORED {
            builder.add(Glob::new(pattern)?);
        }
        for pattern in &config.extra_patterns {
            builder.add(Glob::new(pattern)?);
        }
        let only: Vec<String> = config
            .only_folders
            .iter()
            .map(|f| f.trim_matches('/').to_string())
            .filter(|f| !f.is_empty())
            .collect();
        let fingerprint = format!(
            "v{RULES_VERSION} config={} ignore={:?} only={:?}",
            config.include_obsidian_config, config.extra_patterns, only
        );
        Ok(Self {
            set: builder.build()?,
            skip_config: !config.include_obsidian_config,
            only,
            fingerprint,
        })
    }

    /// Identifies these rules. A device stores it after each pull; when it
    /// changes, the next pull starts from revision 0, because files the old
    /// rules skipped are already behind the device's cursor.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub fn is_ignored(&self, path: &VaultPath) -> bool {
        if !self.only.is_empty() && !self.only.iter().any(|f| path.is_within(f)) {
            return true;
        }
        if self.set.is_match(path.as_str()) {
            return true;
        }
        self.skip_config && path.is_within(CONFIG_DIR) && !is_snippet(path)
    }

    /// Whether a directory walk can skip `dir` and everything under it.
    pub fn skip_dir(&self, dir: &VaultPath) -> bool {
        if !self.only.is_empty() {
            let inside = self.only.iter().any(|f| dir.is_within(f));
            let ancestor = self.only.iter().any(|f| {
                f.starts_with(dir.as_str()) && f.as_bytes().get(dir.as_str().len()) == Some(&b'/')
            });
            if !inside && !ancestor {
                return true;
            }
        }
        if self.skip_config
            && dir.is_within(CONFIG_DIR)
            && dir.as_str() != CONFIG_DIR
            && dir.as_str() != SNIPPETS_DIR
        {
            return true;
        }
        // A pattern like `.trash/**` matches every child; probe with two.
        self.set.is_match(format!("{dir}/x/y.md")) && self.set.is_match(format!("{dir}/y.md"))
    }
}

impl Default for IgnoreRules {
    fn default() -> Self {
        Self::new(&IgnoreConfig::default()).expect("built-in patterns are valid")
    }
}
