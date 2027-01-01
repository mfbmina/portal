//! Core HTTP API gateway routing domain.

pub mod model;
pub mod ports;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use self::model::{
    GatewayConfig, GatewayError, HostPattern, HttpMethod, IncomingRequest, MethodPattern,
    PathPattern, ResolvedTarget, RouteMatchError, RoutingRule, ServiceTarget, TargetOverride,
    UpstreamBaseUrl, UpstreamRequest, UpstreamResponse, normalize_incoming_host,
    validate_literal_path,
};
use self::ports::{GatewayDeps, UpstreamForwarder};
use crate::Error;

#[derive(Debug, Clone)]
struct CompiledRule {
    rule_name: String,
    priority: u32,
    service_name: String,
    upstream_base_url: UpstreamBaseUrl,
    hosts: Vec<HostPattern>,
    paths: Vec<PathPattern>,
    methods: Vec<MethodPattern>,
    headers: BTreeMap<String, String>,
    target: TargetOverride,
}

impl CompiledRule {
    fn matches_non_method(
        &self,
        path: &str,
        normalized_host: Option<&str>,
        incoming_headers: &[(String, String)],
    ) -> bool {
        let host_ok = self.hosts.iter().any(|pattern| match pattern {
            HostPattern::Any => true,
            HostPattern::Exact(expected) => normalized_host == Some(expected.as_str()),
        });
        if !host_ok {
            return false;
        }

        let path_ok = self.paths.iter().any(|pattern| match pattern {
            PathPattern::Any => true,
            PathPattern::Exact(expected) => path == expected,
        });
        if !path_ok {
            return false;
        }

        self.headers.iter().all(|(req_name, req_val)| {
            incoming_headers
                .iter()
                .any(|(name, val)| name.eq_ignore_ascii_case(req_name) && val == req_val)
        })
    }

    fn matches_method(&self, method: HttpMethod) -> bool {
        self.methods.iter().any(|pattern| match pattern {
            MethodPattern::Any => true,
            MethodPattern::Exact(expected) => *expected == method,
        })
    }
}

/// Compiled, immutable, lock-free routing table for concurrent request matching.
#[derive(Debug, Clone)]
pub struct RoutingTable {
    rules: Vec<CompiledRule>,
}

impl RoutingTable {
    /// Validates and compiles a [`GatewayConfig`] into an immutable [`RoutingTable`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::Validation`] on empty/duplicate services, dangling service
    /// references, empty/duplicate rule names, or invalid header matchers.
    pub fn compile(config: GatewayConfig) -> Result<Self, Error> {
        let services = index_services(config.services)?;
        let mut table = Self {
            rules: Vec::with_capacity(config.rules.len()),
        };
        let mut seen_rule_names = HashSet::new();

        for rule in config.rules {
            table.insert_rule(rule, &services, &mut seen_rule_names)?;
        }

        // Stable sort descending by priority so equal-priority rules preserve YAML declaration order.
        table.rules.sort_by_key(|a| std::cmp::Reverse(a.priority));

        Ok(table)
    }

    /// Matches an incoming request against rules ordered by descending priority
    /// (with YAML declaration order breaking ties).
    ///
    /// # Errors
    ///
    /// Returns [`RouteMatchError`] when the path is unsafe, unmatched, or disallowed.
    pub fn match_request(
        &self,
        path: &str,
        method: HttpMethod,
        host: Option<&str>,
        headers: &[(String, String)],
    ) -> Result<ResolvedTarget, RouteMatchError> {
        if validate_literal_path(path, "request path").is_err() {
            return Err(RouteMatchError::BadRequest);
        }

        let normalized_host = host.and_then(normalize_incoming_host);
        let mut allowed_methods = BTreeSet::new();

        for rule in &self.rules {
            if !rule.matches_non_method(path, normalized_host.as_deref(), headers) {
                continue;
            }
            if rule.matches_method(method) {
                let outbound_method = rule.target.method.unwrap_or(method);
                let outbound_path = rule.target.path.as_deref().unwrap_or(path);
                return Ok(ResolvedTarget {
                    rule_name: rule.rule_name.clone(),
                    service_name: rule.service_name.clone(),
                    method: outbound_method,
                    upstream_base_url: rule.upstream_base_url.clone(),
                    upstream_path: rule.upstream_base_url.join_path(outbound_path),
                });
            }
            for pattern in &rule.methods {
                if let MethodPattern::Exact(m) = pattern {
                    allowed_methods.insert(*m);
                }
            }
        }

        if !allowed_methods.is_empty() {
            return Err(RouteMatchError::MethodNotAllowed {
                allow: allowed_methods.into_iter().collect(),
            });
        }

        Err(RouteMatchError::NotFound)
    }

