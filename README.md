# portal

![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)
![Rust: 1.86+](https://img.shields.io/badge/rust-1.86%2B-orange.svg)
![Unsafe: Forbidden](https://img.shields.io/badge/unsafe__code-forbid-brightgreen.svg)

A fast, DB-less, declarative HTTP API gateway written in pure Rust.

`portal` compiles a YAML routing manifest at boot, validates every route before opening a socket, and streams traffic concurrently to upstream services with built-in load balancing, WebSocket/HTTP/2 upgrades, load shedding, and OpenTelemetry observability—packaged in a minimal distroless container.

---

## Why `portal`?

- **Zero external state**: DB-less declarative YAML configuration ([ADR-0004](docs/adr/0004-dbless-declarative-yaml-gateway.md))—no control-plane database required.
- **Fail-fast boot**: Invalid schemas, dangling service references, reserved probe overrides, or ambiguous rules abort startup before serving traffic.
- **Memory-safe & TLS-native**: Built in Rust (2024 edition) with `#![forbid(unsafe_code)]` workspace-wide and `rustls` (`aws-lc-rs`)—no OpenSSL dependency.
- **Production-ready defaults**: Enforced timeout ladders, bounded concurrency load shedding (`503`), off-request-path `/readyz` probes, and native OpenTelemetry traces, RED metrics, and JSON logs.

---

## Architecture

```text
                         ┌───────────────────────────────────────────┐
                         │                portal-api                 │
  Client ──► :8000 ──────┤  TimeoutLayer ──► ConcurrencyLimit (503)  │
             │           │        │                                  │
             │           │        ▼                                  │
             ├─ /healthz │  GatewayService (portal-core)             │
             ├─ /readyz  │    └─ RoutingTable (host/path/method/hdr) │
             └─ /openapi │        │                                  │
                         │        ▼                                  │
                         │  HyperForwarder (portal-adapters)         ├──► Upstream A (weight)
                         │    └─ Pool + Load Balancer + Upgrades     ├──► Upstream B (weight)
                         └───────────────────────────────────────────┘
```

### Workspace Layout

- [`crates/portal-core`](crates/portal-core) — Pure domain logic (`RoutingTable`, `GatewayService`), shared ports (`Clock`, `RouteConfigSource`, `UpstreamForwarder`), typed `Error`, and `testing` fakes. Zero I/O dependencies.
- [`crates/portal-adapters`](crates/portal-adapters) — Driven adapters implementing core ports (`YamlRouteConfigSource`, `HyperForwarder`, `SystemClock`).
- [`crates/portal-runtime`](crates/portal-runtime) — Shared binary spine (`run()`, `RuntimeConfig`, OpenTelemetry setup, off-request-path `/healthz` & `/readyz` probes, graceful `SIGTERM` shutdown).
- [`crates/portal-api`](crates/portal-api) — DB-less Axum HTTP gateway binary, `SERVICE_*` environment configuration, `/openapi.yml` contract endpoint, and composition root.

---

## Features

### Routing & Request Rewriting
- **Multi-dimensional matching**: Match incoming requests by `hosts`, `paths`, `methods`, and `headers` using `exact` or auto-anchored `regex` matchers.
- **Deterministic precedence**: Explicit `u32` `priority` or automatic specificity-based point scoring (with YAML declaration order as tie-breaker).
- **Path & method rewriting**: Override upstream `target.method` and `target.path` with regex capture expansion (`$1`, `${name}`), while preserving query parameters.
- **Spec-compliant errors**: Returns structured JSON errors for `404 route_not_found`, `405 method_not_allowed` (with `Allow` header), `502 bad_gateway`, `503` load shedding, and `504 gateway_timeout`.

### Load Balancing
- **Weighted multi-target services**: Distribute traffic across multiple upstream `targets` with configurable weights (`1..=65535`, default `100`), while keeping single-target `url` shorthand backwards-compatible with a zero-overhead fast path.
- **Lock-free built-in algorithms**:
  - `round_robin` *(default)* — precomputed GCD-reduced smooth weighted round-robin (`O(1)` atomic cursor).
  - `least_requests` — cache-padded atomic in-flight counters with RAII drop guards and rotating tie-breaking.
  - `random` — lock-free thread-local PRNG over cumulative weights.

```yaml
services:
  - name: api
    balancer: least_requests
    targets:
      - url: http://127.0.0.1:9001
        weight: 200
      - url: http://127.0.0.1:9002
        weight: 100
```

### Streaming, gRPC & Protocol Upgrades
- **Zero-copy streaming & SSE**: Streams request and response bodies concurrently via Hyper without buffering payloads in memory. Long-lived SSE and streaming responses survive past the response-header `request` timeout as long as chunks arrive within `idle` (`30000` ms default), and close cleanly on `SIGTERM`.
- **gRPC over HTTP/2**: Supports cleartext HTTP/2 (`h2c://`, `grpc://`) and forced HTTP/2 over TLS (`grpcs://`) upstreams with isolated connection pools, `TE: trailers` preservation, and `application/grpc*` `200 OK` Trailers-Only error mapping.
- **Opt-in gRPC-Web & gRPC-Web-Text**: Pure-Rust streaming translation for `application/grpc-web(+proto)` and base64 `application/grpc-web-text(+proto)` (`grpc_web: true` per service or rule), packing `Frame::Trailers` and `Trailers-Only` responses into `0x80` frames.
- **Protocol upgrades**: Supports HTTP/1.1 WebSocket upgrades and HTTP/2 Extended CONNECT (RFC 8441), configurable per service and overridable per rule (`upgrades: ["websocket"]`).

### Resilience & Protection
- **Unified 3-timeout model**: Configurable globally (`SERVICE_GATEWAY__TIMEOUTS__{CONNECT,REQUEST,IDLE}`), per service, and per rule in milliseconds (`0 < connect < request`, `idle > 0` defaulting to `30000` ms — [ADR-0005](docs/adr/0005-unified-timeouts-and-grpc-streaming-transport.md)).
- **Load shedding**: Caps in-flight requests (`max_concurrent_requests`), active streaming responses (`max_concurrent_streams`), and active upgraded tunnels (`max_concurrent_upgrades`), shedding excess traffic fast with `503`.
- **Connection pooling**: Configurable idle connection pool per upstream host (`upstream_pool_max_idle_per_host`).
- **Graceful shutdown**: Drains in-flight requests, active streams, and upgraded tunnels cleanly on `SIGTERM` / `SIGINT`.

### Observability & Operations
- **OpenTelemetry native**: Traces, RED metrics, and trace-correlated JSON logs exported over OTLP gRPC (`OTEL_EXPORTER_OTLP_ENDPOINT`), with toggleable per-request HTTP telemetry (`SERVICE_GATEWAY__HTTP_TELEMETRY_ENABLED`).
- **Kubernetes-friendly probes**: `/healthz` for liveness and an off-request-path background-evaluated `/readyz` probe that checks gateway configuration readiness (never individual upstream backends) and emits bounded `error` discriminators on `503`.
- **OpenAPI contract**: Serves the gateway's OpenAPI 3.1 specification at `GET /openapi.yml`.

---

## Quick Start

### 1. Define a Routing Manifest

Create a [`portal.yaml`](portal.yaml) file (see [Routing Rules Reference](docs/rules.md) for the full schema):

```yaml
services:
  - name: echo
    url: http://127.0.0.1:9002

rules:
  - name: echo-all
    paths:
      - exact: "*"
    methods:
      - "*"
    service: echo
```

### 2. Run with Cargo

```bash
# Optional: copy sample environment defaults
cp .env.sample .env

# Run the gateway
SERVICE_GATEWAY__CONFIG_PATH=portal.yaml cargo run --release --bin portal-api
```

Or build and run via the included distroless [`Dockerfile`](Dockerfile):

```bash
docker build -t portal-api .
docker run --rm -p 8000:8000 \
  -v "$(pwd)/portal.yaml:/etc/portal/portal.yaml:ro" \
  -e SERVICE_GATEWAY__CONFIG_PATH=/etc/portal/portal.yaml \
  portal-api
```

### 3. Verify Endpoints

```bash
curl -s http://127.0.0.1:8000/healthz
curl -s http://127.0.0.1:8000/readyz
curl -s http://127.0.0.1:8000/openapi.yml
```

### Key Configuration (`SERVICE_*`)

See [`.env.sample`](.env.sample) for defaults:

| Variable | Default | Description |
| --- | --- | --- |
| `SERVICE_HTTP__HOST` / `PORT` | `0.0.0.0` / `8000` | Listener bind address and port |
| `SERVICE_GATEWAY__CONFIG_PATH` | `portal.yaml` | Path to the declarative YAML manifest |
| `SERVICE_GATEWAY__TIMEOUTS__CONNECT` | `2000` | Upstream TCP/TLS connect timeout (ms) |
| `SERVICE_GATEWAY__TIMEOUTS__REQUEST` | `15000` | Upstream response-header TTFB timeout (ms) |
| `SERVICE_GATEWAY__TIMEOUTS__IDLE` | `30000` | Post-header stream/tunnel inactivity timeout (ms) |
| `SERVICE_GATEWAY__MAX_CONCURRENT_REQUESTS` | `1024` | Max in-flight requests before `503` load shedding |
| `SERVICE_GATEWAY__UPSTREAM_POOL_MAX_IDLE_PER_HOST` | `256` | Max idle pooled connections per upstream host |
| `SERVICE_GATEWAY__MAX_CONCURRENT_UPGRADES` | `1024` | Max active upgraded tunnels before `503` |
| `SERVICE_GATEWAY__MAX_CONCURRENT_STREAMS` | `1024` | Max active streaming responses before `503` |
| `SERVICE_GATEWAY__HTTP_TELEMETRY_ENABLED` | `true` | Toggle per-request spans, RED metrics, and access logs |

---

## Benchmarks

`portal` includes a reproducible Docker-based benchmark suite in [`benchmarks/`](benchmarks/README.md) comparing **`portal`** side-by-side against **`Kong 3.9`**, **`Traefik v3.3`**, and **`Envoy v1.32`**.

### Methodology

- **Fair resource caps**: Every gateway runs DB-less inside Docker with identical limits (`2.0` vCPU, `512 MiB` RAM) in [`benchmarks/docker-compose.yml`](benchmarks/docker-compose.yml), proxying to a shared `nginx:1.27-alpine` echo upstream.
- **Two complementary load profiles** via `oha` ([`benchmarks/scripts/compare.sh`](benchmarks/scripts/compare.sh)):
  1. **Max throughput (closed-loop)**: Fixed concurrency (`128` connections by default, after a 5s warmup) measuring peak requests/sec.
  2. **Tail latency (open-loop)**: Fixed request rate (`-q 5000` req/s by default) measuring p50/p95/p99 latency without coordinated omission.
- **Live resource sampling**: Polls `docker stats` during each run to report average CPU %, peak CPU %, and memory usage.
- **Soak & stress verification (`k6`)**: Sustained steady-state load tests, step-up RPS ramps (`1k -> 20k -> 2k`), `503` load-shedding verification, and `504` upstream timeout verification.

### Run the Comparison

```bash
cd benchmarks
./scripts/compare.sh

# Optional overrides:
DURATION=60s CONNECTIONS=256 FIXED_RPS=10000 ./scripts/compare.sh
```

> **Note:** On macOS, Docker Desktop runs containers inside a Linux VM, so absolute RPS reflects VM overhead while relative comparisons remain directional. Run on a bare-metal Linux host for production-grade numbers.

---

## Development

```bash
just up           # Start local dev stack (Jaeger) via docker compose
just gates        # Format check, clippy (-D warnings), unit/doc tests, cargo-deny
just integration  # Run workspace integration tests
cargo bench -p portal-core  # Run Criterion load balancer microbenchmarks
just down         # Stop local dev stack
```

- Architecture rules: [ARCHITECTURE.md](ARCHITECTURE.md)
- AI & contributor workflow: [AGENTS.md](AGENTS.md)
- Routing specification: [docs/rules.md](docs/rules.md)

---

## License

Licensed under the [MIT License](LICENSE).
