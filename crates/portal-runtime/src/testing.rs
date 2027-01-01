//! Test helpers for keeping `tracing` callsites live and recording telemetry in-memory.

use std::io::{self, Write};
use std::sync::{Arc, Mutex, Once};

use opentelemetry::metrics::{Meter, MeterProvider as _};
use opentelemetry::trace::{TraceId, TracerProvider as _};
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::logs::{LogBatch, LogExporter, SdkLoggerProvider};
use opentelemetry_sdk::metrics::data::{Histogram, ResourceMetrics};
use opentelemetry_sdk::metrics::reader::MetricReader;
use opentelemetry_sdk::metrics::{ManualReader, MetricResult, SdkMeterProvider};
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::{SdkTracerProvider, SpanData, SpanExporter};
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::fmt::format::FmtSpan;
use tracing_subscriber::layer::{Layer, SubscriberExt as _};

use crate::config::LogConfig;
use crate::telemetry::{build_fmt_layer, resolve_env_filter_with, should_export_otel_log};

static INIT: Once = Once::new();

/// Installs a minimal global subscriber once so `tracing` does not permanently
/// cache callsites as disabled when a router test runs with no subscriber.
pub fn keep_callsites_live() {
    INIT.call_once(|| {
        let _ = tracing_subscriber::fmt()
            .with_test_writer()
            .with_max_level(tracing::Level::TRACE)
            .try_init();
    });
}

/// Snapshot of a recorded OpenTelemetry span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedSpan {
    /// Span name.
    pub name: String,
    /// Hex-encoded 32-character trace ID.
    pub trace_id: String,
    /// Hex-encoded 16-character span ID.
    pub span_id: String,
}

/// Snapshot of a recorded histogram data point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedPoint {
    /// Number of observations in this data point.
    pub count: u64,
    /// Sorted `(key, value)` attribute pairs.
    pub attributes: Vec<(String, String)>,
}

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
struct InMemorySpanExporter(Arc<Mutex<Vec<SpanData>>>);

impl SpanExporter for InMemorySpanExporter {
    fn export(
        &mut self,
        batch: Vec<SpanData>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = OTelSdkResult> + Send>> {
        let store = Arc::clone(&self.0);
        Box::pin(async move {
            store.lock().unwrap().extend(batch);
            Ok(())
        })
    }
}

#[derive(Clone, Default, Debug)]
struct InMemoryLogExporter(Arc<Mutex<Vec<Option<TraceId>>>>);

impl LogExporter for InMemoryLogExporter {
    async fn export(&self, batch: LogBatch<'_>) -> OTelSdkResult {
        let mut guard = self.0.lock().unwrap();
        for (record, _) in batch.iter() {
            guard.push(record.trace_context().map(|tc| tc.trace_id));
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
struct SharedReader(Arc<ManualReader>);

impl MetricReader for SharedReader {
    fn register_pipeline(&self, pipeline: std::sync::Weak<opentelemetry_sdk::metrics::Pipeline>) {
        self.0.register_pipeline(pipeline);
    }

    fn collect(&self, rm: &mut ResourceMetrics) -> MetricResult<()> {
        self.0.collect(rm)
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.0.force_flush()
    }

    fn shutdown(&self) -> OTelSdkResult {
        self.0.shutdown()
    }

    fn temporality(
        &self,
        kind: opentelemetry_sdk::metrics::InstrumentKind,
    ) -> opentelemetry_sdk::metrics::Temporality {
        self.0.temporality(kind)
    }
}

/// In-memory OpenTelemetry + log recorder for unit and integration tests.
pub struct Recorder {
    log_cfg: LogConfig,
    writer: BufWriter,
    span_exporter: InMemorySpanExporter,
    log_exporter: InMemoryLogExporter,
    metric_reader: SharedReader,
    tracer_provider: SdkTracerProvider,
    meter_provider: SdkMeterProvider,
    logger_provider: SdkLoggerProvider,
}

impl Recorder {
    /// Creates a new in-memory recorder configured with `log_cfg` and W3C propagation.
    #[must_use]
    pub fn new(log_cfg: &LogConfig) -> Self {
        opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());
        let span_exporter = InMemorySpanExporter::default();
        let tracer_provider = SdkTracerProvider::builder()
            .with_simple_exporter(span_exporter.clone())
            .build();

        let metric_reader = SharedReader(Arc::new(ManualReader::builder().build()));
        let meter_provider = SdkMeterProvider::builder()
            .with_reader(metric_reader.clone())
            .build();

        let log_exporter = InMemoryLogExporter::default();
        let logger_provider = SdkLoggerProvider::builder()
            .with_simple_exporter(log_exporter.clone())
            .build();

        Self {
            log_cfg: log_cfg.clone(),
            writer: BufWriter::default(),
            span_exporter,
            log_exporter,
            metric_reader,
            tracer_provider,
            meter_provider,
            logger_provider,
        }
    }

    /// Returns a [`Meter`] backed by the recorder's in-memory metric reader.
    #[must_use]
    pub fn meter(&self) -> Meter {
        self.meter_provider.meter("portal-test")
    }

    /// Builds a `tracing` subscriber wired to the recorder's spans, OTLP logs, and formatted stdout buffer.
    ///
    /// # Panics
    ///
    /// Panics if `log_cfg.level` is not a valid `EnvFilter` directive.
    #[must_use]
    pub fn subscriber(&self) -> impl tracing::Subscriber + Send + Sync + use<> {
        let filter = resolve_env_filter_with(None, &self.log_cfg.level)
            .expect("recorder LogConfig level must be valid");
        let span_events = if self.log_cfg.span_events {
            FmtSpan::CLOSE
        } else {
            FmtSpan::NONE
        };
        let otel_trace_layer =
            tracing_opentelemetry::layer().with_tracer(self.tracer_provider.tracer("portal-test"));
        let otel_log_layer = OpenTelemetryTracingBridge::new(&self.logger_provider)
            .with_filter(filter_fn(|meta| should_export_otel_log(meta.target())));
        let fmt_layer = build_fmt_layer(self.log_cfg.format, self.writer.clone(), span_events);

        tracing_subscriber::registry()
            .with(filter)
            .with(otel_trace_layer)
            .with(otel_log_layer)
            .with(fmt_layer)
    }

    /// Flushes and returns all recorded spans.
    #[must_use]
    pub fn spans(&self) -> Vec<RecordedSpan> {
        let _ = self.tracer_provider.force_flush();
        self.span_exporter
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|s| RecordedSpan {
                name: s.name.to_string(),
                trace_id: s.span_context.trace_id().to_string(),
                span_id: s.span_context.span_id().to_string(),
            })
            .collect()
    }

    /// Flushes and returns `trace_id` values attached to OTLP log records.
    #[must_use]
    pub fn otlp_log_trace_ids(&self) -> Vec<Option<String>> {
        let _ = self.logger_provider.force_flush();
        self.log_exporter
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|tid| tid.map(|id| id.to_string()))
            .collect()
    }