    /// Returns the number of compiled rules in the routing table.
    #[must_use]
    pub fn route_count(&self) -> usize {
        self.rules.len()
    }

    fn insert_rule(
        &mut self,
        rule: RoutingRule,
        services: &HashMap<String, UpstreamBaseUrl>,
        seen_rule_names: &mut HashSet<String>,
    ) -> Result<(), Error> {
        let rule_name = rule.name.trim().to_owned();
        if rule_name.is_empty() {
            return Err(Error::Validation("rule name must not be empty".into()));
        }
        if !seen_rule_names.insert(rule_name.clone()) {
            return Err(Error::Validation(format!(
                "duplicate rule name {rule_name:?}"
            )));
        }

        let service_name = rule.service.trim().to_owned();
        let base_url = services.get(&service_name).ok_or_else(|| {
            Error::Validation(format!(
                "rule {rule_name:?} references unknown service {service_name:?}"
            ))
        })?;

        let hosts = if rule.hosts.is_empty() {
            vec![HostPattern::Any]
        } else {
            rule.hosts
        };
        let paths = if rule.paths.is_empty() {
            vec![PathPattern::Any]
        } else {
            rule.paths
        };
        let methods = if rule.methods.is_empty() {
            vec![MethodPattern::Any]
        } else {
            rule.methods
        };
        let headers = normalize_rule_headers(&rule_name, rule.headers)?;
        let priority = rule
            .priority
            .unwrap_or_else(|| compute_priority(&hosts, &paths, &methods, &headers));

        self.rules.push(CompiledRule {
            rule_name,
            priority,
            service_name,
            upstream_base_url: base_url.clone(),
            hosts,
            paths,
            methods,
            headers,
            target: rule.target,
        });
        Ok(())
    }
}

fn compute_priority(
    hosts: &[HostPattern],
    paths: &[PathPattern],
    methods: &[MethodPattern],
    headers: &BTreeMap<String, String>,
) -> u32 {
    let mut points: u32 = 0;

    for host in hosts {
        if let HostPattern::Exact(h) = host {
            let chars = u32::try_from(h.chars().count()).unwrap_or(u32::MAX);
            points = points.saturating_add(chars);
        }
    }
    for path in paths {
        if let PathPattern::Exact(p) = path {
            let chars = u32::try_from(p.chars().count()).unwrap_or(u32::MAX);
            points = points.saturating_add(chars);
        }
    }
    for method in methods {
        if matches!(method, MethodPattern::Exact(_)) {
            points = points.saturating_add(1);
        }
    }
    let header_points = u32::try_from(headers.len()).unwrap_or(u32::MAX);
    points.saturating_add(header_points)
}

/// Validates and normalizes rule header names to lowercase, rejecting invalid names,
/// control characters, or case-colliding duplicates.
///
/// # Errors
///
/// Returns [`Error::Validation`] if any header name/value is invalid or duplicated.
pub fn normalize_rule_headers(
    rule_name: &str,
    headers: BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, Error> {
    let mut normalized = BTreeMap::new();
    for (raw_name, value) in headers {
        let trimmed = raw_name.trim();
        if trimmed.is_empty()
            || trimmed.contains(':')
            || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(Error::Validation(format!(
                "rule {rule_name:?} has invalid header name {raw_name:?}"
            )));
        }
        if value.chars().any(char::is_control) {
            return Err(Error::Validation(format!(
                "rule {rule_name:?} header {raw_name:?} has invalid control characters"
            )));
        }
        let lower = trimmed.to_ascii_lowercase();
        if normalized.insert(lower.clone(), value).is_some() {
            return Err(Error::Validation(format!(
                "rule {rule_name:?} has duplicate header {lower:?}"
            )));
        }
    }
    Ok(normalized)
}

