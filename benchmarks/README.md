# Benchmarks

Docker-based load, performance comparison, and stress test suite for `portal-api`.

All gateways run DB-less with matching resource caps (`2.0` vCPU, `512 MiB` RAM) against a shared `nginx` echo upstream.

## Prerequisites

- Docker & Docker Compose (`docker compose`)
- Run all commands from `benchmarks/` (or pass `-f benchmarks/docker-compose.yml`).

## 1. Load Test (Steady-State Soak)

Tests latency stability, connection pooling, and `/readyz` health under sustained load:

```bash
cd benchmarks
docker compose up -d --build upstream portal
docker compose run --rm -e RATE=2000 -e DURATION=5m k6 run /scripts/load.js
```

## 2. Performance Comparison (`portal` vs. `kong` vs. `traefik` vs. `envoy`)

Runs `oha` sequentially against all four gateways for both max throughput (closed-loop concurrency) and fixed-rate tail latency (open-loop `-q`), sampling active container CPU % and memory during each run:

```bash
cd benchmarks
./scripts/compare.sh
# Optional overrides:
DURATION=60s CONNECTIONS=256 FIXED_RPS=10000 ./scripts/compare.sh
```

## 3. Stress Test (Saturation, Load-Shedding, Timeouts)

```bash
cd benchmarks
docker compose up -d --build upstream slow-upstream portal

# Step-up RPS ramp (1k -> 20k -> 2k recovery)
docker compose run --rm -e STRESS_MODE=ramp k6 run /scripts/stress.js

# Load-shedding check (bursts > max_concurrent_requests=1024 -> expects 503s)
docker compose run --rm -e STRESS_MODE=shed k6 run /scripts/stress.js

# Upstream timeout check (16s delay > upstream_timeout_ms=15000 -> expects 504)
docker compose run --rm -e STRESS_MODE=timeout k6 run /scripts/stress.js
```

## 4. Load Balancer Benchmarks

Microbenchmarks (`criterion`) for `ServiceBalancer::select()` across 1, 3, 10, and 50 targets (single-threaded and 4-thread contention):

```bash
cargo bench -p portal-core
```

End-to-end weighted multi-upstream routes (`/echo-rr`, `/echo-lr`, `/echo-random` across `upstream` and `upstream-2` with `200:100` weights):

```bash
cd benchmarks
docker compose up -d --build upstream upstream-2 portal
docker compose run --rm oha -z 30s -c 128 --no-tui http://portal:8000/echo-rr
docker compose run --rm oha -z 30s -c 128 --no-tui http://portal:8000/echo-lr
docker compose run --rm oha -z 30s -c 128 --no-tui http://portal:8000/echo-random
```

## Cleanup

```bash
cd benchmarks
docker compose down -v
```

> **Note:** On macOS, Docker Desktop runs containers inside a Linux VM; absolute RPS numbers reflect VM overhead, while relative comparisons across `portal`, `kong`, and `traefik` remain directional. For production-grade numbers, run on a Linux host.
