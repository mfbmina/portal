//! Pure domain models for `portal-core::gateway`.

use std::fmt;

use crate::Error;

const RESERVED_PATHS: [&str; 2] = ["/healthz", "/readyz"];

/// Standard HTTP methods supported by Portal v1 routing rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HttpMethod {
    /// HTTP `GET`.
    Get,
    /// HTTP `POST`.
    Post,
    /// HTTP `PUT`.
    Put,
    /// HTTP `PATCH`.
    Patch,
    /// HTTP `DELETE`.
    Delete,
    /// HTTP `HEAD`.
    Head,
    /// HTTP `OPTIONS`.
    Options,
}

impl HttpMethod {
    /// Parses a standard uppercase HTTP method name.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Validation`] if `raw` is not a supported uppercase verb.
    pub fn parse(raw: &str) -> Result<Self, Error> {
        match raw {
            "GET" => Ok(Self::Get),
            "POST" => Ok(Self::Post),
            "PUT" => Ok(Self::Put),
            "PATCH" => Ok(Self::Patch),
            "DELETE" => Ok(Self::Delete),
            "HEAD" => Ok(Self::Head),
            "OPTIONS" => Ok(Self::Options),
            other => Err(Error::Validation(format!(
                "unsupported HTTP method {other:?}"
            ))),
        }
    }

    /// Returns the canonical uppercase HTTP method string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
            Self::Head => "HEAD",
            Self::Options => "OPTIONS",
        }
    }
}

impl fmt::Display for HttpMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Path matcher for a routing rule.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PathPattern {
    /// Matches an exact literal request path (e.g. `"/v1/users"`).
    Exact(String),
    /// Wildcard `"*"` matching any incoming request path.
    Any,
}

impl PathPattern {
    /// Parses a path entry (`"*"` or a literal path starting with `/`).
    ///
    /// # Errors
    ///
    /// Returns [`Error::Validation`] for empty, relative, reserved, or unsafe paths.
    pub fn parse(raw: &str) -> Result<Self, Error> {
        if raw == "*" {
            return Ok(Self::Any);
        }
        validate_literal_path(raw, "rule path")?;
        if RESERVED_PATHS.contains(&raw) {
            return Err(Error::Validation(format!(
                "path {raw:?} is reserved for gateway health probes"
            )));
        }
        Ok(Self::Exact(raw.to_owned()))
    }
}

/// HTTP method matcher for a routing rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MethodPattern {
    /// Matches a specific HTTP method.
    Exact(HttpMethod),
    /// Wildcard `"*"` matching any supported HTTP method.
    Any,
}

impl MethodPattern {
    /// Parses a method entry (`"*"` or a standard uppercase HTTP verb).
    ///
    /// # Errors
    ///
    /// Returns [`Error::Validation`] if `raw` is neither `"*"` nor a supported verb.
    pub fn parse(raw: &str) -> Result<Self, Error> {
        if raw == "*" {
            return Ok(Self::Any);
        }
        Ok(Self::Exact(HttpMethod::parse(raw)?))
    }
}

/// Validated upstream base URL (`http://` or `https://`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamBaseUrl {
    raw: String,
    base_path: String,
}

impl UpstreamBaseUrl {
    /// Parses and validates an upstream `http://` or `https://` base URL.
    ///
    /// Rejects embedded credentials (`@`), query strings (`?`), fragments (`#`),
    /// control characters, backslashes, and empty hosts.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Validation`] if the URL is invalid.
    pub fn parse(raw: &str) -> Result<Self, Error> {
        let trimmed = raw.trim();
        let rest = trimmed
            .strip_prefix("http://")
            .or_else(|| trimmed.strip_prefix("https://"))
            .ok_or_else(|| {
                Error::Validation(format!(
                    "service url {trimmed:?} must start with http:// or https://"
                ))
            })?;

        if rest.contains('?')
            || rest.contains('#')
            || rest.contains('\\')
            || rest.chars().any(char::is_control)
        {
            return Err(Error::Validation(format!(
                "service url {trimmed:?} contains invalid characters"
            )));
        }

        let (authority, path_part) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, ""),
        };

        if authority.is_empty()
            || authority.contains('@')
            || authority.contains(char::is_whitespace)
        {
            return Err(Error::Validation(format!(
                "service url {trimmed:?} has an invalid authority"
            )));
        }

        let normalized_base = path_part.trim_end_matches('/').to_owned();
        if !normalized_base.is_empty() {
            validate_literal_path(&normalized_base, "service url base path")?;
        }
        let normalized_raw = trimmed.trim_end_matches('/').to_owned();
        Ok(Self {
            raw: normalized_raw,
            base_path: normalized_base,
        })
    }

    /// Returns the normalized base URL string without trailing slash.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// Joins `outbound_path` (which starts with `/`) onto any configured base path.
    #[must_use]
    pub fn join_path(&self, outbound_path: &str) -> String {
        if self.base_path.is_empty() {
            outbound_path.to_owned()
        } else {
            format!("{}{}", self.base_path, outbound_path)
        }
    }
}

