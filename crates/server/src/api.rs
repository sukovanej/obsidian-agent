//! HTTP sync API used by the client daemons. See `obsidian_agent_core::protocol`.

use std::convert::Infallible;
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures_util::{Stream, StreamExt};
use obsidian_agent_core::protocol::{HEADER_BASE, HEADER_DEVICE, HEADER_HASH, HEADER_REV};
use obsidian_agent_core::{Base, VaultPath};
use serde::Deserialize;
use tokio_stream::wrappers::BroadcastStream;

use crate::AppState;
use crate::store::WriteOutcome;

#[derive(Debug)]
pub struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, self.1).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        tracing::error!("{e:#}");
        Self(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
    }
}

fn parse_path(raw: &str) -> Result<VaultPath, ApiError> {
    VaultPath::new(raw).map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.to_string()))
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

fn device(headers: &HeaderMap) -> String {
    header(headers, HEADER_DEVICE)
        .unwrap_or("unknown")
        .to_string()
}

#[derive(Debug, Deserialize)]
pub struct ChangesQuery {
    #[serde(default)]
    since: u64,
}

pub async fn changes(
    State(state): State<AppState>,
    Query(q): Query<ChangesQuery>,
) -> Result<Response, ApiError> {
    let changes = state.with_store(move |s| s.changes_since(q.since)).await?;
    Ok(Json(changes).into_response())
}

pub async fn get_file(
    State(state): State<AppState>,
    Path(raw): Path<String>,
) -> Result<Response, ApiError> {
    let path = parse_path(&raw)?;
    let found = state.with_store(move |s| s.read(&path)).await?;
    let Some((entry, bytes)) = found else {
        return Err(ApiError(StatusCode::NOT_FOUND, format!("{raw} not found")));
    };
    let mut response = bytes.into_response();
    let headers = response.headers_mut();
    if let Some(hash) = &entry.hash {
        headers.insert(HEADER_HASH, HeaderValue::from_str(hash).expect("hex"));
    }
    headers.insert(HEADER_REV, HeaderValue::from(entry.rev));
    Ok(response)
}

pub async fn put_file(
    State(state): State<AppState>,
    Path(raw): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let path = parse_path(&raw)?;
    let base = Base::from_header(header(&headers, HEADER_BASE));
    let device = device(&headers);
    let outcome = state
        .with_store(move |s| s.write(&path, &body, &base, &device))
        .await?;
    Ok(state.respond("put", outcome))
}

pub async fn delete_file(
    State(state): State<AppState>,
    Path(raw): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let path = parse_path(&raw)?;
    let base = Base::from_header(header(&headers, HEADER_BASE));
    let device = device(&headers);
    let outcome = state
        .with_store(move |s| s.delete(&path, &base, &device))
        .await?;
    Ok(state.respond("delete", outcome))
}

/// Server-sent events. Sends the current head right away, then the new head
/// after every change, so a client only needs to call `/api/changes`.
pub async fn events(
    State(state): State<AppState>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, ApiError> {
    let rx = state.events.subscribe();
    let head = state.with_store(|s| s.head()).await?;
    let initial =
        futures_util::stream::once(async move { Ok(Event::default().data(head.to_string())) });
    let updates = BroadcastStream::new(rx).filter_map(|msg| async move {
        // A lagged receiver just gets the next head; the client pulls anyway.
        msg.ok()
            .map(|rev| Ok(Event::default().data(rev.to_string())))
    });
    // Ends when the server shuts down; otherwise every connected daemon would
    // hold graceful shutdown open forever.
    let open = state.metrics.event_stream();
    let stream = initial
        .chain(updates)
        .take_until(state.shutdown.clone().cancelled_owned())
        // Counted as open until the stream is dropped.
        .inspect(move |_| {
            let _ = &open;
        });
    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(20))))
}

impl AppState {
    fn respond(&self, operation: &'static str, outcome: WriteOutcome) -> Response {
        match outcome {
            WriteOutcome::Written(entry) => {
                self.metrics.sync_write(operation, "written");
                self.notify(entry.rev);
                Json(entry).into_response()
            }
            WriteOutcome::Unchanged(entry) => {
                self.metrics.sync_write(operation, "unchanged");
                Json(entry).into_response()
            }
            WriteOutcome::Conflict(entry) => {
                self.metrics.sync_write(operation, "conflict");
                (StatusCode::CONFLICT, Json(entry)).into_response()
            }
        }
    }
}
