//! OpenTelemetry spans and metrics, captured with in-memory exporters.
//!
//! One test only: the meter provider and propagator are process-global.

#![allow(
    clippy::unwrap_used,
    reason = "a panic in a test is a failed assertion"
)]

use std::time::Duration;

use obsidian_agent_server::{ApiKey, ServerConfig};
use opentelemetry::trace::{SpanKind, TracerProvider as _};
use opentelemetry::{KeyValue, Value};
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData, ResourceMetrics};
use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader, SdkMeterProvider};
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SpanData};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::Layer as _;
use tracing_subscriber::layer::SubscriberExt as _;

const SYNC_KEY: &str = "sync-key-sync-key-sync-key-sync-key";
const MCP_KEY: &str = "mcp-key-mcp-key-mcp-key-mcp-key-mcp";

const TRACE_ID: &str = "0af7651916cd43dd8448eb211c80319c";
const PARENT_ID: &str = "b7ad6b7169203331";

// The default single-threaded runtime keeps the server's tasks on this
// thread, where the test's tracing subscriber is installed.
#[tokio::test]
async fn exports_request_and_tool_spans_and_metrics() {
    let spans = InMemorySpanExporter::default();
    let tracer_provider = SdkTracerProvider::builder()
        .with_simple_exporter(spans.clone())
        .build();
    let metrics = InMemoryMetricExporter::default();
    let meter_provider = SdkMeterProvider::builder()
        .with_reader(PeriodicReader::builder(metrics.clone()).build())
        .build();
    opentelemetry::global::set_meter_provider(meter_provider.clone());
    opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());
    // Filtered as the binary filters it.
    let subscriber = tracing_subscriber::registry().with(
        tracing_opentelemetry::layer()
            .with_tracer(tracer_provider.tracer("test"))
            .with_filter(obsidian_agent_server::telemetry::export_filter()),
    );
    let _subscriber = tracing::subscriber::set_default(subscriber);

    let dir = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let config = ServerConfig {
        listen: listener.local_addr().unwrap(),
        data_dir: dir.path().join("data"),
        vault_dir: dir.path().join("vault"),
        sync_api_key: ApiKey::new(SYNC_KEY).unwrap(),
        mcp_api_key: ApiKey::new(MCP_KEY).unwrap(),
        public_hosts: vec![],
        rescan_interval: Duration::from_secs(60),
    };
    let shutdown = CancellationToken::new();
    let server = tokio::spawn(obsidian_agent_server::serve_on(
        listener,
        config,
        shutdown.clone(),
    ));
    let http = reqwest::Client::new();
    for _ in 0..50 {
        if http.get(format!("{url}/health")).send().await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // A daemon upload that continues the caller's trace.
    let response = http
        .put(format!("{url}/api/files/Secret/plan.md"))
        .bearer_auth(SYNC_KEY)
        .header("traceparent", format!("00-{TRACE_ID}-{PARENT_ID}-01"))
        .body("hello")
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let response = http
        .get(format!("{url}/api/files/Secret/missing.md"))
        .bearer_auth(SYNC_KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
    // A daemon with a stale key: the auth middleware logs the path.
    let response = http
        .put(format!("{url}/api/files/Secret/unauth.md"))
        .bearer_auth("stale-key-stale-key-stale-key-stale")
        .body("hello")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);

    // Two tool calls over MCP: one works, one fails.
    let session = mcp_session(&http, &url).await;
    let ok = call_tool(&http, &url, &session, 2, "Secret/plan.md").await;
    assert!(ok.contains("hello"), "{ok}");
    let failed = call_tool(&http, &url, &session, 3, "Secret/missing.md").await;
    assert!(failed.contains(r#""isError":true"#), "{failed}");

    shutdown.cancel();
    server.await.unwrap().unwrap();
    tracer_provider.force_flush().unwrap();
    meter_provider.force_flush().unwrap();
    check_spans(&spans.get_finished_spans().unwrap(), &session);
    check_metrics(&metrics.get_finished_metrics().unwrap());
}

fn check_spans(spans: &[SpanData], session: &str) {
    let put = find_span(spans, "PUT /api/files/{*path}");
    assert_eq!(put.span_kind, SpanKind::Server);
    assert_eq!(put.span_context.trace_id().to_string(), TRACE_ID);
    assert_eq!(put.parent_span_id.to_string(), PARENT_ID);
    assert_eq!(
        attr(put, "http.response.status_code"),
        Some(Value::I64(200))
    );
    assert_eq!(
        attr(put, "http.route"),
        Some(Value::from("/api/files/{*path}"))
    );
    let get = find_span(spans, "GET /api/files/{*path}");
    assert_eq!(
        attr(get, "http.response.status_code"),
        Some(Value::I64(404))
    );

    let tool_spans: Vec<_> = spans
        .iter()
        .filter(|s| s.name == "tools/call read_note")
        .collect();
    assert_eq!(tool_spans.len(), 2, "{:#?}", names(spans));
    for tool in &tool_spans {
        // Each tool call continues the trace of the POST that carried it.
        let post = spans
            .iter()
            .find(|s| s.name == "POST /mcp" && s.span_context.span_id() == tool.parent_span_id)
            .unwrap_or_else(|| panic!("no parent POST /mcp span: {:#?}", names(spans)));
        assert_eq!(post.span_context.trace_id(), tool.span_context.trace_id());
        assert_eq!(
            attr(tool, "gen_ai.tool.name"),
            Some(Value::from("read_note"))
        );
        assert_eq!(
            attr(tool, "mcp.session.id"),
            Some(Value::from(session.to_owned()))
        );
    }
    assert!(
        tool_spans
            .iter()
            .any(|s| attr(s, "error.type") == Some(Value::from("tool_error")))
    );

    // Only the server's own spans: none of rmcp's, which carry whole MCP
    // messages at trace level.
    for span in spans {
        assert!(
            ["GET", "PUT", "POST", "DELETE", "tools/call"]
                .iter()
                .any(|prefix| span.name.starts_with(prefix)),
            "unexpected span {}",
            span.name
        );
    }

    // Nothing exported names a note, in attributes or in span events.
    for span in spans {
        let events = span.events.iter().flat_map(|e| {
            std::iter::once(e.name.to_string())
                .chain(e.attributes.iter().map(|kv| kv.value.as_str().into_owned()))
        });
        let attributes = span
            .attributes
            .iter()
            .map(|kv| kv.value.as_str().into_owned());
        for value in attributes.chain(events) {
            assert!(
                !value.contains("Secret"),
                "{} leaks a path: {value}",
                span.name
            );
        }
    }
}

fn check_metrics(metrics: &[ResourceMetrics]) {
    let requests = points(metrics, "http.server.request.duration");
    assert!(requests.iter().any(|(attrs, count)| {
        *count == 1
            && has(attrs, "http.request.method", "PUT")
            && has(attrs, "http.route", "/api/files/{*path}")
            && attrs.contains(&KeyValue::new("http.response.status_code", 200_i64))
    }));
    let tools = points(metrics, "mcp.server.operation.duration");
    assert!(
        tools.iter().any(|(attrs, count)| *count == 1
            && has(attrs, "gen_ai.tool.name", "read_note")
            && has(attrs, "error.type", "tool_error")),
        "{tools:?}"
    );
    let writes = points(metrics, "obsidian_agent.sync.writes");
    assert!(writes.iter().any(|(attrs, value)| *value == 1
        && has(attrs, "obsidian_agent.operation", "put")
        && has(attrs, "obsidian_agent.outcome", "written")));
}

/// Initialize an MCP session and return its id.
async fn mcp_session(http: &reqwest::Client, url: &str) -> String {
    let response = http
        .post(format!("{url}/mcp"))
        .bearer_auth(MCP_KEY)
        .header("accept", "application/json, text/event-stream")
        .json(&serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "0" }
            }
        }))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let session = response.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_owned();
    response.text().await.unwrap();
    let response = http
        .post(format!("{url}/mcp"))
        .bearer_auth(MCP_KEY)
        .header("accept", "application/json, text/event-stream")
        .header("mcp-session-id", &session)
        .json(&serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    session
}

