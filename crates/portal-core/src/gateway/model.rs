//! Pure domain models for `portal-core::gateway`.

use std::collections::BTreeMap;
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
    /// Matches an auto-anchored regular expression (`^(?:...)$`) against the request path.
    Regex(String),
    /// Wildcard `"*"` matching any incoming request path.
    Any,
}

/// Host matcher for a routing rule.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum HostPattern {
    /// Matches an exact lowercase hostname (ignoring any incoming `:port`).
    Exact(String),
    /// Matches an auto-anchored regular expression (`^(?:...)$`) against the normalized host.
    Regex(String),
    /// Wildcard `"*"` matching any incoming host (including absent `Host` header).
    Any,
}

/// Header value matcher for a routing rule.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum HeaderValuePattern {
    /// Matches an exact literal header value.
    Exact(String),
    /// Matches an auto-anchored regular expression (`^(?:...)$`) against the header value.
    Regex(String),
}

impl HostPattern {
    /// Parses a host entry (`"*"` or a hostname without port, path, or whitespace).
    ///
    /// # Errors
    ///
    /// Returns [`Error::Validation`] if `raw` is empty or contains invalid characters.
    pub fn parse(raw: &str) -> Result<Self, Error> {
        let trimmed = raw.trim();
        if trimmed == "*" {
            return Ok(Self::Any);
        }
        if trimmed.is_empty()
            || trimmed.contains('/')
            || trimmed.contains('?')
            || trimmed.contains('#')
            || trimmed.contains('\\')
            || trimmed.contains('@')
            || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(Error::Validation(format!(
                "rule host {raw:?} is not a valid hostname"
            )));
        }
        let is_bracketed_ipv6 = trimmed.starts_with('[') && trimmed.ends_with(']');
        if !is_bracketed_ipv6 && trimmed.contains(':') {
            return Err(Error::Validation(format!(
                "rule host {raw:?} must not include a port"
            )));
        }
        Ok(Self::Exact(trimmed.to_ascii_lowercase()))
    }
}

/// Normalizes an incoming `Host` / `:authority` header value by stripping any `:port`
/// suffix and converting to ASCII lowercase.
#[must_use]
pub fn normalize_incoming_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let host_only = if let Some(rest) = trimmed.strip_prefix('[') {
        let end = rest.find(']')?;
        &trimmed[..=end + 1]
    } else {
        trimmed.split(':').next().unwrap_or(trimmed)
    };
    if host_only.is_empty() {
        return None;
    }
    Some(host_only.to_ascii_lowercase())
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

/// Wire transport protocol selected for an upstream service target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpstreamTransport {
    /// Standard HTTP/1.1 or ALPN-negotiated HTTP/2 over TLS (`http://`, `https://`).
    #[default]
    HttpAuto,
    /// Cleartext HTTP/2 with prior knowledge (`h2c://`, `grpc://`).
    H2c,
    /// Forced HTTP/2 over TLS (`grpcs://`).
    H2Tls,
}

/// Validated upstream base URL (`http://`, `https://`, `h2c://`, `grpc://`, or `grpcs://`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamBaseUrl {
    raw: String,
    base_path: String,
    transport: UpstreamTransport,
}

impl UpstreamBaseUrl {
    /// Parses and validates an upstream base URL (`http://`, `https://`, `h2c://`, `grpc://`, `grpcs://`).
    ///
    /// Normalizes `h2c://` and `grpc://` to `http://` wire origins with [`UpstreamTransport::H2c`],
    /// and `grpcs://` to `https://` wire origins with [`UpstreamTransport::H2Tls`].
    /// Rejects embedded credentials (`@`), query strings (`?`), fragments (`#`),
    /// control characters, backslashes, and empty hosts.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Validation`] if the URL is invalid.
    pub fn parse(raw: &str) -> Result<Self, Error> {
        let trimmed = raw.trim();
        let (transport, wire_scheme, rest) = if let Some(rest) = trimmed.strip_prefix("http://") {
            (UpstreamTransport::HttpAuto, "http://", rest)
        } else if let Some(rest) = trimmed.strip_prefix("https://") {
            (UpstreamTransport::HttpAuto, "https://", rest)
        } else if let Some(rest) = trimmed.strip_prefix("h2c://") {
            (UpstreamTransport::H2c, "http://", rest)
        } else if let Some(rest) = trimmed.strip_prefix("grpc://") {
            (UpstreamTransport::H2c, "http://", rest)
        } else if let Some(rest) = trimmed.strip_prefix("grpcs://") {
            (UpstreamTransport::H2Tls, "https://", rest)
        } else {
            return Err(Error::Validation(format!(
                "service url {trimmed:?} must start with http://, https://, h2c://, grpc://, or grpcs://"
            )));
        };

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
        let normalized_rest = rest.trim_end_matches('/');
        let normalized_raw = format!("{wire_scheme}{normalized_rest}");
        Ok(Self {
            raw: normalized_raw,
            base_path: normalized_base,
            transport,
        })
    }

