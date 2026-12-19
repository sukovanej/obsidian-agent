//! `install.sh` against a fake release server, installing the binary this
//! crate builds.

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    reason = "a panic in a test is a failed assertion"
)]

use std::fs;
use std::path::Path;
use std::process::Output;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Path as UrlPath, State};
use axum::routing::get;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const BINARY: &str = env!("CARGO_BIN_EXE_obsidian-agent");
const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../install.sh");

#[derive(Clone)]
struct Fake {
    binary: Arc<Vec<u8>>,
    /// Overrides the true checksum when set.
    checksum: Arc<Mutex<Option<String>>>,
    requests: Arc<Mutex<Vec<String>>>,
}

impl Fake {
    fn serve(&self, path: String, name: &str) -> Vec<u8> {
        self.requests.lock().unwrap().push(path);
        match name.strip_suffix(".sha256") {
            Some(asset) => {
                let hash = self.checksum.lock().unwrap().clone().unwrap_or_else(|| {
                    Sha256::digest(&*self.binary)
                        .iter()
                        .fold(String::new(), |mut s, b| {
                            use std::fmt::Write as _;
                            let _ = write!(s, "{b:02x}");
                            s
                        })
                });
                format!("{hash}  {asset}\n").into_bytes()
            }
            None => self.binary.to_vec(),
        }
    }
}

struct Harness {
    url: String,
    fake: Fake,
    dir: TempDir,
}

impl Harness {
    async fn start() -> Self {
        let fake = Fake {
            binary: Arc::new(fs::read(BINARY).unwrap()),
            checksum: Arc::default(),
            requests: Arc::default(),
        };
        let app = Router::new()
            .route(
                "/latest/download/{name}",
                get(|State(f): State<Fake>, UrlPath(name): UrlPath<String>| async move {
                    f.serve(format!("/latest/download/{name}"), &name)
                }),
            )
            .route(
                "/download/{version}/{name}",
                get(
                    |State(f): State<Fake>, UrlPath((version, name)): UrlPath<(String, String)>| async move {
                        f.serve(format!("/download/{version}/{name}"), &name)
                    },
                ),
            )
            .with_state(fake.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        Self {
            url,
            fake,
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn bin_dir(&self) -> std::path::PathBuf {
        self.dir.path().join("bin")
    }

    async fn install(&self, version: Option<&str>) -> Output {
        let mut command = tokio::process::Command::new("sh");
        command
            .arg(SCRIPT)
            .env("OA_RELEASES_URL", &self.url)
            .env("OA_INSTALL_DIR", self.bin_dir())
            .env("HOME", self.dir.path())
            .env_remove("OA_VERSION");
        if let Some(version) = version {
            command.env("OA_VERSION", version);
        }
        command.output().await.unwrap()
    }
}

fn files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[tokio::test]
async fn installs_the_latest_release() {
    let h = Harness::start().await;
    let output = h.install(None).await;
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

    let output = h.install(Some("v0.3.0")).await;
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

    let output = h.install(None).await;
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("checksum mismatch"),
        "{}",
        stderr(&output)
    );
    assert!(files(&h.bin_dir()).is_empty(), "{:?}", files(&h.bin_dir()));
}
