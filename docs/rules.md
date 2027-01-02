# Portal Routing Rules Reference

Portal is a DB-less declarative HTTP API gateway ([ADR-0004](adr/0004-dbless-declarative-yaml-gateway.md)).
Incoming requests are matched against a YAML routing manifest loaded at startup and streamed concurrently to upstream services.

This document is the canonical specification for the YAML schema, validation rules, matching precedence, and target resolution.

---

## 1. Configuration Loading and Startup Guarantees

- **File path**: configured via the `SERVICE_GATEWAY__CONFIG_PATH` environment variable (defaults to `portal.yaml` in `.env.sample`).
- **Fail-fast boot**: Portal reads, parses, and compiles the manifest before opening its HTTP listener. Any syntax error, unknown field, invalid URL/path/method, dangling service reference, or ambiguous route collision aborts startup with a clear validation error.
- **Strict schema**: unknown YAML keys anywhere in the manifest (`services`, `rules`, `target`, or top level) are rejected (`deny_unknown_fields`).
- **Reserved probe paths**: `/healthz` and `/readyz` are reserved for gateway health probes and cannot be claimed by routing rules.
- **Readiness**: `/readyz` reports gateway readiness based on the compiled routing configuration, never on individual upstream backend availability.
- **Reload model**: configuration is loaded once at boot; updating rules requires a rolling restart.

---

## 2. Top-Level Schema

```yaml
services:
  - name: <string>        # required, non-empty, unique
    url: <string>         # required unless `targets` is set; http://, https://, h2c://, grpc://, or grpcs://
    balancer: <string>    # optional, default: round_robin (round_robin | least_requests | random)
    targets:              # required unless `url` is set; non-empty list of weighted targets
      - url: <string>     # required, http://, https://, h2c://, grpc://, or grpcs://
        weight: <u32>     # optional, default: 100 (1..=65535)
    upgrades: [<string>]  # optional, defaults to [] (e.g. ["websocket"])
    grpc_web: <bool>      # optional, defaults to false; enables gRPC-Web / gRPC-Web-Text translation
    timeouts:             # optional, all values in milliseconds
      connect: <u64>      # optional, TCP/TLS connect timeout (ms); defaults to SERVICE_GATEWAY__TIMEOUTS__CONNECT
      request: <u64>      # optional, response-header TTFB timeout (ms); defaults to SERVICE_GATEWAY__TIMEOUTS__REQUEST
      idle: <u64>         # optional, post-header inactivity timeout (ms); defaults to SERVICE_GATEWAY__TIMEOUTS__IDLE (30000)

rules:
  - name: <string>        # required, non-empty, unique
    service: <string>     # required, must match a declared services[].name
    priority: <u32>       # optional, 0..=4294967295; computed via point system when omitted
    hosts: [<matcher>]    # optional, defaults to [] (matches any host); { exact: <str> } or { regex: <str> }
    paths: [<matcher>]    # optional, defaults to [] (matches any path); { exact: <str> } or { regex: <str> }
    methods: [<string>]   # optional, defaults to [] (matches any method)
    headers:              # optional, defaults to {} (matches any headers)
      <name>: <matcher>   # case-insensitive header name, { exact: <str> } or { regex: <str> }
    target:               # optional, defaults to preserving incoming method & path
      method: <string>    # optional, "" or omitted preserves incoming method
      path: <string>      # optional, "" or omitted preserves incoming path; supports $1/${name} captures
    upgrades: [<string>]  # optional; omitted inherits service.upgrades, [] disables, [websocket] overrides
    grpc_web: <bool>      # optional; omitted inherits service.grpc_web, true/false overrides
    timeouts:             # optional, all values in milliseconds (inherits service.timeouts when omitted)
      request: <u64>      # optional, response-header TTFB timeout (ms)
      idle: <u64>         # optional, post-header inactivity timeout (ms)
```

---

## 3. Field-by-Field Reference

### `services` (required)

A non-empty list of upstream service definitions.

