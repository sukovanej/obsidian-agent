//! Tests for vault path normalization and validation.

#![allow(
    clippy::unwrap_used,
    reason = "a panic in a test is a failed assertion"
)]

use std::path::Path;

use obsidian_agent_core::{PathError, VaultPath};

#[test]
fn normalizes_separators_and_empty_segments() {
    assert_eq!(VaultPath::new("a\\b//c.md").unwrap().as_str(), "a/b/c.md");
    assert_eq!(VaultPath::new("a/b/").unwrap().as_str(), "a/b");
}

#[test]
fn rejects_unsafe_paths() {
    assert_eq!(VaultPath::new(""), Err(PathError::Empty));
    assert!(matches!(
        VaultPath::new("/etc/passwd"),
        Err(PathError::Absolute(_))
    ));
    assert!(matches!(
        VaultPath::new("C:/x.md"),
        Err(PathError::Absolute(_))
    ));
    assert!(matches!(
        VaultPath::new("a/../b"),
        Err(PathError::Traversal(_))
    ));
    assert!(matches!(
        VaultPath::new("a/./b"),
        Err(PathError::Traversal(_))
    ));
}

#[test]
fn nfd_and_nfc_are_the_same_path() {
    let nfd = "Cafe\u{301}.md";
    let nfc = "Caf\u{e9}.md";
    assert_eq!(VaultPath::new(nfd).unwrap(), VaultPath::new(nfc).unwrap());
}

#[test]
fn fs_round_trip() {
    let root = Path::new("/vault");
    let p = VaultPath::new("Daily/2026-12-17.md").unwrap();
    assert_eq!(VaultPath::from_fs(root, &p.to_fs(root)).unwrap(), p);
    assert_eq!(
        VaultPath::from_fs(root, Path::new("/elsewhere/x.md")),
        Err(PathError::OutsideVault)
    );
}

#[test]
fn folders_and_extensions() {
    let p = VaultPath::new("Work/Notes/plan.MD").unwrap();
    assert!(p.is_within("Work"));
    assert!(p.is_within("Work/"));
    assert!(!p.is_within("Wor"));
    assert_eq!(p.extension().as_deref(), Some("md"));
    assert!(p.is_text());
    assert!(!VaultPath::new("img.png").unwrap().is_text());
    assert_eq!(VaultPath::new(".gitignore").unwrap().extension(), None);
}
