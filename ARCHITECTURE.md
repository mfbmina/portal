# Architecture Guide for New Rust Services

## Purpose of This Document

This document gives the rules for the architecture of a new Rust service.
Use this document when you plan a new service.
Use this document when you review the code of a new service.
The rules in this document are mandatory, unless the text says "may".

## Overview

Each service is one Cargo workspace.
Each workspace has 1 or more crates.
Each crate has one clear job.
The name of each crate starts with the name of the service.

A service has these crate types:

1. A core crate. This crate holds the domain logic.
2. An adapters crate. This crate connects the domain logic to real infrastructure.
3. One or more binary crates. A binary crate is the entry point of the service, for example an API process or a worker process.
4. A runtime crate, when the service has more than one binary crate. This crate holds the shared spine of a binary: the outer half of `run()`, the configuration every binary reads, the probe routes, the readiness evaluator, and the shutdown signal — the part of a binary crate that is identical in every one of them. It knows no adapter and no domain type.

The dependency direction is always the same:

- A binary crate depends on the adapters crate.
- A binary crate depends on the runtime crate.
- The adapters crate depends on the core crate.
- The runtime crate depends on neither the core crate nor the adapters crate.
- The core crate does not depend on the adapters crate.
- The core crate does not depend on any binary crate.

Do not create a dependency in the other direction. The core crate must stay independent from infrastructure code.

### What a generated service contains

The core and adapters crates are always generated. The binaries are optional, so there are four shapes, chosen by `include_api` and `include_worker`:

| `include_api` | `include_worker` | Result |
| --- | --- | --- |
| true | true | core, adapters, runtime, api, worker |
| true | false | core, adapters, runtime, api |
| false | true | core, adapters, runtime, worker; the worker wires no cache |
| false | false | core and adapters only: a valid library-only workspace, with no runtime crate, no Dockerfile and no `local/` |

Everything a document says about a binary or the runtime crate holds only in the shapes that contain it. The Valkey adapter, its pool, its tests and the compose `valkey` service exist in every shape, because the core `Cache` port is mandatory; only the api wires it, so the cache settings follow the api.

## The Core Crate

The core crate holds the domain logic of the service.

The core crate must contain:

- The domain types of the service. Example: an aggregate, a value object.
- One error type for the domain. Use a small enum for this error type.
- Port traits. A port trait is an interface for something the domain needs, for example a repository or a clock.

The core crate must use `async-trait` to define port traits with async methods.

The core crate must not depend on an I/O crate.
Do not add Postgres crates to the core crate.
Do not add Axum to the core crate.
Do not add NATS crates to the core crate.
Do not add an HTTP client crate to the core crate.

The core crate may depend on plain data crates, for example `chrono`, `uuid`, and `serde`.

Any other type of dependency must be injected via a new port trait.

### One Module per Domain Concept

The core crate must organize its domain types by domain concept, not by technical kind.

Each domain concept gets its own submodule. Example: `resource/`.

Each submodule must contain:

- `model.rs`: the domain type or types for this concept.
- `ports.rs`: the port traits specific to this concept, for example a repository trait.
- `mod.rs`: the domain service for this concept, and its unit tests.

A port that many domain concepts share, for example a `Clock` trait, does not belong to one submodule. Put a shared port at the crate root instead, in a root `ports.rs` file.

A crate-wide type, for example the crate's `Error` enum, also stays at the crate root.

The core crate exposes its canonical port fakes (`FixedClock`, `InMemoryCache`) behind a `testing` feature. Other crates enable it in their dev-dependencies, so the fakes are written once and never copied into a second test module.

## The Adapters Crate

The adapters crate implements the port traits from the core crate.

The adapters crate must depend only on the core crate. Do not add a dependency from the adapters crate to a binary crate.

Use the adapters crate for:

- A repository implementation for Postgres. Use `tokio-postgres` and `deadpool-postgres` for this.
- A real clock implementation.
- The read-through cache implementation, when the service has an api. It uses Valkey.
- Database migrations. Use `refinery` for migrations. Store each migration as one versioned SQL file.
- Building the connection pools.

**The adapters crate builds the pools, and a binary never names a driver type.** `postgres::connect` builds the Postgres pool from the platform-issued connection string, configures its TLS, and runs the migrations. `postgres::ping` pings that pool, and `postgres::readiness_check(pool)` wraps it in the closure `Readiness::probe` takes, so each binary's probe is one line. `cache_pool` builds the Valkey pool. A binary's `boot()` makes one call per dependency and holds an opaque `Pool`. A binary that built its own pool would need `deadpool-postgres`, `rustls` or `deadpool-redis` as a direct dependency, and those are exactly the driver details this crate exists to hold. The adapters crate still reads no environment: the binary loads the configuration and passes the URL and the pool size in.

