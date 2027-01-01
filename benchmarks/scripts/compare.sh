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
  "envoy|http://envoy:10000/echo"
)

measure_with_stats() {
  local name="$1"
  shift
  local container="benchmarks-${name}-1"
  local stats_file
  stats_file=$(mktemp)

  (
    while true; do
      docker stats --no-stream --format "{{.CPUPerc}}\t{{.MemUsage}}" "$container" >>"$stats_file" 2>/dev/null || true
      sleep 1
    done
  ) &
  local sampler_pid=$!

  "$@"
  local rc=$?

  kill "$sampler_pid" 2>/dev/null || true
  wait "$sampler_pid" 2>/dev/null || true

  if [ -s "$stats_file" ]; then
    awk -F'\t' '
      {
        cpu = $1; gsub(/%/, "", cpu);
        if (cpu + 0 > max_cpu) max_cpu = cpu + 0;
        sum_cpu += cpu + 0;
        n++;
        last_mem = $2;
      }
      END {
        if (n > 0)
          printf "Resource usage (%d samples): avg CPU %.2f%% | peak CPU %.2f%% | mem %s\n", n, sum_cpu / n, max_cpu, last_mem;
      }
    ' "$stats_file"
  fi
  rm -f "$stats_file"
  return $rc
}

echo "Starting upstream, portal, kong, traefik, and envoy..."
docker compose up -d --build upstream portal kong traefik envoy

echo "Waiting for gateways to respond..."
for port in 8000 8001 8002 8003; do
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
  measure_with_stats "$name" docker compose run --rm oha -z "${DURATION}" -c "${CONNECTIONS}" --no-tui "${url}"
done

echo ""
echo "=== 2. Fixed-rate open-loop latency (${FIXED_RPS} req/s, ${DURATION}) ==="
for entry in "${TARGETS[@]}"; do
  name="${entry%%|*}"
  url="${entry##*|}"
  echo ""
  echo "--- ${name} @ ${FIXED_RPS} req/s ---"
  measure_with_stats "$name" docker compose run --rm oha -z "${DURATION}" -c "${CONNECTIONS}" -q "${FIXED_RPS}" --no-tui "${url}"
done