fn index_services(services: Vec<ServiceTarget>) -> Result<HashMap<String, UpstreamBaseUrl>, Error> {
    if services.is_empty() {
        return Err(Error::Validation(
            "at least one service must be declared".into(),
        ));
    }
    let mut map = HashMap::with_capacity(services.len());
    for svc in services {
        let name = svc.name.trim().to_owned();
        if name.is_empty() {
            return Err(Error::Validation("service name must not be empty".into()));
        }
        if map.insert(name.clone(), svc.url).is_some() {
            return Err(Error::Validation(format!(
                "duplicate service name {name:?}"
            )));
        }
    }
    Ok(map)
}

/// Stateless gateway request-dispatch service generic over [`GatewayDeps`].
#[derive(Debug, Clone)]
pub struct GatewayService<D> {
    routing_table: Arc<RoutingTable>,
    deps: D,
}

impl<D> GatewayService<D> {
    /// Builds a [`GatewayService`] from a compiled [`RoutingTable`] and dependency bundle.
    #[must_use]
    pub fn new(routing_table: Arc<RoutingTable>, deps: D) -> Self {
        Self {
            routing_table,
            deps,
        }
    }

    /// Matches an incoming request against the routing table and forwards it upstream.
    ///
    /// # Errors
    ///
    /// Returns [`GatewayError`] when matching fails or the upstream call fails.
    pub async fn forward_request<B: Send + 'static>(
        &self,
        incoming: IncomingRequest<B>,
    ) -> Result<UpstreamResponse<B>, GatewayError>
    where
        D: GatewayDeps<B>,
    {
        let resolved = self.routing_table.match_request(
            &incoming.path,
            incoming.method,
            incoming.original_host.as_deref(),
            &incoming.headers,
        )?;

        let request = UpstreamRequest {
            rule_name: resolved.rule_name,
            service_name: resolved.service_name,
            method: resolved.method,
            upstream_base_url: resolved.upstream_base_url,
            upstream_path: resolved.upstream_path,
            raw_query: incoming.raw_query,
            headers: incoming.headers,
            client_ip: incoming.client_ip,
            original_host: incoming.original_host,
            original_proto: incoming.original_proto,
            body: incoming.body,
        };

        self.deps.forwarder().forward(request).await
    }
}

#[cfg(test)]
mod tests {
    use super::model::*;
    use super::*;

    fn sample_service(name: &str, url: &str) -> ServiceTarget {
        ServiceTarget {
            name: name.to_owned(),
            url: UpstreamBaseUrl::parse(url).unwrap(),
        }
    }

    fn compile_single(services: Vec<ServiceTarget>, rules: Vec<RoutingRule>) -> RoutingTable {
        RoutingTable::compile(GatewayConfig { services, rules }).unwrap()
    }

    fn rule(
        name: &str,
        paths: Vec<PathPattern>,
        methods: Vec<MethodPattern>,
        service: &str,
        target: TargetOverride,
    ) -> RoutingRule {
        RoutingRule {
            name: name.into(),
            priority: None,
            hosts: vec![],
            paths,
            methods,
            headers: BTreeMap::new(),
            service: service.into(),
            target,
        }
    }

    #[test]
    fn omitted_empty_paths_and_methods_match_any_request_and_preserve_target() {
        let table = compile_single(
            vec![sample_service("foo", "http://127.0.0.1:9002")],
            vec![rule(
                "catch-all",
                vec![],
                vec![],
                "foo",
                TargetOverride::default(),
            )],
        );
        assert_eq!(table.route_count(), 1);

        let resolved = table
            .match_request("/anything/here", HttpMethod::Delete, None, &[])
            .unwrap();
        assert_eq!(resolved.rule_name, "catch-all");
        assert_eq!(resolved.service_name, "foo");
        assert_eq!(resolved.method, HttpMethod::Delete);
        assert_eq!(resolved.upstream_path, "/anything/here");
    }