Every pool has an explicit checkout timeout, one constant shared by all of them. See Health Checks.

**`instrument.rs` holds the instrumented-call plumbing that every driven adapter shares.** Its `checkout` helper awaits a pool checkout for an already-started call and spends that call with `failed(None)` when the checkout fails, because a call dropped without a verdict records an unclassified failure. Its `Outcome` value names how a finished call ended (succeeded, expected, or failed with a code) before the call is spent, so the rule that a miss is not a failure is testable without a server. A new driven adapter reuses both instead of copying them.

### The cache and its tests

The Valkey adapter is a read-through cache behind the core `Cache` port. Its integration tests run in central CI, which starts a Valkey and exports `VALKEY_URL` because `.github/ci.config.yml` sets `integration-valkey` under `rust:`.

## Domain Transactional Boundaries

A repository port method is one transaction. The adapter must complete a port method's work as one atomic unit.

Do not call 2 repository port methods from one domain service method, and treat the combined result as one transaction. A failure between the 2 calls leaves the first change in place, with the second change missing.

### Update the Same Aggregate

A domain service method may call `find`, mutate the aggregate in memory, then call an update method, against the same aggregate's repository. This is 2 calls to the database, so it needs a guard against a lost update.

Use optimistic concurrency for this guard:

- An aggregate that a service can update has a `version` field.
- The update port method takes the aggregate with its currently-known version.
- The adapter's `UPDATE` statement includes a `WHERE version = <the known version>` condition, and increments the stored version by 1.
- If 0 rows match this condition, the aggregate changed between the read and this call. The adapter returns `Error::Conflict`, not an `Infrastructure` error.

A domain service method that gets `Error::Conflict` from an update call returns it to its own caller as a normal, typed outcome. Do not treat it as an infrastructure failure.

### Do Not Span 2 Aggregates

Do not build a transaction that spans 2 aggregates. Example: a service with a second aggregate, `invoice`, and a change that must touch both `resource` and `invoice` at once, and must not leave one changed without the other. `invoice` is hypothetical: the seed has one aggregate.

A bounded context has one aggregate. A need for a transaction across 2 aggregates is a sign that a bounded context is drawn in the wrong place.

Do not work around this need with a dual write, a manual 2-phase commit, or an ad hoc eventual-consistency shortcut. Do not build a Unit-of-Work object, or any other object that carries one transaction across more than one repository port method call.

If a real requirement needs a transaction across 2 aggregates, stop. Discuss it with the operator before you write any code. An orchestrated saga pattern is planned for this exact case, but it does not exist yet in this project.

## The API Binary Crate

The API binary crate is the HTTP entry point of the service.

The API binary crate must depend on the core crate and the adapters crate.

The API binary crate is responsible for:

- Configuration loading.
- Building the database connection pool and the cache pool, by calling the adapters crate. The adapters crate configures the TLS.
- HTTP routes.
- Health check endpoints.
- Telemetry setup.
- Graceful shutdown.

Use Axum as the web framework. Use Tokio as the async runtime.

Route handlers must not call the database directly. A route handler must call a domain service from the core crate. The domain service uses a port. The port has an adapter from the adapters crate.

### Health Checks

Every binary crate must expose 2 endpoints, even a worker with no other public API surface:

- `/healthz`: this endpoint reports if the process is alive. It checks no dependency at all. A liveness probe that consults the database restarts every pod in the deployment the moment the database blinks.
- `/readyz`: this endpoint reports if the process is ready for traffic. This endpoint must check every driven dependency the process cannot serve without, for example the database connection.

### The cache is deliberately not probed

A dependency the process can **degrade around** must stay out of `/readyz`. A read-through cache that falls back to the repository is the standard example, and it is the api's Valkey: the api builds the cache pool, and `ResourceService::find_resource` reads through it, so `GET /resources/{id}` serves from the cache on a hit. On a miss, or on any cache error, it falls back to Postgres and swallows the cache error. The service therefore answers every request it serves with Valkey unreachable, and probing it would pull the whole fleet out of rotation for a blip the design was built to survive. A cache that is slow rather than down costs latency, and the cache pool's checkout timeout bounds even that.

