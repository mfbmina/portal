//! Core HTTP API gateway routing domain.

pub mod balancer;
pub mod model;
pub mod ports;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use regex::{Regex, RegexBuilder, RegexSet, RegexSetBuilder};

use self::balancer::{InFlightGuard, ServiceBalancer};
use self::model::{
    ForwardedOutcome, GatewayConfig, GatewayError, HeaderValuePattern, HostPattern, HttpMethod,
    IncomingRequest, MethodPattern, PathPattern, ResolvedTarget, RouteMatchError, RoutingRule,
    ServiceTarget, TargetOverride, UpgradeProtocol, UpstreamRequest, UpstreamResponse,
    normalize_incoming_host, validate_literal_path,
};
use self::model::{ResolvedTimeouts, RuleTimeouts, ServiceTimeouts};
use self::ports::{GatewayDeps, UpstreamForwarder};
use crate::Error;

const MAX_REGEX_SIZE_BYTES: usize = 10 * 1024 * 1024;

#[derive(Debug, Clone)]
enum CompiledHostPattern {
    Any,
    Exact(String),
    Regex { set_idx: usize },
}

#[derive(Debug, Clone)]
enum CompiledPathPattern {
    Any,
    Exact(String),
    Regex { set_idx: usize, regex: Arc<Regex> },
}

#[derive(Debug, Clone)]
enum CompiledHeaderPattern {
    Exact(String),
    Regex { set_idx: usize },
}

#[derive(Debug, Clone)]
struct CompiledRule {
    rule_name: String,
    priority: u32,
    service_name: String,
    balancer: Arc<ServiceBalancer>,
    hosts: Vec<CompiledHostPattern>,
    paths: Vec<CompiledPathPattern>,
    methods: Vec<MethodPattern>,
    headers: BTreeMap<String, CompiledHeaderPattern>,
    target: TargetOverride,
    allowed_upgrades: Vec<UpgradeProtocol>,
    timeouts: ResolvedTimeouts,
    grpc_web: bool,
}

impl CompiledRule {
    fn matches_non_method<'a>(
        &'a self,
        path: &str,
        normalized_host: Option<&str>,
        incoming_headers: &[(String, String)],
        host_matches: Option<&regex::SetMatches>,
        path_matches: Option<&regex::SetMatches>,
        header_matches: &HashMap<&str, Vec<regex::SetMatches>>,
    ) -> Option<Option<&'a Arc<Regex>>> {
        let host_ok = self.hosts.iter().any(|pattern| match pattern {
            CompiledHostPattern::Any => true,
            CompiledHostPattern::Exact(expected) => normalized_host == Some(expected.as_str()),
            CompiledHostPattern::Regex { set_idx } => {
                host_matches.is_some_and(|m| m.matched(*set_idx))
            }
        });
        if !host_ok {
            return None;
        }

        let mut matched_path_regex = None;
        let mut path_ok = false;
        for pattern in &self.paths {
            match pattern {
                CompiledPathPattern::Any => {
                    path_ok = true;
                    break;
                }
                CompiledPathPattern::Exact(expected) if path == expected => {
                    path_ok = true;
                    break;
                }
                CompiledPathPattern::Exact(_) => {}
                CompiledPathPattern::Regex { set_idx, regex }
                    if path_matches.is_some_and(|m| m.matched(*set_idx)) =>
                {
                    path_ok = true;
                    matched_path_regex = Some(regex);
                    break;
                }
                CompiledPathPattern::Regex { .. } => {}
            }
        }
        if !path_ok {
            return None;
        }

        let headers_ok = self
            .headers
            .iter()
            .all(|(req_name, req_val)| match req_val {
                CompiledHeaderPattern::Exact(expected) => incoming_headers
                    .iter()
                    .any(|(name, val)| name.eq_ignore_ascii_case(req_name) && val == expected),
                CompiledHeaderPattern::Regex { set_idx } => header_matches
                    .get(req_name.as_str())
                    .is_some_and(|matches_list| matches_list.iter().any(|m| m.matched(*set_idx))),
            });
        if !headers_ok {
            return None;
        }

        Some(matched_path_regex)
    }

    fn matches_method(&self, method: HttpMethod) -> bool {
        self.methods.iter().any(|pattern| match pattern {
            MethodPattern::Any => true,
            MethodPattern::Exact(expected) => *expected == method,
        })
    }
}

struct RegexSetCollector {
    patterns: Vec<String>,
    index_by_pattern: HashMap<String, usize>,
}

impl RegexSetCollector {
    fn new() -> Self {
        Self {
            patterns: Vec::new(),
            index_by_pattern: HashMap::new(),
        }
    }

    fn register(&mut self, anchored: String) -> usize {
        if let Some(&idx) = self.index_by_pattern.get(&anchored) {
            return idx;
        }
        let idx = self.patterns.len();
        self.index_by_pattern.insert(anchored.clone(), idx);
        self.patterns.push(anchored);
        idx
    }

    fn build(self, kind: &str, case_insensitive: bool) -> Result<Option<RegexSet>, Error> {
        if self.patterns.is_empty() {
            return Ok(None);
        }
        let mut builder = RegexSetBuilder::new(&self.patterns);
        builder.size_limit(MAX_REGEX_SIZE_BYTES);
        builder.case_insensitive(case_insensitive);
        builder
            .build()
            .map(Some)
            .map_err(|err| Error::Validation(format!("invalid {kind} regex: {err}")))
    }
}

fn anchor_regex(raw: &str, kind: &str) -> Result<String, Error> {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return Err(Error::Validation(format!(
            "{kind} regex {raw:?} must be non-empty and free of control characters"
        )));
    }
    // Validate the standalone pattern first so unbalanced parens cannot break out of `^(?:...)$`.
    RegexBuilder::new(raw)
        .size_limit(MAX_REGEX_SIZE_BYTES)
        .build()
        .map_err(|err| Error::Validation(format!("invalid {kind} regex {raw:?}: {err}")))?;
    Ok(format!("^(?:{raw})$"))
}

/// Compiled, immutable, lock-free routing table for concurrent request matching.
#[derive(Debug, Clone)]
pub struct RoutingTable {
    rules: Vec<CompiledRule>,
    exact_path_rules: HashMap<String, Vec<usize>>,
    dynamic_rules: Vec<usize>,
    host_regexes: Option<RegexSet>,
    path_regexes: Option<RegexSet>,
    header_regexes: HashMap<String, RegexSet>,
}

