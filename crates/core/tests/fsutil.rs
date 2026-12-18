//! Tests for atomic writes and empty-folder cleanup.

#![allow(
    clippy::unwrap_used,
    reason = "a panic in a test is a failed assertion"
)]

use std::fs;

use obsidian_agent_core::fsutil::{remove_file_and_empty_parents, write_atomic};

#[test]
fn atomic_write_and_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let file = root.join("a/b/note.md");
    write_atomic(&file, b"hello").unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"hello");
    write_atomic(&file, b"again").unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"again");
    assert_eq!(fs::read_dir(file.parent().unwrap()).unwrap().count(), 1);

    remove_file_and_empty_parents(root, &file).unwrap();
    assert!(!root.join("a").exists());
    assert!(root.exists());
}