Adding the cache to `/readyz` is the obvious next move for a reader who sees an adapter with no probe, which is why the reasoning is written here and pointed at from the closure in the api's `lib.rs`. Security and operations review still treat the cache as a real dependency: what is stored under which key, for how long, and what a poisoned entry does. It stays out of readiness only. A dependency the process cannot serve without does join the closure, in the same commit that adds it.

### The response body

Both endpoints answer with `application/json` on every response, including the failing one. `/readyz` answers 200 with a body carrying `status`, or 503 with a body carrying `status` and an `error`. Render that body with `serde`, never by concatenating an error's text into a JSON string: a driver message containing a double quote otherwise emits a body no client can parse, at exactly the moment a client most needs to read it.

**The `error` field is a bounded discriminator, not the cause.** `/readyz` is served on the same unauthenticated listener as the public API, so a raw driver message published there names the database host, the role that failed to authenticate, or a schema object. The body carries one `&'static str` from a closed set — `"database"` for a failed dependency, `"timeout"` for a pass abandoned at the budget, `"stale"` for a verdict older than the evaluator can vouch for — which is enough to say where to look. The full cause goes to the log and only to the log.

A failing readiness must log its cause. That log line is the only account of the failure an operator ever gets: `/readyz` carries no span, no access log and no RED metric, and the kubelet gives up before it reads the body.

### Readiness is evaluated off the request path

A background task re-runs the dependency checks on a fixed interval and stores the verdict; the handler reads that stored verdict and answers in microseconds. Do not check a dependency inside the handler. The platform probes with `timeoutSeconds: 1`, and when a dependency is wedged rather than refusing fast, the kubelet closes the connection at one second — hyper drops the connection future, which drops the handler future, which cancels the check. A handler-side deadline never fires, and neither does the log line that was supposed to survive it: the pod leaves rotation and the log store shows nothing. A fast failure still logs, which is why the request-path design looks correct in local testing.

The stored verdict has three properties that are not optional:

- It goes stale-unready. A verdict older than a few evaluation intervals is not believed, so an evaluator that panicked cannot leave the pod reporting ready forever.
- The first evaluation must complete before the pod can report ready. Until it does, `/readyz` answers not-ready.
- The evaluation interval and the check budget are named constants, with the reasoning written next to them.

A worker binary crate must run a small HTTP server for this reason alone. This server carries no other route. That server mounts no telemetry middleware: it serves only the 2 probes, which the middleware excludes anyway.

The readiness check reaches the evaluator as a closure returning `Result<(), Failure>` (`Readiness::probe(discriminator, check)` wraps one from any error type), where `Failure` carries both registers: the bounded `&'static str` discriminator and the full cause. The closure that fans out over the concrete adapters is built in the composition root, `run()` in `lib.rs`, and never in the runtime crate. That is what keeps the adapters crate's concrete types out of the runtime crate, and it is what lets the probes be unit-tested with no infrastructure at all. Do not hand the pool to a handler.

Do not add a trait for this. A discriminator plus a cause is the whole contract, and a pair of traits over a per-binary enum spelling the same pair is duplication with extra steps: it produced two byte-identical `NotReady` enums, two `Display` impls and two discriminator impls the first time it was tried.

One budget, and it bounds the evaluator: a pass over every dependency is abandoned at 1500ms so a wedged dependency cannot stop the evaluator producing a verdict. There is no second, handler-side budget any more, because the handler awaits nothing.

A healthy check answers in single-digit milliseconds. Use a light probe, for example a single `SELECT 1` or a `PING`, never a heavy operation. The budget sits outside the platform's 1-second probe timeout on purpose — it exists to bound a wedged check, not to beat the kubelet.

Every pool a probe reaches through must have an explicit checkout timeout. deadpool's default is none, which means `get()` queues indefinitely: with a small pool and a merely slow database, readiness queues behind request traffic and every replica reports not-ready at the same moment, turning a brownout into an outage.

The runtime crate binds the listener through `http::bind`, so the api and the worker do not each carry a copy. Tests build configuration through `config::builder_over`, which layers a binary's defaults over the shared sections in the same order the binary does.

### The probes carry no span

Neither endpoint carries a span. Both run at high volume and low diagnostic value for the whole life of the pod. The dependency probes backing `/readyz` are not instrumented either, for the same reason.

## The Worker Binary Crate

A service may have a worker binary crate. Use a worker binary crate for a background process, for example a poller or a message consumer.

The worker binary crate must depend on the core crate and the adapters crate.

