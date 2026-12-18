//! Tests for ignore rules and per-device folder filters.

#![allow(
    clippy::unwrap_used,
    reason = "a panic in a test is a failed assertion"
)]

use obsidian_agent_core::VaultPath;
use obsidian_agent_core::ignore::{IgnoreConfig, IgnoreRules};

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
    assert!(rules.skip_dir(&p(".obsidian")));
    assert!(!rules.skip_dir(&p("Daily")));
}
