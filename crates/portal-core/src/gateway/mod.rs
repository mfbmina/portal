//! Core HTTP API gateway routing domain.

pub mod model;
pub mod ports;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::sync::Arc;

use self::model::{
    GatewayConfig, GatewayError, HttpMethod, IncomingRequest, MethodPattern, PathPattern,
    ResolvedTarget, RouteMatchError, RoutingRule, ServiceTarget, TargetOverride, UpstreamBaseUrl,
    UpstreamRequest, UpstreamResponse, validate_literal_path,
};
use self::ports::{GatewayDeps, UpstreamForwarder};
use crate::Error;

#[derive(Debug, Clone)]
struct CompiledRule {
    rule_name: String,
    service_name: String,
    upstream_base_url: UpstreamBaseUrl,
    target: TargetOverride,
}

/// Compiled, immutable, lock-free routing table for concurrent request matching.
#[derive(Debug, Clone)]
pub struct RoutingTable {
    exact_exact: HashMap<(String, HttpMethod), CompiledRule>,
    exact_any: HashMap<String, CompiledRule>,
    any_exact: HashMap<HttpMethod, CompiledRule>,
    any_any: Option<CompiledRule>,
    exact_path_methods: HashMap<String, BTreeSet<HttpMethod>>,
}

impl RoutingTable {
    /// Validates and compiles a [`GatewayConfig`] into an immutable [`RoutingTable`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::Validation`] on empty/duplicate services, dangling service
    /// references, empty/duplicate rule names, or conflicting `(path, method)` pairs.
    pub fn compile(config: GatewayConfig) -> Result<Self, Error> {
        let services = index_services(config.services)?;
        let mut table = Self {
            exact_exact: HashMap::new(),
            exact_any: HashMap::new(),
            any_exact: HashMap::new(),
            any_any: None,
            exact_path_methods: HashMap::new(),
        };
        let mut seen_rule_names = HashSet::new();

        for rule in config.rules {
            table.insert_rule(rule, &services, &mut seen_rule_names)?;
        }

        Ok(table)
    }

    /// Matches an incoming `(path, method)` pair using 4-tier specificity precedence.
    ///
    /// # Errors
    ///
    /// Returns [`RouteMatchError`] when the path is unsafe, unmatched, or disallowed.
    pub fn match_request(
        &self,
        path: &str,
        method: HttpMethod,
    ) -> Result<ResolvedTarget, RouteMatchError> {
        if validate_literal_path(path, "request path").is_err() {
            return Err(RouteMatchError::BadRequest);
        }

        if let Some(matched) = self.lookup_rule(path, method) {
            let outbound_method = matched.target.method.unwrap_or(method);
            let outbound_path = matched.target.path.as_deref().unwrap_or(path);
            return Ok(ResolvedTarget {
                rule_name: matched.rule_name.clone(),
                service_name: matched.service_name.clone(),
                method: outbound_method,
                upstream_base_url: matched.upstream_base_url.clone(),
                upstream_path: matched.upstream_base_url.join_path(outbound_path),
            });
        }

        if let Some(allowed) = self.exact_path_methods.get(path) {
            return Err(RouteMatchError::MethodNotAllowed {
                allow: allowed.iter().copied().collect(),
            });
        }

        Err(RouteMatchError::NotFound)
    }

    /// Returns the number of compiled route entries across all precedence tiers.
    #[must_use]
    pub fn route_count(&self) -> usize {
        self.exact_exact.len()
            + self.exact_any.len()
            + self.any_exact.len()
            + usize::from(self.any_any.is_some())
    }