    #[test]
    fn higher_priority_wins_and_equal_priority_uses_declaration_order() {
        let table = compile_single(
            vec![
                sample_service("fallback", "http://127.0.0.1:9000"),
                sample_service("users", "http://127.0.0.1:9001"),
            ],
            vec![
                rule(
                    "any-any",
                    vec![PathPattern::Any],
                    vec![MethodPattern::Any],
                    "fallback",
                    TargetOverride::default(),
                ),
                rule(
                    "users-get",
                    vec![PathPattern::Exact("/users".into())],
                    vec![MethodPattern::Exact(HttpMethod::Get)],
                    "users",
                    TargetOverride::from_raw(Some("POST"), Some("/v2/users")).unwrap(),
                ),
            ],
        );

        let r1 = table
            .match_request("/users", HttpMethod::Get, None, &[])
            .unwrap();
        assert_eq!(r1.rule_name, "users-get");
        assert_eq!(r1.method, HttpMethod::Post);
        assert_eq!(r1.upstream_path, "/v2/users");

        let table_tied = compile_single(
            vec![
                sample_service("svc-1", "http://127.0.0.1:9000"),
                sample_service("svc-2", "http://127.0.0.1:9001"),
            ],
            vec![
                rule(
                    "first-any",
                    vec![PathPattern::Any],
                    vec![MethodPattern::Any],
                    "svc-1",
                    TargetOverride::default(),
                ),
                rule(
                    "second-any",
                    vec![PathPattern::Any],
                    vec![MethodPattern::Any],
                    "svc-2",
                    TargetOverride::default(),
                ),
            ],
        );

        let r2 = table_tied
            .match_request("/other", HttpMethod::Get, None, &[])
            .unwrap();
        assert_eq!(r2.rule_name, "first-any");
    }

    #[test]
    fn matches_host_case_insensitively_and_ignores_incoming_port() {
        let table = compile_single(
            vec![sample_service("google", "http://127.0.0.1:9001")],
            vec![RoutingRule {
                name: "google-users".into(),
                priority: None,
                hosts: vec![HostPattern::parse("Google.COM").unwrap()],
                paths: vec![PathPattern::Exact("/users".into())],
                methods: vec![MethodPattern::Exact(HttpMethod::Get)],
                headers: BTreeMap::new(),
                service: "google".into(),
                target: TargetOverride::default(),
            }],
        );

        assert_eq!(
            table
                .match_request("/users", HttpMethod::Get, Some("google.com"), &[])
                .unwrap()
                .rule_name,
            "google-users"
        );
        assert_eq!(
            table
                .match_request("/users", HttpMethod::Get, Some("GOOGLE.COM:8080"), &[])
                .unwrap()
                .rule_name,
            "google-users"
        );
        assert_eq!(
            table
                .match_request("/users", HttpMethod::Get, Some("other.com"), &[])
                .unwrap_err(),
            RouteMatchError::NotFound
        );
        assert_eq!(
            table
                .match_request("/users", HttpMethod::Get, None, &[])
                .unwrap_err(),
            RouteMatchError::NotFound
        );
    }

    #[test]
    fn matches_headers_with_case_insensitive_names_and_all_required() {
        let mut headers = BTreeMap::new();
        headers.insert("X-Env".into(), "prod".into());
        headers.insert("x-tier".into(), "gold".into());

        let table = compile_single(
            vec![sample_service("vip", "http://127.0.0.1:9001")],
            vec![RoutingRule {
                name: "vip-users".into(),
                priority: None,
                hosts: vec![],
                paths: vec![PathPattern::Exact("/users".into())],
                methods: vec![MethodPattern::Exact(HttpMethod::Get)],
                headers,
                service: "vip".into(),
                target: TargetOverride::default(),
            }],
        );

        let matching = vec![
            ("x-env".into(), "prod".into()),
            ("X-TIER".into(), "gold".into()),
            ("accept".into(), "*/*".into()),
        ];
        assert_eq!(
            table
                .match_request("/users", HttpMethod::Get, None, &matching)
                .unwrap()
                .rule_name,
            "vip-users"
        );

        let missing_one = vec![("x-env".into(), "prod".into())];
        assert_eq!(
            table
                .match_request("/users", HttpMethod::Get, None, &missing_one)
                .unwrap_err(),
            RouteMatchError::NotFound
        );

        let wrong_val = vec![
            ("x-env".into(), "staging".into()),
            ("x-tier".into(), "gold".into()),
        ];
        assert_eq!(
            table
                .match_request("/users", HttpMethod::Get, None, &wrong_val)
                .unwrap_err(),
            RouteMatchError::NotFound
        );
    }

