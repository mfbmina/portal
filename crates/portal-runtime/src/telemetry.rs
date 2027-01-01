//! OpenTelemetry initialization with flush-on-drop guard.
//!
//! Configured exclusively through standard `OTEL_*` and `RUST_LOG` environment
//! variables. There is deliberately no explicit `shutdown()` method: the guard
//! flushes tracer and meter providers on drop so failed start-ups still deliver
//! their error spans and logs.

use opentelemetry::KeyValue;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::SdkTracerProvider;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// Holds OpenTelemetry providers alive for the lifetime of `run()`, flushing on drop.
pub struct TelemetryGuard {
    tracer_provider: Option<SdkTracerProvider>,
    meter_provider: Option<SdkMeterProvider>,
}

impl Drop for TelemetryGuard {
    fn drop(&mut self) {
        if let Some(provider) = self.tracer_provider.take() {
            let _ = provider.shutdown();
        }
        if let Some(provider) = self.meter_provider.take() {
            let _ = provider.shutdown();
        }
    }
}

/// Initializes structured JSON logging and OpenTelemetry tracing/metrics once.
#[must_use]
pub fn init(service_name: &str) -> TelemetryGuard {
    opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let json_layer = tracing_subscriber::fmt::layer()
        .json()
        .with_current_span(true)
        .with_span_list(false);

    let resource = Resource::builder()
        .with_attribute(KeyValue::new("service.name", service_name.to_owned()))
        .build();

    let (tracer_provider, meter_provider) = if std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT").is_ok()
    {
        let tracer = opentelemetry_otlp::SpanExporter::builder()
            .with_tonic()
            .build()
            .ok()
            .map(|exporter| {
                SdkTracerProvider::builder()
                    .with_resource(resource.clone())
                    .with_batch_exporter(exporter)
                    .build()
            });

        let meter = opentelemetry_otlp::MetricExporter::builder()
            .with_tonic()
            .build()
            .ok()
            .map(|exporter| {
                SdkMeterProvider::builder()
                    .with_resource(resource)
                    .with_periodic_exporter(exporter)
                    .build()
            });

        (tracer, meter)
    } else {
        (None, None)
    };

    if let Some(ref provider) = meter_provider {
        opentelemetry::global::set_meter_provider(provider.clone());
    }

    if let Some(ref provider) = tracer_provider {
        let otel_layer = tracing_opentelemetry::layer().with_tracer(provider.tracer("portal"));
        let _ = tracing_subscriber::registry()
            .with(filter)
            .with(json_layer)
            .with(otel_layer)
            .try_init();
    } else {
        let _ = tracing_subscriber::registry()
            .with(filter)
            .with(json_layer)
            .try_init();
    }

    TelemetryGuard {
        tracer_provider,
        meter_provider,
    }
}