The worker binary crate must follow the same rules as the API binary crate for configuration, telemetry, and shutdown. The worker binary crate does not need a public HTTP API. The worker binary crate must still serve `/healthz` and `/readyz`, as the Health Checks section states.

If the worker binary crate consumes messages, use NATS JetStream for the message transport.

## Composition Root

Each binary crate has one composition root. The composition root is the place where the service builds concrete objects and injects them into the domain.

The file `main.rs` must be short. `main.rs` must contain 1 or 2 lines. `main.rs` must call `run()` in `lib.rs`.

`run()` in `lib.rs` splits in two. Its outer half — start the telemetry, log the start-up line, run the rest, and report a failure through `tracing::error!` while the telemetry guard is still alive — is identical in every binary and lives in the runtime crate. What stays in the binary is the configuration load and everything after it.

Together they must perform the real start-up logic:

1. Load the configuration.
2. Start the telemetry.
3. Build the database pool with `postgres::connect`, and the cache pool when there is one.
4. Run the database migrations (`connect` does this), from the SQL embedded in the binary, before anything binds a
   port. They are forward-only, and a failure here must stop the process rather than serve
   traffic against a schema the binary does not expect — see
   [ADR-0003](docs/adr/0003-boot-time-forward-only-migrations.md).
5. Build the adapters.
6. Build the domain service with the adapters (a worker that only drives adapters, as the seed one does, stops here).
7. Start the readiness evaluator over the adapters the process cannot serve without.
8. Start the HTTP server or the worker loop.
9. Wait for a shutdown signal.

This structure keeps the start-up logic testable.

A start-up that fails must log its failure as a `tracing::error!` before returning it, while the telemetry guard is still alive. The runtime crate's `run()` is where that happens, once, for every binary. Returning an `Err` from `main` alone is not enough: Rust's `Termination` prints it through `Debug` to stderr, while the SDK's logging layer writes JSON to stdout, so a crash-looping fleet produces no `level: ERROR` record for an alert to fire on.

## Dependency Injection

Use compile-time dependency injection.

A domain service is a generic struct over one dependencies trait. Example: `ResourceService<D: ResourceDeps>`, where `ResourceDeps` names the repository, clock and cache ports as associated types. The composition root declares one type implementing it; tests declare another over fakes. `ResourceDeps` exists so that a caller writes `ResourceService<D>` and not one generic parameter per port. Every port added widens that trait by one associated type, and the signature at every call site stays the same.

The composition root builds the concrete adapter types and passes them into the generic struct.

Do not use a dependency injection framework. Do not use a dependency injection container.

## Configuration

Configure a service only through environment variables.

Do not use a configuration file in production for service process settings (host, port, timeouts,
pool limits). Declarative domain manifests such as `portal`'s gateway routing `.yaml` are domain
input data loaded via a driven port in `portal-adapters` (pointed to by a `SERVICE_*` environment
variable), never a replacement for `SERVICE_*` process configuration — see
[ADR-0004](docs/adr/0004-dbless-declarative-yaml-gateway.md).

Use the `config` crate to load environment variables into a typed struct.

Follow this naming convention:

- Prefix every variable name with `SERVICE_`.
- Use `__` to separate a nested key.
- Give a default value for each setting when possible.
- Let an environment variable override the default value.

Settings every binary reads — the service name, the environment, the HTTP port, the database — are declared once in the runtime crate, and each binary carries them as a `#[serde(flatten)]` field on its own config struct. A binary's own sections sit beside that field and add their defaults to the same builder. Flattened, not nested: `SERVICE_HTTP__PORT` must mean the same thing in every binary, and a level in the middle would rename half the environment.

## Error Handling

Define one error type per crate. Use a small enum for each error type.

Use `thiserror` for the error type, or write the `Display` and `Error` implementations by hand.

Convert an error from a lower layer to an error in the layer above with `From`, or with `#[from]`.

Box the error to `dyn Error` only at the top of `main.rs`. Do not box the error earlier.

A crate's error enum needs more than one variant when it must tell apart 2 different kinds of failure a caller reacts to differently. Example: `Infrastructure`, next to `Conflict` for an optimistic-concurrency failure — see Domain Transactional Boundaries.

## Database Access

Use `tokio-postgres` and `deadpool-postgres` for database access.

Write SQL queries by hand. Do not use an object-relational mapping library.

Use `refinery` for schema migrations. Store each migration as one versioned SQL file.

