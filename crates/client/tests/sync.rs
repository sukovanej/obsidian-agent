//! End-to-end: a real server on a random port and several client vaults.

#![allow(
    clippy::unwrap_used,
    reason = "a panic in a test is a failed assertion"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use obsidian_agent_client::{ClientConfig, Stats, Syncer, sync_once};
use obsidian_agent_core::ignore::IgnoreConfig;
use obsidian_agent_server::{ApiKey, ServerConfig};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

const TOKEN: &str = "sync-secret-sync-secret-sync-secret";

struct Harness {
    dir: TempDir,
    url: String,
    shutdown: CancellationToken,
}

impl Harness {
    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let config = ServerConfig {
            listen: listener.local_addr().unwrap(),
            data_dir: dir.path().join("server-data"),
            vault_dir: dir.path().join("server-vault"),
            sync_api_key: ApiKey::new(TOKEN).unwrap(),
            mcp_api_key: ApiKey::new("mcp-secret-mcp-secret-mcp-secret").unwrap(),
            public_hosts: vec![],
            rescan_interval: Duration::from_millis(300),
        };
        let shutdown = CancellationToken::new();
        tokio::spawn(obsidian_agent_server::serve_on(
            listener,
            config,
            shutdown.clone(),
        ));
        // Wait for the startup scan to finish.
        let http = reqwest::Client::new();
        for _ in 0..50 {
            if http.get(format!("{url}/health")).send().await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Self { dir, url, shutdown }
    }

    fn server_vault(&self) -> PathBuf {
        self.dir.path().join("server-vault")
    }

    fn client_config(&self, name: &str) -> ClientConfig {
        let vault = self.dir.path().join(format!("{name}-vault"));
        fs::create_dir_all(&vault).unwrap();
        ClientConfig {
            vault_dir: vault,
            state_dir: self.dir.path().join(format!("{name}-state")),
            server_url: self.url.clone(),
            api_key: TOKEN.into(),
            device: name.into(),
            ignore: IgnoreConfig::default(),
            full_scan_interval: Duration::from_secs(300),
            pull_interval: Duration::from_secs(60),
        }
    }

