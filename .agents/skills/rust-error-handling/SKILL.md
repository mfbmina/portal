---
name: rust-error-handling
description: >
  Rust error handling patterns — Result, Option, thiserror, anyhow, error design,
  panic discipline, and logging with tracing. Use when handling errors, designing
  error types, choosing between thiserror/anyhow, wrapping errors, or configuring
  panic behavior. Trigger on "Rust error", "Result", "Option", "thiserror", "anyhow",
  "snafu", "unwrap", "expect", "panic", "error handling", "error type", "error enum",
  "bail", "context", "map_err", "Rust tracing", or "error boundary".
---

# Rust Error Handling

Based on Rust API Guidelines, thiserror/anyhow documentation, and community best practices.

## Golden Rule

- `Result<T, E>` for **recoverable** failures (I/O, network, validation, parsing)
- `panic!` only for **programmer bugs** (violated invariants, unreachable states)

```rust
// Correct — recoverable
fn parse_config(path: &Path) -> Result<Config, ConfigError> { ... }

// Correct — invariant violation (bug)
fn index_checked(slice: &[u8], idx: usize) -> u8 {
    assert!(idx < slice.len(), "index {idx} out of bounds for len {}", slice.len());
    slice[idx]
}
```

## Crate Selection

| Crate | Use when | Pattern |
|-------|----------|---------|
| **thiserror** | Writing a **library** — callers need typed errors to match on | Derive `Error` on enums |
| **anyhow** | Writing a **binary/app** — errors are logged, not matched | `anyhow::Result`, `.context()` |
| **snafu** | Need **backtraces per variant** or **selector pattern** | More verbose, more powerful |
| **std only** | Minimal deps, simple error types | Manual `impl Display + Error` |

### Decision Flowchart

```
Is the code a library consumed by others?
├── Yes → thiserror (typed enum errors)
└── No → Is it a binary/CLI/server?
    ├── Yes → anyhow (ergonomic context chaining)
    └── No → std Error impl (minimal)
```

## thiserror Patterns (Libraries)

### Basic Error Enum

```rust
use thiserror::Error;

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum StorageError {
    #[error("key not found: {key}")]
    NotFound { key: String },

    #[error("permission denied for bucket {bucket}")]
    PermissionDenied { bucket: String },

    #[error("connection lost")]
    ConnectionLost,

    #[error("serialization failed")]
    Serialization(#[from] serde_json::Error),

    #[error("I/O error")]
    Io(#[from] std::io::Error),
}
```

### Rules

- Always `#[non_exhaustive]` on public error enums — allows adding variants without breaking
- Use `#[from]` for automatic `From<T>` conversion from source errors
- Use `#[source]` when you need to rename the field:
  ```rust
  #[error("database query failed")]
  Query {
      #[source]
      cause: sqlx::Error,
      query: String,
  },
  ```
- `Display` messages should be **human-readable**, lowercase, no trailing period
- Include relevant context in variant fields (key, path, query)

### Type Alias

Define a crate-level `Result` alias:

```rust
pub type Result<T> = std::result::Result<T, StorageError>;
```

## anyhow Patterns (Binaries)

### Basic Usage

```rust
use anyhow::{Context, Result, bail, ensure};

fn load_config(path: &Path) -> Result<Config> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read config from {}", path.display()))?;

    let config: Config = toml::from_str(&content)
        .context("failed to parse config as TOML")?;

    ensure!(config.port > 0, "port must be positive, got {}", config.port);

    Ok(config)
}
```

### Key Functions

| Function | Use |
|----------|-----|
| `.context("msg")` | Add static context to any error |
| `.with_context(\|\| format!(...))` | Add dynamic context (lazy evaluation) |
| `bail!("msg")` | Return early with an error |
| `ensure!(cond, "msg")` | Return error if condition is false |
| `anyhow!("msg")` | Create an ad-hoc error |

### Converting Between anyhow and thiserror

At application boundaries, convert typed errors to anyhow:

```rust
// In library code (thiserror)
pub fn query(id: &str) -> Result<Record, DatabaseError> { ... }

// In application code (anyhow)
fn handle_request(id: &str) -> anyhow::Result<Response> {
    let record = db::query(id)
        .context("failed to fetch record")?;
    Ok(Response::from(record))
}
```

## The `?` Operator

Always prefer `?` over `match` or `.unwrap()` for propagating errors:

```rust
// Correct — clean error propagation
fn read_data(path: &Path) -> Result<Data> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let data = serde_json::from_reader(reader)?;
    Ok(data)
}

// Wrong — verbose and noisy
fn read_data(path: &Path) -> Result<Data> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) => return Err(e.into()),
    };
    // ...
}
```

### Custom Conversion with `map_err`

```rust
fn parse_port(s: &str) -> Result<u16, ConfigError> {
    s.parse::<u16>()
        .map_err(|e| ConfigError::InvalidPort {
            value: s.to_string(),
            source: e,
        })
}
```

## Option Handling

### Converting Option to Result

```rust
// .ok_or() for static error
let user = users.get(id).ok_or(Error::NotFound { id: id.clone() })?;

// .ok_or_else() for expensive error construction
let config = cache.get(key).ok_or_else(|| {
    Error::CacheMiss { key: key.to_string(), timestamp: Utc::now() }
})?;
```

