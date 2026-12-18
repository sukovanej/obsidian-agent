//! Tests for the sync protocol's base-hash precondition.

#![allow(
    clippy::unwrap_used,
    reason = "a panic in a test is a failed assertion"
)]

use obsidian_agent_core::Base;

#[test]
fn base_header_round_trip() {
    for base in [Base::Any, Base::Absent, Base::Hash("abc".into())] {
        assert_eq!(Base::from_header(Some(&base.to_header())), base);
    }
    assert_eq!(Base::from_header(None), Base::Any);
}

#[test]
fn base_matching() {
    assert!(Base::Any.matches(None));
    assert!(Base::Any.matches(Some("x")));
    assert!(Base::Absent.matches(None));
    assert!(!Base::Absent.matches(Some("x")));
    assert!(Base::Hash("x".into()).matches(Some("x")));
    assert!(!Base::Hash("x".into()).matches(Some("y")));
    assert!(!Base::Hash("x".into()).matches(None));
}
