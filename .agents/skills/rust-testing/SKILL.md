---
name: rust-testing
description: >
  Rust testing patterns — unit tests, integration tests, doc tests, property-based
  testing, benchmarks, mocking, and CI configuration. Use when writing tests, setting
  up test infrastructure, choosing test strategies, or configuring CI for Rust projects.
  Trigger on "Rust test", "#[test]", "#[cfg(test)]", "cargo test", "proptest",
  "criterion", "benchmark", "cargo nextest", "Rust mock", "test helper", "Rust CI",
  "integration test", "doc test", "rstest", or "test fixture".
---

# Rust Testing

Based on The Rust Programming Language, Rust API Guidelines, and community best practices.

## Test Organization

### File Structure

```
src/
├── lib.rs
├── parser.rs           # Contains #[cfg(test)] mod tests { ... }
└── validator.rs        # Contains #[cfg(test)] mod tests { ... }
tests/
├── common/
│   └── mod.rs          # Shared test helpers (this path avoids being run as test)
├── integration_parse.rs    # Integration test — separate compilation unit
└── integration_validate.rs
benches/
└── parser_bench.rs     # Criterion benchmarks
```

### Unit Tests

Place unit tests in the same file as the code, inside `#[cfg(test)]`:

```rust
// src/parser.rs

pub fn parse_port(s: &str) -> Result<u16, ParseError> {
    let port: u16 = s.parse().map_err(|_| ParseError::InvalidPort(s.to_string()))?;
    if port == 0 {
        return Err(ParseError::PortZero);
    }
    Ok(port)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_port_valid() {
        assert_eq!(parse_port("8080").unwrap(), 8080);
    }

    #[test]
    fn test_parse_port_zero_rejected() {
        let err = parse_port("0").unwrap_err();
        assert!(matches!(err, ParseError::PortZero));
    }

    #[test]
    fn test_parse_port_non_numeric() {
        let err = parse_port("abc").unwrap_err();
        assert!(matches!(err, ParseError::InvalidPort(s) if s == "abc"));
    }

    #[test]
    fn test_parse_port_overflow() {
        assert!(parse_port("99999").is_err());
    }
}
```

### Test Naming

Use `test_<scenario>_<expected_behavior>`:

```rust
#[test]
fn test_empty_input_returns_default()
#[test]
fn test_invalid_utf8_returns_error()
#[test]
fn test_duplicate_key_overwrites_value()
```

### Integration Tests

Each file in `tests/` is a separate crate — tests the public API only:

```rust
// tests/integration_storage.rs
use my_crate::{Storage, Config};

mod common;

#[test]
fn test_roundtrip_store_and_retrieve() {
    let storage = common::setup_storage();
    storage.set("key", b"value".to_vec()).unwrap();

    let result = storage.get("key").unwrap();
    assert_eq!(result, b"value");
}

#[test]
fn test_get_missing_key_returns_not_found() {
    let storage = common::setup_storage();
    let err = storage.get("missing").unwrap_err();
    assert!(matches!(err, StorageError::NotFound(_)));
}
```

### Shared Test Helpers

```rust
// tests/common/mod.rs
use my_crate::{Storage, MemoryStorage, Config};

pub fn setup_storage() -> MemoryStorage {
    MemoryStorage::new(Config::default())
}

pub fn sample_data() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("key1", b"value1".to_vec()),
        ("key2", b"value2".to_vec()),
    ]
}
```

## Doc Tests

Runnable examples in documentation — doubles as both docs and tests:

```rust
/// Parses a duration string like "5s", "100ms", or "2m".
///
/// # Examples
///
/// ```
/// use my_crate::parse_duration;
///
/// let d = parse_duration("5s").unwrap();
/// assert_eq!(d, std::time::Duration::from_secs(5));
///
/// let d = parse_duration("100ms").unwrap();
/// assert_eq!(d, std::time::Duration::from_millis(100));
/// ```
///
/// # Errors
///
/// Returns `ParseError` for unrecognized formats:
///
/// ```
/// use my_crate::parse_duration;
///
/// assert!(parse_duration("invalid").is_err());
/// ```
pub fn parse_duration(s: &str) -> Result<Duration, ParseError> { ... }
```

### Special Doc Test Annotations

```rust
/// ```should_panic
/// my_crate::divide(1, 0);  // Panics on division by zero
/// ```

/// ```compile_fail
/// let x: u32 = "not a number";  // Type mismatch
/// ```

/// ```ignore
/// // This test requires a running database
/// let db = connect_to_prod().await;
/// ```

/// ```no_run
/// // Compiles but doesn't execute (e.g., starts a server)
/// my_crate::Server::new().run().await;
/// ```
```

### Hidden Lines

Use `# ` prefix to hide setup boilerplate in doc examples:

```rust
/// ```
/// # use my_crate::Config;
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let config = Config::from_file("app.toml")?;
/// assert!(config.port() > 0);
/// # Ok(())
/// # }
/// ```
```

## Assertion Patterns

### Descriptive Messages

Always include context in assertion messages:

```rust
#[test]
fn test_compute_total() {
    let items = vec![Item::new("A", 10), Item::new("B", 20)];
    let total = compute_total(&items);
    assert_eq!(total, 30, "total for items {items:?}");
}
```

### Pattern Matching with `matches!`

```rust
#[test]
fn test_error_variant() {
    let err = parse("bad input").unwrap_err();
    assert!(
        matches!(err, ParseError::InvalidSyntax { line, .. } if line == 1),
        "expected InvalidSyntax at line 1, got {err:?}"
    );
}
```

### Checking Error Types

```rust
#[test]
fn test_returns_not_found_error() {
    let result = store.get("missing");
    assert!(result.is_err());

    let err = result.unwrap_err();
    assert!(matches!(err, StorageError::NotFound(key) if key == "missing"));
}
```

### Float Comparison

```rust
#[test]
fn test_float_computation() {
    let result = compute_ratio(1.0, 3.0);
    assert!((result - 0.333).abs() < f64::EPSILON * 100.0,
        "expected ~0.333, got {result}");
}
```

## rstest — Fixtures and Parameterized Tests

### Fixtures

```rust
use rstest::*;

#[fixture]
fn config() -> Config {
    Config::builder()
        .port(8080)
        .host("localhost")
        .build()
}

#[fixture]
fn storage(config: Config) -> MemoryStorage {
    MemoryStorage::new(config)
}

#[rstest]
fn test_storage_starts_empty(storage: MemoryStorage) {
    assert_eq!(storage.len(), 0);
}
```

### Parameterized Tests

```rust
#[rstest]
#[case("8080", 8080)]
#[case("443", 443)]
#[case("0", 0)]  // Edge case
fn test_parse_port(#[case] input: &str, #[case] expected: u16) {
    assert_eq!(parse_port(input).unwrap(), expected);
}

#[rstest]
#[case("")]
#[case("abc")]
#[case("99999")]
#[case("-1")]
fn test_parse_port_invalid(#[case] input: &str) {
    assert!(parse_port(input).is_err(), "input: {input}");
}
```

## Property-Based Testing with proptest

Test invariants with randomly generated inputs instead of hand-picked examples:

### Basic Properties

```rust
use proptest::prelude::*;

proptest! {
    #[test]
    fn test_parse_roundtrip(port in 1u16..=65535) {
        let s = port.to_string();
        let parsed = parse_port(&s).unwrap();
        prop_assert_eq!(parsed, port);
    }

    #[test]
    fn test_serialize_deserialize_roundtrip(
        name in "[a-zA-Z][a-zA-Z0-9_]{0,30}",
        value in 0i64..1_000_000,
    ) {
        let item = Item::new(&name, value);
        let json = serde_json::to_string(&item).unwrap();
        let deserialized: Item = serde_json::from_str(&json).unwrap();
        prop_assert_eq!(item, deserialized);
    }
}
```

### Custom Strategies

```rust
fn valid_email() -> impl Strategy<Value = String> {
    ("[a-z]{1,10}", "[a-z]{1,10}", "com|org|net")
        .prop_map(|(user, domain, tld)| format!("{user}@{domain}.{tld}"))
}

proptest! {
    #[test]
    fn test_email_validation_accepts_valid(email in valid_email()) {
        prop_assert!(validate_email(&email).is_ok());
    }
}
```

### When to Use proptest

- Serialization/deserialization roundtrips
- Parser correctness (parse then format should equal original)
- Mathematical properties (commutativity, associativity)
- Data structure invariants (sorted after insert, size increases)
- Fuzzing-like coverage for edge cases

## Mocking

### Prefer Trait Abstractions Over Mock Frameworks

```rust
// Define trait for the dependency
pub trait Clock {
    fn now(&self) -> DateTime<Utc>;
}

// Production implementation
pub struct SystemClock;
impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> { Utc::now() }
}

// Test implementation
struct FakeClock(DateTime<Utc>);
impl Clock for FakeClock {
    fn now(&self) -> DateTime<Utc> { self.0 }
}

#[test]
fn test_token_expiry() {
    let clock = FakeClock(Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap());
    let token = Token::generate(&clock, Duration::hours(1));
    assert!(!token.is_expired(&clock));
}
```

### mockall When Needed

```rust
use mockall::automock;

#[automock]
pub trait Repository {
    fn find(&self, id: &str) -> Result<Record>;
    fn save(&self, record: &Record) -> Result<()>;
}

#[test]
fn test_service_processes_record() {
    let mut mock = MockRepository::new();
    mock.expect_find()
        .with(eq("123"))
        .times(1)
        .returning(|_| Ok(Record::new("123", "test")));

    let service = Service::new(mock);
    let result = service.process("123").unwrap();
    assert_eq!(result.name(), "test");
}
```

### Decision Rule

- **Simple dependency** → manual fake/stub (struct implementing trait)
- **Complex interaction verification** → `mockall`
- **HTTP client** → `wiremock` or `httpmock` with real HTTP
- **Database** → test against real DB (use testcontainers or in-memory SQLite)

## Benchmarks with Criterion

### Setup

```toml
# Cargo.toml
[dev-dependencies]
criterion = { version = "0.5", features = ["html_reports"] }

