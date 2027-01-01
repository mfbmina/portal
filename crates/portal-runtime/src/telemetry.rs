//! OpenTelemetry initialization with flush-on-drop guard.
//!
//! Configured through standard `OTEL_*`, `RUST_LOG`, and `SERVICE_LOG__*`
//! environment variables. There is deliberately no explicit `shutdown()` method:
//! the guard flushes tracer, meter, and logger providers on drop so failed
//! start-ups still deliver their error spans and logs.

use std::fmt;

use opentelemetry::KeyValue;
use opentelemetry::trace::{SpanId, TraceContextExt as _, TraceId, TracerProvider as _};
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::logs::SdkLoggerProvider;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::SdkTracerProvider;
use serde_json::{Map, Value};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::fmt::format::{FmtSpan, Writer};
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields, MakeWriter};
use tracing_subscriber::layer::{Layer, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt;

use crate::Error;
use crate::config::{LogConfig, LogFormat};

/// Holds OpenTelemetry providers alive for the lifetime of `run()`, flushing on drop.
pub struct TelemetryGuard {
    tracer_provider: Option<SdkTracerProvider>,
    meter_provider: Option<SdkMeterProvider>,
    logger_provider: Option<SdkLoggerProvider>,
}

impl Drop for TelemetryGuard {
    fn drop(&mut self) {
        if let Some(provider) = self.tracer_provider.take() {
            let _ = provider.shutdown();
        }
        if let Some(provider) = self.meter_provider.take() {
            let _ = provider.shutdown();
        }
        if let Some(provider) = self.logger_provider.take() {
            let _ = provider.shutdown();
        }
    }
}

/// Builds the OpenTelemetry `Resource` shared by traces, metrics, and logs.
#[must_use]
pub fn build_resource(service_name: &str, env: &str) -> Resource {
    Resource::builder()
        .with_attribute(KeyValue::new("service.name", service_name.to_owned()))
        .with_attribute(KeyValue::new("service.version", env!("CARGO_PKG_VERSION")))
        .with_attribute(KeyValue::new("deployment.environment.name", env.to_owned()))
        .build()
}

/// Initializes structured logging and OpenTelemetry tracing/metrics/logs once.
///
/// # Errors
///
/// Returns [`Error::Telemetry`] if `RUST_LOG` / `SERVICE_LOG__LEVEL` is invalid
/// or an OTLP exporter fails to build when `OTEL_EXPORTER_OTLP_ENDPOINT` is set.
pub fn init(service_name: &str, env: &str, log_cfg: &LogConfig) -> Result<TelemetryGuard, Error> {
    // Validate filter before building providers or mutating global OTel state.
    let filter = resolve_env_filter(log_cfg)?;
    opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());

    let otlp_enabled = std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
        .ok()
        .is_some_and(|val| !val.trim().is_empty());

    let guard = if otlp_enabled {
        let resource = build_resource(service_name, env);
        build_otlp_providers(resource)?
    } else {
        TelemetryGuard {
            tracer_provider: None,
            meter_provider: None,
            logger_provider: None,
        }
    };

    if let Some(ref provider) = guard.meter_provider {
        opentelemetry::global::set_meter_provider(provider.clone());
    }

    let otel_trace_layer = guard
        .tracer_provider
        .as_ref()
        .map(|provider| tracing_opentelemetry::layer().with_tracer(provider.tracer("portal")));
    let otel_log_layer = guard.logger_provider.as_ref().map(|provider| {
        OpenTelemetryTracingBridge::new(provider)
            .with_filter(filter_fn(|meta| should_export_otel_log(meta.target())))
    });

    let span_events = if log_cfg.span_events {
        FmtSpan::CLOSE
    } else {
        FmtSpan::NONE
    };
    let fmt_layer = build_fmt_layer(log_cfg.format, std::io::stdout, span_events);

    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(otel_trace_layer)
        .with(otel_log_layer)
        .with(fmt_layer)
        .try_init();

    Ok(guard)
}

pub(crate) fn should_export_otel_log(target: &str) -> bool {
    let root = target.split("::").next().unwrap_or("");
    !(root.starts_with("opentelemetry")
        || matches!(root, "tonic" | "h2" | "hyper" | "hyper_util" | "tower"))
}