    #[test]
    fn returns_405_with_allow_list_when_host_path_headers_match_but_method_disallowed() {
        let mut headers = BTreeMap::new();
        headers.insert("foo".into(), "bar".into());

        let table = compile_single(
            vec![sample_service("foo", "http://127.0.0.1:9002")],
            vec![RoutingRule {
                name: "items-read".into(),
                priority: None,
                hosts: vec![HostPattern::Exact("api.local".into())],
                paths: vec![PathPattern::Exact("/items".into())],
                methods: vec![
                    MethodPattern::Exact(HttpMethod::Get),
                    MethodPattern::Exact(HttpMethod::Head),
                ],
                headers,
                service: "foo".into(),
                target: TargetOverride::default(),
            }],
        );

        let ok_headers = vec![("Foo".into(), "bar".into())];
        let err = table
            .match_request(
                "/items",
                HttpMethod::Post,
                Some("api.local:3000"),
                &ok_headers,
            )
            .unwrap_err();
        assert_eq!(
            err,
            RouteMatchError::MethodNotAllowed {
                allow: vec![HttpMethod::Get, HttpMethod::Head]
            }
        );

        // Wrong host -> 404, not 405
        assert_eq!(
            table
                .match_request("/items", HttpMethod::Post, Some("other.local"), &ok_headers)
                .unwrap_err(),
            RouteMatchError::NotFound
        );

        // Missing header -> 404, not 405
        assert_eq!(
            table
                .match_request("/items", HttpMethod::Post, Some("api.local"), &[])
                .unwrap_err(),
            RouteMatchError::NotFound
        );
    }

    #[test]
    fn rejects_invalid_hosts_and_header_names_or_values() {
        for bad_host in [
            "",
            "   ",
            "google.com:8080",
            "google.com/path",
            "user@google.com",
            "google.com?a=1",
            "bad host",
        ] {
            assert!(
                matches!(HostPattern::parse(bad_host), Err(Error::Validation(_))),
                "expected Validation error for host {bad_host:?}"
            );
        }

        let mut bad_name = BTreeMap::new();
        bad_name.insert("bad name".into(), "val".into());
        assert!(matches!(
            RoutingTable::compile(GatewayConfig {
                services: vec![sample_service("foo", "http://127.0.0.1:9002")],
                rules: vec![RoutingRule {
                    name: "bad-hdr-name".into(),
                    priority: None,
                    hosts: vec![],
                    paths: vec![],
                    methods: vec![],
                    headers: bad_name,
                    service: "foo".into(),
                    target: TargetOverride::default(),
                }],
            }),
            Err(Error::Validation(_))
        ));

        let mut bad_val = BTreeMap::new();
        bad_val.insert("x-test".into(), "bad\r\nval".into());
        assert!(matches!(
            RoutingTable::compile(GatewayConfig {
                services: vec![sample_service("foo", "http://127.0.0.1:9002")],
                rules: vec![RoutingRule {
                    name: "bad-hdr-val".into(),
                    priority: None,
                    hosts: vec![],
                    paths: vec![],
                    methods: vec![],
                    headers: bad_val,
                    service: "foo".into(),
                    target: TargetOverride::default(),
                }],
            }),
            Err(Error::Validation(_))
        ));
    }

    #[test]
    fn rejects_unsafe_traversal_encoded_segments_and_control_chars() {
        let table = compile_single(
            vec![sample_service("foo", "http://127.0.0.1:9002")],
            vec![rule(
                "all",
                vec![PathPattern::Any],
                vec![MethodPattern::Any],
                "foo",
                TargetOverride::default(),
            )],
        );

        for bad in [
            "//evil.com",
            "/v1/../secret",
            "/v1/%2e%2e/secret",
            "/%2e./admin",
            "/.%2E/admin",
            "/..%2fadmin",
            "/v1/..;foo/admin",
            "/\\evil",
            "/bad?q=1",
            "/bad#frag",
            "/bad\r\n",
            "relative",
        ] {
            assert_eq!(
                table
                    .match_request(bad, HttpMethod::Get, None, &[])
                    .unwrap_err(),
                RouteMatchError::BadRequest,
                "expected BadRequest for {bad:?}"
            );
        }
    }

