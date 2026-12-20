//! OpenTelemetry spans and metrics.
//!
//! The server uses only the OpenTelemetry API. Spans go through `tracing`
//! and reach an exporter only when the binary installs a
//! `tracing-opentelemetry` layer. Instruments come from the global meter
//! provider, which records nothing until the binary installs one. With
//! neither set up, all of this costs close to nothing.
//!
//! No span or metric carries a note path, note content or search query: the
//! route template (`/api/files/{*path}`) and the tool name stand in for them.

use std::fmt;
use std::sync::Arc;
use std::time::Instant;

use axum::extract::{MatchedPath, Request, State};
use axum::http::{HeaderMap, Method};
use axum::middleware::Next;
use axum::response::Response;
use opentelemetry::metrics::{Counter, Histogram, UpDownCounter};
use opentelemetry::propagation::Extractor;
use opentelemetry::trace::TraceContextExt as _;
use opentelemetry::{InstrumentationScope, KeyValue};
use tracing::Instrument as _;
use tracing::field::Empty;
use tracing::{Level, Span};
use tracing_opentelemetry::OpenTelemetrySpanExt as _;
use tracing_subscriber::filter::Targets;

/// Target of the spans this module opens. The binary keeps them out of the
/// console log, where their attributes would only add noise.
pub const SPAN_TARGET: &str = "obsidian_agent::otel";

/// Name of the instrumentation scope of every span and metric here.
pub const SCOPE: &str = "obsidian-agent-server";

/// Filter for the `tracing-opentelemetry` layer: the spans of this module
/// and nothing else, whatever `RUST_LOG` says.
///
/// The layer attaches every event it lets through to the enclosing span, so
/// log lines such as the auth middleware's rejection, which names the path,
/// would otherwise be exported. Spans of dependencies are left out too:
/// rmcp's carry whole MCP messages at trace level.
pub fn export_filter() -> Targets {
    Targets::new().with_target(SPAN_TARGET, Level::INFO)
}

/// Histogram bucket boundaries in seconds, from the OpenTelemetry HTTP
/// semantic conventions.
const DURATION_BUCKETS: [f64; 14] = [
    0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0,
];

/// The server's instruments. Cheap to clone.
#[derive(Clone)]
pub(crate) struct Metrics(Arc<Instruments>);

struct Instruments {
    http_duration: Histogram<f64>,
    tool_duration: Histogram<f64>,
    sync_writes: Counter<u64>,
    rescan_changes: Counter<u64>,
    event_streams: UpDownCounter<i64>,
}

impl fmt::Debug for Metrics {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Metrics").finish_non_exhaustive()
    }
}

impl Metrics {
    /// Instruments from the global meter provider as it is now. Call this
    /// after the binary has installed its provider.
    pub(crate) fn from_global() -> Self {
        let meter = opentelemetry::global::meter_with_scope(
            InstrumentationScope::builder(SCOPE)
                .with_version(env!("CARGO_PKG_VERSION"))
                .build(),
        );
        Self(Arc::new(Instruments {
            http_duration: meter
                .f64_histogram("http.server.request.duration")
                .with_unit("s")
                .with_description("Duration of HTTP server requests, up to the response headers.")
                .with_boundaries(DURATION_BUCKETS.to_vec())
                .build(),
            tool_duration: meter
                .f64_histogram("mcp.server.operation.duration")
                .with_unit("s")
                .with_description("Duration of MCP tool calls.")
                .with_boundaries(DURATION_BUCKETS.to_vec())
                .build(),
            sync_writes: meter
                .u64_counter("obsidian_agent.sync.writes")
                .with_unit("{write}")
                .with_description("Uploads and deletes through the sync API, by outcome.")
                .build(),
            rescan_changes: meter
                .u64_counter("obsidian_agent.rescan.changes")
                .with_unit("{change}")
                .with_description("Edits made directly in the vault folder, found by a rescan.")
                .build(),
            event_streams: meter
                .i64_up_down_counter("obsidian_agent.events.streams")
                .with_unit("{stream}")
                .with_description(
                    "Open change feeds (/api/events), about one per connected daemon.",
                )
                .build(),
        }))
    }

    /// Count one upload (`operation` "put") or delete through the sync API.
    pub(crate) fn sync_write(&self, operation: &'static str, outcome: &'static str) {
        self.0.sync_writes.add(
            1,
            &[
                KeyValue::new("obsidian_agent.operation", operation),
                KeyValue::new("obsidian_agent.outcome", outcome),
            ],
        );
    }

    pub(crate) fn rescan_changes(&self, count: usize) {
        self.0
            .rescan_changes
            .add(u64::try_from(count).unwrap_or(u64::MAX), &[]);
    }

    /// Count an open change feed until the returned guard drops.
    pub(crate) fn event_stream(&self) -> EventStreamGuard {
        self.0.event_streams.add(1, &[]);
        EventStreamGuard(self.clone())
    }

