//! Self-update from GitHub releases.
//!
//! The daemon asks GitHub for the latest release, and when it is newer than
//! the running version and carries a binary for this platform, downloads it
//! next to the running executable, checks its SHA-256 against the digest
//! GitHub reports for the asset, runs it once with `--version`, and swaps it
//! in, keeping the old one as `<exe>.old`. The caller then restarts into the
//! new binary.
//!
//! The new version starts on trial. [`startup`] counts its starts in
//! `<exe>.pending`; the caller confirms it with [`Trial::confirm`] once it has
//! run for a while. A version that keeps failing gets rolled back with
//! [`roll_back`], which also records it in `<exe>.skip` so it isn't installed
//! again.

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use futures_util::StreamExt;
use reqwest::header::{ACCEPT, USER_AGENT};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};

pub use semver;

/// Where to look for releases and which asset to take.
#[derive(Debug, Clone)]
pub struct UpdateConfig {
    /// GitHub API base, `https://api.github.com` outside tests.
    pub api_url: String,
    /// `owner/name` of the repository.
    pub repo: String,
    /// Name of the release asset built for this platform.
    pub asset: String,
    /// The running version.
    pub current: Version,
    /// A version that was rolled back; never install it again.
    pub skip: Option<Version>,
}

/// A newer release with a binary for this platform.
#[derive(Debug, Clone)]
pub struct Release {
    pub version: Version,
    pub download_url: String,
    /// Lowercase hex SHA-256 of the asset.
    pub sha256: String,
}

#[derive(Debug)]
pub struct Updater {
    http: reqwest::Client,
    config: UpdateConfig,
}

#[derive(Deserialize)]
struct ApiRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<ApiAsset>,
}

#[derive(Deserialize)]
struct ApiAsset {
    name: String,
    browser_download_url: String,
    /// `sha256:<hex>`, filled in by GitHub on upload.
    digest: Option<String>,
}

impl Updater {
    pub fn new(config: UpdateConfig) -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            // A stalled download fails; a slow one may take as long as it needs.
            .read_timeout(Duration::from_secs(60))
            // With the real GitHub API, never follow a download URL or a
            // redirect to plain HTTP.
            .https_only(config.api_url.starts_with("https://"))
            .build()?;
        Ok(Self { http, config })
    }

    pub fn config(&self) -> &UpdateConfig {
        &self.config
    }

    /// The latest release, if it is newer than the running version and has
    /// an asset for this platform. GitHub's "latest" never points at a draft
    /// or a pre-release; they are skipped here too in case it ever does.
    pub async fn check(&self) -> Result<Option<Release>> {
        let url = format!(
            "{}/repos/{}/releases/latest",
            self.config.api_url.trim_end_matches('/'),
            self.config.repo
        );
        let response = self
            .http
            .get(&url)
            .header(
                USER_AGENT,
                concat!("obsidian-agent/", env!("CARGO_PKG_VERSION")),
            )
            .header(ACCEPT, "application/vnd.github+json")
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .with_context(|| format!("GET {url}"))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let release: ApiRelease = response
            .error_for_status()
            .with_context(|| format!("GET {url}"))?
            .json()
            .await
            .context("reading the release")?;
        if release.draft || release.prerelease {
            return Ok(None);
        }
        let tag = release.tag_name.trim_start_matches('v');
        let version = Version::parse(tag)
            .with_context(|| format!("release tag {} is not a version", release.tag_name))?;
        if version <= self.config.current || !version.pre.is_empty() {
            return Ok(None);
        }
        if self.config.skip.as_ref() == Some(&version) {
            tracing::debug!(%version, "skipping a version that was rolled back");
            return Ok(None);
        }
        let Some(asset) = release
            .assets
            .into_iter()
            .find(|a| a.name == self.config.asset)
        else {
            tracing::debug!(%version, asset = %self.config.asset, "release has no binary for this platform");
            return Ok(None);
        };
        let sha256 = asset
            .digest
            .as_deref()
            .and_then(|d| d.strip_prefix("sha256:"))
            .filter(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(str::to_ascii_lowercase)
            .with_context(|| format!("asset {} has no SHA-256 digest", asset.name))?;
        Ok(Some(Release {
            version,
            download_url: asset.browser_download_url,
            sha256,
        }))
    }

    /// Download `release`, verify it, and put it in place of `exe`, keeping
    /// the old binary as `<exe>.old` and putting the new version on trial. On
    /// any error `exe` is left as it was.
    pub async fn install(&self, release: &Release, exe: &Path) -> Result<()> {
        let dir = exe.parent().context("executable path has no parent")?;
        // Created before the download, so a folder we can't write to fails
        // without fetching anything.
        let mut file = tempfile::Builder::new()
            .prefix(TEMP_PREFIX)
            // Windows runs only files with an executable extension.
            .suffix(std::env::consts::EXE_SUFFIX)
            .tempfile_in(dir)
            .with_context(|| format!("cannot write to {}", dir.display()))?;

        let response = self
            .http
            .get(&release.download_url)
            .header(
                USER_AGENT,
                concat!("obsidian-agent/", env!("CARGO_PKG_VERSION")),
            )
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .with_context(|| format!("downloading {}", release.download_url))?;
        let mut hasher = Sha256::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("downloading the release")?;
            hasher.update(&chunk);
            file.write_all(&chunk)?;
        }
        let actual = hex(&hasher.finalize());
        ensure!(
            actual == release.sha256,
            "checksum mismatch: expected {}, got {actual}",
            release.sha256
        );
        file.as_file().sync_all()?;
        make_executable(file.path())?;
        // Close the handle; Windows won't run a file that is open for writing.
        let new = file.into_temp_path();

        check_runs(&new, &release.version).await?;
        // Written first: a marker naming a version that isn't running is
        // ignored, so a failed swap leaves nothing to clean up.
        write_marker(exe, &release.version, 0)?;
        if let Err(e) = replace(&new, exe) {
            let _ = std::fs::remove_file(sibling(exe, PENDING));
            return Err(e);
        }
        // `new` was renamed away; dropping it finds nothing to delete.
        Ok(())
    }

    /// Check now and then every `every`, until an update is installed over
    /// `exe`. Returns the installed version. Errors are logged and retried on
    /// the next check.
    pub async fn run(&self, exe: &Path, every: Duration) -> Version {
        let mut interval = tokio::time::interval(every);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            match self.check().await {
                Ok(Some(release)) => {
                    tracing::info!(version = %release.version, "installing update");
                    match self.install(&release, exe).await {
                        Ok(()) => return release.version,
                        Err(e) => {
                            tracing::warn!(version = %release.version, "update failed: {e:#}");
                        }
                    }
                }
                Ok(None) => tracing::debug!(current = %self.config.current, "no update"),
                Err(e) => tracing::warn!("update check failed: {e:#}"),
            }
        }
    }
}