    /// Returns the normalized wire base URL string without trailing slash.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// Returns the upstream wire transport selected by the URL scheme.
    #[must_use]
    pub const fn transport(&self) -> UpstreamTransport {
        self.transport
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

/// Default weight assigned to an upstream target when omitted.
pub const DEFAULT_TARGET_WEIGHT: u32 = 100;

/// Maximum allowed weight for an upstream target.
pub const MAX_TARGET_WEIGHT: u32 = 65_535;

/// Load-balancing algorithm used to select among a service's upstream targets.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum BalancerAlgorithm {
    /// Smooth weighted round-robin selection.
    #[default]
    RoundRobin,
    /// Weighted least-in-flight-requests selection.
    LeastRequests,
    /// Weighted pseudo-random selection.
    Random,
}

impl BalancerAlgorithm {
    /// Parses a load-balancing algorithm name (`"round_robin"`, `"least_requests"`, `"random"`).
    ///
    /// # Errors
    ///
    /// Returns [`Error::Validation`] if `raw` is not a supported algorithm.
    pub fn parse(raw: &str) -> Result<Self, Error> {
        match raw.trim() {
            "round_robin" => Ok(Self::RoundRobin),
            "least_requests" => Ok(Self::LeastRequests),
            "random" => Ok(Self::Random),
            other => Err(Error::Validation(format!(
                "unsupported balancer algorithm {other:?}"
            ))),
        }
    }
}

/// Validated upstream endpoint with a routing weight (`1..=65535`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceEndpoint {
    /// Validated upstream base URL.
    pub url: UpstreamBaseUrl,
    /// Relative selection weight (`1..=65535`, defaults to `100`).
    pub weight: u32,
}

impl ServiceEndpoint {
    /// Validates that `weight` is within `1..=65535`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Validation`] if `weight` is `0` or exceeds `65535`.
    pub fn validate_weight(weight: u32) -> Result<(), Error> {
        if weight == 0 || weight > MAX_TARGET_WEIGHT {
            return Err(Error::Validation(format!(
                "target weight {weight} must be between 1 and {MAX_TARGET_WEIGHT}"
            )));
        }
        Ok(())
    }

    /// Creates a validated [`ServiceEndpoint`] with `weight` in `1..=65535`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Validation`] if `weight` is `0` or exceeds `65535`.
    pub fn new(url: UpstreamBaseUrl, weight: u32) -> Result<Self, Error> {
        Self::validate_weight(weight)?;
        Ok(Self { url, weight })
    }

    /// Creates a [`ServiceEndpoint`] with the default weight (`100`).
    #[must_use]
    pub const fn with_default_weight(url: UpstreamBaseUrl) -> Self {
        Self {
            url,
            weight: DEFAULT_TARGET_WEIGHT,
        }
    }
}

/// Upstream service declaration (`services[]` in YAML).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceTarget {
    /// Unique service identifier referenced by `rules[].service`.
    pub name: String,
    /// Load-balancing algorithm across `targets`.
    pub balancer: BalancerAlgorithm,
    /// Non-empty list of weighted upstream endpoints.
    pub targets: Vec<ServiceEndpoint>,
    /// Default HTTP upgrade protocols allowed for rules targeting this service.
    pub upgrades: Vec<UpgradeProtocol>,
    /// Optional per-service timeout overrides in milliseconds (`connect`, `request`, `idle`).
    pub timeouts: ServiceTimeouts,
    /// Enables gRPC-Web (`application/grpc-web*`) translation for this service.
    pub grpc_web: bool,
}

/// Per-service timeout overrides in milliseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ServiceTimeouts {
    /// Upstream TCP/TLS connect timeout in milliseconds.
    pub connect: Option<u64>,
    /// Upstream response-header (TTFB) timeout in milliseconds.
    pub request: Option<u64>,
    /// Post-header stream/tunnel inactivity timeout in milliseconds.
    pub idle: Option<u64>,
}

/// Per-rule timeout overrides in milliseconds (`None` inherits the target service).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RuleTimeouts {
    /// Upstream response-header (TTFB) timeout in milliseconds.
    pub request: Option<u64>,
    /// Post-header stream/tunnel inactivity timeout in milliseconds.
    pub idle: Option<u64>,
}