    /// Open the span of a tool call and start its clock. `parent` is the
    /// trace context of the HTTP request that carried the call.
    pub(crate) fn tool_call(
        &self,
        tool: &str,
        session: Option<&str>,
        parent: Option<&HttpContext>,
    ) -> ToolCall {
        let span = tracing::info_span!(
            target: SPAN_TARGET,
            parent: None,
            "tools/call",
            otel.name = format!("tools/call {tool}"),
            otel.kind = "server",
            otel.status_code = Empty,
            mcp.method.name = "tools/call",
            mcp.session.id = session,
            gen_ai.operation.name = "execute_tool",
            gen_ai.tool.name = tool,
            "error.type" = Empty,
        );
        if let Some(parent) = parent {
            let _ = span.set_parent(parent.0.clone());
        }
        ToolCall {
            metrics: self.clone(),
            span,
            tool: tool.to_owned(),
            start: Instant::now(),
        }
    }
}

/// Decrements the open change feed count when the feed ends.
pub(crate) struct EventStreamGuard(Metrics);

impl Drop for EventStreamGuard {
    fn drop(&mut self) {
        self.0.0.event_streams.add(-1, &[]);
    }
}

/// A tool call in progress. See [`Metrics::tool_call`].
pub(crate) struct ToolCall {
    metrics: Metrics,
    span: Span,
    tool: String,
    start: Instant,
}

impl ToolCall {
    pub(crate) fn span(&self) -> Span {
        self.span.clone()
    }

    /// Close the span and record the duration. `error` is the `error.type`
    /// of a failed call.
    pub(crate) fn finish(self, error: Option<&str>) {
        let mut attributes = vec![
            KeyValue::new("mcp.method.name", "tools/call"),
            KeyValue::new("gen_ai.operation.name", "execute_tool"),
            KeyValue::new("gen_ai.tool.name", self.tool),
        ];
        if let Some(error) = error {
            self.span.record("otel.status_code", "ERROR");
            self.span.record("error.type", error);
            attributes.push(KeyValue::new("error.type", error.to_owned()));
        }
        self.metrics
            .0
            .tool_duration
            .record(self.start.elapsed().as_secs_f64(), &attributes);
    }
}

/// Trace context of an HTTP request, put in the request's extensions so
/// handlers further in (the MCP tool calls) can continue the trace.
#[derive(Debug, Clone)]
pub(crate) struct HttpContext(opentelemetry::Context);

/// Axum middleware: a server span per request, continuing a W3C
/// `traceparent` sent by the caller, and the `http.server.request.duration`
/// histogram.
pub(crate) async fn http(
    State(metrics): State<Metrics>,
    mut request: Request,
    next: Next,
) -> Response {
    let method = method_name(request.method());
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|p| p.as_str().to_owned());
    let span = tracing::info_span!(
        target: SPAN_TARGET,
        "HTTP request",
        otel.name = route.as_ref().map_or_else(|| method.to_owned(), |r| format!("{method} {r}")),
        otel.kind = "server",
        otel.status_code = Empty,
        http.request.method = method,
        http.route = route.as_deref(),
        http.response.status_code = Empty,
        "error.type" = Empty,
    );
    let remote = opentelemetry::global::get_text_map_propagator(|propagator| {
        propagator.extract(&HeaderExtractor(request.headers()))
    });
    if remote.span().span_context().is_valid() {
        let _ = span.set_parent(remote);
    }
    request.extensions_mut().insert(HttpContext(span.context()));

    let start = Instant::now();
    let response = next.run(request).instrument(span.clone()).await;
    let status = response.status();

    span.record("http.response.status_code", i64::from(status.as_u16()));
    let mut attributes = vec![
        KeyValue::new("http.request.method", method),
        KeyValue::new("http.response.status_code", i64::from(status.as_u16())),
    ];
    if let Some(route) = route {
        attributes.push(KeyValue::new("http.route", route));
    }
    if status.is_server_error() {
        span.record("otel.status_code", "ERROR");
        span.record("error.type", status.as_str());
        attributes.push(KeyValue::new("error.type", status.as_str().to_owned()));
    }
    metrics
        .0
        .http_duration
        .record(start.elapsed().as_secs_f64(), &attributes);
    response
}

/// The method as the semantic conventions name it: `_OTHER` for anything
/// non-standard, so a client can't create unbounded metric series.
fn method_name(method: &Method) -> &'static str {
    match *method {
        Method::GET => "GET",
        Method::HEAD => "HEAD",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::DELETE => "DELETE",
        Method::CONNECT => "CONNECT",
        Method::OPTIONS => "OPTIONS",
        Method::TRACE => "TRACE",
        Method::PATCH => "PATCH",
        _ => "_OTHER",
    }
}

struct HeaderExtractor<'a>(&'a HeaderMap);

impl Extractor for HeaderExtractor<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|v| v.to_str().ok())
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(axum::http::HeaderName::as_str).collect()
    }
}