fn build_otlp_providers(resource: Resource) -> Result<TelemetryGuard, Error> {
    let span_exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_tonic()
        .build()
        .map_err(|err| Error::Telemetry(format!("span exporter: {err}")))?;
    let tracer = SdkTracerProvider::builder()
        .with_resource(resource.clone())
        .with_batch_exporter(span_exporter)
        .build();

    let metric_exporter = opentelemetry_otlp::MetricExporter::builder()
        .with_tonic()
        .build()
        .map_err(|err| Error::Telemetry(format!("metric exporter: {err}")))?;
    let meter = SdkMeterProvider::builder()
        .with_resource(resource.clone())
        .with_periodic_exporter(metric_exporter)
        .build();

    let log_exporter = opentelemetry_otlp::LogExporter::builder()
        .with_tonic()
        .build()
        .map_err(|err| Error::Telemetry(format!("log exporter: {err}")))?;
    let logger = SdkLoggerProvider::builder()
        .with_resource(resource)
        .with_batch_exporter(log_exporter)
        .build();

    Ok(TelemetryGuard {
        tracer_provider: Some(tracer),
        meter_provider: Some(meter),
        logger_provider: Some(logger),
    })
}

fn resolve_env_filter(log_cfg: &LogConfig) -> Result<EnvFilter, Error> {
    resolve_env_filter_with(std::env::var("RUST_LOG").ok(), &log_cfg.level)
}

pub(crate) fn resolve_env_filter_with(
    rust_log: Option<String>,
    fallback_level: &str,
) -> Result<EnvFilter, Error> {
    let directive = rust_log
        .filter(|val| !val.trim().is_empty())
        .unwrap_or_else(|| fallback_level.to_owned());
    EnvFilter::try_new(&directive)
        .map_err(|err| Error::Telemetry(format!("invalid log filter {directive:?}: {err}")))
}

pub(crate) fn build_fmt_layer<S, W>(
    format: LogFormat,
    writer: W,
    span_events: FmtSpan,
) -> Box<dyn Layer<S> + Send + Sync>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    W: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    match format {
        LogFormat::Json => Box::new(
            tracing_subscriber::fmt::layer()
                .with_writer(writer)
                .with_span_events(span_events)
                .event_format(CorrelatedJsonFormat),
        ),
        LogFormat::Pretty => Box::new(
            tracing_subscriber::fmt::layer()
                .with_writer(writer)
                .with_span_events(span_events)
                .pretty(),
        ),
        LogFormat::Compact => Box::new(
            tracing_subscriber::fmt::layer()
                .with_writer(writer)
                .with_span_events(span_events)
                .compact(),
        ),
    }
}

fn extract_trace_context<S>(
    ctx: &FmtContext<'_, S, impl for<'a> FormatFields<'a> + 'static>,
) -> Option<(TraceId, SpanId)>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    if let Some(span_ref) = ctx.lookup_current()
        && let Some(otel_data) = span_ref
            .extensions()
            .get::<tracing_opentelemetry::OtelData>()
    {
        let parent_sc = otel_data.parent_cx.span().span_context().clone();
        // When `span.set_parent(...)` is called after span creation, `parent_cx`
        // holds the authoritative trace_id while `builder.trace_id` may still hold
        // the pre-parenting fallback ID.
        let trace_id = parent_sc
            .is_valid()
            .then(|| parent_sc.trace_id())
            .or(otel_data.builder.trace_id);
        let span_id = otel_data
            .builder
            .span_id
            .or_else(|| parent_sc.is_valid().then(|| parent_sc.span_id()));
        if let (Some(tid), Some(sid)) = (trace_id, span_id) {
            return Some((tid, sid));
        }
    }

    let otel_cx = opentelemetry::Context::current();
    let span_ref = otel_cx.span();
    let span_cx = span_ref.span_context();
    span_cx
        .is_valid()
        .then(|| (span_cx.trace_id(), span_cx.span_id()))
}

struct CorrelatedJsonFormat;

impl<S, N> FormatEvent<S, N> for CorrelatedJsonFormat
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let mut root = Map::new();
        let timestamp = OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .map_err(|_| fmt::Error)?;
        root.insert("timestamp".to_owned(), Value::String(timestamp));
        root.insert(
            "level".to_owned(),
            Value::String(event.metadata().level().as_str().to_owned()),
        );
        root.insert(
            "target".to_owned(),
            Value::String(event.metadata().target().to_owned()),
        );

        if let Some((tid, sid)) = extract_trace_context(ctx) {
            root.insert("trace_id".to_owned(), Value::String(tid.to_string()));
            root.insert("span_id".to_owned(), Value::String(sid.to_string()));
        }

        let mut fields = Map::new();
        let mut visitor = JsonFieldVisitor(&mut fields);
        event.record(&mut visitor);
        root.insert("fields".to_owned(), Value::Object(fields));

        let serialized = serde_json::to_string(&Value::Object(root)).map_err(|_| fmt::Error)?;
        writeln!(writer, "{serialized}")
    }
}

