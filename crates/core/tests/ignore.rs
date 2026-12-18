//! Tests for ignore rules and per-device folder filters.

#![allow(
    clippy::unwrap_used,
    reason = "a panic in a test is a failed assertion"
)]

use obsidian_agent_core::VaultPath;
use obsidian_agent_core::ignore::{IgnoreConfig, IgnoreRules, is_snippet};

fn p(s: &str) -> VaultPath {
    VaultPath::new(s).unwrap()
}

#[test]
fn default_rules() {
    let rules = IgnoreRules::default();
    assert!(rules.is_ignored(&p(".DS_Store")));
    assert!(rules.is_ignored(&p("Daily/.DS_Store")));
    assert!(rules.is_ignored(&p("Daily/.note.md.icloud")));
    assert!(rules.is_ignored(&p(".obsidian/workspace.json")));
    assert!(rules.is_ignored(&p(".obsidian/app.json")));
    assert!(rules.is_ignored(&p(".trash/old.md")));
    assert!(rules.is_ignored(&p("Daily/.oa-tmp-123")));
    assert!(!rules.is_ignored(&p("Daily/2026-12-17.md")));
    assert!(!rules.is_ignored(&p("attachments/photo.png")));
}

#[test]
fn obsidian_config_opt_in() {
    let rules = IgnoreRules::new(&IgnoreConfig {
        include_obsidian_config: true,
        ..Default::default()
    })
    .unwrap();
    assert!(!rules.is_ignored(&p(".obsidian/app.json")));
    assert!(rules.is_ignored(&p(".obsidian/workspace-mobile.json")));
}

#[test]
fn only_folders() {
    let rules = IgnoreRules::new(&IgnoreConfig {
        only_folders: vec!["Work/".into()],
        ..Default::default()
    })
    .unwrap();
    assert!(!rules.is_ignored(&p("Work/plan.md")));
    assert!(rules.is_ignored(&p("Personal/diary.md")));
    assert!(rules.is_ignored(&p("Workout.md")));
    assert!(!rules.skip_dir(&p("Work")));
    assert!(rules.skip_dir(&p("Personal")));
}

#[test]
fn skip_dirs() {
    let rules = IgnoreRules::default();
    assert!(rules.skip_dir(&p(".trash")));
    assert!(rules.skip_dir(&p(".git")));
    assert!(rules.skip_dir(&p(".obsidian/plugins")));
    assert!(rules.skip_dir(&p(".obsidian/snippets/nested")));
    assert!(!rules.skip_dir(&p(".obsidian")));
    assert!(!rules.skip_dir(&p(".obsidian/snippets")));
    assert!(!rules.skip_dir(&p("Daily")));
}

#[test]
fn css_snippets_sync_without_the_rest_of_the_config() {
    let rules = IgnoreRules::default();
    assert!(!rules.is_ignored(&p(".obsidian/snippets/tags.css")));
    assert!(!rules.is_ignored(&p(".obsidian/snippets/Tags.CSS")));
    assert!(rules.is_ignored(&p(".obsidian/snippets/notes.md")));
    assert!(rules.is_ignored(&p(".obsidian/snippets/nested/tags.css")));
    assert!(rules.is_ignored(&p(".obsidian/tags.css")));
    assert!(rules.is_ignored(&p(".obsidian/themes/Minimal/theme.css")));
}

#[test]
fn css_snippets_can_be_ignored_explicitly() {
    let rules = IgnoreRules::new(&IgnoreConfig {
        extra_patterns: vec![".obsidian/snippets/**".into()],
        ..Default::default()
    })
    .unwrap();
    assert!(rules.is_ignored(&p(".obsidian/snippets/tags.css")));
}

#[test]
fn snippet_paths() {
    assert!(is_snippet(&p(".obsidian/snippets/tags.css")));
    assert!(!is_snippet(&p(".obsidian/snippets/.css")));
    assert!(!is_snippet(&p(".obsidian/snippetsx/tags.css")));
    assert!(!is_snippet(&p(".obsidian/snippets")));
    assert!(!is_snippet(&p("snippets/tags.css")));
}
