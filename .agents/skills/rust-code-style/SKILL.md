---
name: rust-code-style
description: >
  Rust code style, naming conventions, module organization, API design, and Clippy
  configuration. Use when writing or reviewing Rust code, designing APIs, organizing
  modules, or configuring lints. Trigger on "Rust style", "Rust naming", "Rust API",
  "Rust module", "Clippy", "Rust conventions", "Rust code review", "Rust lint",
  "cargo clippy", "Rust design", "trait design", "Rust imports", "Rust struct",
  "derive", "pub(crate)", or "Rust documentation".
---

# Rust Code Style

Based on the Rust API Guidelines, Clippy pedantic lints, and community best practices.

## Naming Conventions (RFC 430)

| Item | Convention | Example |
|------|-----------|---------|
| Crates | `snake_case` | `my_crate` |
| Modules | `snake_case` | `network_client` |
| Types (structs, enums, traits) | `CamelCase` | `HttpClient`, `ParseError` |
| Functions, methods | `snake_case` | `fetch_data`, `is_valid` |
| Local variables | `snake_case` | `retry_count` |
| Constants | `SCREAMING_SNAKE_CASE` | `MAX_RETRIES` |
| Statics | `SCREAMING_SNAKE_CASE` | `DEFAULT_TIMEOUT` |
| Type parameters | Single uppercase or short `CamelCase` | `T`, `K`, `V`, `Idx` |
| Lifetimes | Short lowercase | `'a`, `'ctx`, `'de` |
| Feature flags | `kebab-case` | `serde-support` |

### Conversion Methods

Follow the standard naming for type conversions:

| Prefix | Cost | Ownership | Example |
|--------|------|-----------|---------|
| `as_` | Free | Borrows `&self` | `as_str()`, `as_bytes()` |
| `to_` | Expensive | Borrows `&self` | `to_string()`, `to_vec()` |
| `into_` | Variable | Consumes `self` | `into_inner()`, `into_bytes()` |
| `from_` | Variable | Static constructor | `from_str()`, `from_parts()` |
| `try_` | Fallible | Any | `try_from()`, `try_into()` |

### Iterator Methods

| Method | Returns | Ownership |
|--------|---------|-----------|
| `iter()` | `Iterator<Item = &T>` | Borrows |
| `iter_mut()` | `Iterator<Item = &mut T>` | Mutably borrows |
| `into_iter()` | `Iterator<Item = T>` | Consumes |

### Getter/Setter Naming

```rust
// Correct — no get_ prefix for getters
impl Config {
    fn port(&self) -> u16 { self.port }
    fn set_port(&mut self, port: u16) { self.port = port; }
}

// Wrong
impl Config {
    fn get_port(&self) -> u16 { self.port }
}
```

### Predicate Methods

Boolean-returning methods use `is_`, `has_`, or `can_` prefix:

```rust
fn is_empty(&self) -> bool;
fn has_permissions(&self, perm: Permissions) -> bool;
fn can_execute(&self) -> bool;
```

## Module Organization

### File Structure

Prefer file-per-module over `mod.rs` (Rust 2018+ edition):

```
src/
├── lib.rs           # Crate root — pub mod declarations + re-exports
├── config.rs        # Module file (not config/mod.rs)
├── server.rs
├── client/          # Sub-module directory (only when needed)
│   ├── http.rs
│   └── grpc.rs
└── error.rs         # Centralized error types
```

### Visibility

```rust
// Prefer minimum visibility
pub struct Server { ... }         // Part of public API
pub(crate) fn internal_helper();  // Crate-internal only
fn private_fn();                  // Module-private (default)

// Never pub fields without justification
pub struct Config {
    port: u16,                    // Private — use getter/setter
}
```

### Re-exports and Prelude

```rust
// lib.rs — re-export commonly used types at crate root
pub use config::Config;
pub use error::{Error, Result};
pub use server::Server;

// Optional prelude for convenience
pub mod prelude {
    pub use crate::{Config, Error, Result, Server};
}
```

## Imports

### Ordering

Group imports with blank lines between groups:

```rust
// 1. Standard library
use std::collections::HashMap;
use std::sync::Arc;

// 2. External crates
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

// 3. Crate-internal
use crate::config::Config;
use crate::error::Result;

// 4. Self (current module)
use self::handler::RequestHandler;
```

### Rules

- **No glob imports** except in preludes, tests, and derive macros
- **Import types directly**, not via module path: `use std::collections::HashMap` not `std::collections::HashMap::new()`
- **Group related imports** with braces: `use std::io::{self, Read, Write}`

## Structs and Enums

### Derive Order

Follow a consistent derive order:

```rust
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ResourceId(String);
```

Standard order: `Debug` > `Clone` > `Copy` > `PartialEq` > `Eq` > `PartialOrd` > `Ord` > `Hash` > `Default` > `Serialize` > `Deserialize`

### Builder Pattern

Use for structs with more than 3 fields or optional configuration:

```rust
pub struct ServerConfig {
    host: String,
    port: u16,
    max_connections: usize,
    timeout: Duration,
    tls: Option<TlsConfig>,
}

impl ServerConfig {
    pub fn builder() -> ServerConfigBuilder {
        ServerConfigBuilder::default()
    }
}

pub struct ServerConfigBuilder {
    host: String,
    port: u16,
    max_connections: usize,
    timeout: Duration,
    tls: Option<TlsConfig>,
}

impl ServerConfigBuilder {
    pub fn host(mut self, host: impl Into<String>) -> Self {
        self.host = host.into();
        self
    }

    pub fn port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    pub fn build(self) -> ServerConfig {
        ServerConfig {
            host: self.host,
            port: self.port,
            max_connections: self.max_connections,
            timeout: self.timeout,
            tls: self.tls,
        }
    }
}
```

For simple cases, use the `derive_builder` or `typed-builder` crate.

### Non-Exhaustive

Mark public enums and structs as `#[non_exhaustive]` to allow future additions:

```rust
#[derive(Debug)]
#[non_exhaustive]
pub enum StorageError {
    NotFound { key: String },
    PermissionDenied,
    ConnectionLost,
}

#[derive(Debug)]
#[non_exhaustive]
pub struct Metadata {
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}
```

### Newtype Pattern

Wrap primitive types to add type safety and domain meaning:

```rust
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UserId(String);

impl UserId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

// Now these can't be accidentally swapped:
fn assign_role(user: UserId, role: RoleId) { ... }
```

## Trait Design

### Common Traits

Always implement these traits when applicable:

| Trait | When |
|-------|------|
| `Debug` | Always — derive on all types |
| `Clone` | When copies are needed |
| `Display` | On all error types and user-facing types |
| `Default` | When a sensible default exists |
| `Send + Sync` | Ensure for types used across threads |
| `From<T>` | For infallible conversions |
| `TryFrom<T>` | For fallible conversions |

### Extension Traits

Add methods to external types without newtype:

```rust
pub trait StringExt {
    fn truncate_with_ellipsis(&self, max_len: usize) -> String;
}

impl StringExt for str {
    fn truncate_with_ellipsis(&self, max_len: usize) -> String {
        if self.len() <= max_len {
            self.to_string()
        } else {
            format!("{}...", &self[..max_len.saturating_sub(3)])
        }
    }
}
```

### Sealed Traits

Prevent external implementations of public traits:

```rust
mod private {
    pub trait Sealed {}
}

pub trait Storage: private::Sealed {
    fn get(&self, key: &str) -> Option<Vec<u8>>;
    fn set(&mut self, key: &str, value: Vec<u8>);
}

// Only types in this crate can implement Storage
impl private::Sealed for MemoryStorage {}
impl Storage for MemoryStorage { ... }
```

## Functions

### Parameter Design

```rust
// Accept borrowed types for read-only access
fn process(data: &[u8]) -> Result<Output> { ... }

// Use Into<T> for ergonomic string params
fn connect(host: impl Into<String>, port: u16) -> Result<Connection> { ... }

// Use AsRef<T> for path-like params
fn read_file(path: impl AsRef<Path>) -> Result<Vec<u8>> { ... }

// Return impl Trait for opaque iterator types
fn active_connections(&self) -> impl Iterator<Item = &Connection> {
    self.connections.iter().filter(|c| c.is_active())
}
```