/// Effective timeout overrides (in milliseconds) resolved for a matched rule.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResolvedTimeouts {
    /// Upstream TCP/TLS connect timeout in milliseconds (`None` uses process default).
    pub connect: Option<u64>,
    /// Upstream response-header (TTFB) timeout in milliseconds (`None` uses process default).
    pub request: Option<u64>,
    /// Post-header stream/tunnel inactivity timeout in milliseconds (`None` uses process default).
    pub idle: Option<u64>,
}

impl ServiceTarget {
    /// Builds a single-target [`ServiceTarget`] with default balancer and weight.
    #[must_use]
    pub fn single(name: impl Into<String>, url: UpstreamBaseUrl) -> Self {
        Self {
            name: name.into(),
            balancer: BalancerAlgorithm::default(),
            targets: vec![ServiceEndpoint::with_default_weight(url)],
            upgrades: vec![],
            timeouts: ServiceTimeouts::default(),
            grpc_web: false,
        }
    }
}

/// Supported HTTP upgrade protocols for L7 tunneling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum UpgradeProtocol {
    /// RFC 6455 / RFC 8441 WebSocket protocol (`websocket`).
    WebSocket,
}

impl UpgradeProtocol {
    /// Parses a supported upgrade protocol name (case-insensitive).
    ///
    /// # Errors
    ///
    /// Returns [`Error::Validation`] if `raw` is not a supported upgrade protocol.
    pub fn parse(raw: &str) -> Result<Self, Error> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("websocket") {
            Ok(Self::WebSocket)
        } else {
            Err(Error::Validation(format!(
                "unsupported upgrade protocol {raw:?}"
            )))
        }
    }

    /// Returns the canonical lowercase upgrade token.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WebSocket => "websocket",
        }
    }
}

impl fmt::Display for UpgradeProtocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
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
    /// Optional explicit priority (`0..=u32::MAX`); when `None`, computed via the point system.
    pub priority: Option<u32>,
    /// Normalized host patterns (defaults to `[HostPattern::Any]` when omitted/empty).
    pub hosts: Vec<HostPattern>,
    /// Normalized path patterns (defaults to `[PathPattern::Any]` when omitted/empty).
    pub paths: Vec<PathPattern>,
    /// Normalized method patterns (defaults to `[MethodPattern::Any]` when omitted/empty).
    pub methods: Vec<MethodPattern>,
    /// Required request headers (`lowercase_name -> value matcher`; empty matches any headers).
    pub headers: BTreeMap<String, HeaderValuePattern>,
    /// Target service name (must exist in `services`).
    pub service: String,
    /// Optional outbound method/path overrides.
    pub target: TargetOverride,
    /// Optional per-rule upgrade protocol override (`None` inherits `service.upgrades`).
    pub upgrades: Option<Vec<UpgradeProtocol>>,
    /// Optional per-rule timeout overrides in milliseconds (`None` inherits `service.timeouts`).
    pub timeouts: RuleTimeouts,
    /// Optional per-rule gRPC-Web override (`None` inherits `service.grpc_web`).
    pub grpc_web: Option<bool>,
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
    /// Effective upgrade protocols authorized for this matched rule.
    pub allowed_upgrades: Vec<UpgradeProtocol>,
    /// Effective timeout overrides (in milliseconds) for this matched rule.
    pub timeouts: ResolvedTimeouts,
    /// Whether gRPC-Web translation is enabled for this matched rule.
    pub grpc_web: bool,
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

/// Incoming HTTP request handed from the transport edge into `GatewayService`.
#[derive(Debug)]
pub struct IncomingRequest<B> {
    /// Request path without query string.
    pub path: String,
    /// Incoming raw query string without leading `?`.
    pub raw_query: Option<String>,
    /// Incoming HTTP method.
    pub method: HttpMethod,
    /// Raw request headers as `(name, value)` pairs.
    pub headers: Vec<(String, String)>,
    /// Client IP address if known from the peer socket.
    pub client_ip: Option<String>,
    /// Incoming `Host` header value if present.
    pub original_host: Option<String>,
    /// Incoming scheme (`"http"` or `"https"`).
    pub original_proto: Option<String>,
    /// Requested upgrade protocol from HTTP/2 Extended CONNECT (`:protocol`), if any.
    pub requested_upgrade: Option<UpgradeProtocol>,
    /// Opaque streaming request body.
    pub body: B,
}