    #[test]
    fn validates_service_urls_names_and_dangling_references() {
        for bad_url in [
            "ftp://127.0.0.1:9000",
            "http://user:pass@127.0.0.1:9000",
            "http://127.0.0.1:9000?a=1",
            "http://127.0.0.1:9000\\bad",
            "http://",
        ] {
            assert!(
                matches!(UpstreamBaseUrl::parse(bad_url), Err(Error::Validation(_))),
                "expected Validation error for {bad_url:?}"
            );
        }

        let with_base = UpstreamBaseUrl::parse("https://api.internal:8443/prefix/").unwrap();
        assert_eq!(with_base.as_str(), "https://api.internal:8443/prefix");
        assert_eq!(with_base.join_path("/users"), "/prefix/users");

        assert!(matches!(
            RoutingTable::compile(GatewayConfig {
                services: vec![],
                rules: vec![],
            }),
            Err(Error::Validation(msg)) if msg.contains("at least one service")
        ));
        assert!(matches!(
            RoutingTable::compile(GatewayConfig {
                services: vec![sample_service(" ", "http://127.0.0.1:9000")],
                rules: vec![],
            }),
            Err(Error::Validation(msg)) if msg.contains("service name")
        ));
        assert!(matches!(
            RoutingTable::compile(GatewayConfig {
                services: vec![
                    sample_service("dup", "http://127.0.0.1:9000"),
                    sample_service("dup", "http://127.0.0.1:9001"),
                ],
                rules: vec![],
            }),
            Err(Error::Validation(msg)) if msg.contains("duplicate service")
        ));
        assert!(matches!(
            RoutingTable::compile(GatewayConfig {
                services: vec![sample_service("foo", "http://127.0.0.1:9000")],
                rules: vec![rule("dangling", vec![], vec![], "missing", TargetOverride::default())],
            }),
            Err(Error::Validation(msg)) if msg.contains("unknown service")
        ));
    }

    #[test]
    fn rejects_reserved_probe_paths_and_invalid_methods_or_targets() {
        for reserved in ["/healthz", "/readyz"] {
            assert!(matches!(
                PathPattern::parse(reserved),
                Err(Error::Validation(msg)) if msg.contains("reserved")
            ));
        }
        assert!(matches!(
            PathPattern::parse("no-leading-slash"),
            Err(Error::Validation(_))
        ));
        assert!(matches!(
            PathPattern::parse("/bad?query=1"),
            Err(Error::Validation(_))
        ));
        assert!(matches!(
            MethodPattern::parse("get"),
            Err(Error::Validation(_))
        ));
        assert_eq!(MethodPattern::parse("*").unwrap(), MethodPattern::Any);
        assert!(matches!(
            TargetOverride::from_raw(Some("INVALID"), None),
            Err(Error::Validation(_))
        ));
        assert!(matches!(
            TargetOverride::from_raw(None, Some("no-slash")),
            Err(Error::Validation(_))
        ));
        assert_eq!(
            TargetOverride::from_raw(Some(""), Some("")).unwrap(),
            TargetOverride::default()
        );
    }