[[bench]]
name = "parser_bench"
harness = false
```

### Writing Benchmarks

```rust
// benches/parser_bench.rs
use criterion::{black_box, criterion_group, criterion_main, Criterion, BenchmarkId};
use my_crate::parse;

fn bench_parse_small(c: &mut Criterion) {
    let input = "key=value";
    c.bench_function("parse_small", |b| {
        b.iter(|| parse(black_box(input)))
    });
}

fn bench_parse_sizes(c: &mut Criterion) {
    let mut group = c.benchmark_group("parse_by_size");
    for size in [10, 100, 1000, 10000] {
        let input = "k=v&".repeat(size);
        group.bench_with_input(
            BenchmarkId::from_parameter(size),
            &input,
            |b, input| b.iter(|| parse(black_box(input))),
        );
    }
    group.finish();
}

criterion_group!(benches, bench_parse_small, bench_parse_sizes);
criterion_main!(benches);
```

### Running Benchmarks

```bash
cargo bench                    # Run all benchmarks
cargo bench -- parse           # Filter by name
cargo bench -- --save-baseline before  # Save baseline for comparison
# ... make changes ...
cargo bench -- --baseline before       # Compare against baseline
```

## cargo-nextest

Faster parallel test runner with better output:

```bash
# Install
cargo install cargo-nextest

# Run
cargo nextest run                    # All tests
cargo nextest run -p my_crate        # Specific package
cargo nextest run -- test_parse      # Filter by name
cargo nextest run --retries 2        # Retry flaky tests

# CI output
cargo nextest run --profile ci       # JUnit XML output
```

### Configuration

```toml
# .config/nextest.toml
[profile.default]
retries = 0
fail-fast = true

[profile.ci]
retries = 2
fail-fast = false
junit.path = "target/nextest/ci/junit.xml"
```

## Async Tests

### tokio::test

```rust
#[tokio::test]
async fn test_fetch_data() {
    let client = HttpClient::new();
    let result = client.get("https://api.example.com/data").await;
    assert!(result.is_ok());
}

// Multi-threaded runtime
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_concurrent_access() {
    // ...
}
```

### Time Control

```rust
#[tokio::test]
async fn test_timeout_triggers() {
    tokio::time::pause();  // Freeze time

    let result = tokio::time::timeout(
        Duration::from_secs(5),
        async { tokio::time::sleep(Duration::from_secs(10)).await },
    ).await;

    assert!(result.is_err(), "should have timed out");
}
```

### Async Test Helpers

```rust
async fn setup_test_server() -> (SocketAddr, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        serve(listener).await;
    });
    (addr, handle)
}

#[tokio::test]
async fn test_client_connects() {
    let (addr, _server) = setup_test_server().await;
    let client = Client::connect(addr).await.unwrap();
    assert!(client.is_connected());
}
```

## CI Configuration

### Recommended CI Steps

```yaml
# GitHub Actions example
jobs:
  test:
    steps:
      - uses: actions/checkout@v4
      - uses: dtolnay/rust-toolchain@stable
        with:
          components: clippy, rustfmt

      # Format check
      - run: cargo fmt --all --check

      # Lint
      - run: cargo clippy --all-targets --all-features -- -D warnings

      # Test
      - run: cargo nextest run --all-features

      # Doc tests (nextest doesn't run these)
      - run: cargo test --doc

      # Dependency audit
      - run: cargo install cargo-deny
      - run: cargo deny check
```

### Essential CI Commands

| Command | Purpose |
|---------|---------|
| `cargo fmt --all --check` | Verify formatting |
| `cargo clippy --all-targets --all-features -- -D warnings` | Lint with all features |
| `cargo test --all-features` | Run all tests |
| `cargo test --doc` | Run doc tests |
| `cargo deny check` | Audit dependencies (licenses, advisories) |
| `cargo nextest run` | Parallel test execution |

## Anti-Patterns

| Anti-pattern | Correct approach |
|-------------|-----------------|
| `#[test] fn test() { ... }` with no assertions | Every test must assert something |
| `unwrap()` without context in test name | Use descriptive test names + assertion messages |
| Testing private functions directly | Test through public API; refactor if needed |
| Single monolithic integration test | Break into focused tests per behavior |
| Sleeping in tests (`thread::sleep`) | Use `tokio::time::pause()` or condition variables |
| Hard-coded file paths in tests | Use `tempfile` crate or `env!("CARGO_MANIFEST_DIR")` |
| Ignoring flaky tests with `#[ignore]` | Fix the flakiness; use nextest retries as last resort |
| Mock everything | Prefer real implementations; mock only external I/O |
| No doc tests | All public API functions should have runnable examples |
| `assert!(x == y)` | Use `assert_eq!(x, y)` — better error messages |
