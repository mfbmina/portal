# portal

The only gateway for API and MCP.

## Workspace layout

- `crates/portal-core` — pure domain logic, shared ports (`Clock`, `RouteConfigSource`, `UpstreamForwarder`), `RoutingTable`, `GatewayService`, domain `Error`, and `testing` fakes (`FixedClock`). Zero I/O dependencies.
- `crates/portal-adapters` — driven adapters implementing `portal-core` ports (`clock`, `YamlRouteConfigSource`, `HyperForwarder`).
- `crates/portal-runtime` — shared binary spine (`run()`, `RuntimeConfig`, OpenTelemetry init, off-request-path `/healthz` & `/readyz` probes, `http::bind`, `shutdown::signal`).
- `crates/portal-api` — DB-less Axum HTTP gateway binary, `SERVICE_*` env config (`SERVICE_GATEWAY__CONFIG_PATH`), `openapi.yml` served at `/openapi.yml`, and composition root (see [ADR-0004](docs/adr/0004-dbless-declarative-yaml-gateway.md)).

## Routing rules

Routing is configured declaratively via a YAML manifest (see [portal.yaml](portal.yaml) and the canonical [Routing Rules Reference](docs/rules.md)).

## Local development

```bash
just up           # Start local dev stack via docker compose
just gates        # Format check, clippy (-D warnings), unit/doc tests, cargo-deny
just integration  # Run workspace integration tests
just down         # Stop local dev stack
```

## HTTP endpoints

- `GET /healthz` — liveness probe (`application/json`)
- `GET /readyz` — off-request-path readiness probe (`application/json`, bounded `error` discriminator on 503)
- `GET /openapi.yml` — OpenAPI 3.1 contract
- `ANY /*` — streams matched requests to the configured upstream service (404 `route_not_found`, 405 `method_not_allowed`, 502 `bad_gateway`, 504 `gateway_timeout`)
