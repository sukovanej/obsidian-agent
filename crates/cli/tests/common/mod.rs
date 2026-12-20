//! A fake GitHub release server for the install script tests. It serves
//! the binary this crate builds under any asset name, with a `.sha256` file
//! next to it.

#![allow(
    dead_code,
    unreachable_pub,
    reason = "each test file uses its own part of this module"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Path as UrlPath, State};
use axum::routing::get;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

pub const BINARY: &str = env!("CARGO_BIN_EXE_obsidian-agent");

#[derive(Clone)]
pub struct Fake {
    pub binary: Arc<Vec<u8>>,
    /// Overrides the true checksum when set.
    pub checksum: Arc<Mutex<Option<String>>>,
    pub requests: Arc<Mutex<Vec<String>>>,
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

pub struct Harness {
    pub url: String,
    pub fake: Fake,
    pub dir: TempDir,
}

impl Harness {
    pub async fn start() -> Self {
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

    pub fn bin_dir(&self) -> PathBuf {
        self.dir.path().join("bin")
    }
}

pub fn files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

pub fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}
