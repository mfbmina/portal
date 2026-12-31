# Apply migrations at boot from embedded SQL, and give up rollback to do it

**Status:** Superseded while `portal` runs DB-less — see [ADR-0004](0004-dbless-declarative-yaml-gateway.md). Remains the contract if a future control-plane crate reintroduces PostgreSQL persistence.

The schema has to be current before the first request is served, and there are only two
places that can be true: a step outside the process, or the process itself. This service
puts it in the process. `run()` calls `run_migrations(&pool)` at step 4 of the composition
root, before the listener binds at step 7, and `refinery::embed_migrations!("migrations")`
compiles the SQL under `crates/portal-adapters/migrations/` into the binary.

The deciding constraint is the production image. It is distroless: no shell, no
`refinery` CLI, and no copy of the `.sql` files on disk. A migration step that runs
*outside* the binary therefore needs a second image, built from a second Dockerfile,
carrying a toolchain the service itself does not have — and it needs the SQL and the binary
to be versioned together anyway, which is precisely what embedding already guarantees. The
binary that knows which schema it expects is the artifact that should apply it.

The second half of the decision is not a preference. `refinery` is forward-only: it has no
revert, no down operation, and no notion of a paired down file. There is nothing to
configure and nothing to opt into. So this service's rollback strategy for the *schema* is
roll-forward — a bad migration is undone by writing the next one — and the recipe set says
so: there is a `just migrate-create` that scaffolds the next `V<n>__<slug>.sql`, and
deliberately no down counterpart.

## Considered options

- **Migrations at boot, from SQL embedded in the binary, forward-only** *(chosen)* — the
  artifact that needs the schema is the artifact that applies it, so a deploy cannot
  half-land as a new binary against an old schema. Nothing extra ships to production, and
  the ordering guarantee is a line of Rust rather than a pipeline step someone can skip
  under pressure.
- **A separate migration job before the rollout, as the Go sibling template does with
  `goose`** *(rejected)* — it is the more orthodox shape and it does buy an explicit
  rollback verb. The cost here is a second image with a migration toolchain in it, a second
  place the SQL has to be, and a deployment ordering contract maintained in the platform
  rather than in the service. It also does not remove the failure it appears to remove: a
  migration that fails in a pre-rollout job blocks the deploy just as surely, only further
  from the logs of the thing that needed it.
- **Ship the `refinery` CLI in the runtime image and run it from an entrypoint script**
  *(rejected)* — this trades the distroless base for the convenience, which costs the
  attack surface the base was chosen to remove, for a step the binary can already do.
- **Manual migrations, applied by an operator before the deploy** *(rejected)* — the status
  quo everywhere it has been tried, and the failure mode is a schema that is current in
  staging and not in production, discovered by a 500.
- **Replace `refinery` with an engine that has down migrations** *(rejected for now)* — see
  the upgrade path below. `refinery` is the golden-path choice in `ARCHITECTURE.md`, and
  swapping it to buy a rollback the team has not yet needed is a larger commitment than the
  problem currently justifies.

## Consequences

- **There is no automated schema rollback, and there is no recipe that pretends there is.**
  Undoing a migration means writing another migration, reviewing it, and deploying it —
  minutes to hours, not a command. Anyone whose mental model of "roll back the release"
  includes the schema is wrong here, which is the main reason this ADR exists.
- **A migration that fails at boot means the pod does not start.** That is deliberate: a
  process serving traffic against a schema it does not expect corrupts data, and a
  crash-loop does not. It is still an availability trade, and at rollout it is a
  crash-loop across every replica at once rather than one bad pod — a genuinely bad
  migration, unlike a concurrent one, still stops the whole fleet.
- **A slow migration is downtime.** It runs with the listener not yet bound, so a rewrite
  of a large table, an `ACCESS EXCLUSIVE` lock, or an index built non-concurrently stops
  the deploy for its whole duration. `sre` treats that as a deployment risk rather than a
  schema change.
- **Every replica runs the migration, one at a time.** The pinned `refinery` 0.9.2 serialises
  nothing on its own: there is no `pg_advisory_lock` and no `LOCK` statement anywhere in it, it
  creates its history table with `CREATE TABLE IF NOT EXISTS`, and it applies each pending
  migration in its own transaction together with the row recording it. So `run_migrations` takes
  a Postgres session-level `pg_advisory_lock` around the runner itself, and the replicas that
  lose the race block until the winner commits and then find the work already recorded. Without
  it they all read the same empty history, all start the same DDL, one commits and the rest abort
  on the history table's `version` primary key — once per schema release, into a CrashLoopBackOff
  an operator waits out. The lock is released explicitly on both the success and the failure
  path, because a session lock outlives the statement and the connection goes back to a pool that
  recycles rather than closes it. Note the pool's checkout timeout does not bound the wait: it
  bounds acquiring the connection, and the lock is taken on one already held — so a slow
  migration makes the replicas behind it wait, which is what they should do.
- **A released `V*.sql` is immutable.** `refinery` will not re-run a version it has
  recorded, so editing one in place leaves already-migrated databases permanently diverged
  from freshly migrated ones. Reviewers treat an edit to a released file as a blocker.
- **Migrations must be backward-compatible with the previous binary**, because the binary
  is what can be rolled back. Drop a column in the release *after* the one that stopped
  reading it; the two-step is the price of a one-way schema.
- `just migrate-up` stays, and now means only "apply pending migrations to a database no
  binary is driving" — a local stack, a scratch database, an integration run. It shells out
  to the external `refinery` CLI, which developers install and production does not have.

**Accepted ceiling**: this decision is calibrated for a service whose schema is one table
and whose deploys are small. It has never been tested by a migration large enough to make
the boot-time window hurt, so the "slow migration is downtime" consequence above is
reasoned rather than measured, and the first genuinely large table will be the first real
test. Nothing here enforces the backward-compatibility rule either — no gate reads the SQL,
so it rests on review, which is the part of this ADR most likely to rot. The advisory lock
is exercised by an integration test that starts four concurrent runs against a live
database. Central CI runs the integration tests against a native Postgres, so that test guards
the pipeline as well as anyone who runs the full suite. Upgrade path: if
the absence of a rollback becomes a real cost rather than a theoretical one, the honest
fixes are to replace `refinery` with an engine that has down migrations — `sqlx::migrate`
is the closest golden-path-compatible option — or to keep paired up/down files behind a
small hand-rolled runner. Both are a change to `ARCHITECTURE.md` § Database Access and a
rewrite of the existing migration history, not a config flag, and neither should be
attempted to fix one bad afternoon.
