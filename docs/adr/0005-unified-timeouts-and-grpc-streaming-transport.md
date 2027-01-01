# Unify data-plane timeouts and declare gRPC/streaming transport explicitly

`portal` proxies short-lived REST calls, long-lived Server-Sent Events (SSE), WebSocket tunnels,
and HTTP/2 gRPC streams through a single 4-crate hexagonal data plane (`portal-core`,
`portal-adapters`, `portal-runtime`, and `portal-api`). Treating all traffic with a single
total-request timeout kills active SSE streams prematurely, while implicit HTTP/2 probing breaks
plaintext `h2c` gRPC backends and forces browsers to use `gRPC-Web` without trailer translation.

So `portal` adopts three orthogonal, millisecond-denominated timeouts (`connect`, `request`, and
`idle`, with `idle` defaulting to `30000` ms across both streaming bodies and WebSocket tunnels),
explicit upstream HTTP/2 transport selection in `UpstreamBaseUrl`, and opt-in `gRPC-Web`
translation in `portal-adapters`.

## Considered options

- **Unified `timeouts: { connect, request, idle }` in `portal.yaml` and `SERVICE_GATEWAY__TIMEOUTS__*` in env, plus explicit `h2c://`/`grpc://`/`grpcs://` schemes and opt-in `grpc_web`** *(chosen)* —
  eliminates overlapping `upstream_timeout_ms` / `request_timeout_ms` / `upgrade_idle_timeout_ms` /
  `stream_idle_timeout_ms` knobs; keeps `portal-core` zero-I/O by parsing URL schemes into
  `UpstreamTransport` + normalized `http://`/`https://` wire origins; and isolates `IdleTimeoutBody`,
  `h2c` clients, `TE: trailers`, and `GrpcWebBody` (`0x80` trailer framing + streaming base64)
  inside `portal-adapters`.
- **Keep separate process-only `*_MS` timeouts and add `protocol: h2c` on `ServiceTarget`** *(rejected)* —
  diverges env var names from YAML keys, duplicates idle-timeout semantics between SSE and
  WebSockets, and adds extra top-level service fields where `h2c://` / `grpc://` / `grpcs://`
  match Kong/Traefik conventions.
- **Auto-enable `gRPC-Web` translation globally on `application/grpc-web*` requests** *(rejected)* —
  runs body/base64 framing on routes never intended for browser gRPC-Web; opt-in `grpc_web`
  (service default + optional rule override, mirroring `upgrades`) keeps blast radius explicit.

## Consequences

- `GatewaySettings` and `.env.sample` hold process-level defaults via
  `SERVICE_GATEWAY__TIMEOUTS__{CONNECT,REQUEST,IDLE}` (all in milliseconds; no `_MS` suffix),
  matching the per-service/per-rule `timeouts` override structure in `portal.yaml`.
  `0 < connect < request` and `idle > 0` are enforced at boot, while `request` governs header
  TTFB and `idle` governs post-header chunk/frame inactivity.
- `HyperForwarder` caches clients per distinct `(TransportMode, connect)` timeout and raises the
  outer `TimeoutLayer` ceiling in `portal-api` to `max(gateway.timeouts.request, max_rule_request)`
  so per-rule `timeouts.request` overrides are never clipped.
- `HttpTelemetryLayer` marks HTTP `200 OK` responses carrying `ErrorCause` (such as gRPC
  Trailers-Only gateway errors) as `outcome = "failed"` without coupling `portal-runtime` to gRPC.
- `docs/rules.md` remains the canonical user-facing schema contract and is updated alongside each
  YAML field addition ([ADR-0004](0004-dbless-declarative-yaml-gateway.md)).

**Accepted ceiling**: `grpc_web` covers binary `application/grpc-web(+proto)` and streaming
base64 `application/grpc-web-text(+proto)` in pure Rust without gateway-level CORS middleware or
`.pb` descriptor JSON transcoding. Upgrade path: compose CORS headers via dedicated CORS rules
and add descriptor-based transcoding as an optional adapter later.
