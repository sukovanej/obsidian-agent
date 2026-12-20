//! `install.sh` against a fake release server, installing the binary this
//! crate builds.

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    reason = "a panic in a test is a failed assertion"
)]

mod common;

use std::fs;
use std::process::Output;

use common::{Harness, files, stderr};

const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../install.sh");

async fn install(h: &Harness, version: Option<&str>) -> Output {
    let mut command = tokio::process::Command::new("sh");
    command
        .arg(SCRIPT)
        .env("OA_RELEASES_URL", &h.url)
        .env("OA_INSTALL_DIR", h.bin_dir())
        .env("HOME", h.dir.path())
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

    let installed = h.bin_dir().join("obsidian-agent");
    assert_eq!(fs::read(&installed).unwrap(), *h.fake.binary);
    let version = std::process::Command::new(&installed)
        .arg("--version")
        .output()
        .unwrap();
    assert!(version.status.success());
    assert_eq!(files(&h.bin_dir()), ["obsidian-agent"], "no temp files");

    let requests = h.fake.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].starts_with("/latest/download/obsidian-agent-"));
    assert!(requests[1].ends_with(".sha256"));
}

#[tokio::test]
async fn installs_a_chosen_version_over_an_old_binary() {
    let h = Harness::start().await;
    fs::create_dir_all(h.bin_dir()).unwrap();
    fs::write(h.bin_dir().join("obsidian-agent"), b"old").unwrap();

    let output = install(&h, Some("v0.3.0")).await;
    assert!(output.status.success(), "{}", stderr(&output));

    assert_eq!(
        fs::read(h.bin_dir().join("obsidian-agent")).unwrap(),
        *h.fake.binary
    );
    let requests = h.fake.requests.lock().unwrap().clone();
    assert!(
        requests[0].starts_with("/download/0.3.0/obsidian-agent-"),
        "{requests:?}"
    );
}

#[tokio::test]
async fn a_checksum_mismatch_installs_nothing() {
    let h = Harness::start().await;
    *h.fake.checksum.lock().unwrap() = Some("0".repeat(64));

    let output = install(&h, None).await;
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("checksum mismatch"),
        "{}",
        stderr(&output)
    );
    assert!(files(&h.bin_dir()).is_empty(), "{:?}", files(&h.bin_dir()));
}
