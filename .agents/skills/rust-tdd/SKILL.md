---
name: rust-tdd
description: >
  Strict test-driven development in Rust — Red, Green, Refactor — adapted to this service's rules
  (hand-written fakes for ports, real Postgres and Valkey for adapters, no mocking framework).
  Never write production code without a failing test first. The
  `tdd-for-agents` skill covers working with an agent; this one covers the Rust mechanics.
when_to_use:
  - Before writing any function, method, module or crate
  - Before changing behaviour (a bug fix or a feature)
  - Before adding an enum variant, a public struct field, a route or an error variant
  - Whenever the question is "how do I implement X?" — the answer starts with "which test fails
    without X?"
---

# TDD in Rust

> **Golden rule:** if no test is failing right now, you may not write production code. If the
> suite is red, you may not refactor.

## 1. Red, Green, Refactor

**Red — write the failing test.**

- The smallest test that captures the next increment of behaviour — one acceptance criterion of
  the task at a time.
- It must fail **for the right reason**: an assertion, not a compile error. If it fails only because
  the code does not compile, add the minimal signature (a `todo!()` body) and run again.
- Run **only that test**: `cargo test <test_name>`. Read the failure message; it is your map. If it
  is unclear, sharpen the assertion.
- Quote the test name and the failing line: that is the "Red observed" in the PR's gate report.

**Green — the minimal implementation.**

- The least code that makes the test pass; returning a hard-coded value is fine if that is enough
  for this test. "Doing it right" belongs to Refactor, with the suite green.
- Run `cargo test`. **Every** test passes before you go on.

**Refactor — improve with the net in place.**

- With the suite green: extract, rename, remove duplication (rule of three), move code to its
  proper module and crate.
- Run `cargo test` after **each** change; if it goes red, revert.
- Keep a refactor in its own commit (`refactor:`), adding no behaviour. Then back to Red.

The Red is observed, not necessarily committed: it lives in the working tree, and the commit is the
Green (test plus implementation), so every commit leaves the suite green.

## 2. Where a test goes here

| What | Where | How |
|---|---|---|
| Domain logic in `portal-core` | `#[cfg(test)] mod tests` in the same file | Strictly test-driven; a hand-written fake for each port |
| An adapter in `portal-adapters` | `crates/portal-adapters/tests/` | Integration test against real Postgres or Valkey, written before the adapter |
| A handler or router | The binary crate's `tests/` | Call the router with a real or faked core; use the runtime's `testing` helper (see AGENTS.md) |
| Start-up and shutdown | The binary's `tests/serve.rs` | Spawns the real binary |
| A bug | Beside the code it concerns | The test that reproduces it comes first, then the fix |

**No database mocks**, and **no mocking framework**: a fake is a small struct that implements the
port trait. A test that counts calls to an internal method checks the implementation; assert on
behaviour you can observe.

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn returns_not_found_when_resource_is_absent() {
        let service = ResourceService::new(FakeRepo::empty());
        let err = service.get(ResourceId::new()).await.unwrap_err();
        assert!(matches!(err, Error::NotFound));
    }
}
```

## 3. Tools and what is forbidden

- `cargo test` always: unit, integration and doc tests. `#[tokio::test]` for async.
- `matches!` for assertions on enum variants.
- `rstest` (parametrised tests), `insta` (snapshots) and `proptest` (property tests) are **not**
  dependencies of this service. They are good tools, but adding one is a dependency decision
  (AGENTS.md § Doubt and escalation, row 6): ask before introducing it, and do not reach for it
  by default.
- **Forbidden in tests:** real network calls beyond the local Postgres and Valkey, a real
  `tokio::time::sleep` (use `tokio::time::pause()` or inject a clock), and the real `$HOME` or
  working directory (use a temporary directory).
- A parser that takes outside text or bytes deserves, beyond examples, a test that feeds it
  arbitrary and hostile input and asserts it never panics. A counter-example from a real bug
  becomes a named `#[test]` written **before** the fix.

## 4. Names

- `<verb>_<object>_<condition>`: `parses_empty_input_as_error`, `returns_conflict_on_stale_version`.
  No `test_` prefix; the attribute already says it.
- One behaviour per test. If you need an "and", write two.

## 5. Coverage, and when to stop

Do not chase a percentage; chase **covered behaviours**. Central CI nonetheless fails a PR whose
changed lines are under 80% covered, and there is no exclusion list: new code needs a test that
runs it. Stop adding tests when every relevant decision path has a named test, the documented edge
cases exist (empty, one, many, unicode, error) and you cannot write a new test that fails.

## 6. Checklist before the commit

- [ ] I wrote the test **before** the implementation, and saw it **fail**.
- [ ] `cargo test` is green, and `just gates` after the commit.
- [ ] A new parser has the hostile-input test of § 3.
- [ ] The commit keeps `feat:`/`fix:` (behaviour plus test) apart from `refactor:`.
- [ ] No test is `#[ignore]`d except one that needs a service central CI does not start, with its
  reason and a local recipe.

## 7. Forbidden anti-patterns

- Writing the tests **after** the code "to cover it".
- `#[ignore]` as "I'll fix it later": file a GitHub Project task and delete the test, or leave it red and stop.
- Mocking everything. Prefer a simple fake.
- Sleeping in tests.
- A test that validates the implementation instead of observable behaviour.
- Silencing a failing test with `assert!(true)` or by deleting the assertion. That is fraud.

## 8. When the test is hard to write

That is a design smell, not a testing problem. Does the function do **one thing**? Does it depend on
global state or I/O that should be injected through a trait or a parameter? Does it mix a decision
with an effect — separate the pure part (unit test) from the part that acts (integration test)? If you
are still stuck, **stop and ask the human**: it is a topic for discussion, not for improvisation.
