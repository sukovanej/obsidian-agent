//! Logging, and OpenTelemetry export of traces and metrics over OTLP/HTTP.
//!
//! Export is off unless the standard OpenTelemetry variables ask for it:
//! a signal is exported when `OTEL_EXPORTER_OTLP_ENDPOINT` or its
//! signal-specific endpoint is set, or `OTEL_TRACES_EXPORTER` /
//! `OTEL_METRICS_EXPORTER` is `otlp`. `none` there, or `OTEL_SDK_DISABLED=true`,
//! turns it off. The exporter itself reads the other `OTEL_EXPORTER_OTLP_*`
//! variables (headers, timeout, compression), the batch span processor reads
//! `OTEL_BSP_*`, and the metric reader `OTEL_METRIC_EXPORT_INTERVAL`.

use anyhow::{Context, Result, bail};
use obsidian_agent_server::telemetry::SPAN_TARGET;
use opentelemetry::KeyValue;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_otlp::{MetricExporter, Protocol, SpanExporter, WithExportConfig as _};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::SdkTracerProvider;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::Layer as _;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

/// The installed exporters. Call [`Telemetry::shutdown`] before exiting so
/// the last spans and metrics go out.
#[derive(Debug, Default)]
pub(crate) struct Telemetry {
    tracer: Option<SdkTracerProvider>,
    meter: Option<SdkMeterProvider>,
}

/// Set up logging to stderr, filtered by `RUST_LOG` (default `info`). With
/// `export`, also set up OpenTelemetry export as the environment asks, under
/// `service` as the default `service.name`.
pub(crate) fn init(export: bool, service: &str) -> Result<Telemetry> {
    let telemetry = if export {
        Telemetry::from_env(service)?
    } else {
        Telemetry::default()
    };
    // The server's spans exist for export; on the console their attributes
    // would prefix every log line.
    let console = tracing_subscriber::fmt::layer()
        .with_filter(env_filter().add_directive(format!("{SPAN_TARGET}=off").parse()?));
    // The server's spans are exported whatever RUST_LOG says.
    let exported = format!("{SPAN_TARGET}=info").parse()?;
    let otel = telemetry.tracer.as_ref().map(|provider| {
        let tracer = provider.tracer(obsidian_agent_server::telemetry::SCOPE);
        tracing_opentelemetry::layer()
            .with_tracer(tracer)
            .with_filter(env_filter().add_directive(exported))
    });
    tracing_subscriber::registry()
        .with(console)
        .with(otel)
        .try_init()?;
    if let Some(endpoint) = telemetry.summary() {
        tracing::info!("exporting {endpoint} over OTLP");
    }
    Ok(telemetry)
}

fn env_filter() -> EnvFilter {
    EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"))
}

impl Telemetry {
    fn from_env(service: &str) -> Result<Self> {
        let export_traces = enabled("TRACES")?;
        let export_metrics = enabled("METRICS")?;
        if !export_traces && !export_metrics {
            return Ok(Self::default());
        }
        let resource = resource(service);
        let tracer = if export_traces {
            check_protocol("TRACES")?;
            let exporter = SpanExporter::builder()
                .with_http()
                .with_protocol(Protocol::HttpBinary)
                .build()
                .context("OpenTelemetry trace exporter")?;
            let provider = SdkTracerProvider::builder()
                .with_batch_exporter(exporter)
                .with_resource(resource.clone())
                .build();
            // Continue traces from callers that send a W3C `traceparent`.
            opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());
            Some(provider)
        } else {
            None
        };
        let meter = if export_metrics {
            check_protocol("METRICS")?;
            let exporter = MetricExporter::builder()
                .with_http()
                .with_protocol(Protocol::HttpBinary)
                .build()
                .context("OpenTelemetry metric exporter")?;
            let provider = SdkMeterProvider::builder()
                .with_periodic_exporter(exporter)
                .with_resource(resource)
                .build();
            opentelemetry::global::set_meter_provider(provider.clone());
            Some(provider)
        } else {
            None
        };
        Ok(Self { tracer, meter })
    }

    fn summary(&self) -> Option<&'static str> {
        match (&self.tracer, &self.meter) {
            (Some(_), Some(_)) => Some("traces and metrics"),
            (Some(_), None) => Some("traces"),
            (None, Some(_)) => Some("metrics"),
            (None, None) => None,
        }
    }

    /// Flush what is still buffered and stop the exporters. Blocks while the
    /// last batch goes out, so it runs on the blocking pool.
    pub(crate) async fn shutdown(self) {
        if self.tracer.is_none() && self.meter.is_none() {
            return;
        }
        let done = tokio::task::spawn_blocking(move || {
            if let Some(tracer) = self.tracer
                && let Err(e) = tracer.shutdown()
            {
                tracing::warn!("flushing traces failed: {e}");
            }
            if let Some(meter) = self.meter
                && let Err(e) = meter.shutdown()
            {
                tracing::warn!("flushing metrics failed: {e}");
            }
        });
        let _ = done.await;
    }
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// Whether to export `signal` (`TRACES` or `METRICS`). See the module docs.
fn enabled(signal: &str) -> Result<bool> {
    if var("OTEL_SDK_DISABLED").is_some_and(|v| v.trim().eq_ignore_ascii_case("true")) {
        return Ok(false);
    }
    let exporter_var = format!("OTEL_{signal}_EXPORTER");
    match var(&exporter_var)
        .map(|v| v.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("none") => return Ok(false),
        Some("otlp") => return Ok(true),
        Some(other) => bail!("{exporter_var}={other} is not supported; use otlp or none"),
        None => {}
    }
    Ok(var("OTEL_EXPORTER_OTLP_ENDPOINT").is_some()
        || var(&format!("OTEL_EXPORTER_OTLP_{signal}_ENDPOINT")).is_some())
}

/// Only OTLP over HTTP with protobuf is built in. Fail loudly rather than
/// send HTTP to a collector's gRPC port.
fn check_protocol(signal: &str) -> Result<()> {
    for name in [
        format!("OTEL_EXPORTER_OTLP_{signal}_PROTOCOL"),
        "OTEL_EXPORTER_OTLP_PROTOCOL".to_owned(),
    ] {
        if let Some(protocol) = var(&name) {
            if protocol.trim() != "http/protobuf" {
                bail!("{name}={protocol} is not supported; only http/protobuf is");
            }
            break;
        }
    }
    Ok(())
}

/// `OTEL_SERVICE_NAME` and `OTEL_RESOURCE_ATTRIBUTES` win over `service`.
fn resource(service: &str) -> Resource {
    let named = var("OTEL_SERVICE_NAME").is_some()
        || var("OTEL_RESOURCE_ATTRIBUTES").is_some_and(|attrs| {
            attrs
                .split(',')
                .any(|a| a.trim().starts_with("service.name="))
        });
    let mut builder = Resource::builder()
        .with_attribute(KeyValue::new("service.version", env!("CARGO_PKG_VERSION")));
    if !named {
        builder = builder.with_service_name(service.to_owned());
    }
    builder.build()
}