impl RoutingTable {
    /// Validates and compiles a [`GatewayConfig`] into an immutable [`RoutingTable`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::Validation`] on empty/duplicate services, dangling service
    /// references, empty/duplicate rule names, or invalid header/regex matchers.
    pub fn compile(config: GatewayConfig) -> Result<Self, Error> {
        let services = index_services(config.services)?;
        let mut rules = Vec::with_capacity(config.rules.len());
        let mut seen_rule_names = HashSet::new();
        let mut host_collector = RegexSetCollector::new();
        let mut path_collector = RegexSetCollector::new();
        let mut compiled_path_regexes: Vec<Arc<Regex>> = Vec::new();
        let mut header_collectors: HashMap<String, RegexSetCollector> = HashMap::new();

        for rule in config.rules {
            let compiled = compile_rule(
                rule,
                &services,
                &mut seen_rule_names,
                &mut host_collector,
                &mut path_collector,
                &mut compiled_path_regexes,
                &mut header_collectors,
            )?;
            rules.push(compiled);
        }

        // Stable sort descending by priority so equal-priority rules preserve YAML declaration order.
        rules.sort_by_key(|a| std::cmp::Reverse(a.priority));

        let mut exact_path_rules: HashMap<String, Vec<usize>> = HashMap::new();
        let mut dynamic_rules = Vec::new();
        for (idx, rule) in rules.iter().enumerate() {
            let mut has_dynamic = false;
            for pattern in &rule.paths {
                match pattern {
                    CompiledPathPattern::Exact(literal) => {
                        let entry = exact_path_rules.entry(literal.clone()).or_default();
                        if entry.last().copied() != Some(idx) {
                            entry.push(idx);
                        }
                    }
                    CompiledPathPattern::Any | CompiledPathPattern::Regex { .. } => {
                        has_dynamic = true;
                    }
                }
            }
            if has_dynamic {
                dynamic_rules.push(idx);
            }
        }

        let host_regexes = host_collector.build("host", true)?;
        let path_regexes = path_collector.build("path", false)?;
        let mut header_regexes = HashMap::with_capacity(header_collectors.len());
        for (name, collector) in header_collectors {
            if let Some(set) = collector.build(&format!("header {name:?}"), false)? {
                header_regexes.insert(name, set);
            }
        }

        Ok(Self {
            rules,
            exact_path_rules,
            dynamic_rules,
            host_regexes,
            path_regexes,
            header_regexes,
        })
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
        let (resolved, _guard) = self.match_request_with_guard(path, method, host, headers)?;
        Ok(resolved)
    }

