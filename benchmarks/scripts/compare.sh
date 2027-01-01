#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

DURATION="${DURATION:-30s}"
CONNECTIONS="${CONNECTIONS:-128}"
FIXED_RPS="${FIXED_RPS:-5000}"

TARGETS=(
  "portal|http://portal:8000/echo"
  "kong|http://kong:8000/echo"
  "traefik|http://traefik:80/echo"
)

echo "Starting upstream, portal, kong, and traefik..."
docker compose up -d --build upstream portal kong traefik

echo "Waiting for gateways to respond..."
for port in 8000 8001 8002; do
  until curl -sf "http://127.0.0.1:${port}/echo" >/dev/null; do
    sleep 1
  done
done

echo ""
echo "=== 1. Max throughput (fixed concurrency: ${CONNECTIONS} connections, ${DURATION}) ==="
for entry in "${TARGETS[@]}"; do
  name="${entry%%|*}"
  url="${entry##*|}"
  echo ""
  echo "--- ${name} (warmup 5s) ---"
  docker compose run --rm oha -z 5s -c "${CONNECTIONS}" --no-tui "${url}" >/dev/null
  echo "--- ${name} (measured ${DURATION}) ---"
  docker compose run --rm oha -z "${DURATION}" -c "${CONNECTIONS}" --no-tui "${url}"
  docker stats --no-stream --format "table {{.Name}}\t{{.CPUPerc}}\t{{.MemUsage}}" "benchmarks-${name}-1" 2>/dev/null || true
done

echo ""
echo "=== 2. Fixed-rate open-loop latency (${FIXED_RPS} req/s, ${DURATION}) ==="
for entry in "${TARGETS[@]}"; do
  name="${entry%%|*}"
  url="${entry##*|}"
  echo ""
  echo "--- ${name} @ ${FIXED_RPS} req/s ---"
  docker compose run --rm oha -z "${DURATION}" -c "${CONNECTIONS}" -q "${FIXED_RPS}" --no-tui "${url}"
done
