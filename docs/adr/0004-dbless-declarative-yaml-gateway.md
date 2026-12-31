# Run portal DB-less and load declarative routing rules from a YAML manifest

`portal` is a core HTTP API gateway whose data plane matches concurrent incoming requests
against declarative routing rules and streams them to underlying upstream services. Carrying a
mandatory PostgreSQL database, forward-only migrations, and a Valkey cache in the data plane
couples gateway start-up and readiness to external stateful infrastructure that the core routing
and forwarding path does not need.

So `portal` runs DB-less across its 4-crate hexagonal workspace (`portal-core`,
`portal-adapters`, `portal-runtime`, and `portal-api`). Process configuration stays strictly in
`SERVICE_*` environment variables loaded through the `config` crate (including the path to the
routing manifest, `SERVICE_GATEWAY__CONFIG_PATH`, and timeout/concurrency limits), while
upstream `services` and named routing `rules` live in a declarative `.yaml` manifest loaded
through a driven port in `portal-adapters` and validated fail-fast at boot.

## Considered options

- **DB-less data plane with `SERVICE_*` process env config and a declarative `.yaml` routing
  manifest** *(chosen)* — eliminates database and cache blast radius from gateway boot and
  `/readyz`, keeps routing rules version-controlled and validated before binding the listener,
  and preserves the 4-crate hexagonal boundary (`portal-core` stays zero-I/O).
- **Keep PostgreSQL and Valkey wired as the primary routing store** *(rejected)* — adds
  operational coupling, migration boot latency, and failure modes to a data plane whose v1
  routing table is static and declarative; violates the simplicity goal of the core gateway.
- **Load process settings (host, port, timeouts) from the same `.yaml` file** *(rejected)* —
  violates `ARCHITECTURE.md` § Configuration; keeping process settings in `SERVICE_*`
  environment variables preserves 12-factor portability across environments.

## Consequences

- `portal-runtime` drops `DbConfig` (`SERVICE_DB__*`); `portal-api` boots and serves traffic
  without PostgreSQL or Valkey. [ADR-0003](0003-boot-time-forward-only-migrations.md) is
  superseded while `portal` operates DB-less.
- The `.yaml` file is domain routing data loaded via a driven port in `portal-adapters` (never
  a replacement for `SERVICE_*` process configuration). Unknown YAML fields are rejected at boot.
- `/readyz` continues to run off the request path in `portal-runtime` over a closure supplied by
  `portal-api::boot()`, reporting gateway readiness without probing individual upstream services
  (so one unhealthy backend cannot pull the entire gateway out of rotation).
- A dedicated rules reference document (planned under docs/rules.md in Epic #5) will serve as the
  canonical user-facing contract for the YAML routing schema and must be updated in the same PR
  whenever rule semantics change.

**Accepted ceiling**: routing configuration is loaded once at boot, so changing rules requires a
rolling restart rather than live hot-reload. Upgrade path: wrap the compiled `RoutingTable` in
an atomic snapshot (`ArcSwap`) behind the same `RouteConfigSource` port if zero-downtime reload
or a database-backed control plane is needed later.