    fn match_request_with_guard(
        &self,
        path: &str,
        method: HttpMethod,
        host: Option<&str>,
        headers: &[(String, String)],
    ) -> Result<(ResolvedTarget, Option<InFlightGuard<'_>>), RouteMatchError> {
        if validate_literal_path(path, "request path").is_err() {
            return Err(RouteMatchError::BadRequest);
        }

        let normalized_host = host.and_then(normalize_incoming_host);
        let host_matches = normalized_host
            .as_deref()
            .and_then(|h| self.host_regexes.as_ref().map(|set| set.matches(h)));
        let path_matches = self.path_regexes.as_ref().map(|set| set.matches(path));

        let mut header_matches: HashMap<&str, Vec<regex::SetMatches>> = HashMap::new();
        if !self.header_regexes.is_empty() {
            for (name, val) in headers {
                let lower = name.to_ascii_lowercase();
                if let Some((key, set)) = self.header_regexes.get_key_value(&lower) {
                    header_matches
                        .entry(key.as_str())
                        .or_default()
                        .push(set.matches(val));
                }
            }
        }

        let mut allowed_methods = BTreeSet::new();
        let exact_candidates = self
            .exact_path_rules
            .get(path)
            .map_or(&[][..], Vec::as_slice);
        let candidates = CandidateRules {
            exact: exact_candidates,
            dynamic: &self.dynamic_rules,
            i: 0,
            j: 0,
        };

        for idx in candidates {
            let rule = &self.rules[idx];
            let Some(matched_path_regex) = rule.matches_non_method(
                path,
                normalized_host.as_deref(),
                headers,
                host_matches.as_ref(),
                path_matches.as_ref(),
                &header_matches,
            ) else {
                continue;
            };
            if rule.matches_method(method) {
                let outbound_method = rule.target.method.unwrap_or(method);
                let outbound_path =
                    resolve_outbound_path(path, rule.target.path.as_deref(), matched_path_regex)?;
                let selected = rule.balancer.select();
                let resolved = ResolvedTarget {
                    rule_name: rule.rule_name.clone(),
                    service_name: rule.service_name.clone(),
                    method: outbound_method,
                    upstream_base_url: selected.url.clone(),
                    upstream_path: selected.url.join_path(&outbound_path),
                    allowed_upgrades: rule.allowed_upgrades.clone(),
                    timeouts: rule.timeouts,
                    grpc_web: rule.grpc_web,
                };
                return Ok((resolved, selected.guard));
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

    /// Returns the highest configured per-rule/service `request` timeout in milliseconds, if any.
    #[must_use]
    pub fn max_rule_request_timeout_ms(&self) -> Option<u64> {
        self.rules.iter().filter_map(|r| r.timeouts.request).max()
    }

    /// Validates every compiled rule's effective `connect < request` against process defaults.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Validation`] if any rule has effective `connect >= request`.
    pub fn validate_timeouts_against(
        &self,
        default_connect: u64,
        default_request: u64,
    ) -> Result<(), Error> {
        for rule in &self.rules {
            let connect = rule.timeouts.connect.unwrap_or(default_connect);
            let request = rule.timeouts.request.unwrap_or(default_request);
            if connect >= request {
                return Err(Error::Validation(format!(
                    "rule {:?} effective connect timeout ({connect} ms) must be less than request timeout ({request} ms)",
                    rule.rule_name
                )));
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn exact_path_index_len(&self) -> usize {
        self.exact_path_rules.len()
    }
}

struct CandidateRules<'a> {
    exact: &'a [usize],
    dynamic: &'a [usize],
    i: usize,
    j: usize,
}

impl Iterator for CandidateRules<'_> {
    type Item = usize;

    fn next(&mut self) -> Option<Self::Item> {
        match (self.exact.get(self.i), self.dynamic.get(self.j)) {
            (Some(&e), Some(&d)) if e < d => {
                self.i += 1;
                Some(e)
            }
            (Some(&e), Some(&d)) if d < e => {
                self.j += 1;
                Some(d)
            }
            (Some(&e), Some(_)) => {
                self.i += 1;
                self.j += 1;
                Some(e)
            }
            (Some(&e), None) => {
                self.i += 1;
                Some(e)
            }
            (None, Some(&d)) => {
                self.j += 1;
                Some(d)
            }
            (None, None) => None,
        }
    }
}

fn resolve_outbound_path(
    incoming_path: &str,
    target_path: Option<&str>,
    matched_path_regex: Option<&Arc<Regex>>,
) -> Result<String, RouteMatchError> {
    let Some(template) = target_path else {
        return Ok(incoming_path.to_owned());
    };
    if template.contains('$')
        && let Some(re) = matched_path_regex
        && let Some(caps) = re.captures(incoming_path)
    {
        let mut expanded = String::with_capacity(template.len());
        caps.expand(template, &mut expanded);
        if validate_literal_path(&expanded, "expanded target.path").is_err() {
            return Err(RouteMatchError::BadRequest);
        }
        return Ok(expanded);
    }
    Ok(template.to_owned())
}

fn compile_rule(
    rule: RoutingRule,
    services: &HashMap<String, IndexedService>,
    seen_rule_names: &mut HashSet<String>,
    host_collector: &mut RegexSetCollector,
    path_collector: &mut RegexSetCollector,
    compiled_path_regexes: &mut Vec<Arc<Regex>>,
    header_collectors: &mut HashMap<String, RegexSetCollector>,
) -> Result<CompiledRule, Error> {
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
    let indexed_service = services.get(&service_name).ok_or_else(|| {
        Error::Validation(format!(
            "rule {rule_name:?} references unknown service {service_name:?}"
        ))
    })?;
    let balancer = Arc::clone(&indexed_service.balancer);
    let allowed_upgrades = rule
        .upgrades
        .unwrap_or_else(|| indexed_service.upgrades.clone());
    let timeouts =
        resolve_and_validate_rule_timeouts(&rule_name, indexed_service.timeouts, rule.timeouts)?;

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

    let compiled_hosts = hosts
        .into_iter()
        .map(|h| match h {
            HostPattern::Any => Ok(CompiledHostPattern::Any),
            HostPattern::Exact(s) => Ok(CompiledHostPattern::Exact(s)),
            HostPattern::Regex(raw) => {
                let anchored = anchor_regex(&raw, "host")?;
                let set_idx = host_collector.register(anchored);
                Ok(CompiledHostPattern::Regex { set_idx })
            }
        })
        .collect::<Result<Vec<_>, Error>>()?;

    let compiled_paths = paths
        .into_iter()
        .map(|p| match p {
            PathPattern::Any => Ok(CompiledPathPattern::Any),
            PathPattern::Exact(s) => Ok(CompiledPathPattern::Exact(s)),
            PathPattern::Regex(raw) => {
                let anchored = anchor_regex(&raw, "path")?;
                let set_idx = path_collector.register(anchored.clone());
                let regex = if let Some(existing) = compiled_path_regexes.get(set_idx) {
                    Arc::clone(existing)
                } else {
                    let compiled = RegexBuilder::new(&anchored)
                        .size_limit(MAX_REGEX_SIZE_BYTES)
                        .build()
                        .map_err(|err| Error::Validation(format!("invalid path regex: {err}")))?;
                    let arc = Arc::new(compiled);
                    compiled_path_regexes.push(Arc::clone(&arc));
                    arc
                };
                Ok(CompiledPathPattern::Regex { set_idx, regex })
            }
        })
        .collect::<Result<Vec<_>, Error>>()?;

    let compiled_headers = headers
        .into_iter()
        .map(|(name, val)| match val {
            HeaderValuePattern::Exact(s) => Ok((name, CompiledHeaderPattern::Exact(s))),
            HeaderValuePattern::Regex(raw) => {
                let anchored = anchor_regex(&raw, &format!("header {name:?}"))?;
                let set_idx = header_collectors
                    .entry(name.clone())
                    .or_insert_with(RegexSetCollector::new)
                    .register(anchored);
                Ok((name, CompiledHeaderPattern::Regex { set_idx }))
            }
        })
        .collect::<Result<BTreeMap<_, _>, Error>>()?;

    Ok(CompiledRule {
        rule_name,
        priority,
        service_name,
        balancer,
        hosts: compiled_hosts,
        paths: compiled_paths,
        methods,
        headers: compiled_headers,
        target: rule.target,
        allowed_upgrades,
        timeouts,
        grpc_web: rule.grpc_web.unwrap_or(indexed_service.grpc_web),
    })
}

fn validate_non_zero_timeout(value: Option<u64>, label: &str) -> Result<(), Error> {
    if value == Some(0) {
        return Err(Error::Validation(format!(
            "{label} timeout must be greater than 0 ms"
        )));
    }
    Ok(())
}

fn resolve_and_validate_rule_timeouts(
    rule_name: &str,
    service: ServiceTimeouts,
    rule: RuleTimeouts,
) -> Result<ResolvedTimeouts, Error> {
    validate_non_zero_timeout(rule.request, &format!("rule {rule_name:?} request"))?;
    validate_non_zero_timeout(rule.idle, &format!("rule {rule_name:?} idle"))?;
    let resolved = ResolvedTimeouts {
        connect: service.connect,
        request: rule.request.or(service.request),
        idle: rule.idle.or(service.idle),
    };
    if let (Some(c), Some(r)) = (resolved.connect, resolved.request)
        && c >= r
    {
        return Err(Error::Validation(format!(
            "rule {rule_name:?} connect timeout ({c} ms) must be less than request timeout ({r} ms)"
        )));
    }
    Ok(resolved)
}

fn compute_priority(
    hosts: &[HostPattern],
    paths: &[PathPattern],
    methods: &[MethodPattern],
    headers: &BTreeMap<String, HeaderValuePattern>,
) -> u32 {
    let mut points: u32 = 0;

    for host in hosts {
        match host {
            HostPattern::Exact(h) => {
                let chars = u32::try_from(h.chars().count()).unwrap_or(u32::MAX);
                points = points.saturating_add(chars);
            }
            HostPattern::Regex(_) => {
                points = points.saturating_add(1);
            }
            HostPattern::Any => {}
        }
    }
    for path in paths {
        match path {
            PathPattern::Exact(p) => {
                let chars = u32::try_from(p.chars().count()).unwrap_or(u32::MAX);
                points = points.saturating_add(chars);
            }
            PathPattern::Regex(_) => {
                points = points.saturating_add(1);
            }
            PathPattern::Any => {}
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
    headers: BTreeMap<String, HeaderValuePattern>,
) -> Result<BTreeMap<String, HeaderValuePattern>, Error> {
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
        let raw_val = match &value {
            HeaderValuePattern::Exact(v) | HeaderValuePattern::Regex(v) => v,
        };
        if raw_val.chars().any(char::is_control) {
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

struct IndexedService {
    balancer: Arc<ServiceBalancer>,
    upgrades: Vec<UpgradeProtocol>,
    timeouts: ServiceTimeouts,
    grpc_web: bool,
}

fn index_services(services: Vec<ServiceTarget>) -> Result<HashMap<String, IndexedService>, Error> {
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
        validate_non_zero_timeout(svc.timeouts.connect, &format!("service {name:?} connect"))?;
        validate_non_zero_timeout(svc.timeouts.request, &format!("service {name:?} request"))?;
        validate_non_zero_timeout(svc.timeouts.idle, &format!("service {name:?} idle"))?;
        if let (Some(c), Some(r)) = (svc.timeouts.connect, svc.timeouts.request)
            && c >= r
        {
            return Err(Error::Validation(format!(
                "service {name:?} connect timeout ({c} ms) must be less than request timeout ({r} ms)"
            )));
        }
        if svc.targets.is_empty() {
            return Err(Error::Validation(format!(
                "service {name:?} must declare at least one target"
            )));
        }
        for endpoint in &svc.targets {
            model::ServiceEndpoint::validate_weight(endpoint.weight)?;
        }
        let indexed = IndexedService {
            balancer: Arc::new(ServiceBalancer::new(svc.balancer, svc.targets)),
            upgrades: svc.upgrades,
            timeouts: svc.timeouts,
            grpc_web: svc.grpc_web,
        };
        if map.insert(name.clone(), indexed).is_some() {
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
        self.forward_request_with_rule(incoming).await.result
    }

    /// Matches an incoming request and forwards it upstream, returning the matched rule name
    /// alongside the result for telemetry attribution.
    pub async fn forward_request_with_rule<B: Send + 'static>(
        &self,
        incoming: IncomingRequest<B>,
    ) -> ForwardedOutcome<B>
    where
        D: GatewayDeps<B>,
    {
        let (resolved, _in_flight_guard) = match self.routing_table.match_request_with_guard(
            &incoming.path,
            incoming.method,
            incoming.original_host.as_deref(),
            &incoming.headers,
        ) {
            Ok(pair) => pair,
            Err(err) => {
                return ForwardedOutcome {
                    rule_name: None,
                    result: Err(err.into()),
                };
            }
        };

        let rule_name = resolved.rule_name.clone();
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
            allowed_upgrades: resolved.allowed_upgrades,
            requested_upgrade: incoming.requested_upgrade,
            timeouts: resolved.timeouts,
            grpc_web: resolved.grpc_web,
            body: incoming.body,
        };

        let result = self.deps.forwarder().forward(request).await;
        ForwardedOutcome {
            rule_name: Some(rule_name),
            result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::model::*;
    use super::*;

    fn sample_service(name: &str, url: &str) -> ServiceTarget {
        ServiceTarget::single(name, UpstreamBaseUrl::parse(url).unwrap())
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
            upgrades: None,
            timeouts: RuleTimeouts::default(),
            grpc_web: None,
        }
    }

    #[test]
    fn parses_upgrade_protocol_case_insensitively_and_rejects_unknown() {
        assert_eq!(
            UpgradeProtocol::parse("websocket").unwrap(),
            UpgradeProtocol::WebSocket
        );
        assert_eq!(
            UpgradeProtocol::parse("WebSocket").unwrap(),
            UpgradeProtocol::WebSocket
        );
        assert!(matches!(
            UpgradeProtocol::parse("h2c"),
            Err(Error::Validation(_))
        ));
        assert!(matches!(
            UpgradeProtocol::parse(""),
            Err(Error::Validation(_))
        ));
    }

    #[test]
    fn resolves_rule_upgrades_inheriting_overriding_and_disabling_service_default() {
        let mut ws_service = sample_service("realtime", "http://127.0.0.1:9001");
        ws_service.upgrades = vec![UpgradeProtocol::WebSocket];
        let http_service = sample_service("api", "http://127.0.0.1:9002");

        let mut inherit_rule = rule(
            "inherit-ws",
            vec![PathPattern::parse("/ws").unwrap()],
            vec![MethodPattern::Exact(HttpMethod::Get)],
            "realtime",
            TargetOverride::default(),
        );
        inherit_rule.upgrades = None;

        let mut opt_out_rule = rule(
            "opt-out",
            vec![PathPattern::parse("/status").unwrap()],
            vec![MethodPattern::Exact(HttpMethod::Get)],
            "realtime",
            TargetOverride::default(),
        );
        opt_out_rule.upgrades = Some(vec![]);

        let mut opt_in_rule = rule(
            "opt-in",
            vec![PathPattern::parse("/stream").unwrap()],
            vec![MethodPattern::Exact(HttpMethod::Get)],
            "api",
            TargetOverride::default(),
        );
        opt_in_rule.upgrades = Some(vec![UpgradeProtocol::WebSocket]);

        let table = compile_single(
            vec![ws_service, http_service],
            vec![inherit_rule, opt_out_rule, opt_in_rule],
        );

        let inherited = table
            .match_request("/ws", HttpMethod::Get, None, &[])
            .unwrap();
        assert_eq!(inherited.allowed_upgrades, vec![UpgradeProtocol::WebSocket]);

        let opted_out = table
            .match_request("/status", HttpMethod::Get, None, &[])
            .unwrap();
        assert!(opted_out.allowed_upgrades.is_empty());

        let opted_in = table
            .match_request("/stream", HttpMethod::Get, None, &[])
            .unwrap();
        assert_eq!(opted_in.allowed_upgrades, vec![UpgradeProtocol::WebSocket]);
    }

    #[test]
    fn resolves_service_and_rule_timeouts_and_validates_bounds() {
        let mut svc = sample_service("llm", "http://127.0.0.1:9001");
        svc.timeouts = ServiceTimeouts {
            connect: Some(1_500),
            request: Some(20_000),
            idle: Some(45_000),
        };

        let inherit_rule = rule(
            "inherit",
            vec![PathPattern::parse("/chat").unwrap()],
            vec![MethodPattern::Exact(HttpMethod::Post)],
            "llm",
            TargetOverride::default(),
        );

        let mut override_rule = rule(
            "override",
            vec![PathPattern::parse("/batch").unwrap()],
            vec![MethodPattern::Exact(HttpMethod::Post)],
            "llm",
            TargetOverride::default(),
        );
        override_rule.timeouts = RuleTimeouts {
            request: Some(60_000),
            idle: Some(120_000),
        };

        let table = compile_single(vec![svc.clone()], vec![inherit_rule, override_rule]);
        let hit1 = table
            .match_request("/chat", HttpMethod::Post, None, &[])
            .unwrap();
        assert_eq!(
            hit1.timeouts,
            ResolvedTimeouts {
                connect: Some(1_500),
                request: Some(20_000),
                idle: Some(45_000),
            }
        );

        let hit2 = table
            .match_request("/batch", HttpMethod::Post, None, &[])
            .unwrap();
        assert_eq!(
            hit2.timeouts,
            ResolvedTimeouts {
                connect: Some(1_500),
                request: Some(60_000),
                idle: Some(120_000),
            }
        );

        // Zero or inverted (connect >= request) must be rejected at compile time.
        let mut bad_zero = svc.clone();
        bad_zero.timeouts.idle = Some(0);
        assert!(matches!(
            RoutingTable::compile(GatewayConfig {
                services: vec![bad_zero],
                rules: vec![],
            }),
            Err(Error::Validation(_))
        ));

        let mut bad_inverted = svc;
        bad_inverted.timeouts = ServiceTimeouts {
            connect: Some(10_000),
            request: Some(5_000),
            idle: None,
        };
        assert!(matches!(
            RoutingTable::compile(GatewayConfig {
                services: vec![bad_inverted],
                rules: vec![],
            }),
            Err(Error::Validation(_))
        ));

        // Mixed YAML override + process default validation and max_rule_request_timeout_ms.
        assert_eq!(table.max_rule_request_timeout_ms(), Some(60_000));
        assert!(table.validate_timeouts_against(2_000, 15_000).is_ok());

        let mut partial_rule = rule(
            "partial",
            vec![PathPattern::parse("/partial").unwrap()],
            vec![MethodPattern::Exact(HttpMethod::Get)],
            "partial-svc",
            TargetOverride::default(),
        );
        partial_rule.timeouts = RuleTimeouts {
            request: Some(1_000),
            idle: None,
        };
        let partial_table = compile_single(
            vec![sample_service("partial-svc", "http://127.0.0.1:9002")],
            vec![partial_rule],
        );
        assert!(matches!(
            partial_table.validate_timeouts_against(2_000, 15_000),
            Err(Error::Validation(_))
        ));

        let no_override_table = compile_single(
            vec![sample_service("plain", "http://127.0.0.1:9002")],
            vec![rule(
                "plain",
                vec![],
                vec![],
                "plain",
                TargetOverride::default(),
            )],
        );
        assert_eq!(no_override_table.max_rule_request_timeout_ms(), None);
        assert!(
            no_override_table
                .validate_timeouts_against(2_000, 15_000)
                .is_ok()
        );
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
                upgrades: None,
                timeouts: RuleTimeouts::default(),
                grpc_web: None,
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
        headers.insert("X-Env".into(), HeaderValuePattern::Exact("prod".into()));
        headers.insert("x-tier".into(), HeaderValuePattern::Exact("gold".into()));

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
                upgrades: None,
                timeouts: RuleTimeouts::default(),
                grpc_web: None,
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
        headers.insert("foo".into(), HeaderValuePattern::Exact("bar".into()));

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
                upgrades: None,
                timeouts: RuleTimeouts::default(),
                grpc_web: None,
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
        bad_name.insert("bad name".into(), HeaderValuePattern::Exact("val".into()));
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
                    upgrades: None,
                    timeouts: RuleTimeouts::default(),
                    grpc_web: None,
                }],
            }),
            Err(Error::Validation(_))
        ));

        let mut bad_val = BTreeMap::new();
        bad_val.insert(
            "x-test".into(),
            HeaderValuePattern::Exact("bad\r\nval".into()),
        );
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
                    upgrades: None,
                    timeouts: RuleTimeouts::default(),
                    grpc_web: None,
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
                requested_upgrade: None,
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
                requested_upgrade: None,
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
                requested_upgrade: None,
            }))
            .unwrap_err();
        assert_eq!(err_504, GatewayError::GatewayTimeout);
    }

    #[test]
    fn point_system_prioritizes_more_specific_rule_declared_later() {
        let mut headers = BTreeMap::new();
        headers.insert("x-env".into(), HeaderValuePattern::Exact("prod".into()));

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
                    upgrades: None,
                    timeouts: RuleTimeouts::default(),
                    grpc_web: None,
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

    #[test]
    fn matches_auto_anchored_regex_paths_hosts_and_headers() {
        let mut headers = BTreeMap::new();
        headers.insert(
            "x-api-version".into(),
            HeaderValuePattern::Regex(r"202[5-7]-\d{2}".into()),
        );
        let table = compile_single(
            vec![sample_service("svc", "http://127.0.0.1:9001")],
            vec![RoutingRule {
                name: "regex-rule".into(),
                priority: None,
                hosts: vec![HostPattern::Regex(r"api-\d+\.example\.com".into())],
                paths: vec![PathPattern::Regex(r"/v1/users/[0-9a-f]+".into())],
                methods: vec![MethodPattern::Exact(HttpMethod::Get)],
                headers,
                service: "svc".into(),
                target: TargetOverride::default(),
                upgrades: None,
                timeouts: RuleTimeouts::default(),
                grpc_web: None,
            }],
        );

        let matched = table
            .match_request(
                "/v1/users/abc123",
                HttpMethod::Get,
                Some("API-42.example.com:8443"),
                &[("X-Api-Version".into(), "2027-01".into())],
            )
            .unwrap();
        assert_eq!(matched.rule_name, "regex-rule");

        // Auto-anchoring must reject partial substring matches.
        for (p, h, hdr) in [
            ("/prefix/v1/users/abc123", "api-42.example.com", "2027-01"),
            ("/v1/users/abc123/extra", "api-42.example.com", "2027-01"),
            ("/v1/users/abc123", "evil-api-42.example.com", "2027-01"),
            ("/v1/users/abc123", "api-42.example.com", "v2027-01"),
        ] {
            assert_eq!(
                table
                    .match_request(
                        p,
                        HttpMethod::Get,
                        Some(h),
                        &[("x-api-version".into(), hdr.into())],
                    )
                    .unwrap_err(),
                RouteMatchError::NotFound,
                "expected NotFound for partial match ({p}, {h}, {hdr})"
            );
        }
    }

    #[test]
    fn expands_target_path_captures_on_winning_regex_rule() {
        let table = compile_single(
            vec![sample_service("svc", "http://127.0.0.1:9001/api")],
            vec![RoutingRule {
                name: "rewrite".into(),
                priority: None,
                hosts: vec![],
                paths: vec![PathPattern::Regex(
                    r"/v1/users/([0-9]+)/orders/([a-z]+)".into(),
                )],
                methods: vec![MethodPattern::Exact(HttpMethod::Get)],
                headers: BTreeMap::new(),
                service: "svc".into(),
                target: TargetOverride::from_raw(None, Some("/v2/orders/$2/for/$1")).unwrap(),
                upgrades: None,
                timeouts: RuleTimeouts::default(),
                grpc_web: None,
            }],
        );

        let matched = table
            .match_request("/v1/users/42/orders/books", HttpMethod::Get, None, &[])
            .unwrap();
        assert_eq!(matched.upstream_path, "/api/v2/orders/books/for/42");
    }

    #[test]
    fn rejects_invalid_regex_patterns_at_compile_time() {
        for bad in ["/v1/(unclosed", "/v1/users)|(?:/admin"] {
            let res = RoutingTable::compile(GatewayConfig {
                services: vec![sample_service("svc", "http://127.0.0.1:9001")],
                rules: vec![RoutingRule {
                    name: "bad-regex".into(),
                    priority: None,
                    hosts: vec![],
                    paths: vec![PathPattern::Regex(bad.into())],
                    methods: vec![],
                    headers: BTreeMap::new(),
                    service: "svc".into(),
                    target: TargetOverride::default(),
                    upgrades: None,
                    timeouts: RuleTimeouts::default(),
                    grpc_web: None,
                }],
            });
            assert!(
                matches!(res, Err(Error::Validation(_))),
                "expected Validation error for {bad:?}"
            );
        }
    }

    #[test]
    fn prioritizes_exact_match_over_regex_match_when_priority_omitted() {
        let regex_rule = RoutingRule {
            name: "regex-users".into(),
            priority: None,
            hosts: vec![],
            paths: vec![PathPattern::Regex(r"/users/.*".into())],
            methods: vec![MethodPattern::Exact(HttpMethod::Get)],
            headers: BTreeMap::new(),
            service: "svc-a".into(),
            target: TargetOverride::default(),
            upgrades: None,
            timeouts: RuleTimeouts::default(),
            grpc_web: None,
        };
        let exact_rule = RoutingRule {
            name: "exact-users-me".into(),
            priority: None,
            hosts: vec![],
            paths: vec![PathPattern::Exact("/users/me".into())],
            methods: vec![MethodPattern::Exact(HttpMethod::Get)],
            headers: BTreeMap::new(),
            service: "svc-b".into(),
            target: TargetOverride::default(),
            upgrades: None,
            timeouts: RuleTimeouts::default(),
            grpc_web: None,
        };

        let table = compile_single(
            vec![
                sample_service("svc-a", "http://127.0.0.1:9001"),
                sample_service("svc-b", "http://127.0.0.1:9002"),
            ],
            vec![regex_rule, exact_rule],
        );

        let matched = table
            .match_request("/users/me", HttpMethod::Get, None, &[])
            .unwrap();
        assert_eq!(matched.rule_name, "exact-users-me");
    }

    #[test]
    fn rejects_unsafe_expanded_target_path_and_empty_or_control_regexes() {
        // Control characters and empty regexes must fail compilation.
        for bad in ["", "/v1/\nusers"] {
            let res = RoutingTable::compile(GatewayConfig {
                services: vec![sample_service("svc", "http://127.0.0.1:9001")],
                rules: vec![RoutingRule {
                    name: "bad".into(),
                    priority: None,
                    hosts: vec![],
                    paths: vec![PathPattern::Regex(bad.into())],
                    methods: vec![],
                    headers: BTreeMap::new(),
                    service: "svc".into(),
                    target: TargetOverride::default(),
                    upgrades: None,
                    timeouts: RuleTimeouts::default(),
                    grpc_web: None,
                }],
            });
            assert!(matches!(res, Err(Error::Validation(_))));
        }

        // Capture expansion that produces an authority-confusion path `//...` must return BadRequest.
        let table = compile_single(
            vec![sample_service("svc", "http://127.0.0.1:9001")],
            vec![RoutingRule {
                name: "unsafe-expand".into(),
                priority: None,
                hosts: vec![],
                paths: vec![PathPattern::Regex(r"/proxy(/.*)".into())],
                methods: vec![MethodPattern::Exact(HttpMethod::Get)],
                headers: BTreeMap::new(),
                service: "svc".into(),
                target: TargetOverride::from_raw(None, Some("/$1")).unwrap(),
                upgrades: None,
                timeouts: RuleTimeouts::default(),
                grpc_web: None,
            }],
        );
        assert_eq!(
            table
                .match_request("/proxy/evil", HttpMethod::Get, None, &[])
                .unwrap_err(),
            RouteMatchError::BadRequest
        );
    }

    #[test]
    fn shares_regex_set_indices_across_multiple_rules() {
        let mut h1 = BTreeMap::new();
        h1.insert("x-ver".into(), HeaderValuePattern::Regex(r"v1\.\d+".into()));
        let mut h2 = BTreeMap::new();
        h2.insert("x-ver".into(), HeaderValuePattern::Regex(r"v2\.\d+".into()));

        let table = compile_single(
            vec![
                sample_service("svc-1", "http://127.0.0.1:9001"),
                sample_service("svc-2", "http://127.0.0.1:9002"),
            ],
            vec![
                RoutingRule {
                    name: "r1".into(),
                    priority: None,
                    hosts: vec![HostPattern::Regex(r".*\.example\.com".into())],
                    paths: vec![PathPattern::Regex(r"/items/\d+".into())],
                    methods: vec![MethodPattern::Exact(HttpMethod::Get)],
                    headers: h1,
                    service: "svc-1".into(),
                    target: TargetOverride::default(),
                    upgrades: None,
                    timeouts: RuleTimeouts::default(),
                    grpc_web: None,
                },
                RoutingRule {
                    name: "r2".into(),
                    priority: None,
                    hosts: vec![HostPattern::Regex(r".*\.example\.com".into())],
                    paths: vec![PathPattern::Regex(r"/items/\d+".into())],
                    methods: vec![MethodPattern::Exact(HttpMethod::Get)],
                    headers: h2,
                    service: "svc-2".into(),
                    target: TargetOverride::default(),
                    upgrades: None,
                    timeouts: RuleTimeouts::default(),
                    grpc_web: None,
                },
            ],
        );

        let m2 = table
            .match_request(
                "/items/99",
                HttpMethod::Get,
                Some("app.example.com"),
                &[("x-ver".into(), "v2.3".into())],
            )
            .unwrap();
        assert_eq!(m2.rule_name, "r2");
    }

    #[tokio::test]
    async fn forward_request_with_rule_returns_matched_rule_on_success_and_error() {
        struct StubForwarder {
            fail: bool,
        }
        #[async_trait::async_trait]
        impl UpstreamForwarder<Vec<u8>> for StubForwarder {
            async fn forward(
                &self,
                request: UpstreamRequest<Vec<u8>>,
            ) -> Result<UpstreamResponse<Vec<u8>>, GatewayError> {
                if self.fail {
                    return Err(GatewayError::BadGateway("upstream down".to_owned()));
                }
                Ok(UpstreamResponse {
                    status: 200,
                    headers: vec![],
                    body: request.body,
                })
            }
        }
        struct StubDeps(StubForwarder);
        impl GatewayDeps<Vec<u8>> for StubDeps {
            type Forwarder = StubForwarder;
            fn forwarder(&self) -> &Self::Forwarder {
                &self.0
            }
        }

        let rt = Arc::new(compile_single(
            vec![sample_service("svc", "http://127.0.0.1:9001")],
            vec![RoutingRule {
                name: "users-get".to_owned(),
                priority: None,
                hosts: vec![],
                paths: vec![PathPattern::Exact("/users".to_owned())],
                methods: vec![MethodPattern::Exact(HttpMethod::Get)],
                headers: std::collections::BTreeMap::new(),
                service: "svc".to_owned(),
                target: TargetOverride::default(),
                upgrades: None,
                timeouts: RuleTimeouts::default(),
                grpc_web: None,
            }],
        ));

        let svc = GatewayService::new(rt.clone(), StubDeps(StubForwarder { fail: false }));
        let outcome = svc
            .forward_request_with_rule(IncomingRequest {
                path: "/users".to_owned(),
                raw_query: None,
                method: HttpMethod::Get,
                headers: vec![],
                client_ip: None,
                original_host: None,
                original_proto: None,
                body: Vec::new(),
                requested_upgrade: None,
            })
            .await;
        assert_eq!(outcome.rule_name.as_deref(), Some("users-get"));
        assert_eq!(outcome.result.unwrap().status, 200);

        let failing_svc = GatewayService::new(rt, StubDeps(StubForwarder { fail: true }));
        let err_outcome = failing_svc
            .forward_request_with_rule(IncomingRequest {
                path: "/users".to_owned(),
                raw_query: None,
                method: HttpMethod::Get,
                headers: vec![],
                client_ip: None,
                original_host: None,
                original_proto: None,
                body: Vec::new(),
                requested_upgrade: None,
            })
            .await;
        assert_eq!(err_outcome.rule_name.as_deref(), Some("users-get"));
        assert!(matches!(
            err_outcome.result,
            Err(GatewayError::BadGateway(_))
        ));

        let miss_outcome = failing_svc
            .forward_request_with_rule(IncomingRequest {
                path: "/missing".to_owned(),
                raw_query: None,
                method: HttpMethod::Get,
                headers: vec![],
                client_ip: None,
                original_host: None,
                original_proto: None,
                body: Vec::new(),
                requested_upgrade: None,
            })
            .await;
        assert!(miss_outcome.rule_name.is_none());
        assert_eq!(miss_outcome.result.unwrap_err(), GatewayError::NotFound);
    }

    #[test]
    fn exact_path_index_preserves_precedence_and_405_across_100_rules() {
        let mut rules = Vec::new();
        for i in 0..100 {
            rules.push(RoutingRule {
                name: format!("exact-{i}"),
                priority: None,
                hosts: vec![],
                paths: vec![PathPattern::Exact(format!("/svc/{i}"))],
                methods: vec![MethodPattern::Exact(HttpMethod::Get)],
                headers: BTreeMap::new(),
                service: "svc".to_owned(),
                target: TargetOverride::default(),
                upgrades: None,
                timeouts: RuleTimeouts::default(),
                grpc_web: None,
            });
        }
        // Higher-priority regex override on /svc/42 for POST, plus a fallback wildcard.
        rules.push(RoutingRule {
            name: "regex-42-post".to_owned(),
            priority: Some(200),
            hosts: vec![],
            paths: vec![PathPattern::Regex("^/svc/42$".to_owned())],
            methods: vec![MethodPattern::Exact(HttpMethod::Post)],
            headers: BTreeMap::new(),
            service: "svc".to_owned(),
            target: TargetOverride::default(),
            upgrades: None,
            timeouts: RuleTimeouts::default(),
            grpc_web: None,
        });
        rules.push(RoutingRule {
            name: "fallback-get".to_owned(),
            priority: Some(1),
            hosts: vec![],
            paths: vec![PathPattern::Any],
            methods: vec![MethodPattern::Exact(HttpMethod::Get)],
            headers: BTreeMap::new(),
            service: "svc".to_owned(),
            target: TargetOverride::default(),
            upgrades: None,
            timeouts: RuleTimeouts::default(),
            grpc_web: None,
        });

        let table = compile_single(
            vec![ServiceTarget::single(
                "svc",
                UpstreamBaseUrl::parse("http://upstream:8080").unwrap(),
            )],
            rules,
        );

        assert_eq!(table.exact_path_index_len(), 100);

        let hit = table
            .match_request("/svc/42", HttpMethod::Get, None, &[])
            .unwrap();
        assert_eq!(hit.rule_name, "exact-42");

        let post_hit = table
            .match_request("/svc/42", HttpMethod::Post, None, &[])
            .unwrap();
        assert_eq!(post_hit.rule_name, "regex-42-post");

        let err = table
            .match_request("/svc/7", HttpMethod::Delete, None, &[])
            .unwrap_err();
        assert_eq!(
            err,
            RouteMatchError::MethodNotAllowed {
                allow: vec![HttpMethod::Get]
            }
        );

        let fallback = table
            .match_request("/unlisted", HttpMethod::Get, None, &[])
            .unwrap();
        assert_eq!(fallback.rule_name, "fallback-get");
    }

    #[test]
    fn parses_balancer_algorithm_and_rejects_unknown_values() {
        assert_eq!(BalancerAlgorithm::default(), BalancerAlgorithm::RoundRobin);
        assert_eq!(
            BalancerAlgorithm::parse("round_robin").unwrap(),
            BalancerAlgorithm::RoundRobin
        );
        assert_eq!(
            BalancerAlgorithm::parse("least_requests").unwrap(),
            BalancerAlgorithm::LeastRequests
        );
        assert_eq!(
            BalancerAlgorithm::parse("random").unwrap(),
            BalancerAlgorithm::Random
        );
        assert!(matches!(
            BalancerAlgorithm::parse("sticky"),
            Err(Error::Validation(_))
        ));
    }

    #[test]
    fn compiles_weighted_targets_and_rejects_invalid_targets_or_weights() {
        let table = RoutingTable::compile(GatewayConfig {
            services: vec![ServiceTarget {
                name: "api".into(),
                balancer: BalancerAlgorithm::LeastRequests,
                targets: vec![
                    ServiceEndpoint::new(
                        UpstreamBaseUrl::parse("http://127.0.0.1:9001").unwrap(),
                        200,
                    )
                    .unwrap(),
                    ServiceEndpoint::new(
                        UpstreamBaseUrl::parse("http://127.0.0.1:9002").unwrap(),
                        100,
                    )
                    .unwrap(),
                ],
                upgrades: vec![],
                timeouts: ServiceTimeouts::default(),
                grpc_web: false,
            }],
            rules: vec![rule(
                "all",
                vec![],
                vec![],
                "api",
                TargetOverride::default(),
            )],
        })
        .unwrap();
        let resolved = table
            .match_request("/health", HttpMethod::Get, None, &[])
            .unwrap();
        assert_eq!(resolved.upstream_base_url.as_str(), "http://127.0.0.1:9001");

        // Empty targets must be rejected.
        let empty = RoutingTable::compile(GatewayConfig {
            services: vec![ServiceTarget {
                name: "api".into(),
                balancer: BalancerAlgorithm::RoundRobin,
                targets: vec![],
                upgrades: vec![],
                timeouts: ServiceTimeouts::default(),
                grpc_web: false,
            }],
            rules: vec![],
        });
        assert!(matches!(empty, Err(Error::Validation(_))));

        // Zero or out-of-range weights must be rejected by both constructor and compiler.
        assert!(matches!(
            ServiceEndpoint::new(UpstreamBaseUrl::parse("http://127.0.0.1:9001").unwrap(), 0),
            Err(Error::Validation(_))
        ));
        assert!(matches!(
            ServiceEndpoint::new(
                UpstreamBaseUrl::parse("http://127.0.0.1:9001").unwrap(),
                65_536
            ),
            Err(Error::Validation(_))
        ));
        let invalid_struct_weight = RoutingTable::compile(GatewayConfig {
            services: vec![ServiceTarget {
                name: "api".into(),
                balancer: BalancerAlgorithm::RoundRobin,
                targets: vec![ServiceEndpoint {
                    url: UpstreamBaseUrl::parse("http://127.0.0.1:9001").unwrap(),
                    weight: 0,
                }],
                upgrades: vec![],
                timeouts: ServiceTimeouts::default(),
                grpc_web: false,
            }],
            rules: vec![],
        });
        assert!(matches!(invalid_struct_weight, Err(Error::Validation(_))));
    }

    #[test]
    fn resolves_rule_grpc_web_inheriting_and_overriding_service_default() {
        let mut svc_enabled = sample_service("grpc-on", "h2c://127.0.0.1:50051");
        svc_enabled.grpc_web = true;
        let svc_disabled = sample_service("grpc-off", "h2c://127.0.0.1:50052");

        let mut r_inherit = rule(
            "inherit",
            vec![PathPattern::Exact("/inherit".into())],
            vec![],
            "grpc-on",
            TargetOverride::default(),
        );
        r_inherit.grpc_web = None;
        let mut r_disable = rule(
            "disable",
            vec![PathPattern::Exact("/disable".into())],
            vec![],
            "grpc-on",
            TargetOverride::default(),
        );
        r_disable.grpc_web = Some(false);
        let mut r_enable = rule(
            "enable",
            vec![PathPattern::Exact("/enable".into())],
            vec![],
            "grpc-off",
            TargetOverride::default(),
        );
        r_enable.grpc_web = Some(true);

        let table = RoutingTable::compile(GatewayConfig {
            services: vec![svc_enabled, svc_disabled],
            rules: vec![r_inherit, r_disable, r_enable],
        })
        .unwrap();

        assert!(
            table
                .match_request("/inherit", HttpMethod::Post, None, &[])
                .unwrap()
                .grpc_web
        );
        assert!(
            !table
                .match_request("/disable", HttpMethod::Post, None, &[])
                .unwrap()
                .grpc_web
        );
        assert!(
            table
                .match_request("/enable", HttpMethod::Post, None, &[])
                .unwrap()
                .grpc_web
        );
    }
}