const TEMP_PREFIX: &str = ".obsidian-agent-update-";
const OLD: &str = "old";
const PENDING: &str = "pending";
const SKIP: &str = "skip";
const FAILED: &str = "failed";

/// Starts a new version gets before it is rolled back.
pub const MAX_STARTS: u32 = 3;

/// Remove what an earlier update left next to `exe`: downloads cut short by
/// a crash or power loss, and a rolled-back binary, which Windows couldn't
/// delete while it ran.
pub fn remove_leftovers(exe: &Path) {
    let _ = std::fs::remove_file(sibling(exe, FAILED));
    let Some(dir) = exe.parent() else { return };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with(TEMP_PREFIX) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// What the running binary is, as far as updates go.
#[derive(Debug)]
pub enum Startup {
    /// Not a fresh update, or one that was already confirmed.
    Normal,
    /// A freshly installed version, not yet confirmed.
    Trial(Trial),
    /// This version failed [`MAX_STARTS`] times; go back to `<exe>.old`.
    RollBack(Version),
}

/// A freshly installed version that hasn't proven itself yet.
#[derive(Debug)]
pub struct Trial {
    exe: PathBuf,
    version: Version,
    /// Starts counted before this one.
    starts: u32,
}

impl Trial {
    pub fn version(&self) -> &Version {
        &self.version
    }

    /// The new version works: forget the old binary and any skipped version.
    pub fn confirm(self) {
        for suffix in [PENDING, OLD, SKIP] {
            let _ = std::fs::remove_file(sibling(&self.exe, suffix));
        }
    }

    /// The daemon was stopped on purpose; don't count this start.
    pub fn stopped(self) {
        let _ = write_marker(&self.exe, &self.version, self.starts);
    }
}

/// Count a start of `current`. Call once, early, every time the daemon
/// starts.
pub fn startup(exe: &Path, current: &Version) -> Startup {
    let pending = sibling(exe, PENDING);
    let marker = std::fs::read_to_string(&pending).ok().and_then(|s| {
        let mut parts = s.split_whitespace();
        let version = Version::parse(parts.next()?).ok()?;
        let starts = parts.next()?.parse::<u32>().ok()?;
        Some((version, starts))
    });
    let Some((version, starts)) = marker.filter(|(v, _)| v == current) else {
        // No update in progress, or a marker for a version that isn't the
        // one running (a failed swap, a manual reinstall).
        let _ = std::fs::remove_file(&pending);
        let _ = std::fs::remove_file(sibling(exe, OLD));
        return Startup::Normal;
    };
    if starts >= MAX_STARTS {
        return Startup::RollBack(version);
    }
    if let Err(e) = write_marker(exe, &version, starts + 1) {
        tracing::warn!("cannot count this start of {version}: {e:#}");
    }
    Startup::Trial(Trial {
        exe: exe.to_path_buf(),
        version,
        starts,
    })
}

/// Put `<exe>.old` back in place of `exe` and remember `bad` in
/// `<exe>.skip`. The caller then restarts into `exe`.
pub fn roll_back(exe: &Path, bad: &Version) -> Result<()> {
    let old = sibling(exe, OLD);
    ensure!(old.exists(), "no previous binary at {}", old.display());
    // Moved aside rather than deleted: Windows can't delete a running binary.
    let failed = sibling(exe, FAILED);
    let _ = std::fs::remove_file(&failed);
    std::fs::rename(exe, &failed).with_context(|| format!("moving {} aside", exe.display()))?;
    if let Err(e) = std::fs::rename(&old, exe) {
        let _ = std::fs::rename(&failed, exe);
        return Err(e).with_context(|| format!("restoring {}", old.display()));
    }
    std::fs::write(sibling(exe, SKIP), bad.to_string())?;
    let _ = std::fs::remove_file(sibling(exe, PENDING));
    Ok(())
}

/// The version [`roll_back`] recorded, if any.
pub fn skipped_version(exe: &Path) -> Option<Version> {
    let text = std::fs::read_to_string(sibling(exe, SKIP)).ok()?;
    Version::parse(text.trim()).ok()
}

fn write_marker(exe: &Path, version: &Version, starts: u32) -> Result<()> {
    let pending = sibling(exe, PENDING);
    std::fs::write(&pending, format!("{version} {starts}\n"))
        .with_context(|| format!("writing {}", pending.display()))
}

/// `<exe>.<suffix>`, in the same folder.
fn sibling(exe: &Path, suffix: &str) -> PathBuf {
    let mut name = exe.file_name().unwrap_or_default().to_os_string();
    name.push(".");
    name.push(suffix);
    exe.with_file_name(name)
}

/// Run the new binary with `--version` and expect it to print `version`.
/// Catches a binary for the wrong platform or a broken build before it
/// replaces a working one.
async fn check_runs(path: &Path, version: &Version) -> Result<()> {
    let mut attempt = 0;
    let output = loop {
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            tokio::process::Command::new(path)
                .arg("--version")
                .kill_on_drop(true)
                .output(),
        )
        .await
        .context("the new binary did not answer --version in time")?;
        match result {
            // Unix: a process forked elsewhere while the file was still open
            // for writing holds it until that process execs. Windows: a virus
            // scanner may hold a fresh file open for a moment (sharing
            // violation, error 32).
            Err(e)
                if attempt < 30
                    && (e.kind() == std::io::ErrorKind::ExecutableFileBusy
                        || (cfg!(windows) && e.raw_os_error() == Some(32))) =>
            {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            result => break result.context("the new binary does not run")?,
        }
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let printed = stdout.split_whitespace().last().unwrap_or_default();
    if !output.status.success() || printed != version.to_string() {
        bail!(
            "the new binary printed {:?} for --version, expected {version}",
            stdout.trim()
        );
    }
    Ok(())
}

/// Put `new` in place of `exe`, keeping the old binary as `<exe>.old`.
/// On Unix the old one is hard-linked (or copied) first, so `exe` never goes
/// missing. Windows can't replace a running executable but can rename it, so
/// there the old one moves aside.
fn replace(new: &Path, exe: &Path) -> Result<()> {
    let old = sibling(exe, OLD);
    let _ = std::fs::remove_file(&old);
    if cfg!(windows) {
        std::fs::rename(exe, &old).with_context(|| format!("moving {} aside", exe.display()))?;
        if let Err(e) = std::fs::rename(new, exe) {
            let _ = std::fs::rename(&old, exe);
            return Err(e).with_context(|| format!("replacing {}", exe.display()));
        }
    } else {
        if std::fs::hard_link(exe, &old).is_err() {
            std::fs::copy(exe, &old)
                .with_context(|| format!("keeping a copy of {}", exe.display()))?;
        }
        std::fs::rename(new, exe).with_context(|| format!("replacing {}", exe.display()))?;
    }
    Ok(())
}

#[cfg(unix)]
fn make_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) -> Result<()> {
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}