### Option Combinators

```rust
// Prefer combinators over match
let port: u16 = env::var("PORT")
    .ok()
    .and_then(|s| s.parse().ok())
    .unwrap_or(8080);

// Chaining with ?
fn find_user_email(id: UserId) -> Result<String> {
    let user = repo.find(id).context("user not found")?;
    let email = user.email.ok_or(Error::NoEmail { user_id: id })?;
    Ok(email)
}
```

### Never Use

```rust
// Wrong — panics on None
let value = map.get("key").unwrap();

// Wrong — silent default that hides bugs
let value = map.get("key").unwrap_or(&default);  // Only if default is truly correct
```

## Error Design Principles

### Domain Errors at Boundaries

Convert external errors into domain-specific errors at module boundaries:

```rust
// storage/error.rs — domain errors
#[derive(Debug, Error)]
pub enum StorageError {
    #[error("item not found: {0}")]
    NotFound(String),

    #[error("storage unavailable")]
    Unavailable(#[source] Box<dyn std::error::Error + Send + Sync>),
}

// storage/postgres.rs — convert at boundary
impl PostgresStore {
    pub fn get(&self, key: &str) -> Result<Item, StorageError> {
        self.client.query_one(SQL, &[&key])
            .map_err(|e| match e {
                sqlx::Error::RowNotFound => StorageError::NotFound(key.to_string()),
                other => StorageError::Unavailable(Box::new(other)),
            })?
            .try_into()
    }
}
```

### Error Message Quality

```rust
// Good — specific, actionable
#[error("failed to bind to {host}:{port}")]
BindFailed { host: String, port: u16, #[source] cause: io::Error },

// Bad — vague
#[error("server error")]
ServerError,

// Bad — exposes internals
#[error("sqlx::Error: {0}")]
Database(sqlx::Error),
```

### Display vs Debug

- `Display` — human-readable, for users/logs: `"failed to connect to database"`
- `Debug` — developer-readable, for debugging: includes all fields, source chain

## Panic Discipline

### Libraries MUST NOT Panic

```toml
# Cargo.toml — enforce in libraries
[lints.clippy]
unwrap_used = "deny"
expect_used = "deny"
panic = "deny"
```

### When Panic Is Acceptable

1. **Tests** — `unwrap()` and `expect()` are fine in test code
2. **Examples** — doc examples may use `unwrap()` for brevity
3. **Invariant violations** — truly impossible states (with comment explaining why)
4. **Setup/initialization** — `expect("critical resource must be available")`

```rust
// Acceptable — compile-time regex, can't fail
static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\d{4}-\d{2}-\d{2}$").expect("hardcoded regex is valid")
});
```

### FFI Boundaries

Use `catch_unwind` at FFI boundaries to prevent unwinding across language boundaries:

```rust
#[no_mangle]
pub extern "C" fn process(ptr: *const u8, len: usize) -> i32 {
    let result = std::panic::catch_unwind(|| {
        // ... Rust code that might panic
    });
    match result {
        Ok(Ok(())) => 0,
        Ok(Err(_)) => -1,
        Err(_) => -2,  // Panic caught
    }
}
```

## Logging with tracing

### Setup

```rust
use tracing::{info, warn, error, instrument};

#[instrument(skip(self), fields(request_id = %req.id))]
async fn handle_request(&self, req: Request) -> Result<Response> {
    info!("processing request");

    let result = self.service.process(&req).await
        .map_err(|e| {
            error!(error = %e, "service processing failed");
            e
        })?;

    Ok(Response::from(result))
}
```

### Rules

- `error!` — at boundaries where the error is **handled** (logged/returned to user)
- `warn!` — for degraded behavior (fallback used, retry needed)
- `info!` — for significant events (request received, connection established)
- `debug!` / `trace!` — for development diagnostics
- Use structured fields: `error!(key = %value, "message")` not string interpolation
- **Handle-once**: log OR propagate, never both

## Handle-Once Rule

An error should be handled (logged, returned to user, converted) at exactly one point:

```rust
// Correct — propagate with context, log at boundary
fn inner() -> Result<()> {
    do_thing().context("inner operation failed")?;  // Propagate
    Ok(())
}

fn boundary() {
    if let Err(e) = inner() {
        error!(error = ?e, "request failed");  // Log once at boundary
        // return error response to user
    }
}

// Wrong — log AND propagate
fn inner() -> Result<()> {
    if let Err(e) = do_thing() {
        error!("failed: {e}");   // Logged here...
        return Err(e.into());    // ...AND propagated (will be logged again)
    }
    Ok(())
}
```

## Anti-Patterns

| Anti-pattern | Correct approach |
|-------------|-----------------|
| `.unwrap()` in library code | `?` with proper error type |
| `panic!("error: {e}")` for recoverable errors | Return `Err(e)` |
| `Box<dyn Error>` as public error type | Use `thiserror` enum |
| String matching on error messages | `errors::Is` / `errors::As` / match on enum |
| Logging AND returning the same error | Handle once — log OR return |
| `unwrap_or_default()` hiding real errors | Explicit handling with `?` or `match` |
| Ignoring errors with `let _ = ...` | At minimum, log with `debug!` |
| `Result<(), String>` as error type | Define proper error enum |
| Catching panics as error handling | Use `Result<T, E>` from the start |
