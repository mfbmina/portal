---
name: tdd-for-agents
description: >
  Test-Driven Development adapted for working with AI code agents. Teaches the
  Red-Green-Refactor cycle with agents, Double Loop TDD, assertion patterns, and
  practical workflows for writing tests first and letting the agent implement.
  Trigger on "TDD", "test-driven", "test first", "red green refactor", "escrever
  testes primeiro", "write tests first", "desenvolvimento orientado a testes",
  "test-driven development", or "TDD with agent".
---

# TDD for Code Agents

Test-Driven Development adapted for working with AI coding agents. The core insight: **tests are the perfect specification for agents** — they provide clear, verifiable targets that guide implementation toward correct behavior.

## When This Skill Activates

Activate when the user wants to develop code using TDD principles with a code agent. This applies to any language (Rust, Go, TypeScript, Python, etc.) and any kind of functionality (business logic, parsers, APIs, data structures).

## The Agent TDD Workflow

The classic Red-Green-Refactor cycle adapts naturally to human+agent collaboration:

```
Human writes failing test (RED)
  → Commit the test
    → Agent implements until test passes (GREEN)
      → Commit the implementation
        → Human + Agent refactor together (REFACTOR)
          → Commit the refactored code
            → Repeat
```

### Why This Works

- **Tests as specification** — The failing test is an unambiguous spec. No room for misinterpretation.
- **Small verifiable steps** — Each cycle produces a working increment you can verify.
- **Regression safety** — Every behavior has a test before it has implementation.
- **Agent constraint** — The test bounds what the agent can do. It can't over-engineer or drift off-target.

## Step 1: Describe the Behavior

Before writing any test, state what you want in plain language. This is the human's job — the agent can help refine, but the intent comes from you.

**Good behavior descriptions:**

```
"A function that parses a port number from a string.
 Valid ports are 1-65535. Empty strings, non-numeric input,
 and zero should return an error."
```

```
"An HTTP handler that returns 404 when the resource doesn't exist,
 400 when the request body is invalid JSON, and 201 on success."
```

**Bad behavior descriptions:**

```
"A port parser"               → Too vague. What are the edge cases?
"Make the API work"           → No observable behavior defined.
```

## Step 2: Write the Failing Test (RED)

Write the **simplest test** that captures one behavior. The test MUST fail before any implementation exists.

### Rust Example

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_port_valid() {
        assert_eq!(parse_port("8080"), Ok(8080));
    }
}
```

At this point, `parse_port` doesn't exist yet — the code won't compile. That's correct. **A compilation failure counts as RED.**

### Go Example

```go
func TestParsePort_Valid(t *testing.T) {
    got, err := ParsePort("8080")
    if err != nil {
        t.Fatalf("ParsePort(%q) unexpected error: %v", "8080", err)
    }
    if got != 8080 {
        t.Errorf("ParsePort(%q) = %d, want %d", "8080", got, 8080)
    }
}
```

### TypeScript Example

```typescript
import { describe, it, expect } from 'vitest';
import { parsePort } from './parser';

describe('parsePort', () => {
  it('parses valid port number', () => {
    expect(parsePort('8080')).toBe(8080);
  });
});
```

### Rules for RED

1. **One behavior per test** — Don't test happy path + error cases in the same test
2. **Descriptive names** — `test_parse_port_zero_rejected` not `test_parse_port_2`
3. **Include context in assertions** — `assert_eq!(got, want, "input: {input}")` not bare `assert_eq!`
4. **Commit the failing test** — This records the spec in version control before implementation

## Step 3: Ask the Agent to Implement (GREEN)

Now tell the agent to make the test pass. Be explicit:

**Good prompts to the agent:**

```
"Implement parse_port so the test passes. Write the minimum code needed."
```

```
"Make this test green. Don't add extra functionality beyond what the test requires."
```

**Bad prompts:**

```
"Write a complete port parser with all edge cases."
→ This skips the TDD cycle — you lose the incremental safety.
```

```
"Implement this and also add validation, logging, and error handling."
→ Too many things at once. One test, one behavior.
```

### What to Verify at GREEN

1. **Run the tests** — Confirm they actually pass
2. **Check for over-engineering** — Did the agent add code beyond what the test requires?
3. **Commit** — Lock in the passing state before moving on

## Step 4: Refactor (REFACTOR)

With a green test suite as your safety net, improve the code:

- Remove duplication
- Improve naming
- Extract functions/types
- Simplify logic

The agent can help here, but **run tests after every change**. If a test breaks during refactoring, you introduced a bug — revert and try again.

### Refactoring Prompts

```
"The tests are green. Refactor parse_port to be more idiomatic. Keep all tests passing."
```

```
"Extract the validation logic into a separate function. Tests must still pass."
```

## Step 5: Add the Next Test and Repeat

Now add the next behavior — one test at a time:

```rust
#[test]
fn test_parse_port_zero_rejected() {
    assert!(parse_port("0").is_err());
}

#[test]
fn test_parse_port_non_numeric() {
    assert!(parse_port("abc").is_err());
}

#[test]
fn test_parse_port_overflow() {
    assert!(parse_port("99999").is_err());
}
```

Each test follows the same cycle: RED → commit → GREEN → commit → REFACTOR → commit.

## Double Loop TDD

For larger features, use two nested loops:

```
Outer Loop: Acceptance Test (human-defined, end-to-end)
  ┌─────────────────────────────────────────────────┐
  │ Write failing acceptance test                    │
  │   ┌───────────────────────────────────────┐     │
  │   │ Inner Loop: Unit Tests (agent-driven) │     │
  │   │   RED → GREEN → REFACTOR              │     │
  │   │   RED → GREEN → REFACTOR              │     │
  │   │   RED → GREEN → REFACTOR              │     │
  │   └───────────────────────────────────────┘     │
  │ Acceptance test passes                          │
  │ REFACTOR                                        │
  └─────────────────────────────────────────────────┘
