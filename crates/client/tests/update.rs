//! Self-update against a fake GitHub API on a random port, with real
//! binaries compiled by rustc standing in for releases.

#![allow(
    clippy::unwrap_used,
    reason = "a panic in a test is a failed assertion"
)]

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::routing::get;
use obsidian_agent_client::lock_state;
use obsidian_agent_client::update::{
    MAX_STARTS, Startup, UpdateConfig, Updater, remove_leftovers, roll_back, skipped_version,
    startup,
};
use semver::Version;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const ASSET: &str = "obsidian-agent-test-target";

#[derive(Clone, Default)]
struct Fake {
    release: Arc<Mutex<Option<Value>>>,
    asset: Arc<Mutex<Vec<u8>>>,
}

struct Harness {
    url: String,
    fake: Fake,
    dir: TempDir,
}

impl Harness {
    async fn start() -> Self {
        let fake = Fake::default();
        let app = Router::new()
            .route(
                "/repos/owner/repo/releases/latest",
                get(|State(fake): State<Fake>| async move {
                    match fake.release.lock().unwrap().clone() {
                        Some(release) => Ok(axum::Json(release)),
                        None => Err(axum::http::StatusCode::NOT_FOUND),
                    }
                }),
            )
            .route(
                "/download",
                get(|State(fake): State<Fake>| async move { fake.asset.lock().unwrap().clone() }),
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

    fn updater(&self, current: &str) -> Updater {
        self.updater_skipping(current, None)
    }

    fn updater_skipping(&self, current: &str, skip: Option<&str>) -> Updater {
        Updater::new(UpdateConfig {
            api_url: self.url.clone(),
            repo: "owner/repo".into(),
            asset: ASSET.into(),
            current: current.parse().unwrap(),
            skip: skip.map(|v| v.parse().unwrap()),
        })
        .unwrap()
    }

    /// Publish a release whose asset is `bytes`, with its true digest.
    fn publish(&self, tag: &str, bytes: &[u8]) {
        self.publish_with_digest(tag, bytes, &sha256(bytes));
    }

    fn publish_with_digest(&self, tag: &str, bytes: &[u8], digest: &str) {
        *self.fake.asset.lock().unwrap() = bytes.to_vec();
        self.set_release(json!({
            "tag_name": tag,
            "draft": false,
            "prerelease": false,
            "assets": [
                { "name": "main.js", "browser_download_url": format!("{}/nothing", self.url), "digest": null },
                {
                    "name": ASSET,
                    "browser_download_url": format!("{}/download", self.url),
                    "digest": format!("sha256:{digest}"),
                },
            ],
        }));
    }

    fn set_release(&self, release: Value) {
        *self.fake.release.lock().unwrap() = Some(release);
    }

    /// The "running" executable the update replaces.
    fn exe(&self) -> PathBuf {
        let exe = self.dir.path().join(exe_name());
        fs::write(&exe, b"old binary").unwrap();
        exe
    }

    fn files(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// Publish `version` as a real binary and install it over a fresh exe.
    async fn install(&self, version: &str) -> PathBuf {
        let exe = self.exe();
        self.publish(version, &fake_binary(version));
        let updater = self.updater("0.2.0");
        let release = updater.check().await.unwrap().unwrap();
        updater.install(&release, &exe).await.unwrap();
        exe
    }
}

fn exe_name() -> String {
    format!("obsidian-agent{}", std::env::consts::EXE_SUFFIX)
}

/// `exe_name()` plus each suffix, sorted like `Harness::files`.
fn names(suffixes: &[&str]) -> Vec<String> {
    let mut names: Vec<String> = suffixes
        .iter()
        .map(|s| format!("{}{s}", exe_name()))
        .collect();
    names.sort();
    names
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .fold(String::new(), |mut s, b| {
            use std::fmt::Write as _;
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// A real executable for this platform that answers `--version` with
/// `obsidian-agent <version>`. Compiled once per version.
fn fake_binary(version: &str) -> Vec<u8> {
    static CACHE: OnceLock<Mutex<HashMap<String, Vec<u8>>>> = OnceLock::new();
    static DIR: OnceLock<TempDir> = OnceLock::new();
    let mut cache = CACHE.get_or_init(Mutex::default).lock().unwrap();
    if let Some(bytes) = cache.get(version) {
        return bytes.clone();
    }
    let dir = DIR.get_or_init(|| tempfile::tempdir().unwrap()).path();
    let src = dir.join(format!("fake-{version}.rs"));
    let out = dir.join(format!("fake-{version}{}", std::env::consts::EXE_SUFFIX));
    fs::write(
        &src,
        format!("fn main() {{ println!(\"obsidian-agent {version}\"); }}\n"),
    )
    .unwrap();
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let status = std::process::Command::new(rustc)
        .arg("--edition=2021")
        .args(["--crate-name", "fake"])
        .arg("-o")
        .arg(&out)
        .arg(&src)
        .status()
        .unwrap();
    assert!(status.success(), "rustc failed to build the fake binary");
    let bytes = fs::read(&out).unwrap();
    cache.insert(version.into(), bytes.clone());
    bytes
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    fs::metadata(path).unwrap().permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_path: &Path) -> bool {
    true
}

fn v(s: &str) -> Version {
    s.parse().unwrap()
}

#[tokio::test]
async fn installs_a_newer_release_and_keeps_the_old_binary() {
    let h = Harness::start().await;
    let exe = h.install("0.3.0").await;

    assert_eq!(fs::read(&exe).unwrap(), fake_binary("0.3.0"));
    assert!(is_executable(&exe));
    let old = h.dir.path().join(format!("{}.old", exe_name()));
    assert_eq!(fs::read(old).unwrap(), b"old binary");
    assert_eq!(h.files(), names(&["", ".old", ".pending"]), "no temp files");
}

#[tokio::test]
async fn run_returns_once_an_update_is_installed() {
    let h = Harness::start().await;
    let exe = h.exe();
    let bytes = fake_binary("0.2.1");
    let updater = h.updater("0.2.0");
    let run = tokio::spawn({
        let exe = exe.clone();
        async move { updater.run(&exe, Duration::from_millis(50)).await }
    });

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!run.is_finished(), "nothing to install yet");
    h.publish("v0.2.1", &bytes);

    let version = tokio::time::timeout(Duration::from_secs(30), run)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(version, v("0.2.1"));
    assert_eq!(fs::read(&exe).unwrap(), bytes);
}

#[tokio::test]
async fn ignores_a_release_that_is_not_newer() {
    let h = Harness::start().await;
    let updater = h.updater("0.3.0");
    h.publish("0.3.0", b"same");
    assert!(updater.check().await.unwrap().is_none());
    h.publish("0.2.9", b"older");
    assert!(updater.check().await.unwrap().is_none());
}

#[tokio::test]
async fn ignores_drafts_and_pre_releases() {
    let h = Harness::start().await;
    let updater = h.updater("0.2.0");
    h.publish("0.4.0-beta.1", b"beta");
    assert!(updater.check().await.unwrap().is_none());

    h.publish("0.4.0", b"new");
    let mut release = h.fake.release.lock().unwrap().clone().unwrap();
    release["prerelease"] = json!(true);
    h.set_release(release.clone());
    assert!(updater.check().await.unwrap().is_none());
    release["prerelease"] = json!(false);
    release["draft"] = json!(true);
    h.set_release(release);
    assert!(updater.check().await.unwrap().is_none());
}

#[tokio::test]
async fn ignores_a_release_without_a_binary_for_this_platform() {
    let h = Harness::start().await;
    h.set_release(json!({ "tag_name": "0.3.0", "assets": [] }));
    assert!(h.updater("0.2.0").check().await.unwrap().is_none());
}

#[tokio::test]
async fn no_release_at_all_is_not_an_error() {
    let h = Harness::start().await;
    assert!(h.updater("0.2.0").check().await.unwrap().is_none());
}

#[tokio::test]
async fn skips_the_version_that_was_rolled_back() {
    let h = Harness::start().await;
    h.publish("0.3.0", b"bad");
    let updater = h.updater_skipping("0.2.0", Some("0.3.0"));
    assert!(updater.check().await.unwrap().is_none());
    h.publish("0.3.1", b"fixed");
    assert_eq!(updater.check().await.unwrap().unwrap().version, v("0.3.1"));
}

#[tokio::test]
async fn an_asset_without_a_digest_is_an_error() {
    let h = Harness::start().await;
    h.set_release(json!({
        "tag_name": "0.3.0",
        "assets": [{ "name": ASSET, "browser_download_url": format!("{}/download", h.url) }],
    }));
    let err = h.updater("0.2.0").check().await.unwrap_err();
    assert!(format!("{err:#}").contains("no SHA-256 digest"), "{err:#}");
}

#[tokio::test]
async fn a_checksum_mismatch_leaves_the_executable_alone() {
    let h = Harness::start().await;
    let exe = h.exe();
    h.publish_with_digest("0.3.0", b"new binary", &sha256(b"something else"));
    let updater = h.updater("0.2.0");

    let release = updater.check().await.unwrap().unwrap();
    let err = updater.install(&release, &exe).await.unwrap_err();

    assert!(format!("{err:#}").contains("checksum mismatch"), "{err:#}");
    assert_eq!(fs::read(&exe).unwrap(), b"old binary");
    assert_eq!(h.files(), names(&[""]));
}

#[tokio::test]
async fn a_binary_that_reports_the_wrong_version_is_not_installed() {
    let h = Harness::start().await;
    let exe = h.exe();
    h.publish("0.3.0", &fake_binary("0.2.0"));
    let updater = h.updater("0.2.0");

    let release = updater.check().await.unwrap().unwrap();
    let err = updater.install(&release, &exe).await.unwrap_err();

    assert!(format!("{err:#}").contains("expected 0.3.0"), "{err:#}");
    assert_eq!(fs::read(&exe).unwrap(), b"old binary");
    assert_eq!(h.files(), names(&[""]));
}

#[tokio::test]
async fn a_confirmed_update_forgets_the_old_binary() {
    let h = Harness::start().await;
    let exe = h.install("0.3.0").await;

    let Startup::Trial(trial) = startup(&exe, &v("0.3.0")) else {
        panic!("a fresh update starts on trial");
    };
    trial.confirm();

    assert_eq!(h.files(), names(&[""]));
    assert!(matches!(startup(&exe, &v("0.3.0")), Startup::Normal));
}

#[tokio::test]
async fn an_update_that_keeps_failing_rolls_back() {
    let h = Harness::start().await;
    let exe = h.install("0.3.0").await;

    // Each start that doesn't end in confirm() or stopped() counts.
    for _ in 0..MAX_STARTS {
        assert!(matches!(startup(&exe, &v("0.3.0")), Startup::Trial(_)));
    }
    let Startup::RollBack(bad) = startup(&exe, &v("0.3.0")) else {
        panic!("expected a rollback after {MAX_STARTS} failed starts");
    };
    assert_eq!(bad, v("0.3.0"));
    roll_back(&exe, &bad).unwrap();

    assert_eq!(fs::read(&exe).unwrap(), b"old binary");
    assert_eq!(skipped_version(&exe), Some(v("0.3.0")));
    assert_eq!(h.files(), names(&["", ".failed", ".skip"]));
    // The old version starts normally and cleans up the failed binary.
    remove_leftovers(&exe);
    assert!(matches!(startup(&exe, &v("0.2.0")), Startup::Normal));
    assert_eq!(h.files(), names(&["", ".skip"]));
}

#[tokio::test]
async fn a_stop_on_purpose_does_not_count_as_a_failed_start() {
    let h = Harness::start().await;
    let exe = h.install("0.3.0").await;
    for _ in 0..MAX_STARTS * 2 {
        let Startup::Trial(trial) = startup(&exe, &v("0.3.0")) else {
            panic!("clean stops must not lead to a rollback");
        };
        trial.stopped();
    }
}

#[tokio::test]
async fn a_marker_for_another_version_is_ignored() {
    let h = Harness::start().await;
    let exe = h.install("0.3.0").await;
    // The swap is undone by hand: 0.2.0 runs, the marker names 0.3.0.
    assert!(matches!(startup(&exe, &v("0.2.0")), Startup::Normal));
    assert_eq!(h.files(), names(&[""]));
}

#[tokio::test]
async fn remove_leftovers_deletes_interrupted_downloads_and_failed_binaries() {
    let h = Harness::start().await;
    let exe = h.exe();
    fs::write(h.dir.path().join(".obsidian-agent-update-abc123"), b"half").unwrap();
    fs::write(
        h.dir.path().join(format!("{}.failed", exe_name())),
        b"rolled back",
    )
    .unwrap();
    fs::write(h.dir.path().join("unrelated"), b"keep").unwrap();
    remove_leftovers(&exe);
    let mut expected = names(&[""]);
    expected.push("unrelated".into());
    expected.sort();
    assert_eq!(h.files(), expected);
}

#[tokio::test]
async fn only_one_process_holds_a_state_folder() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let first = lock_state(&state, Duration::ZERO).await.unwrap();
    let err = lock_state(&state, Duration::ZERO).await.unwrap_err();
    assert!(
        format!("{err:#}").contains("another obsidian-agent client"),
        "{err:#}"
    );

    // A restarting daemon waits for the old process to let go.
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(first);
    });
    lock_state(&state, Duration::from_secs(10)).await.unwrap();
}
