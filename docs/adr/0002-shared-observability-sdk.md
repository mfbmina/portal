# Standardize telemetry on OpenTelemetry and forbid per-binary `observability.rs`

Hand-rolled `observability.rs` modules drift across binary crates and services. That duplication
is the cheap part of the problem.

The expensive part is that the duplicated telemetry was **broken in production, silently, in
five separate ways** — every one confirmed by reading the shipped code rather than inferred.
Log-to-trace correlation had never worked once: the `tracing-subscriber` JSON formatter emits no
`trace_id`, so the collector's `trace_parser` failed on every single line, and it is configured
`on_error = "send_quiet"`. HTTP server spans did not exist: one service installed
`TraceLayer::new_for_http()`, which creates its span at `DEBUG` under an `info` filter, and the
others installed no middleware at all. RED metrics did not exist anywhere, because no service
ever constructed a `SdkMeterProvider`. And the telemetry describing a failure was thrown away by
construction: `shutdown()` sat after the last `?`, so any start-up error returned before the
flush.

Not one of those failures produced an error message. Each service looked instrumented, had a
collector pointed at it, and shipped a dashboard nobody could explain.

So this service takes telemetry from `opentelemetry` via one shared setup in `portal-runtime`
(`telemetry::init` at the top of `run()`, `HttpTelemetryLayer` as the outermost `.layer(...)` on
the finished router, and outbound client instrumentation in `portal-adapters`). Correctness lives
in one tested place rather than in a comment asking the next author to remember.

Note what is now **absent**: there is no `observability.rs` in this repository, and no
`tracing_subscriber` registry built outside a test. One reappearing is a finding, not a
refactor.

## Considered options

- **Standardized `opentelemetry` telemetry setup, shared across binaries** *(chosen)* — the
  failure modes above are subtle, invisible, and identical in every binary, which is the exact
  profile of a thing that belongs in one tested place.
- **Keep a local `observability.rs` per binary and fix each copy** *(rejected)* — duplicated
  bootstrap code inevitably drifts, and writing an OTel bootstrap correctly is recurring work
  every time a new binary is added.
- **Depend on `tower-http`'s `TraceLayer` and accept traces only** *(rejected)* — `TraceLayer`
  defaults to `DEBUG` spans and offers no metrics, no access log, and no probe exclusion, so
  3 of the 4 signals would still be hand-rolled per binary.

## Consequences

- **Traces, metrics, and logs over OTLP gRPC**: when `OTEL_EXPORTER_OTLP_ENDPOINT` is set,
  `telemetry::init` builds `SdkTracerProvider`, `SdkMeterProvider`, and `SdkLoggerProvider`
  (via `opentelemetry-appender-tracing` with `experimental_use_tracing_span_context` and
  exporter/transport target suppression), sharing a `Resource` with `service.name`,
  `service.version`, and `deployment.environment.name`. Configuration for endpoint, sampling, and
  TLS comes from standard `OTEL_*` environment variables.
- **Customizable stdout logs with trace correlation**: stdout logs are emitted as single-line
  JSON by default (`CorrelatedJsonFormat`, including RFC 3339 timestamps and active
  `trace_id`/`span_id`) and can be customized via `SERVICE_LOG__FORMAT` (`json`, `pretty`,
  `compact`), `SERVICE_LOG__LEVEL` (overridden by `RUST_LOG`), and `SERVICE_LOG__SPAN_EVENTS`.
- **Flush on drop**: `TelemetryGuard` flushes tracer, meter, and logger providers on drop with no
  explicit `shutdown()` call, ensuring spans and logs from failed start-ups are still delivered.
- **Bounded RED metrics and single access log**: `HttpTelemetryLayer` extracts incoming W3C
  `traceparent`/`tracestate`, creates `INFO` spans, records `http.server.request.duration`
  aggregated by bounded `rule` (`http.client.request.duration` in `portal-adapters` aggregates
  by `service` and `rule`), emits exactly one access log per incoming request, and excludes
  `/healthz` and `/readyz` across all three signals.

**Accepted ceiling**: this service tests that it mounted the telemetry middleware, log schema,
OTLP log bridge, and outbound forwarder instrumentation correctly using
`portal_runtime::testing::Recorder`. There is also no first-party runtime metric beyond
process uptime — saturation, the fourth signal an operator wants, has to come from
infrastructure collectors. Upgrade path: extract a dedicated internal telemetry crate if multiple
repositories eventually share the exact same runtime wrapper.