Migrations are forward-only. `refinery` has no revert operation, so there is no down file and
no recipe that undoes a migration: the way back from a bad one is the next one. `refinery`
will not re-run a version it has already recorded, so a `V*.sql` file that has run anywhere is
immutable — change it by adding a migration, never by editing it. Every migration must also be
safe against the *previous* binary, since the binary is the only half of a release that can be
rolled back. The binaries apply the embedded migrations themselves at boot, serialized across
replicas by a Postgres advisory lock so a rollout does not turn into one aborted DDL per pod; see
[ADR-0003](docs/adr/0003-boot-time-forward-only-migrations.md).

## Telemetry

Use the `tracing` crate for logs and spans.

Telemetry comes from `opentelemetry`. Do not write a bootstrap, a logger, or an HTTP telemetry middleware by hand. There is deliberately **no** `observability.rs` in this service: a file by that name reappearing is a finding, not a refactor.

A binary crate calls `portal::init` once, at the top of `run()` — which for a service with a runtime crate means once in that crate, on every binary's behalf — and holds the returned guard in a named binding for the life of the process. The guard flushes on drop, which is what makes every `?` after it still deliver the spans describing the failure. Do not call a shutdown function at the end of `run()`; a shutdown placed after the last `?` is precisely how the telemetry for a failed start-up used to be discarded.

A crate that serves HTTP mounts the middleware once, with `.layer(...)` on the finished router. Never `.route_layer(...)`: that wraps only the path router, so a request matching no route produces no span, no log and no metric — the requests most worth seeing. One layer emits all three signals, and excludes the probe paths from all three with one check.

Export goes to an OTLP collector over gRPC. Endpoint, sampling and TLS come from the standard `OTEL_*` environment, never from this service's own configuration: in the cluster the platform injects them, so a `SERVICE_OTEL__*` block would be dead config that silently does nothing. Logs go to stdout as JSON and are picked up there; the SDK compiles no OTLP log exporter at all.

Every service exports the RED baseline (`http.server.request.duration`) without writing any metric code. A metric label must have bounded cardinality: never a request id, a user id, or a raw path. That histogram's label set is fixed in the SDK, so changing it is a redeploy of the SDK rather than a config change here.

A driven adapter instruments its outbound calls. For a database, use `portal::db`: describe the target once with `Database::new(System, op)`, start a call with `Instrumentation::call`, which returns a `Call`, and give a verdict on every call. Record the rows a query returned with `db::returned_rows`. An async call goes through `Call::instrumented`, which takes the future and spends the call with its result. Use the matching outbound instrumentation helpers for cache and HTTP client calls rather than a hand-rolled wrapper. The shared plumbing every adapter uses is in `instrument.rs` (see The Adapters Crate). Give a not-found `expected()`, never `failed()` — asking whether a row exists and learning it does not is the normal path, and marking it an error paints that path red and inflates every error-rate query the service has. A dropped call with no verdict records an unclassified failure. Do not instrument the probe's own dependency check.

**Timeout layers go inside the observability layer.** The HTTP middleware is the outermost layer on the router: the observability `.layer(...)` is applied last. A timeout, a concurrency limit or a body limit sits inside it, so a request that times out is still seen by the span, the access log and the RED metric, and is recorded as the failure it was. A timeout layer placed outside it turns exactly those requests into ones no signal describes.

## Graceful Shutdown

Every binary crate must shut down gracefully.

Handle the SIGTERM signal. Handle the Ctrl+C signal.

Put the shutdown logic in one file. Name this file `shutdown.rs`.

Use `tokio::select!` to wait for the shutdown signal together with the main work of the process.

The telemetry guard flushes the tracer and the meter one after the other, so the process needs time to drain in-flight work *and then* flush. A deployment's termination grace period must exceed the sum of the two, or the last spans of a shutdown — often the interesting ones — are killed with the pod.

## Communication Between Services

A service calls another service over plain HTTP.

The calling service reads the identity of the user from a trusted header. An upstream gateway sets this header.

Do not share a Rust crate for the wire format between 2 services. Each service defines its own request and response types. A type in one service may look similar to a type in another service. This is acceptable. Do not extract a shared crate for this reason alone.

This rule is about the wire format, and only that. It does not forbid a shared crate as such: `opentelemetry` is shared on purpose, because telemetry is a contract with the platform's collector rather than between 2 services, and the duplicated copies of it drifted and broke in production. The test is whether a change to the crate forces a coordinated deployment of 2 services. A wire-format type does; a span attribute does not.

## Tests

Write a unit test in the same file as the code under test. Use the module `#[cfg(test)] mod tests` for this.

