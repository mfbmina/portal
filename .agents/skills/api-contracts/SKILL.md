---
name: api-contracts
description: >
  Spec-first governance for HTTP APIs that have an OpenAPI contract:
  the spec is the source of truth, every operation is tagged public or private, and
  served routes match the declared contract. Use when adding, changing, or
  reviewing an HTTP endpoint/operation in a service that has an openapi spec, or when
  asked to "skip the spec" / wire a route quickly. Language-agnostic.
---

# API contracts — spec-first

The OpenAPI spec is the **source of truth**. Code is generated from it; you implement
the generated interface. You never hand-wire a route or invent a response field.

## The loop (every endpoint change)

```
1. Edit the spec first        → add/change the operation in the openapi spec
2. Tag it                     → exactly one of `public` (clients) or `private` (service-to-service)
3. Regenerate                 → run the codegen (per-language skill says how)
4. Implement the generated    → fill the generated server interface; do NOT add routes by hand
   interface
5. Let the gates run          → see below
```

If a teammate says *"just add the route, don't touch the spec"* — you still do the loop.
Hand-wiring a route is not faster here; it fails the gates (below). Edit the spec.

## Hard rules

1. **Spec before code.** No new/changed route without the spec change in the same change.
2. **Exactly one audience tag** per operation: `public` or `private`. Untagged ⇒ the
   codegen can't route it and CI fails.
3. **Routes are generated, never hand-written.** Implement the generated interface; do
   not register routes directly on the router.
4. **No undocumented response fields.** The response shape comes from the spec's schema.
5. **Public ≠ private is more than a tag** — auth, rate-limit and stability differ.
   Promoting an op from `private` to `public` is a contract review, not a flag flip.

## The three gates (CI enforces these)

| Gate | Enforces |
| --- | --- |
| **codegen drift** | the committed generated code == regenerating from the spec |
| **route-coverage** | every served route is declared in the spec (catches hand-wired routes) |
| **api-lint** | the spec is well-formed, snake_case, versioned, tagged (central Spectral + oasdiff) |

A hand-wired route survives route-coverage only if you also hand-edit the spec — and then
the **drift** gate fails, because regenerating adds the route to the generated code. The
only green path is the loop above.

## Mechanics

In this Rust service, `crates/portal-api/openapi.yml` is the contract served at `/openapi.yml`. Edit the spec first, in the same change as the handler, and keep wire types and documented error statuses in lockstep.