    #[test]
    fn gateway_service_matches_rewrites_and_forwards_or_surfaces_errors() {
        use std::sync::Mutex;

        struct RecordedRequest {
            rule_name: String,
            service_name: String,
            method: HttpMethod,
            upstream_base_url: String,
            upstream_path: String,
            raw_query: Option<String>,
            headers: Vec<(String, String)>,
            client_ip: Option<String>,
            original_host: Option<String>,
            original_proto: Option<String>,
        }

        struct RecordingForwarder {
            seen: Mutex<Vec<RecordedRequest>>,
            fail_with: Option<GatewayError>,
        }

        #[async_trait::async_trait]
        impl UpstreamForwarder<Vec<u8>> for RecordingForwarder {
            async fn forward(
                &self,
                request: UpstreamRequest<Vec<u8>>,
            ) -> Result<UpstreamResponse<Vec<u8>>, GatewayError> {
                if let Some(err) = &self.fail_with {
                    return Err(err.clone());
                }
                self.seen.lock().unwrap().push(RecordedRequest {
                    rule_name: request.rule_name,
                    service_name: request.service_name,
                    method: request.method,
                    upstream_base_url: request.upstream_base_url.as_str().to_owned(),
                    upstream_path: request.upstream_path,
                    raw_query: request.raw_query,
                    headers: request.headers,
                    client_ip: request.client_ip,
                    original_host: request.original_host,
                    original_proto: request.original_proto,
                });
                Ok(UpstreamResponse {
                    status: 200,
                    headers: vec![("x-upstream".into(), "ok".into())],
                    body: request.body,
                })
            }
        }

        struct TestDeps {
            forwarder: RecordingForwarder,
        }

        impl GatewayDeps<Vec<u8>> for TestDeps {
            type Forwarder = RecordingForwarder;
            fn forwarder(&self) -> &Self::Forwarder {
                &self.forwarder
            }
        }

        let table = Arc::new(compile_single(
            vec![sample_service("users", "http://127.0.0.1:9001/api")],
            vec![rule(
                "legacy-users",
                vec![PathPattern::Exact("/legacy".into())],
                vec![MethodPattern::Exact(HttpMethod::Get)],
                "users",
                TargetOverride::from_raw(Some("POST"), Some("/v2/users")).unwrap(),
            )],
        ));

        let svc = GatewayService::new(
            table.clone(),
            TestDeps {
                forwarder: RecordingForwarder {
                    seen: Mutex::new(Vec::new()),
                    fail_with: None,
                },
            },
        );

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let resp = rt
            .block_on(svc.forward_request(IncomingRequest {
                path: "/legacy".into(),
                raw_query: Some("a=1&b=2".into()),
                method: HttpMethod::Get,
                headers: vec![("x-test".into(), "1".into())],
                client_ip: Some("10.0.0.1".into()),
                original_host: Some("api.portal.local".into()),
                original_proto: Some("https".into()),
                body: b"hello".to_vec(),
            }))
            .unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"hello");

