//! HTTP client for the server's sync API.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use futures_util::{Stream, StreamExt};
use obsidian_agent_core::protocol::{HEADER_BASE, HEADER_DEVICE, HEADER_HASH, HEADER_REV};
use obsidian_agent_core::{Base, ChangesResponse, FileEntry, VaultPath, content_hash};
use reqwest::{Method, StatusCode, Url};

#[derive(Debug)]
pub enum PushResult {
    Accepted(FileEntry),
    /// The server holds something other than our base.
    Conflict(FileEntry),
}

/// A file as downloaded, with the server's hash and revision.
#[derive(Debug)]
pub struct Fetched {
    pub bytes: Vec<u8>,
    pub hash: String,
    pub rev: u64,
}

#[derive(Clone)]
pub struct Remote {
    http: reqwest::Client,
    base: Url,
    token: String,
    device: String,
}

impl std::fmt::Debug for Remote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Remote")
            .field("base", &self.base.as_str())
            .field("device", &self.device)
            .finish_non_exhaustive()
    }
}

impl Remote {
    pub fn new(server_url: &str, token: &str, device: &str) -> Result<Self> {
        let mut base =
            Url::parse(server_url).with_context(|| format!("bad server URL {server_url}"))?;
        if !base.path().ends_with('/') {
            let path = format!("{}/", base.path());
            base.set_path(&path);
        }
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        Ok(Self {
            http,
            base,
            token: token.to_string(),
            device: device.to_string(),
        })
    }

    fn url(&self, segments: &[&str]) -> Url {
        let mut url = self.base.clone();
        {
            let mut parts = url.path_segments_mut().expect("http URL has a path");
            parts.pop_if_empty();
            parts.extend(segments);
        }
        url
    }

    fn file_url(&self, path: &VaultPath) -> Url {
        let mut segments = vec!["api", "files"];
        segments.extend(path.as_str().split('/'));
        self.url(&segments)
    }

    fn request(&self, method: Method, url: Url) -> reqwest::RequestBuilder {
        self.http
            .request(method, url)
            .bearer_auth(&self.token)
            .header(HEADER_DEVICE, &self.device)
    }

    pub async fn changes(&self, since: u64) -> Result<ChangesResponse> {
        let response = self
            .request(Method::GET, self.url(&["api", "changes"]))
            .timeout(Duration::from_secs(60))
            .query(&[("since", since)])
            .send()
            .await?;
        Ok(check(response).await?.json().await?)
    }

    /// Download a live file. `None` if the server has no such file.
    pub async fn fetch(&self, path: &VaultPath) -> Result<Option<Fetched>> {
        let response = self
            .request(Method::GET, self.file_url(path))
            .timeout(Duration::from_secs(600))
            .send()
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let response = check(response).await?;
        let rev = response
            .headers()
            .get(HEADER_REV)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let claimed = response
            .headers()
            .get(HEADER_HASH)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let bytes = response.bytes().await?.to_vec();
        let hash = content_hash(&bytes);
        if let Some(claimed) = claimed
            && claimed != hash
        {
            bail!("download of {path} is corrupt: expected {claimed}, got {hash}");
        }
        Ok(Some(Fetched { bytes, hash, rev }))
    }

    pub async fn put(&self, path: &VaultPath, bytes: Vec<u8>, base: &Base) -> Result<PushResult> {
        let response = self
            .request(Method::PUT, self.file_url(path))
            .timeout(Duration::from_secs(600))
            .header(HEADER_BASE, base.to_header())
            .body(bytes)
            .send()
            .await?;
        push_result(response).await
    }

    pub async fn delete(&self, path: &VaultPath, base: &Base) -> Result<PushResult> {
        let response = self
            .request(Method::DELETE, self.file_url(path))
            .timeout(Duration::from_secs(60))
            .header(HEADER_BASE, base.to_header())
            .send()
            .await?;
        push_result(response).await
    }

    /// Server-sent revision numbers. Ends when the connection drops.
    pub async fn events(&self) -> Result<impl Stream<Item = Result<u64>> + use<>> {
        let response = self
            .request(Method::GET, self.url(&["api", "events"]))
            .header("accept", "text/event-stream")
            .send()
            .await?;
        let bytes = check(response).await?.bytes_stream();
        let mut buffer = String::new();
        Ok(bytes
            .map(move |chunk| -> Result<Vec<u64>> {
                buffer.push_str(&String::from_utf8_lossy(&chunk?).replace('\r', ""));
                let mut revs = Vec::new();
                // Events end with a blank line.
                while let Some(end) = buffer.find("\n\n") {
                    let event: String = buffer.drain(..end + 2).collect();
                    for line in event.lines() {
                        if let Some(data) = line.strip_prefix("data:")
                            && let Ok(rev) = data.trim().parse()
                        {
                            revs.push(rev);
                        }
                    }
                }
                Ok(revs)
            })
            .flat_map(|batch| {
                futures_util::stream::iter(match batch {
                    Ok(revs) => revs.into_iter().map(Ok).collect::<Vec<_>>(),
                    Err(e) => vec![Err(e)],
                })
            }))
    }
}

async fn check(response: reqwest::Response) -> Result<reqwest::Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let body = response.text().await.unwrap_or_default();
    bail!("server answered {status}: {}", body.trim())
}

async fn push_result(response: reqwest::Response) -> Result<PushResult> {
    if response.status() == StatusCode::CONFLICT {
        return Ok(PushResult::Conflict(response.json().await?));
    }
    Ok(PushResult::Accepted(check(response).await?.json().await?))
}
