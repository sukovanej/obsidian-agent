//! The server's auth, as Claude clients see it over HTTP.

#![allow(
    clippy::unwrap_used,
    reason = "a panic in a test is a failed assertion"
)]

use std::time::Duration;

use obsidian_agent_server::{ApiKey, ServerConfig};
use reqwest::StatusCode;
use tokio_util::sync::CancellationToken;

const SYNC_KEY: &str = "sync-key-sync-key-sync-key-sync-key";
const MCP_KEY: &str = "mcp-key-mcp-key-mcp-key-mcp-key-mcp";

const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#;

struct Server {
    url: String,
    _dir: tempfile::TempDir,
    shutdown: CancellationToken,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

async fn start() -> Server {
    let dir = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = ServerConfig {
        listen: addr,
        data_dir: dir.path().join("data"),
        vault_dir: dir.path().join("vault"),
        sync_api_key: ApiKey::new(SYNC_KEY).unwrap(),
        mcp_api_key: ApiKey::new(MCP_KEY).unwrap(),
        public_hosts: vec!["vault.example.com".into()],
        rescan_interval: Duration::from_secs(60),
    };
    let shutdown = CancellationToken::new();
    tokio::spawn(obsidian_agent_server::serve_on(
        listener,
        config,
        shutdown.clone(),
    ));
    let url = format!("http://{addr}");
    for _ in 0..50 {
        if reqwest::get(format!("{url}/health")).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Server {
        url,
        _dir: dir,
        shutdown,
    }
}

fn mcp_post(server: &Server) -> reqwest::RequestBuilder {
    reqwest::Client::new()
        .post(format!("{}/mcp", server.url))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(INITIALIZE)
}

#[tokio::test]
async fn mcp_accepts_the_key_in_claude_header_forms() {
    let server = start().await;
    for (name, value) in [
        ("authorization", format!("Bearer {MCP_KEY}")),
        ("x-api-key", MCP_KEY.to_string()),
    ] {
        let response = mcp_post(&server).header(name, value).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{name}");
        let body = response.text().await.unwrap();
        assert!(
            body.contains(r#""serverInfo":{"name":"obsidian-agent""#),
            "{name}: {body}"
        );
        assert!(
            body.contains(r#""title":"Obsidian Agent""#)
                && body.contains(r#""websiteUrl":"https://github.com/sukovanej/obsidian-agent""#),
            "{name}: {body}"
        );
    }
}

#[tokio::test]
async fn mcp_rejects_missing_wrong_and_sync_keys() {
    let server = start().await;
    for auth in [
        None,
        Some("Bearer wrong".to_string()),
        Some(format!("Bearer {SYNC_KEY}")),
    ] {
        let mut request = mcp_post(&server);
        if let Some(auth) = &auth {
            request = request.header("authorization", auth);
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{auth:?}");
        // No resource_metadata pointer, so Claude doesn't try OAuth.
        assert_eq!(response.headers()["www-authenticate"], "Bearer");
    }
}

#[tokio::test]
async fn no_oauth_discovery_endpoints() {
    let server = start().await;
    for path in [
        "/.well-known/oauth-protected-resource",
        "/.well-known/oauth-protected-resource/mcp",
        "/.well-known/oauth-authorization-server",
        "/.well-known/openid-configuration",
    ] {
        let response = reqwest::get(format!("{}{path}", server.url)).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn sync_api_keys_are_separate() {
    let server = start().await;
    let http = reqwest::Client::new();
    let changes = format!("{}/api/changes", server.url);
    let with = |key: &str| http.get(&changes).bearer_auth(key).send();
    assert_eq!(with(SYNC_KEY).await.unwrap().status(), StatusCode::OK);
    assert_eq!(
        with(MCP_KEY).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        http.get(&changes).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn mcp_checks_the_host_header() {
    let server = start().await;
    let ok = mcp_post(&server)
        .header("authorization", format!("Bearer {MCP_KEY}"))
        .header("host", "vault.example.com")
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK);
    let bad = mcp_post(&server)
        .header("authorization", format!("Bearer {MCP_KEY}"))
        .header("host", "evil.example.net")
        .send()
        .await
        .unwrap();
    assert!(bad.status().is_client_error(), "{}", bad.status());
}
