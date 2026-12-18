//! Tests for API key validation and the header forms the server accepts.

#![allow(
    clippy::unwrap_used,
    reason = "a panic in a test is a failed assertion"
)]

use axum::http::{HeaderMap, HeaderValue};
use obsidian_agent_server::auth::{ApiKey, KeyError, generate_key, is_authorized};

const KEY: &str = "0123456789abcdef0123456789abcdef";

fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        map.append(*name, HeaderValue::from_str(value).unwrap());
    }
    map
}

#[test]
fn validates_keys() {
    assert_eq!(ApiKey::new("short").unwrap_err(), KeyError::TooShort);
    assert_eq!(
        ApiKey::new(&format!("{KEY} with space")).unwrap_err(),
        KeyError::InvalidChars
    );
    assert!(ApiKey::new(&format!("  {KEY}\n")).unwrap().matches(KEY));
    assert_eq!(format!("{:?}", ApiKey::new(KEY).unwrap()), "ApiKey(***)");
}

#[test]
fn generated_keys_are_valid_and_distinct() {
    let (a, b) = (generate_key(), generate_key());
    assert_eq!(a.len(), 64);
    assert_ne!(a, b);
    assert!(ApiKey::new(&a).is_ok());
}

#[test]
fn accepted_header_forms() {
    let key = ApiKey::new(KEY).unwrap();
    for h in [
        headers(&[("authorization", &format!("Bearer {KEY}"))]),
        headers(&[("authorization", &format!("bearer  {KEY}"))]),
        headers(&[("authorization", KEY)]),
        headers(&[("x-api-key", KEY)]),
        headers(&[("authorization", "Bearer wrong"), ("x-api-key", KEY)]),
    ] {
        assert!(is_authorized(&key, &h), "{h:?}");
    }
}

#[test]
fn rejected_header_forms() {
    let key = ApiKey::new(KEY).unwrap();
    for h in [
        headers(&[]),
        headers(&[("authorization", "Bearer wrong")]),
        headers(&[("authorization", &format!("Basic {KEY}"))]),
        headers(&[("authorization", &format!("Bearer {KEY}x"))]),
        headers(&[("x-auth-token", KEY)]),
    ] {
        assert!(!is_authorized(&key, &h), "{h:?}");
    }
}