async fn call_tool(
    http: &reqwest::Client,
    url: &str,
    session: &str,
    id: u64,
    path: &str,
) -> String {
    http.post(format!("{url}/mcp"))
        .bearer_auth(MCP_KEY)
        .header("accept", "application/json, text/event-stream")
        .header("mcp-session-id", session)
        .json(&serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": "read_note", "arguments": { "path": path } }
        }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap()
}

fn names(spans: &[SpanData]) -> Vec<&str> {
    spans.iter().map(|s| s.name.as_ref()).collect()
}

fn find_span<'a>(spans: &'a [SpanData], name: &str) -> &'a SpanData {
    spans
        .iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("no span {name}: {:#?}", names(spans)))
}

fn attr(span: &SpanData, key: &str) -> Option<Value> {
    span.attributes
        .iter()
        .find(|kv| kv.key.as_str() == key)
        .map(|kv| kv.value.clone())
}

fn has(attrs: &[KeyValue], key: &str, value: &str) -> bool {
    attrs.contains(&KeyValue::new(key.to_owned(), value.to_owned()))
}

/// Attributes and value (a sum's value, a histogram's count) of every data
/// point of the metric `name`.
fn points(metrics: &[ResourceMetrics], name: &str) -> Vec<(Vec<KeyValue>, u64)> {
    let mut out = Vec::new();
    for metric in metrics
        .iter()
        .flat_map(ResourceMetrics::scope_metrics)
        .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
        .filter(|m| m.name() == name)
    {
        match metric.data() {
            AggregatedMetrics::F64(MetricData::Histogram(h)) => {
                for p in h.data_points() {
                    out.push((p.attributes().cloned().collect(), p.count()));
                }
            }
            AggregatedMetrics::U64(MetricData::Sum(s)) => {
                for p in s.data_points() {
                    out.push((p.attributes().cloned().collect(), p.value()));
                }
            }
            other => panic!("unexpected data for {name}: {other:?}"),
        }
    }
    assert!(!out.is_empty(), "no metric {name}");
    out
}
