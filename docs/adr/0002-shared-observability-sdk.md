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

So this service takes telemetry from `opentelemetry` via one shared setup (`portal::init` at the
top of `run()`, one `.layer(...)` on the finished router, and `portal::db` instrumentation per
driven adapter). Correctness lives in one tested place rather than in a comment asking the next
author to remember.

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

- Configuration comes from the standard `OTEL_*` environment (endpoint, sampling, TLS), so a
  `SERVICE_OTEL__*` block would be dead config that silently does nothing.
- The telemetry guard flushes on drop with no explicit `shutdown()` call, ensuring spans from
  failed start-ups are still delivered.
- The RED histogram's label set is fixed and bounded, preventing accidental high-cardinality
  regressions from route-level changes.

**Accepted ceiling**: this service tests that it *mounted* the telemetry middleware, log schema
and database instrumentation correctly using `portal::testing::Recorder`. There is also no
first-party runtime metric beyond process uptime — saturation, the fourth signal an operator
wants, has to come from infrastructure collectors. Upgrade path: extract a dedicated internal
telemetry crate if multiple repositories eventually share the exact same `portal` wrapper.