    fn lookup_rule(&self, path: &str, method: HttpMethod) -> Option<&CompiledRule> {
        self.exact_exact
            .get(&(path.to_owned(), method))
            .or_else(|| self.exact_any.get(path))
            .or_else(|| self.any_exact.get(&method))
            .or(self.any_any.as_ref())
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

        let compiled = CompiledRule {
            rule_name,
            service_name,
            upstream_base_url: base_url.clone(),
            target: rule.target,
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

        for path in &paths {
            for method in &methods {
                self.insert_pair(path, *method, &compiled)?;
            }
        }
        Ok(())
    }

    fn insert_pair(
        &mut self,
        path: &PathPattern,
        method: MethodPattern,
        compiled: &CompiledRule,
    ) -> Result<(), Error> {
        match (path, method) {
            (PathPattern::Exact(p), MethodPattern::Exact(m)) => {
                if let Some(existing) = self.exact_exact.get(&(p.clone(), m)) {
                    return Err(conflict_err(&compiled.rule_name, &existing.rule_name, p, m));
                }
                self.exact_exact.insert((p.clone(), m), compiled.clone());
                self.exact_path_methods
                    .entry(p.clone())
                    .or_default()
                    .insert(m);
            }
            (PathPattern::Exact(p), MethodPattern::Any) => {
                if let Some(existing) = self.exact_any.get(p) {
                    return Err(conflict_err(
                        &compiled.rule_name,
                        &existing.rule_name,
                        p,
                        "*",
                    ));
                }
                self.exact_any.insert(p.clone(), compiled.clone());
            }
            (PathPattern::Any, MethodPattern::Exact(m)) => {
                if let Some(existing) = self.any_exact.get(&m) {
                    return Err(conflict_err(
                        &compiled.rule_name,
                        &existing.rule_name,
                        "*",
                        m,
                    ));
                }
                self.any_exact.insert(m, compiled.clone());
            }
            (PathPattern::Any, MethodPattern::Any) => {
                if let Some(existing) = &self.any_any {
                    return Err(conflict_err(
                        &compiled.rule_name,
                        &existing.rule_name,
                        "*",
                        "*",
                    ));
                }
                self.any_any = Some(compiled.clone());
            }
        }
        Ok(())
    }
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

fn conflict_err(
    new_rule: &str,
    existing_rule: &str,
    path: &str,
    method: impl fmt::Display,
) -> Error {
    Error::Validation(format!(
        "rule {new_rule:?} conflicts with rule {existing_rule:?} on ({method}, {path})"
    ))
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
        let resolved = self
            .routing_table
            .match_request(&incoming.path, incoming.method)?;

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

    #[test]
    fn omitted_empty_paths_and_methods_match_any_request_and_preserve_target() {
        let table = compile_single(
            vec![sample_service("foo", "http://127.0.0.1:9002")],
            vec![RoutingRule {
                name: "catch-all".into(),
                paths: vec![],
                methods: vec![],
                service: "foo".into(),
                target: TargetOverride::default(),
            }],
        );
        assert_eq!(table.route_count(), 1);

        let resolved = table
            .match_request("/anything/here", HttpMethod::Delete)
            .unwrap();
        assert_eq!(resolved.rule_name, "catch-all");
        assert_eq!(resolved.service_name, "foo");
        assert_eq!(resolved.method, HttpMethod::Delete);
        assert_eq!(resolved.upstream_path, "/anything/here");
    }

    #[test]
    fn specificity_precedence_prefers_exact_over_wildcard_regardless_of_order() {
        let table = compile_single(
            vec![
                sample_service("fallback", "http://127.0.0.1:9000"),
                sample_service("users", "http://127.0.0.1:9001"),
            ],
            vec![
                RoutingRule {
                    name: "any-any".into(),
                    paths: vec![PathPattern::Any],
                    methods: vec![MethodPattern::Any],
                    service: "fallback".into(),
                    target: TargetOverride::default(),
                },
                RoutingRule {
                    name: "any-path-post".into(),
                    paths: vec![PathPattern::Any],
                    methods: vec![MethodPattern::Exact(HttpMethod::Post)],
                    service: "fallback".into(),
                    target: TargetOverride::from_raw(None, Some("/posts")).unwrap(),
                },
                RoutingRule {
                    name: "users-any-method".into(),
                    paths: vec![PathPattern::Exact("/users".into())],
                    methods: vec![MethodPattern::Any],
                    service: "users".into(),
                    target: TargetOverride::default(),
                },
                RoutingRule {
                    name: "users-get".into(),
                    paths: vec![PathPattern::Exact("/users".into())],
                    methods: vec![MethodPattern::Exact(HttpMethod::Get)],
                    service: "users".into(),
                    target: TargetOverride::from_raw(Some("POST"), Some("/v2/users")).unwrap(),
                },
            ],
        );
        assert_eq!(table.route_count(), 4);

        let r1 = table.match_request("/users", HttpMethod::Get).unwrap();
        assert_eq!(r1.rule_name, "users-get");
        assert_eq!(r1.method, HttpMethod::Post);
        assert_eq!(r1.upstream_path, "/v2/users");

        let r2 = table.match_request("/users", HttpMethod::Delete).unwrap();
        assert_eq!(r2.rule_name, "users-any-method");

        let r3 = table.match_request("/other", HttpMethod::Post).unwrap();
        assert_eq!(r3.rule_name, "any-path-post");
        assert_eq!(r3.upstream_path, "/posts");

        let r4 = table.match_request("/other", HttpMethod::Get).unwrap();
        assert_eq!(r4.rule_name, "any-any");
    }

    #[test]
    fn rejects_duplicate_effective_path_and_method_conflict_naming_both_rules() {
        let err = RoutingTable::compile(GatewayConfig {
            services: vec![sample_service("foo", "http://127.0.0.1:9002")],
            rules: vec![
                RoutingRule {
                    name: "rule-a".into(),
                    paths: vec![PathPattern::Exact("/v1/items".into())],
                    methods: vec![MethodPattern::Exact(HttpMethod::Get)],
                    service: "foo".into(),
                    target: TargetOverride::default(),
                },
                RoutingRule {
                    name: "rule-b".into(),
                    paths: vec![PathPattern::Exact("/v1/items".into())],
                    methods: vec![MethodPattern::Exact(HttpMethod::Get)],
                    service: "foo".into(),
                    target: TargetOverride::default(),
                },
            ],
        })
        .unwrap_err();

        assert!(
            matches!(err, Error::Validation(ref msg) if msg.contains("rule-a") && msg.contains("rule-b"))
        );
    }

    #[test]
    fn returns_405_with_allow_list_when_exact_path_matches_but_method_disallowed() {
        let table = compile_single(
            vec![sample_service("foo", "http://127.0.0.1:9002")],
            vec![RoutingRule {
                name: "items-read".into(),
                paths: vec![PathPattern::Exact("/items".into())],
                methods: vec![
                    MethodPattern::Exact(HttpMethod::Get),
                    MethodPattern::Exact(HttpMethod::Head),
                ],
                service: "foo".into(),
                target: TargetOverride::default(),
            }],
        );

        let err = table.match_request("/items", HttpMethod::Post).unwrap_err();
        assert_eq!(
            err,
            RouteMatchError::MethodNotAllowed {
                allow: vec![HttpMethod::Get, HttpMethod::Head]
            }
        );

        assert_eq!(
            table
                .match_request("/missing", HttpMethod::Get)
                .unwrap_err(),
            RouteMatchError::NotFound
        );
    }

    #[test]
    fn rejects_unsafe_traversal_encoded_segments_and_control_chars() {
        let table = compile_single(
            vec![sample_service("foo", "http://127.0.0.1:9002")],
            vec![RoutingRule {
                name: "all".into(),
                paths: vec![PathPattern::Any],
                methods: vec![MethodPattern::Any],
                service: "foo".into(),
                target: TargetOverride::default(),
            }],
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
                table.match_request(bad, HttpMethod::Get).unwrap_err(),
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
                rules: vec![RoutingRule {
                    name: "dangling".into(),
                    paths: vec![],
                    methods: vec![],
                    service: "missing".into(),
                    target: TargetOverride::default(),
                }],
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
            vec![RoutingRule {
                name: "legacy-users".into(),
                paths: vec![PathPattern::Exact("/legacy".into())],
                methods: vec![MethodPattern::Exact(HttpMethod::Get)],
                service: "users".into(),
                target: TargetOverride::from_raw(Some("POST"), Some("/v2/users")).unwrap(),
            }],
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
}
