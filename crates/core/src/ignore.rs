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

/// Decides which vault paths a device syncs.
#[derive(Debug, Clone)]
pub struct IgnoreRules {
    set: GlobSet,
    only: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct IgnoreConfig {
    /// Sync `.obsidian/` (plugins, themes, settings). Off by default because
    /// iCloud already carries it between personal devices.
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
        if !config.include_obsidian_config {
            builder.add(Glob::new(".obsidian/**")?);
        }
        for pattern in &config.extra_patterns {
            builder.add(Glob::new(pattern)?);
        }
        Ok(Self {
            set: builder.build()?,
            only: config
                .only_folders
                .iter()
                .map(|f| f.trim_matches('/').to_string())
                .filter(|f| !f.is_empty())
                .collect(),
        })
    }

    pub fn is_ignored(&self, path: &VaultPath) -> bool {
        if !self.only.is_empty() && !self.only.iter().any(|f| path.is_within(f)) {
            return true;
        }
        self.set.is_match(path.as_str())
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
        // A pattern like `.trash/**` matches every child; probe with two.
        self.set.is_match(format!("{dir}/x/y.md")) && self.set.is_match(format!("{dir}/y.md"))
    }
}

impl Default for IgnoreRules {
    fn default() -> Self {
        Self::new(&IgnoreConfig::default()).expect("built-in patterns are valid")
    }
}