| Field | Required | Type | Constraints & Semantics |
|---|---|---|---|
| `name` | **Yes** | `string` | Non-empty, unique across `services`. Referenced by `rules[].service`. |
| `url` | Conditional | `string` | Single-target shorthand (mutually exclusive with `targets`). Must use `http://`, `https://`, `h2c://`, `grpc://`, or `grpcs://` with an explicit host (`h2c://` and `grpc://` force cleartext HTTP/2; `grpcs://` forces HTTP/2 over TLS). Must not contain embedded credentials (`user:pass@`), query strings (`?`), fragments (`#`), backslashes (`\`), or control characters. Trailing `/` is normalized. |
| `balancer` | No | `string` | Load-balancing algorithm across `targets`: `round_robin` (default), `least_requests`, or `random`. |
| `targets` | Conditional | `list<object>` | Non-empty list of weighted upstream targets (mutually exclusive with `url`). Each entry requires `url` (same constraints as `services[].url`) and accepts optional `weight` (`1..=65535`, defaults to `100`). |
| `upgrades` | No | `list<string>` | Optional default HTTP upgrade protocols allowed for rules targeting this service (supported: `"websocket"`, case-insensitive). Omitting `upgrades` or setting `upgrades: []` disables upgrades by default. |
| `grpc_web` | No | `boolean` | Optional, defaults to `false`. Enables opt-in translation between `application/grpc-web(+proto)` / `application/grpc-web-text(+proto)` clients and HTTP/2 `application/grpc` upstreams (`TE: trailers`, `0x80` trailer framing, and `Trailers-Only` packing). |
| `timeouts` | No | `object` | Optional per-service timeouts in **milliseconds**: `connect` (`> 0`), `request` (`> connect`), and `idle` (`> 0`, default `30000`). Omitted fields inherit `SERVICE_GATEWAY__TIMEOUTS__*`. |

### `rules` (required)

A list of routing rules evaluated against incoming HTTP requests.

| Field | Required | Type | Constraints & Semantics |
|---|---|---|---|
| `name` | **Yes** | `string` | Non-empty, unique across `rules`. Used in diagnostics, logs, and spans. |
| `service` | **Yes** | `string` | Must reference an existing `services[].name`. |
| `priority` | No | `integer` (`u32`) | Explicit rule priority (`0` to `4294967295`). When provided, the point system is ignored and this value is used directly. When omitted, priority is computed from the rule's matching criteria. |
| `hosts` | No | `list<matcher>` | List of `{ exact: <str> }` or `{ regex: <str> }` entries (e.g., `exact: "google.com"`, `exact: "*"`, or `regex: "api-[0-9]+\\.example\\.com"`). Omitting `hosts` or setting `hosts: []` matches any host. Hostnames are normalized (case-insensitive, `:port` stripped); regexes are auto-anchored (`^(?:...)$`) and matched case-insensitively. |
| `paths` | No | `list<matcher>` | List of `{ exact: <str> }` or `{ regex: <str> }` entries (e.g., `exact: "/v1/users"`, `exact: "*"`, or `regex: "/v1/users/([0-9]+)"`). Omitting `paths` or setting `paths: []` matches any path. Regexes are auto-anchored (`^(?:...)$`). Exact paths cannot be `/healthz` or `/readyz`. |
| `methods` | No | `list<string>` | Uppercase HTTP verbs (`GET`, `POST`, `PUT`, `PATCH`, `DELETE`, `HEAD`, `OPTIONS`) or `"*"` to match any method. Omitting `methods` or setting `methods: []` is equivalent to `methods: ["*"]`. |
| `headers` | No | `map<string, matcher>` | Required request headers (`header_name: { exact: <str> }` or `{ regex: <str> }`). Header names are matched case-insensitively and must be unique within a rule; regex values are auto-anchored (`^(?:...)$`). Every configured header must be present on the incoming request. Omitting `headers` or setting `headers: {}` matches any headers. |
| `target` | No | `object` | Optional upstream request override. When omitted, the incoming request's method and path are forwarded unchanged. |
| `target.method` | No | `string` | Uppercase HTTP verb (`GET`, `POST`, `PUT`, `PATCH`, `DELETE`, `HEAD`, `OPTIONS`). Omitting it or setting `""` preserves the incoming request method. |
| `target.path` | No | `string` | Literal path starting with `/` (no `?`, `#`, `\`, `..`, or control characters). Supports `$1` / `${name}` capture expansion when matched via a `paths` `regex`. Omitting it or setting `""` preserves the incoming request path. |
| `upgrades` | No | `list<string>` | Optional per-rule upgrade protocol override (supported: `"websocket"`, case-insensitive). When omitted, inherits `service.upgrades`. Setting `upgrades: []` explicitly disables upgrades on this rule even if the service enables them. |
| `grpc_web` | No | `boolean` | Optional per-rule gRPC-Web translation override. When omitted, inherits `service.grpc_web`; setting `true` or `false` explicitly overrides the service default. |
| `timeouts` | No | `object` | Optional per-rule timeout overrides in **milliseconds**: `request` (`> service.timeouts.connect`) and `idle` (`> 0`). Omitted fields inherit `service.timeouts`. |

---

## 4. Matching and Priority Precedence

Every rule specifies up to four matching dimensions (`hosts`, `paths`, `methods`, `headers`):

- `hosts` omitted, `[]`, or `["*"]` matches any host (and ignores any incoming `:port`).
- `paths` omitted, `[]`, or `["*"]` matches any path.
- `methods` omitted, `[]`, or `["*"]` matches any method.
- `headers` omitted or `{}` matches any headers; otherwise **every** listed `(name, value)` must match (case-insensitive on `name`, exact on `value`).

When an incoming request arrives, Portal evaluates rules in **descending priority order** (higher priority = higher precedence) and selects the **first rule** where **all** specified dimensions match. When two rules have the same priority, **YAML declaration order** breaks the tie.

### Priority Calculation

1. **Explicit `priority` (`0..=4294967295`)**: if `priority` is set on the rule, Portal ignores the point system and uses the given `u32` value.
2. **Point system (when `priority` is omitted)**:
   - `+1` point per exact `methods` entry (wildcards/omitted add `0`).
   - `+1` point per `headers` entry.
   - `+1` point per character in each `exact` `hosts` entry (`regex` adds `+1`; wildcards/omitted add `0`).
   - `+1` point per character in each `exact` `paths` entry (`regex` adds `+1`; wildcards/omitted add `0`).
   - Points are summed with saturating `u32` arithmetic (capped at `4294967295`).

### Unmatched Requests (`404` vs `405`)

- **No rule matches the `(host, path, headers)` criteria**: Portal returns `404 Not Found` with JSON body `{"error":"route_not_found"}`.
- **At least one rule matches `(host, path, headers)`, but none allows the incoming HTTP method**: Portal returns `405 Method Not Allowed` with JSON body `{"error":"method_not_allowed"}` and an `Allow` header listing the permitted methods across those matching rules.

---

## 5. Target Resolution Matrix

Once a rule matches, Portal builds the upstream request URL and method as follows:

| Incoming Request | `service.url` | `target.method` | `target.path` | Outbound Request |
|---|---|---|---|---|
| `GET /v1/users?active=true` | `http://127.0.0.1:9002` | *(omitted)* | *(omitted)* | `GET http://127.0.0.1:9002/v1/users?active=true` |
| `GET /v1/users?active=true` | `http://127.0.0.1:9002/api` | *(omitted)* | *(omitted)* | `GET http://127.0.0.1:9002/api/v1/users?active=true` |
| `GET /legacy/users?page=2` | `http://127.0.0.1:9002` | `POST` | `/v2/users/search` | `POST http://127.0.0.1:9002/v2/users/search?page=2` |
| `POST /orders` | `http://127.0.0.1:9002` | `""` | `""` | `POST http://127.0.0.1:9002/orders` |

Query parameters from the incoming request are preserved on the forwarded upstream request.

---

## 6. Valid Configuration Examples

### Minimal Catch-All Pass-Through

Omitting `paths`, `methods`, and `target` forwards every request unchanged to `foo`:

<!-- portal:valid -->
```yaml
services:
  - name: foo
    url: http://127.0.0.1:9002

rules:
  - name: catch-all
    service: foo
```

### Weighted Multi-Target Service

Distributes traffic across multiple weighted upstream endpoints using `least_requests`:

<!-- portal:valid -->
```yaml
services:
  - name: api
    balancer: least_requests
    targets:
      - url: http://127.0.0.1:9001
        weight: 200
      - url: http://127.0.0.1:9002

rules:
  - name: api-catch-all
    service: api
```

### Explicit Wildcard (`*`) and Empty `target`

Equivalent catch-all using explicit `"*"` wildcards and empty `target` strings:

<!-- portal:valid -->
```yaml
services:
  - name: foo
    url: http://127.0.0.1:9002

rules:
  - name: explicit-wildcard
    paths:
      - exact: "*"
    methods: ["*"]
    service: foo
    target:
      method: ""
      path: ""
```

### Multi-Path, Method-Restricted Rule (`405` on Disallowed Verbs)

Restricts `/users` and `/accounts` to `GET` and `POST`. A `DELETE /users` request receives `405 Method Not Allowed` with `Allow: GET, POST`, while `GET /unknown` receives `404 Not Found`:

<!-- portal:valid name="method-restricted" -->
```yaml
services:
  - name: users-svc
    url: http://127.0.0.1:9002

rules:
  - name: users-read-write
    paths:
      - exact: /users
      - exact: /accounts
    methods:
      - GET
      - POST
    service: users-svc
```

### Declaration-Order Precedence (First Rule Wins)

Demonstrates rules evaluated in YAML declaration order from most specific to catch-all fallback:

<!-- portal:valid name="precedence" -->
```yaml
services:
  - name: orders-write
    url: http://127.0.0.1:9001
  - name: orders-read
    url: http://127.0.0.1:9002
  - name: audit-svc
    url: http://127.0.0.1:9003
  - name: fallback-svc
    url: http://127.0.0.1:9004

rules:
  - name: create-order
    paths:
      - exact: /orders
    methods: [POST]
    service: orders-write

  - name: orders-any-method
    paths:
      - exact: /orders
    service: orders-read

  - name: delete-audit
    methods: [DELETE]
    service: audit-svc

  - name: default-fallback
    service: fallback-svc
```

### Rewriting Method and Path with `target`

Translates `GET /legacy/users` into an upstream `POST /v2/users/search` call:

<!-- portal:valid name="target-rewrite" -->
```yaml
services:
  - name: users-v2
    url: https://users.internal:8443

rules:
  - name: legacy-users-search
    paths:
      - exact: /legacy/users
    methods: [GET]
    service: users-v2
    target:
      method: POST
      path: /v2/users/search
```

### Host and Header Matching

Matches `GET /legacy/users` only when `Host` is `google.com` (ignoring any `:port`) and header `foo` (case-insensitive) equals `bar`:

<!-- portal:valid name="host-and-headers" -->
```yaml
services:
  - name: users-v2
    url: https://users.internal:8443

rules:
  - name: legacy-users-search
    paths:
      - exact: /legacy/users
    hosts:
      - exact: google.com
    methods: [GET]
    headers:
      foo:
        exact: bar
    service: users-v2
    target:
      method: POST
      path: /v2/users/search
```

### Path-Only and Method-Only Rules

`orders-all-methods` accepts any HTTP method on `/orders`; `health-options` handles `OPTIONS` on any path:

<!-- portal:valid -->
```yaml
services:
  - name: orders-svc
    url: http://127.0.0.1:9002
  - name: cors-svc
    url: http://127.0.0.1:9003

rules:
  - name: orders-all-methods
    paths:
      - exact: /orders
    service: orders-svc

  - name: global-options
    methods: [OPTIONS]
    service: cors-svc
```

### Explicit Priority Override

Explicit `priority` overrides the point system, so `catch-all-override` (`priority: 100`) wins over `specific-low` (`priority: 1`):

<!-- portal:valid name="explicit-priority" -->
```yaml
services:
  - name: primary-svc
    url: http://127.0.0.1:9001
  - name: override-svc
    url: http://127.0.0.1:9002

rules:
  - name: specific-low
    priority: 1
    paths:
      - exact: /v1/users
    methods: [GET]
    service: primary-svc

  - name: catch-all-override
    priority: 100
    service: override-svc
```

### Regex Matching and `$1` Capture Rewrite

Matches `api-<digits>.example.com`, `/v1/users/<id>`, and `x-ver: 202x-xx` with auto-anchored regexes and rewrites `target.path` using `$1`:

<!-- portal:valid name="regex-and-captures" -->
```yaml
services:
  - name: users-v2
    url: https://users.internal:8443

rules:
  - name: users-regex-rewrite
    hosts:
      - regex: "api-[0-9]+\\.example\\.com"
    paths:
      - regex: "/v1/users/([0-9]+)"
    methods: [GET]
    headers:
      x-ver:
        regex: "202[5-7]-[0-9]{2}"
    service: users-v2
    target:
      path: "/v2/users/$1"
```

---

## 7. Invalid Configurations (Rejected at Startup)

### Missing Required Rule `name` or `service`

<!-- portal:invalid -->
```yaml
services:
  - name: foo
    url: http://127.0.0.1:9002

rules:
  - name: ""
    paths:
      - exact: /items
    service: foo
```

### Reference to Undeclared Service

<!-- portal:invalid -->
```yaml
services:
  - name: foo
    url: http://127.0.0.1:9002

rules:
  - name: broken-ref
    paths:
      - exact: /items
    service: does-not-exist
```

### Duplicate Rule `name`

<!-- portal:invalid -->
```yaml
services:
  - name: foo
    url: http://127.0.0.1:9002

rules:
  - name: duplicate-rule
    paths:
      - exact: /items
    methods: [GET]
    service: foo

  - name: duplicate-rule
    paths:
      - exact: /other
    methods: [POST]
    service: foo
```

### Reserved Probe Path (`/healthz` or `/readyz`)

<!-- portal:invalid -->
```yaml
services:
  - name: foo
    url: http://127.0.0.1:9002

rules:
  - name: hijack-healthz
    paths:
      - exact: /healthz
    service: foo
```

### Unknown Field Rejected by Schema

<!-- portal:invalid -->
```yaml
services:
  - name: foo
    url: http://127.0.0.1:9002

rules:
  - name: legacy-strip
    paths:
      - exact: /items
    service: foo
    strip_path: true
```

### Out-of-Range `priority`

<!-- portal:invalid -->
```yaml
services:
  - name: foo
    url: http://127.0.0.1:9002

rules:
  - name: negative-priority
    priority: -1
    service: foo
```

### Plain-String Path Matcher Rejected

<!-- portal:invalid -->
```yaml
services:
  - name: foo
    url: http://127.0.0.1:9002

rules:
  - name: legacy-plain-string
    paths: ["/items"]
    service: foo
```
