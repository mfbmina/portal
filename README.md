# portal

The only gateway for API and MCP.

## Workspace layout

- `crates/portal-core` — pure domain logic, shared ports (`Clock`, `Cache`), domain `Error`, and `testing` fakes (`FixedClock`, `InMemoryCache`). Zero I/O dependencies.
- `crates/portal-adapters` — driven adapters implementing `portal-core` ports (`postgres` with `refinery` forward-only embedded migrations, `valkey` read-through cache, `clock`, shared call verdict plumbing).
- `crates/portal-runtime` — shared binary spine (`run()`, `RuntimeConfig`, OpenTelemetry init, off-request-path `/healthz` & `/readyz` probes, `http::bind`, `shutdown::signal`).
- `crates/portal-api` — Axum HTTP binary, `SERVICE_*` env config, spec-first `openapi.yml` served at `/openapi.yml`, and composition root.

## Local development

```bash
just up           # Start Postgres, Valkey, and Jaeger via docker compose
just gates        # Format check, clippy (-D warnings), unit/doc tests, cargo-deny
just integration  # Run integration tests against Postgres and Valkey
just down         # Stop local dev stack
```

## HTTP endpoints

- `GET /healthz` — liveness probe (`application/json`)
- `GET /readyz` — off-request-path readiness probe (`application/json`, bounded `error` discriminator on 503)
- `GET /openapi.yml` — OpenAPI 3.1 contract
- `POST /resources` — create a resource
- `GET /resources/{id}` — fetch a resource (read-through cached via Valkey)
- `PATCH /resources/{id}` — rename a resource (optimistic concurrency via `version`)