```

### Example: Building an HTTP API

**Outer loop** (acceptance test):

```rust
#[tokio::test]
async fn test_create_user_endpoint() {
    let app = spawn_app().await;
    let response = app.post("/users")
        .json(&json!({"name": "Alice", "email": "alice@example.com"}))
        .send().await;

    assert_eq!(response.status(), 201);
    let body: User = response.json().await;
    assert_eq!(body.name, "Alice");
}
```

This fails — nothing is implemented yet. Now use the **inner loop** to build each piece:

1. Unit test for `User` struct validation → implement → refactor
2. Unit test for `UserRepository::save` → implement → refactor
3. Unit test for `CreateUserHandler` → implement → refactor
4. Wire everything together → acceptance test passes
5. Refactor the full feature

## Spec-Driven Development + TDD

Combine natural language specs with executable tests:

| Layer | Who Writes | Purpose |
|-------|-----------|---------|
| **Spec** (natural language) | Human | Define WHAT to build and WHY |
| **Acceptance tests** | Human | Verify the spec is satisfied |
| **Unit tests** | Human + Agent | Verify each component |
| **Implementation** | Agent | Make tests pass |

### Practical Example

**Spec:**
> "We need a rate limiter that allows N requests per window.
> It should use a sliding window algorithm, return remaining quota
> in headers, and return 429 when exceeded."

**Acceptance test (from spec):**

```rust
#[test]
fn test_rate_limiter_allows_within_limit() { ... }

#[test]
fn test_rate_limiter_rejects_over_limit() { ... }

#[test]
fn test_rate_limiter_resets_after_window() { ... }

#[test]
fn test_rate_limiter_returns_remaining_in_headers() { ... }
```

**Then TDD the inner components one test at a time.**

## Assertion Patterns

### Arrange-Act-Assert (AAA)

Every test follows this structure:

```rust
#[test]
fn test_transfer_reduces_source_balance() {
    // Arrange — set up the preconditions
    let mut source = Account::new(1000);
    let mut target = Account::new(0);

    // Act — perform the action under test
    source.transfer(&mut target, 300).unwrap();

    // Assert — verify the outcome
    assert_eq!(source.balance(), 700, "source balance after transfer of 300");
    assert_eq!(target.balance(), 300, "target balance after transfer of 300");
}
```

### One Concept Per Test

```rust
// Good — each test verifies one thing
#[test]
fn test_transfer_reduces_source_balance() { ... }

#[test]
fn test_transfer_increases_target_balance() { ... }

#[test]
fn test_transfer_insufficient_funds_returns_error() { ... }

// Bad — tests everything at once
#[test]
fn test_transfer() {
    // 50 lines testing happy path, errors, edge cases...
}
```

### Descriptive Failure Messages

When a test fails, the message alone should tell you what went wrong:

```rust
// Good
assert_eq!(
    parse_port(input),
    expected,
    "parse_port({input:?}) should return {expected:?}"
);

// Bad
assert_eq!(parse_port(input), expected);  // Failure: 8080 != 0 — what input?
```

## When NOT to Use TDD

TDD is powerful but not universal. Skip it for:

| Situation | Better approach |
|-----------|----------------|
| **Exploratory spikes** | Write throwaway code first, then TDD the real thing |
| **UI layout/visual** | Visual regression tests, snapshot tests, Storybook |
| **Configuration/glue code** | Integration tests at a higher level |
| **Learning a new API** | Experiment in a scratch file, then TDD when you understand |
| **One-off scripts** | Just write it — cost of TDD exceeds benefit |

Kent Beck: *"If you don't know what to type, spike first. Then throw it away and TDD the real thing."*

## Anti-Patterns with Agents

| Anti-pattern | Why it's bad | Correct approach |
|-------------|-------------|-----------------|
| Ask agent for code without tests | No verification, no spec, no safety net | Write test first, then ask agent to implement |
| Accept implementation without running tests | Agent may have introduced bugs | Always run tests after agent writes code |
| Let agent write tests AND implementation | Tests may be designed to pass, not to verify | Human writes tests (the spec), agent implements |
| Test implementation details | Tests break on every refactor | Test observable behavior through public API |
| One giant test for everything | Can't isolate failures | One behavior per test |
| Skip the commit between RED and GREEN | Lose the ability to diff test vs implementation | Commit at each phase boundary |
| Mock everything | Tests pass but system doesn't work | Prefer real implementations; mock only external I/O |
| Skip REFACTOR phase | Technical debt accumulates | Refactor with green tests as safety net |

## The Test Pyramid with Agents

```
        /  E2E   \        Human writes — few, validate full flows
       /----------\
      / Integration \      Human + Agent — verify component interactions
     /--------------\
    /    Unit Tests   \    Agent implements — many, fast, isolated
   /------------------\
```

- **Unit tests**: Agent can help write many of these once you establish the pattern
- **Integration tests**: Human defines the boundaries, agent implements the wiring
- **E2E tests**: Human-driven — these capture the acceptance criteria from the spec

## Quick Reference

```
1. Describe behavior (human)
2. Write ONE failing test (human) → commit
3. Run test — confirm RED
4. Ask agent: "make this test pass, minimum code" → GREEN
5. Run tests — confirm GREEN → commit
6. Refactor with agent → tests still GREEN → commit
7. Go to step 2 with next behavior
```

**Mantra**: Red → Commit → Green → Commit → Refactor → Commit → Repeat.