    /// Collects all histogram data points for `metric_name`.
    #[must_use]
    pub fn histogram_points(&self, metric_name: &str) -> Vec<RecordedPoint> {
        let mut rm = ResourceMetrics {
            resource: Resource::builder_empty().build(),
            scope_metrics: Vec::new(),
        };
        let _ = self.metric_reader.collect(&mut rm);
        rm.scope_metrics
            .iter()
            .flat_map(|sm| sm.metrics.iter())
            .find(|m| m.name == metric_name)
            .and_then(|m| m.data.as_any().downcast_ref::<Histogram<f64>>())
            .map(|hist| {
                hist.data_points
                    .iter()
                    .map(|dp| {
                        let mut attributes: Vec<(String, String)> = dp
                            .attributes
                            .iter()
                            .map(|kv| (kv.key.as_str().to_owned(), kv.value.as_str().into_owned()))
                            .collect();
                        attributes.sort();
                        RecordedPoint {
                            count: dp.count,
                            attributes,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Returns all raw formatted log output captured by the recorder.
    #[must_use]
    pub fn raw_logs(&self) -> String {
        String::from_utf8(self.writer.0.lock().unwrap().clone()).unwrap()
    }

    /// Parses captured JSON log lines into [`serde_json::Value`].
    #[must_use]
    pub fn json_logs(&self) -> Vec<serde_json::Value> {
        self.raw_logs()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use opentelemetry::KeyValue;

    use super::*;
    use crate::config::LogFormat;

    #[test]
    fn recorder_captures_spans_metrics_and_correlated_logs() {
        keep_callsites_live();
        let recorder = Recorder::new(&LogConfig {
            format: LogFormat::Json,
            level: "info".to_owned(),
            span_events: false,
        });
        let _guard = tracing::subscriber::set_default(recorder.subscriber());

        let hist = recorder.meter().f64_histogram("test.duration").build();
        hist.record(0.25, &[KeyValue::new("rule", "r1")]);

        let span = tracing::info_span!("unit_span");
        let _entered = span.enter();
        tracing::info!("unit log");
        drop(_entered);
        drop(span);

        assert_eq!(recorder.spans().len(), 1);
        assert_eq!(recorder.otlp_log_trace_ids().len(), 1);
        assert_eq!(recorder.json_logs().len(), 1);
        let pts = recorder.histogram_points("test.duration");
        assert_eq!(pts.len(), 1);
        assert_eq!(pts[0].count, 1);
        assert!(
            pts[0]
                .attributes
                .contains(&("rule".to_owned(), "r1".to_owned()))
        );
    }
}