### Guard Clauses

Early returns reduce nesting — happy path stays left-aligned:

```rust
fn process_request(req: &Request) -> Result<Response> {
    if !req.is_authenticated() {
        return Err(Error::Unauthorized);
    }

    if req.payload().is_empty() {
        return Err(Error::EmptyPayload);
    }

    let data = parse_payload(req.payload())?;
    let result = compute(data)?;
    Ok(Response::new(result))
}
```

## Documentation

### Doc Comment Structure

```rust
/// Creates a new connection pool with the given configuration.
///
/// The pool lazily initializes connections up to `max_size`. Connections
/// are recycled after `idle_timeout` of inactivity.
///
/// # Examples
///
/// ```
/// use my_crate::Pool;
///
/// let pool = Pool::new(Config::default());
/// let conn = pool.get().await?;
/// # Ok::<(), my_crate::Error>(())
/// ```
///
/// # Errors
///
/// Returns [`Error::InvalidConfig`] if `max_size` is zero.
///
/// # Panics
///
/// Panics if called outside a tokio runtime.
pub fn new(config: Config) -> Result<Self> { ... }
```

### Rules

- `///` for public items — always
- `//!` for module-level documentation in `lib.rs` or `mod.rs`
- Include `# Examples` with compilable code for all public functions
- Include `# Errors` section documenting when `Result::Err` is returned
- Include `# Panics` section if the function can panic
- Use `#![deny(missing_docs)]` in `lib.rs` for libraries
- Use `[`backtick links`]` to cross-reference types: `[`Config`]`

## Clippy Configuration

### Recommended Cargo.toml Lints

```toml
[lints.rust]
unsafe_code = "forbid"

[lints.clippy]
# Enable pedantic by default
pedantic = { level = "warn", priority = -1 }

# Common pedantic exceptions
module_name_repetitions = "allow"
must_use_candidate = "allow"
missing_errors_doc = "allow"
missing_panics_doc = "allow"

# Restriction lints — selective
unwrap_used = "warn"
expect_used = "warn"
panic = "warn"
todo = "warn"
unimplemented = "warn"
dbg_macro = "warn"
print_stdout = "warn"
print_stderr = "warn"
```

### Key Clippy Lints

| Lint | Why |
|------|-----|
| `clippy::pedantic` | Catches subtle issues, encourages idiomatic code |
| `clippy::unwrap_used` | Forces explicit error handling |
| `clippy::expect_used` | Forces explicit error handling |
| `clippy::panic` | Prevents panics in library code |
| `clippy::needless_pass_by_value` | Prefer borrowing over unnecessary moves |
| `clippy::large_enum_variant` | Warns about memory-inefficient enums |
| `clippy::redundant_closure` | Simplifies closures |

## Anti-Patterns

| Anti-pattern | Correct approach |
|-------------|-----------------|
| `.unwrap()` in production code | Use `?`, `.ok_or()`, or `match` |
| `.clone()` to satisfy borrow checker | Restructure ownership, use `Cow<T>`, or `Arc<T>` |
| `String` in function params | Accept `&str` or `impl Into<String>` |
| `Vec<T>` in function params | Accept `&[T]` for read-only |
| `Box<dyn Trait>` when static dispatch works | Use generics `fn foo<T: Trait>(t: T)` |
| `Arc<Mutex<T>>` everywhere | Prefer message passing or scoped access |
| `pub` on struct fields | Use getters/setters, expose only what's needed |
| Barrel re-exports (`pub use *`) | Explicit re-exports for clarity |
| `impl Default` duplicating `::new()` | Have `Default::default()` delegate to `new()` |
| Stringly-typed APIs | Use enums and newtypes |
| `match` with single arm | Use `if let` |
| `return` at end of function | Implicit return (expression-oriented) |

## Formatting

Use `rustfmt` with default settings. Add `.rustfmt.toml` only for:

```toml
# .rustfmt.toml — only deviations from defaults
edition = "2021"
max_width = 100
use_field_init_shorthand = true
```

Never disable `rustfmt` on entire files. Use `#[rustfmt::skip]` sparingly on specific items.
