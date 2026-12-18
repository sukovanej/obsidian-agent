//! Tests for the server store: writes, conflicts, deletes, history and rescans.

#![allow(
    clippy::unwrap_used,
    reason = "a panic in a test is a failed assertion"
)]

use std::fs;

use obsidian_agent_core::{Base, VaultPath, content_hash};
use obsidian_agent_server::store::{Store, WriteOutcome};

fn store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("data"), &dir.path().join("vault")).unwrap();
    (dir, store)
}

fn p(s: &str) -> VaultPath {
    VaultPath::new(s).unwrap()
}

#[test]
fn write_read_and_log() {
    let (_dir, mut s) = store();
    let out = s.write(&p("a.md"), b"one", &Base::Absent, "mac").unwrap();
    let WriteOutcome::Written(e1) = out else {
        panic!("{out:?}")
    };
    assert_eq!(e1.rev, 1);
    assert_eq!(fs::read(s.vault_dir().join("a.md")).unwrap(), b"one");
    assert_eq!(s.read(&p("a.md")).unwrap().unwrap().1, b"one");

    let out = s
        .write(
            &p("a.md"),
            b"two",
            &Base::from_hash(e1.hash.as_deref()),
            "pc",
        )
        .unwrap();
    assert!(matches!(out, WriteOutcome::Written(ref e) if e.rev == 2));
    assert_eq!(s.log(Some(&p("a.md")), 10).unwrap().len(), 2);
    assert_eq!(s.head().unwrap(), 2);
}

#[test]
fn identical_upload_is_a_no_op_even_with_stale_base() {
    let (_dir, mut s) = store();
    s.write(&p("a.md"), b"one", &Base::Absent, "mac").unwrap();
    // A second device got the same bytes through iCloud and pushes them
    // believing the file is new.
    let out = s.write(&p("a.md"), b"one", &Base::Absent, "pc").unwrap();
    assert!(matches!(out, WriteOutcome::Unchanged(_)));
    assert_eq!(s.head().unwrap(), 1);
}

#[test]
fn stale_base_conflicts() {
    let (_dir, mut s) = store();
    s.write(&p("a.md"), b"one", &Base::Absent, "mac").unwrap();
    let out = s.write(&p("a.md"), b"other", &Base::Absent, "pc").unwrap();
    let WriteOutcome::Conflict(current) = out else {
        panic!("{out:?}")
    };
    assert_eq!(current.hash.unwrap(), content_hash(b"one"));
}

#[test]
fn delete_and_revert() {
    let (_dir, mut s) = store();
    let e = s
        .write(&p("dir/a.md"), b"one", &Base::Absent, "mac")
        .unwrap();
    let out = s
        .delete(
            &p("dir/a.md"),
            &Base::from_hash(e.entry().hash.as_deref()),
            "mac",
        )
        .unwrap();
    assert!(matches!(out, WriteOutcome::Written(ref e) if e.is_deleted()));
    assert!(!s.vault_dir().join("dir").exists());
    assert!(s.read(&p("dir/a.md")).unwrap().is_none());

    s.revert(&p("dir/a.md"), 1, "mcp").unwrap();
    assert_eq!(fs::read(s.vault_dir().join("dir/a.md")).unwrap(), b"one");
}

#[test]
fn changes_since_compacts_to_latest_state() {
    let (_dir, mut s) = store();
    s.write(&p("a.md"), b"1", &Base::Any, "x").unwrap();
    s.write(&p("b.md"), b"1", &Base::Any, "x").unwrap();
    s.write(&p("a.md"), b"2", &Base::Any, "x").unwrap();
    let all = s.changes_since(0).unwrap();
    assert_eq!(all.cursor, 3);
    assert_eq!(
        all.entries
            .iter()
            .map(|e| e.path.as_str())
            .collect::<Vec<_>>(),
        ["b.md", "a.md"]
    );
    let tail = s.changes_since(2).unwrap();
    assert_eq!(tail.entries.len(), 1);
    assert_eq!(s.changes_since(3).unwrap().cursor, 3);
}

#[test]
fn reconcile_picks_up_direct_edits() {
    let (_dir, mut s) = store();
    s.write(&p("keep.md"), b"keep", &Base::Any, "x").unwrap();
    s.write(&p("gone.md"), b"gone", &Base::Any, "x").unwrap();
    let vault = s.vault_dir().to_path_buf();
    fs::write(vault.join("new.md"), b"new").unwrap();
    fs::remove_file(vault.join("gone.md")).unwrap();
    fs::write(vault.join(".DS_Store"), b"junk").unwrap();

    let changed = s.reconcile().unwrap();
    let mut paths: Vec<_> = changed
        .iter()
        .map(|e| (e.path.as_str(), e.is_deleted()))
        .collect();
    paths.sort_unstable();
    assert_eq!(paths, [("gone.md", true), ("new.md", false)]);
    assert_eq!(
        s.reconcile().unwrap(),
        [] as [obsidian_agent_core::FileEntry; 0]
    );
}