/// Upstream service declaration (`services[]` in YAML).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceTarget {
    /// Unique service identifier referenced by `rules[].service`.
    pub name: String,
    /// Validated upstream base URL.
    pub url: UpstreamBaseUrl,
}

/// Optional target method and path overrides (`rules[].target` in YAML).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TargetOverride {
    /// Outbound HTTP method override; `None` preserves the incoming method.
    pub method: Option<HttpMethod>,
    /// Outbound path override; `None` preserves the incoming path.
    pub path: Option<String>,
}

impl TargetOverride {
    /// Builds a validated [`TargetOverride`] from optional raw strings.
    ///
    /// Empty strings (`""`) normalize to `None` (preserve incoming request value).
    ///
    /// # Errors
    ///
    /// Returns [`Error::Validation`] if a non-empty method or path is invalid.
    pub fn from_raw(method: Option<&str>, path: Option<&str>) -> Result<Self, Error> {
        let parsed_method = match method.map(str::trim).filter(|s| !s.is_empty()) {
            Some(m) => Some(HttpMethod::parse(m)?),
            None => None,
        };
        let parsed_path = match path.map(str::trim).filter(|s| !s.is_empty()) {
            Some(p) => {
                validate_literal_path(p, "target.path")?;
                Some(p.to_owned())
            }
            None => None,
        };
        Ok(Self {
            method: parsed_method,
            path: parsed_path,
        })
    }
}

/// Declarative routing rule (`rules[]` in YAML).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutingRule {
    /// Mandatory unique rule name.
    pub name: String,
    /// Normalized path patterns (defaults to `[PathPattern::Any]` when omitted/empty).
    pub paths: Vec<PathPattern>,
    /// Normalized method patterns (defaults to `[MethodPattern::Any]` when omitted/empty).
    pub methods: Vec<MethodPattern>,
    /// Target service name (must exist in `services`).
    pub service: String,
    /// Optional outbound method/path overrides.
    pub target: TargetOverride,
}

/// Raw validated gateway configuration loaded from a [`RouteConfigSource`](super::ports::RouteConfigSource).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayConfig {
    /// Declared upstream services.
    pub services: Vec<ServiceTarget>,
    /// Declared routing rules.
    pub rules: Vec<RoutingRule>,
}

/// Outcome when matching an incoming request against [`RoutingTable`](super::RoutingTable).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTarget {
    /// Matched rule name (bounded label for telemetry).
    pub rule_name: String,
    /// Matched service name (bounded label for telemetry).
    pub service_name: String,
    /// Outbound HTTP method after applying `target.method`.
    pub method: HttpMethod,
    /// Upstream base URL.
    pub upstream_base_url: UpstreamBaseUrl,
    /// Outbound path (joined with any `service.url` base path).
    pub upstream_path: String,
}

/// Typed match failure returned by [`RoutingTable::match_request`](super::RoutingTable::match_request).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteMatchError {
    /// Incoming path contains unsafe traversal, control chars, or authority-confusion sequences.
    BadRequest,
    /// No rule matched the incoming path.
    NotFound,
    /// Exact path matched at least one rule, but none allowed the incoming method.
    MethodNotAllowed {
        /// Allowed HTTP methods for the matched path (for RFC 9110 `Allow` header).
        allow: Vec<HttpMethod>,
    },
}

/// Validates a literal HTTP path against control chars, query/fragment injection,
/// authority confusion, and encoded/matrix path traversal sequences.
///
/// # Errors
///
/// Returns [`Error::Validation`] if `path` is malformed or unsafe.
pub(crate) fn validate_literal_path(path: &str, field: &str) -> Result<(), Error> {
    if !path.starts_with('/') {
        return Err(Error::Validation(format!(
            "{field} {path:?} must start with '/'"
        )));
    }
    if path.contains('?')
        || path.contains('#')
        || path.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(Error::Validation(format!(
            "{field} {path:?} must not contain query, fragment, whitespace, or control characters"
        )));
    }
    if is_unsafe_path(path) {
        return Err(Error::Validation(format!(
            "{field} {path:?} contains unsafe traversal or authority sequences"
        )));
    }
    Ok(())
}

fn is_unsafe_path(path: &str) -> bool {
    if path.starts_with("//") || path.contains('\\') {
        return true;
    }
    let lower = path.to_ascii_lowercase();
    if lower.contains("%2e") || lower.contains("%2f") || lower.contains("%5c") {
        return true;
    }
    path.split('/')
        .any(|seg| matches!(seg.split(';').next(), Some("..")))
}