    fn client(&self, name: &str) -> Client {
        let config = self.client_config(name);
        Client {
            vault: config.vault_dir.canonicalize().unwrap(),
            syncer: config.syncer().unwrap(),
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

struct Client {
    vault: PathBuf,
    syncer: Syncer,
}

impl Client {
    fn write(&self, rel: &str, content: &str) {
        let path = self.vault.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn read(&self, rel: &str) -> Option<String> {
        fs::read_to_string(self.vault.join(rel)).ok()
    }

    async fn sync(&mut self) -> Stats {
        sync_once(&mut self.syncer).await.unwrap()
    }
}

fn files(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
        .map(|e| {
            e.path()
                .strip_prefix(dir)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect();
    out.sort();
    out
}

#[tokio::test]
async fn create_edit_delete_propagate() {
    let h = Harness::start().await;
    let mut a = h.client("mac");
    let mut b = h.client("pc");

    a.write("Daily/2026-12-17.md", "# Today\n");
    assert_eq!(a.sync().await.pushed, 1);
    assert_eq!(
        fs::read_to_string(h.server_vault().join("Daily/2026-12-17.md")).unwrap(),
        "# Today\n"
    );

    assert_eq!(b.sync().await.pulled, 1);
    assert_eq!(b.read("Daily/2026-12-17.md").unwrap(), "# Today\n");

    b.write("Daily/2026-12-17.md", "# Today\n\n- buy milk\n");
    b.sync().await;
    a.sync().await;
    assert_eq!(
        a.read("Daily/2026-12-17.md").unwrap(),
        "# Today\n\n- buy milk\n"
    );

    fs::remove_file(a.vault.join("Daily/2026-12-17.md")).unwrap();
    a.sync().await;
    b.sync().await;
    assert_eq!(b.read("Daily/2026-12-17.md"), None);
    assert!(!b.vault.join("Daily").exists(), "empty folder left behind");
}

#[tokio::test]
async fn icloud_echo_is_not_a_conflict() {
    let h = Harness::start().await;
    let mut a = h.client("mac");
    let mut b = h.client("pc");

    a.write("note.md", "same\n");
    a.sync().await;
    // iCloud delivers the same bytes to the PC before its daemon pulls.
    b.write("note.md", "same\n");
    let stats = b.sync().await;
    assert_eq!(stats.conflicts, 0);
    assert_eq!(files(&b.vault), ["note.md"]);
    assert_eq!(files(&h.server_vault()), ["note.md"]);
}

#[tokio::test]
async fn separate_edits_merge() {
    let h = Harness::start().await;
    let mut a = h.client("mac");
    let mut b = h.client("pc");

    a.write("plan.md", "# Plan\n\nfirst\n\nsecond\n");
    a.sync().await;
    b.sync().await;

    a.write("plan.md", "# Plan\n\nfirst, edited on mac\n\nsecond\n");
    b.write("plan.md", "# Plan\n\nfirst\n\nsecond, edited on pc\n");
    a.sync().await;
    let stats = b.sync().await;
    assert_eq!(stats.merged, 1);
    a.sync().await;

    let expected = "# Plan\n\nfirst, edited on mac\n\nsecond, edited on pc\n";
    assert_eq!(a.read("plan.md").unwrap(), expected);
    assert_eq!(b.read("plan.md").unwrap(), expected);
    assert_eq!(
        fs::read_to_string(h.server_vault().join("plan.md")).unwrap(),
        expected
    );
}

#[tokio::test]
async fn overlapping_edits_keep_both() {
    let h = Harness::start().await;
    let mut a = h.client("mac");
    let mut b = h.client("pc");

    a.write("idea.md", "original\n");
    a.sync().await;
    b.sync().await;

    a.write("idea.md", "mac version\n");
    b.write("idea.md", "pc version\n");
    a.sync().await;
    assert_eq!(b.sync().await.conflicts, 1);
    a.sync().await;

    assert_eq!(b.read("idea.md").unwrap(), "mac version\n");
    let conflict = files(&b.vault)
        .into_iter()
        .find(|f| f.starts_with("idea (conflict pc "))
        .unwrap();
    assert_eq!(b.read(&conflict).unwrap(), "pc version\n");
    assert_eq!(a.read(&conflict).unwrap(), "pc version\n");
}

#[tokio::test]
async fn delete_loses_to_edit() {
    let h = Harness::start().await;
    let mut a = h.client("mac");
    let mut b = h.client("pc");

    a.write("keep.md", "v1\n");
    a.sync().await;
    b.sync().await;

    a.write("keep.md", "v2\n");
    a.sync().await;
    fs::remove_file(b.vault.join("keep.md")).unwrap();
    b.sync().await;
    assert_eq!(b.read("keep.md").unwrap(), "v2\n");
}

#[tokio::test]
async fn evicted_icloud_file_is_not_deleted() {
    let h = Harness::start().await;
    let mut a = h.client("mac");

    a.write("Books/long.md", "content\n");
    a.sync().await;
    // macOS evicts the file and leaves a stub.
    fs::remove_file(a.vault.join("Books/long.md")).unwrap();
    a.write("Books/.long.md.icloud", "stub");
    a.sync().await;
    assert!(h.server_vault().join("Books/long.md").exists());
}

#[tokio::test]
async fn binary_files_and_ignored_files() {
    let h = Harness::start().await;
    let mut a = h.client("mac");
    let mut b = h.client("pc");

    fs::create_dir_all(a.vault.join("attachments")).unwrap();
    fs::write(
        a.vault.join("attachments/pic.png"),
        [0u8, 159, 146, 150, 255],
    )
    .unwrap();
    a.write(".DS_Store", "junk");
    a.write(".obsidian/workspace.json", "{}");
    a.sync().await;
    b.sync().await;
    assert_eq!(files(&b.vault), ["attachments/pic.png"]);
    assert_eq!(
        fs::read(b.vault.join("attachments/pic.png")).unwrap(),
        [0u8, 159, 146, 150, 255]
    );
}

#[tokio::test]
async fn server_side_edits_reach_clients() {
    let h = Harness::start().await;
    let mut a = h.client("mac");
    fs::write(
        h.server_vault().join("from-server.md"),
        "written on the droplet\n",
    )
    .unwrap();
    tokio::time::sleep(Duration::from_millis(800)).await;
    a.sync().await;
    assert_eq!(
        a.read("from-server.md").unwrap(),
        "written on the droplet\n"
    );
}

#[tokio::test]
async fn css_snippets_sync_but_the_rest_of_the_config_does_not() {
    let h = Harness::start().await;
    let mut a = h.client("mac");
    let snippets = h.server_vault().join(".obsidian/snippets");
    fs::create_dir_all(&snippets).unwrap();
    fs::write(snippets.join("tags.css"), ".tag { color: red; }\n").unwrap();
    fs::write(h.server_vault().join(".obsidian/app.json"), "{}").unwrap();
    tokio::time::sleep(Duration::from_millis(800)).await;
    a.sync().await;
    assert_eq!(files(&a.vault), [".obsidian/snippets/tags.css"]);

    a.write(".obsidian/snippets/tags.css", ".tag { color: blue; }\n");
    a.write(".obsidian/plugins/x/data.json", "{}");
    a.sync().await;
    assert_eq!(
        fs::read_to_string(snippets.join("tags.css")).unwrap(),
        ".tag { color: blue; }\n"
    );
    assert!(!h.server_vault().join(".obsidian/plugins").exists());
}

#[tokio::test]
async fn files_the_old_rules_skipped_come_down_when_the_rules_change() {
    let h = Harness::start().await;
    let mut old = h.client_config("mac");
    old.ignore.extra_patterns = vec![".obsidian/snippets/**".into()];
    let mut a = Client {
        vault: old.vault_dir.canonicalize().unwrap(),
        syncer: old.syncer().unwrap(),
    };
    let mut b = h.client("pc");
    b.write("note.md", "hi\n");
    b.write(".obsidian/snippets/tags.css", ".tag {}\n");
    b.sync().await;
    a.sync().await;
    assert_eq!(files(&a.vault), ["note.md"]);

    // Same vault and state, default rules: the snippet is behind the cursor.
    let mut a = h.client("mac");
    let stats = a.sync().await;
    assert_eq!(stats.pulled, 1);
    assert_eq!(files(&a.vault), [".obsidian/snippets/tags.css", "note.md"]);
    assert!(a.sync().await.is_empty());
}

#[tokio::test]
async fn daemon_syncs_live() {
    let h = Harness::start().await;
    let mut a = h.client("mac");
    let config = h.client_config("pc");
    let b_vault = config.vault_dir.canonicalize().unwrap();
    let stop = CancellationToken::new();
    let daemon = tokio::spawn(obsidian_agent_client::run(
        config,
        stop.clone().cancelled_owned(),
    ));

    // Server change reaches the running daemon through the event stream.
    a.write("live.md", "hello\n");
    a.sync().await;
    wait_for(|| fs::read_to_string(b_vault.join("live.md")).ok().as_deref() == Some("hello\n"))
        .await;

    // Local change in the daemon's vault reaches the server through the watcher.
    fs::write(b_vault.join("reply.md"), "hi back\n").unwrap();
    let server = h.server_vault();
    wait_for(|| fs::read_to_string(server.join("reply.md")).ok().as_deref() == Some("hi back\n"))
        .await;

    stop.cancel();
    daemon.await.unwrap().unwrap();
}

async fn wait_for(mut check: impl FnMut() -> bool) {
    for _ in 0..100 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("condition not met within 10s");
}
