//! `install.ps1` against a fake release server, installing the binary this
//! crate builds.

#![cfg(windows)]
#![allow(
    clippy::unwrap_used,
    reason = "a panic in a test is a failed assertion"
)]

mod common;

use std::fs;
use std::process::Output;
use std::time::Duration;

use common::{Harness, files, stderr};

const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../install.ps1");

async fn install(h: &Harness, version: Option<&str>) -> Output {
    let mut command = tokio::process::Command::new("powershell");
    command
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(SCRIPT)
        .env("OA_RELEASES_URL", &h.url)
        .env("OA_INSTALL_DIR", h.bin_dir())
        // Never touch the PATH of whoever runs the tests.
        .env("OA_NO_MODIFY_PATH", "1")
        .env_remove("OA_VERSION");
    if let Some(version) = version {
        command.env("OA_VERSION", version);
    }
    command.output().await.unwrap()
}

#[tokio::test]
async fn installs_the_latest_release() {
    let h = Harness::start().await;
    let output = install(&h, None).await;
    assert!(output.status.success(), "{}", stderr(&output));

    let installed = h.bin_dir().join("obsidian-agent.exe");
    assert_eq!(fs::read(&installed).unwrap(), *h.fake.binary);
    assert_eq!(files(&h.bin_dir()), ["obsidian-agent.exe"], "no temp files");

    let requests = h.fake.requests.lock().unwrap().clone();
    assert_eq!(
        requests,
        [
            "/latest/download/obsidian-agent-x86_64-pc-windows-msvc.exe",
            "/latest/download/obsidian-agent-x86_64-pc-windows-msvc.exe.sha256",
        ]
    );
}

#[tokio::test]
async fn replaces_the_binary_of_a_running_daemon() {
    let h = Harness::start().await;
    let output = install(&h, None).await;
    assert!(output.status.success(), "{}", stderr(&output));

    // A daemon that keeps retrying an unreachable server holds the binary.
    let vault = h.dir.path().join("vault");
    fs::create_dir_all(&vault).unwrap();
    let mut daemon = tokio::process::Command::new(h.bin_dir().join("obsidian-agent.exe"))
        .arg("client")
        .arg("--vault")
        .arg(&vault)
        .args(["--server", "http://127.0.0.1:9"])
        .args(["--api-key", "test-key-test-key-test-key-test-key"])
        .arg("--state-dir")
        .arg(h.dir.path().join("state"))
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        daemon.try_wait().unwrap().is_none(),
        "the daemon should be running"
    );

    let output = install(&h, Some("v0.3.0")).await;
    assert!(output.status.success(), "{}", stderr(&output));
    daemon.kill().await.unwrap();

    assert_eq!(
        files(&h.bin_dir()),
        ["obsidian-agent.exe", "obsidian-agent.exe.old"]
    );
    let requests = h.fake.requests.lock().unwrap().clone();
    assert_eq!(
        requests[2],
        "/download/0.3.0/obsidian-agent-x86_64-pc-windows-msvc.exe"
    );
}

#[tokio::test]
async fn a_checksum_mismatch_installs_nothing() {
    let h = Harness::start().await;
    *h.fake.checksum.lock().unwrap() = Some("0".repeat(64));

    let output = install(&h, None).await;
    assert!(!output.status.success());
    let err = stderr(&output);
    assert!(err.contains("checksum mismatch"), "{err}");
    assert!(files(&h.bin_dir()).is_empty(), "{:?}", files(&h.bin_dir()));
}
