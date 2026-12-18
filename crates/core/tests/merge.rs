//! Tests for three-way merge and conflict file names.

#![allow(
    clippy::unwrap_used,
    reason = "a panic in a test is a failed assertion"
)]

use obsidian_agent_core::VaultPath;
use obsidian_agent_core::merge::{conflict_path, merge_text};

#[test]
fn clean_merge_of_separate_edits() {
    let base = "# Title\n\none\n\ntwo\n";
    let ours = "# Title\n\none (edited here)\n\ntwo\n";
    let theirs = "# Title\n\none\n\ntwo (edited there)\n";
    assert_eq!(
        merge_text(base, ours, theirs).unwrap(),
        "# Title\n\none (edited here)\n\ntwo (edited there)\n"
    );
}

#[test]
fn overlapping_edits_conflict() {
    assert!(merge_text("a\n", "b\n", "c\n").is_err());
}

#[test]
fn conflict_names() {
    let p = VaultPath::new("Daily/2026-12-17.md").unwrap();
    assert_eq!(
        conflict_path(&p, "work mac", "2026-12-17 1830").as_str(),
        "Daily/2026-12-17 (conflict work-mac 2026-12-17 1830).md"
    );
    let p = VaultPath::new("README").unwrap();
    assert_eq!(
        conflict_path(&p, "pc", "x").as_str(),
        "README (conflict pc x)"
    );
}