struct JsonFieldVisitor<'a>(&'a mut Map<String, Value>);

impl Visit for JsonFieldVisitor<'_> {
    fn record_f64(&mut self, field: &Field, value: f64) {
        if let Some(num) = serde_json::Number::from_f64(value) {
            self.0.insert(field.name().to_owned(), Value::Number(num));
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.0
            .insert(field.name().to_owned(), Value::Number(value.into()));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.0
            .insert(field.name().to_owned(), Value::Number(value.into()));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.0.insert(field.name().to_owned(), Value::Bool(value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.0
            .insert(field.name().to_owned(), Value::String(value.to_owned()));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.0
            .insert(field.name().to_owned(), Value::String(format!("{value:?}")));
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, Write};
    use std::sync::{Arc, Mutex};

    use opentelemetry_sdk::logs::{LogBatch, LogExporter};
    use opentelemetry_sdk::trace::SdkTracerProvider;

    use super::*;
    use crate::config::{LogConfig, LogFormat};

    #[derive(Clone, Default)]
    struct BufWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for BufWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for BufWriter {
        type Writer = Self;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    #[derive(Clone, Default, Debug)]
    struct RecordingLogExporter {
        trace_ids: Arc<Mutex<Vec<Option<TraceId>>>>,
    }

    impl LogExporter for RecordingLogExporter {
        async fn export(&self, batch: LogBatch<'_>) -> opentelemetry_sdk::error::OTelSdkResult {
            let mut guard = self.trace_ids.lock().unwrap();
            for (record, _) in batch.iter() {
                guard.push(record.trace_context().map(|tc| tc.trace_id));
            }
            Ok(())
        }
    }

    #[test]
    fn json_log_includes_rfc3339_timestamp_and_trace_context_when_span_is_active() {
        let writer = BufWriter::default();
        let tracer_provider = SdkTracerProvider::builder().build();
        let otel_layer = tracing_opentelemetry::layer().with_tracer(tracer_provider.tracer("test"));
        let filter = resolve_env_filter_with(None, "info").unwrap();
        let fmt_layer = build_fmt_layer(LogFormat::Json, writer.clone(), FmtSpan::NONE);
        let subscriber = tracing_subscriber::registry()
            .with(filter)
            .with(otel_layer)
            .with(fmt_layer);
        let _guard = tracing::subscriber::set_default(subscriber);

        let span = tracing::info_span!("test_request");
        let _entered = span.enter();
        tracing::info!(
            route = "users",
            f = 1.5_f64,
            i = -1_i64,
            u = 2_u64,
            b = true,
            d = ?vec![1_u8],
            "handled request"
        );

        let output = String::from_utf8(writer.0.lock().unwrap().clone()).unwrap();
        let line: serde_json::Value = serde_json::from_str(output.trim()).unwrap();
        let timestamp = line["timestamp"]
            .as_str()
            .expect("timestamp must be RFC3339 string");
        assert!(OffsetDateTime::parse(timestamp, &Rfc3339).is_ok());
        let trace_id = line["trace_id"]
            .as_str()
            .unwrap_or_else(|| panic!("trace_id must be present in: {output}"));
        let span_id = line["span_id"].as_str().expect("span_id must be present");
        assert_eq!(trace_id.len(), 32);
        assert_eq!(span_id.len(), 16);
        assert_eq!(line["fields"]["route"], "users");
        assert_eq!(line["fields"]["f"], 1.5);
        assert_eq!(line["fields"]["i"], -1);
        assert_eq!(line["fields"]["u"], 2);
        assert_eq!(line["fields"]["b"], true);
        assert_eq!(line["fields"]["d"], "[1]");
        assert_eq!(line["fields"]["message"], "handled request");
    }

    #[test]
    fn otlp_log_bridge_attaches_trace_id_inside_tracing_span() {
        let exporter = RecordingLogExporter::default();
        let logger_provider = SdkLoggerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let tracer_provider = SdkTracerProvider::builder().build();

        let otel_trace_layer =
            tracing_opentelemetry::layer().with_tracer(tracer_provider.tracer("test"));
        let otel_log_layer = OpenTelemetryTracingBridge::new(&logger_provider);

        let subscriber = tracing_subscriber::registry()
            .with(otel_trace_layer)
            .with(otel_log_layer);
        let _guard = tracing::subscriber::set_default(subscriber);

        let span = tracing::info_span!("otlp_log_span");
        let _entered = span.enter();
        tracing::info!("otlp correlated log");
        drop(_entered);
        drop(span);
        let _ = logger_provider.force_flush();

        let recorded = exporter.trace_ids.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert!(recorded[0].is_some(), "OTLP log record must carry trace_id");
    }

    #[test]
    fn pretty_and_compact_formats_with_span_events_emit_output() {
        for format in [LogFormat::Pretty, LogFormat::Compact] {
            let writer = BufWriter::default();
            let fmt_layer = build_fmt_layer(format, writer.clone(), FmtSpan::CLOSE);
            let subscriber = tracing_subscriber::registry().with(fmt_layer);
            let _guard = tracing::subscriber::set_default(subscriber);

            let span = tracing::info_span!("fmt_span");
            let _entered = span.enter();
            tracing::info!("formatted line");
            drop(_entered);
            drop(span);

            let output = String::from_utf8(writer.0.lock().unwrap().clone()).unwrap();
            assert!(output.contains("formatted line"));
        }
    }

    #[test]
    fn rust_log_overrides_service_log_level() {
        let filter = resolve_env_filter_with(Some("debug".to_owned()), "error").unwrap();
        assert_eq!(filter.to_string(), "debug");

        let fallback = resolve_env_filter_with(Some("  ".to_owned()), "warn").unwrap();
        assert_eq!(fallback.to_string(), "warn");
    }

    #[test]
    fn resource_includes_service_name_version_and_environment() {
        let res = build_resource("portal-api", "staging");
        let attrs: std::collections::HashMap<_, _> = res
            .iter()
            .map(|(k, v)| (k.as_str().to_owned(), v.as_str().into_owned()))
            .collect();
        assert_eq!(
            attrs.get("service.name").map(String::as_str),
            Some("portal-api")
        );
        assert_eq!(
            attrs.get("deployment.environment.name").map(String::as_str),
            Some("staging")
        );
        assert!(attrs.contains_key("service.version"));
    }

    #[test]
    fn invalid_log_level_returns_telemetry_error() {
        let cfg = LogConfig {
            format: LogFormat::Json,
            level: "invalid[directive".to_owned(),
            span_events: false,
        };
        assert!(matches!(resolve_env_filter(&cfg), Err(Error::Telemetry(_))));
    }

    #[test]
    fn otel_log_filter_suppresses_exporter_and_transport_targets() {
        assert!(!should_export_otel_log("opentelemetry"));
        assert!(!should_export_otel_log("opentelemetry_sdk::logs"));
        assert!(!should_export_otel_log("opentelemetry-otlp::exporter"));
        assert!(!should_export_otel_log("tonic::transport"));
        assert!(!should_export_otel_log("h2::codec"));
        assert!(!should_export_otel_log("hyper::client"));
        assert!(!should_export_otel_log("hyper_util::client"));
        assert!(!should_export_otel_log("tower::buffer"));
        assert!(should_export_otel_log("portal_api::routes"));
    }

    #[tokio::test]
    async fn build_otlp_providers_builds_and_flushes_on_drop() {
        let resource = build_resource("portal-test", "local");
        let guard = build_otlp_providers(resource).unwrap();
        assert!(guard.tracer_provider.is_some());
        assert!(guard.meter_provider.is_some());
        assert!(guard.logger_provider.is_some());
        drop(guard);
    }

    #[test]
    fn json_log_falls_back_to_active_otel_context_without_tracing_otel_layer() {
        use opentelemetry::trace::{SpanContext, TraceFlags, TraceState};

        let writer = BufWriter::default();
        let fmt_layer = build_fmt_layer(LogFormat::Json, writer.clone(), FmtSpan::NONE);
        let subscriber = tracing_subscriber::registry().with(fmt_layer);
        let _guard = tracing::subscriber::set_default(subscriber);

        let tid = TraceId::from_hex("4bf92f3577b34da6a3ce929d0e0e4736").unwrap();
        let sid = SpanId::from_hex("00f067aa0ba902b7").unwrap();
        let sc = SpanContext::new(tid, sid, TraceFlags::SAMPLED, true, TraceState::default());
        let cx = opentelemetry::Context::new().with_remote_span_context(sc);
        let _otel_guard = cx.attach();

        tracing::info!("remote context log");
        let output = String::from_utf8(writer.0.lock().unwrap().clone()).unwrap();
        let line: serde_json::Value = serde_json::from_str(output.trim()).unwrap();
        assert_eq!(line["trace_id"], "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_eq!(line["span_id"], "00f067aa0ba902b7");
    }
}