/// Outbound HTTP request built by `GatewayService` for an [`UpstreamForwarder`](super::ports::UpstreamForwarder).
#[derive(Debug)]
pub struct UpstreamRequest<B> {
    /// Matched rule name (bounded label for telemetry).
    pub rule_name: String,
    /// Matched service name (bounded label for telemetry).
    pub service_name: String,
    /// Outbound HTTP method (after `target.method` override).
    pub method: HttpMethod,
    /// Upstream base URL.
    pub upstream_base_url: UpstreamBaseUrl,
    /// Outbound path (after `target.path` override and `service.url` base path join).
    pub upstream_path: String,
    /// Preserved raw query string without leading `?`.
    pub raw_query: Option<String>,
    /// Incoming request headers to sanitize and forward.
    pub headers: Vec<(String, String)>,
    /// Client IP address for `X-Forwarded-For`.
    pub client_ip: Option<String>,
    /// Original `Host` for `X-Forwarded-Host`.
    pub original_host: Option<String>,
    /// Original scheme for `X-Forwarded-Proto`.
    pub original_proto: Option<String>,
    /// Effective upgrade protocols authorized for this request.
    pub allowed_upgrades: Vec<UpgradeProtocol>,
    /// Requested upgrade protocol from HTTP/2 Extended CONNECT (`:protocol`), if any.
    pub requested_upgrade: Option<UpgradeProtocol>,
    /// Effective timeout overrides (in milliseconds) for this request.
    pub timeouts: ResolvedTimeouts,
    /// Whether gRPC-Web translation is enabled for this request.
    pub grpc_web: bool,
    /// Opaque streaming request body.
    pub body: B,
}

/// Upstream HTTP response returned by an [`UpstreamForwarder`](super::ports::UpstreamForwarder).
#[derive(Debug)]
pub struct UpstreamResponse<B> {
    /// HTTP status code returned by the upstream service.
    pub status: u16,
    /// Upstream response headers (hop-by-hop headers already stripped by adapter).
    pub headers: Vec<(String, String)>,
    /// Opaque streaming response body.
    pub body: B,
}

/// Result of [`super::GatewayService::forward_request_with_rule`], carrying the
/// matched rule name (when routing succeeded) alongside the forwarding result.
#[derive(Debug)]
pub struct ForwardedOutcome<B> {
    /// Matched rule name when a routing rule matched, or `None` on pre-match errors.
    pub rule_name: Option<String>,
    /// Upstream response or gateway forwarding error.
    pub result: Result<UpstreamResponse<B>, GatewayError>,
}

/// Typed gateway forwarding errors mapped to bounded HTTP responses at the API edge.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GatewayError {
    /// Incoming request failed domain validation (e.g. unsafe path).
    #[error("bad request")]
    BadRequest,
    /// No routing rule matched the request path.
    #[error("route not found")]
    NotFound,
    /// Exact path matched, but the HTTP method is not allowed.
    #[error("method not allowed")]
    MethodNotAllowed {
        /// Permitted HTTP methods for RFC 9110 `Allow` header.
        allow: Vec<HttpMethod>,
    },
    /// Upstream connection or transport failed.
    #[error("bad gateway: {0}")]
    BadGateway(String),
    /// Upstream connection or response timed out.
    #[error("gateway timeout")]
    GatewayTimeout,
    /// Gateway shed the request or upgrade because concurrency capacity was exhausted.
    #[error("service unavailable")]
    ServiceUnavailable,
}

impl From<RouteMatchError> for GatewayError {
    fn from(err: RouteMatchError) -> Self {
        match err {
            RouteMatchError::BadRequest => Self::BadRequest,
            RouteMatchError::NotFound => Self::NotFound,
            RouteMatchError::MethodNotAllowed { allow } => Self::MethodNotAllowed { allow },
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_base_url_parses_h2c_grpc_and_grpcs_transports() {
        let h2c = UpstreamBaseUrl::parse("h2c://127.0.0.1:50051/").unwrap();
        assert_eq!(h2c.transport(), UpstreamTransport::H2c);
        assert_eq!(h2c.as_str(), "http://127.0.0.1:50051");

        let grpc = UpstreamBaseUrl::parse("grpc://svc.local:50051/v1/").unwrap();
        assert_eq!(grpc.transport(), UpstreamTransport::H2c);
        assert_eq!(grpc.as_str(), "http://svc.local:50051/v1");

        let grpcs = UpstreamBaseUrl::parse("grpcs://svc.local:443").unwrap();
        assert_eq!(grpcs.transport(), UpstreamTransport::H2Tls);
        assert_eq!(grpcs.as_str(), "https://svc.local:443");

        let http = UpstreamBaseUrl::parse("http://svc.local:8080").unwrap();
        assert_eq!(http.transport(), UpstreamTransport::HttpAuto);
    }
}