Use a hand-written fake for a port in a unit test. Do not use a mocking framework.

Write an integration test in a separate `tests/` directory. Put an integration test that needs a real database in the adapters crate. A binary crate may also have its own `tests/` directory.

Central CI runs the unit tests with coverage, and separately runs `cargo test --workspace --tests` against a native Postgres, with `DATABASE_URL`, `SERVICE_DB__URL` and `DATABASE_OWNER_URL` exported, and a native Valkey, with `VALKEY_URL`. The integration tests therefore run on every pull request, and a test that guards a migration or a lock guards the pipeline. Anything that needs a service the central job cannot start must be `#[ignore]`d with a reason, and gets a local recipe. Nothing needs one today.

A helper that builds a router calls `portal_runtime::testing::keep_callsites_live` first, because `tracing` caches callsite interest from the first subscriber installed and a router driven with none disables those callsites for every later test in the process.

## Extra Standalone Libraries

A service may need a calculation library or a rendering library that has no link to persistence. Example: a rating engine, a document renderer.

A service may put this kind of library in its own crate inside the workspace.

This extra crate must stay independent. The core crate must not depend on this extra crate. This extra crate must not depend on the core crate or the adapters crate.

## Stateless Services

Some services do not need durable storage. A stateless service may skip the core crate and the adapters crate. A stateless service may use one single crate.

Even a single-crate service must still follow the rules for configuration, telemetry, shutdown, and health checks.

A stateless service that polls or pushes data must rely on the idempotency of the downstream consumer for correctness. Do not rely on local state for correctness in this case.

## Summary Checklist

Use this checklist before you merge a new service:

- [ ] The core crate has no I/O dependency.
- [ ] Each domain concept in the core crate has its own submodule, with a `model.rs`, a `ports.rs`, and a `mod.rs`.
- [ ] A port shared by more than one domain concept, and the crate's `Error` enum, live at the core crate's root, not inside a submodule.
- [ ] Every port trait lives in the core crate.
- [ ] Every adapter lives in the adapters crate.
- [ ] The adapters crate builds the connection pools (`postgres::connect`, `cache_pool`), and no binary names a driver type.
- [ ] A domain service method calls at most one repository port method, unless it is a find-then-update pair on the same aggregate.
- [ ] A find-then-update pair on the same aggregate uses optimistic concurrency: a `version` field, and a `Conflict` error on a stale write.
- [ ] No transaction spans 2 aggregates. A cross-aggregate consistency need is discussed with the operator, not worked around with a dual write or a Unit-of-Work object.
- [ ] `main.rs` is 1 or 2 lines and calls `run()`.
- [ ] Configuration comes only from environment variables.
- [ ] Every error type is a small typed enum.
- [ ] The database access uses raw SQL, not an object-relational mapping library.
- [ ] Migrations use `refinery`, are forward-only, and run at boot inside `run()` before any
      listener binds, under an advisory lock so concurrent replicas queue rather than abort.
- [ ] No already-released `V*.sql` file was edited in place.
- [ ] Telemetry comes from `opentelemetry`. No `observability.rs` exists in any crate.
- [ ] The telemetry guard is a named binding held for the life of `run()`, with no explicit shutdown call.
- [ ] An HTTP crate mounts the middleware with `.layer` on the finished router, not `.route_layer`.
- [ ] Every driven adapter's outbound calls are instrumented, and a not-found records `expected` rather than `failed`.
- [ ] Timeout, limit and similar layers sit inside the observability layer, never outside it.
- [ ] Shutdown handles SIGTERM and Ctrl+C with `tokio::select!`.
- [ ] `/healthz` and `/readyz` exist on every binary crate, including a worker.
- [ ] `/readyz` checks a real dependency, behind a closure built in the composition root, and leaves out any dependency the process can degrade around.
- [ ] Readiness is evaluated by a background task, not on the request path, and the stored verdict goes stale-unready.
- [ ] Both probes answer `application/json`, the 503 body is rendered by `serde`, and its `error` is a bounded discriminator rather than a driver message.
- [ ] A failing readiness logs its full cause from the evaluator.
- [ ] Every connection pool has an explicit checkout timeout.
- [ ] A failed start-up is logged as a `tracing::error!` before it is returned.
- [ ] Cross-service calls use plain HTTP with a trusted header, not a shared wire-format crate.
- [ ] Unit tests sit next to the code, with hand-written fakes.
- [ ] Integration tests sit in a separate `tests/` directory, and any that need a service central CI does not start are `#[ignore]`d with a reason and a local recipe.
