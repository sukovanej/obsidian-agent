//! Shutdown with daemons connected: the server must stop promptly, or every
//! restart waits for systemd to kill it.

#![allow(
    clippy::unwrap_used,
    reason = "a panic in a test is a failed assertion"
)]

use std::time::{Duration, Instant};

use obsidian_agent_server::{ApiKey, ServerConfig};
use tokio_util::sync::CancellationToken;

const SYNC_KEY: &str = "sync-key-sync-key-sync-key-sync-key";

#[tokio::test]
async fn shutdown_ends_open_event_streams() {
    let dir = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = ServerConfig {
        listen: addr,
        data_dir: dir.path().join("data"),
        vault_dir: dir.path().join("vault"),
        sync_api_key: ApiKey::new(SYNC_KEY).unwrap(),
        mcp_api_key: ApiKey::new("mcp-key-mcp-key-mcp-key-mcp-key-mcp").unwrap(),
        public_hosts: vec![],
        rescan_interval: Duration::from_secs(60),
    };
    let shutdown = CancellationToken::new();
    let server = tokio::spawn(obsidian_agent_server::serve_on(
        listener,
        config,
        shutdown.clone(),
    ));

    // Two daemons following the change feed, as in production.
    let http = reqwest::Client::new();
    let mut streams = Vec::new();
    for _ in 0..2 {
        let mut response = loop {
            match http
                .get(format!("http://{addr}/api/events"))
                .bearer_auth(SYNC_KEY)
                .send()
                .await
            {
                Ok(response) => break response,
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        };
        assert!(response.status().is_success());
        // The current head arrives right away.
        let first = response.chunk().await.unwrap().unwrap();
        assert!(String::from_utf8_lossy(&first).contains("data:"));
        streams.push(response);
    }

    let started = Instant::now();
    shutdown.cancel();
    // Well under the 10 s grace period: the streams end, the server doesn't
    // just give up waiting on them.
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("the server did not stop within 5 s")
        .unwrap()
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));

    for mut stream in streams {
        let rest = tokio::time::timeout(Duration::from_secs(5), async {
            while let Ok(Some(_)) = stream.chunk().await {}
        })
        .await;
        assert!(rest.is_ok(), "the event stream stayed open after shutdown");
    }
}