        let seen = svc.deps.forwarder.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].rule_name, "legacy-users");
        assert_eq!(seen[0].service_name, "users");
        assert_eq!(seen[0].method, HttpMethod::Post);
        assert_eq!(seen[0].upstream_base_url, "http://127.0.0.1:9001/api");
        assert_eq!(seen[0].upstream_path, "/api/v2/users");
        assert_eq!(seen[0].raw_query.as_deref(), Some("a=1&b=2"));
        assert_eq!(seen[0].headers, vec![("x-test".into(), "1".into())]);
        assert_eq!(seen[0].client_ip.as_deref(), Some("10.0.0.1"));
        assert_eq!(seen[0].original_host.as_deref(), Some("api.portal.local"));
        assert_eq!(seen[0].original_proto.as_deref(), Some("https"));
        drop(seen);

        let err_405 = rt
            .block_on(svc.forward_request(IncomingRequest {
                path: "/legacy".into(),
                raw_query: None,
                method: HttpMethod::Delete,
                headers: vec![],
                client_ip: None,
                original_host: None,
                original_proto: None,
                body: Vec::new(),
            }))
            .unwrap_err();
        assert_eq!(
            err_405,
            GatewayError::MethodNotAllowed {
                allow: vec![HttpMethod::Get]
            }
        );

        let failing_svc = GatewayService::new(
            table,
            TestDeps {
                forwarder: RecordingForwarder {
                    seen: Mutex::new(Vec::new()),
                    fail_with: Some(GatewayError::GatewayTimeout),
                },
            },
        );
        let err_504 = rt
            .block_on(failing_svc.forward_request(IncomingRequest {
                path: "/legacy".into(),
                raw_query: None,
                method: HttpMethod::Get,
                headers: vec![],
                client_ip: None,
                original_host: None,
                original_proto: None,
                body: Vec::new(),
            }))
            .unwrap_err();
        assert_eq!(err_504, GatewayError::GatewayTimeout);
    }

    #[test]
    fn point_system_prioritizes_more_specific_rule_declared_later() {
        let mut headers = BTreeMap::new();
        headers.insert("x-env".into(), "prod".into());

        let table = compile_single(
            vec![
                sample_service("fallback", "http://127.0.0.1:9001"),
                sample_service("specific", "http://127.0.0.1:9002"),
            ],
            vec![
                // 0 points (wildcards/omitted)
                rule(
                    "catch-all",
                    vec![PathPattern::Any],
                    vec![MethodPattern::Any],
                    "fallback",
                    TargetOverride::default(),
                ),
                // "/users" (6) + GET (1) = 7 points
                rule(
                    "users-get",
                    vec![PathPattern::Exact("/users".into())],
                    vec![MethodPattern::Exact(HttpMethod::Get)],
                    "fallback",
                    TargetOverride::default(),
                ),
                // "api.local" (9) + "/users" (6) + GET (1) + 1 header (1) = 17 points
                RoutingRule {
                    name: "api-users-prod".into(),
                    priority: None,
                    hosts: vec![HostPattern::Exact("api.local".into())],
                    paths: vec![PathPattern::Exact("/users".into())],
                    methods: vec![MethodPattern::Exact(HttpMethod::Get)],
                    headers,
                    service: "specific".into(),
                    target: TargetOverride::default(),
                },
            ],
        );

        let matched = table
            .match_request(
                "/users",
                HttpMethod::Get,
                Some("api.local"),
                &[("x-env".into(), "prod".into())],
            )
            .unwrap();
        assert_eq!(matched.rule_name, "api-users-prod");
    }

    #[test]
    fn explicit_priority_overrides_point_system() {
        let mut high_explicit = rule(
            "high-explicit",
            vec![PathPattern::Any],
            vec![MethodPattern::Any],
            "svc-a",
            TargetOverride::default(),
        );
        high_explicit.priority = Some(u32::MAX);

        let mut low_explicit = rule(
            "low-explicit",
            vec![PathPattern::Exact("/very/long/specific/path".into())],
            vec![MethodPattern::Exact(HttpMethod::Get)],
            "svc-b",
            TargetOverride::default(),
        );
        low_explicit.priority = Some(0);

        let table = compile_single(
            vec![
                sample_service("svc-a", "http://127.0.0.1:9001"),
                sample_service("svc-b", "http://127.0.0.1:9002"),
            ],
            vec![low_explicit, high_explicit],
        );

        let matched = table
            .match_request("/very/long/specific/path", HttpMethod::Get, None, &[])
            .unwrap();
        assert_eq!(matched.rule_name, "high-explicit");
    }

    #[test]
    fn equal_priority_breaks_ties_by_yaml_declaration_order() {
        let mut first = rule(
            "first",
            vec![PathPattern::Exact("/items".into())],
            vec![MethodPattern::Exact(HttpMethod::Get)],
            "svc-a",
            TargetOverride::default(),
        );
        first.priority = Some(10);

        let mut second = rule(
            "second",
            vec![PathPattern::Exact("/items".into())],
            vec![MethodPattern::Exact(HttpMethod::Get)],
            "svc-b",
            TargetOverride::default(),
        );
        second.priority = Some(10);

        let table = compile_single(
            vec![
                sample_service("svc-a", "http://127.0.0.1:9001"),
                sample_service("svc-b", "http://127.0.0.1:9002"),
            ],
            vec![first, second],
        );

        let matched = table
            .match_request("/items", HttpMethod::Get, None, &[])
            .unwrap();
        assert_eq!(matched.rule_name, "first");
    }

    #[test]
    fn point_system_scores_wildcards_zero_and_aggregates_405_across_priority_order() {
        // Explicit wildcard "*" should score 0, losing to "/a" (2 points).
        let wildcard = rule(
            "wildcard",
            vec![PathPattern::Any],
            vec![MethodPattern::Any],
            "svc-a",
            TargetOverride::default(),
        );
        let post_only = rule(
            "post-a",
            vec![PathPattern::Exact("/a".into())],
            vec![MethodPattern::Exact(HttpMethod::Post)],
            "svc-b",
            TargetOverride::default(),
        );

        let table = compile_single(
            vec![
                sample_service("svc-a", "http://127.0.0.1:9001"),
                sample_service("svc-b", "http://127.0.0.1:9002"),
            ],
            vec![wildcard, post_only],
        );

        let matched = table
            .match_request("/a", HttpMethod::Post, None, &[])
            .unwrap();
        assert_eq!(matched.rule_name, "post-a");

        // On GET /a, post-a doesn't allow GET, so wildcard still matches GET.
        let fallback = table
            .match_request("/a", HttpMethod::Get, None, &[])
            .unwrap();
        assert_eq!(fallback.rule_name, "wildcard");
    }
}
