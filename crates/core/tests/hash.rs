//! Tests for content hashing.

#![allow(
    clippy::unwrap_used,
    reason = "a panic in a test is a failed assertion"
)]

use obsidian_agent_core::content_hash;

#[test]
fn same_bytes_same_hash() {
    assert_eq!(content_hash(b"hello"), content_hash(b"hello"));
    assert_ne!(content_hash(b"hello"), content_hash(b"hello!"));
    assert_eq!(content_hash(b"").len(), 64);
}
