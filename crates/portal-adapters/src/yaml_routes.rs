//! Declarative YAML routing manifest loader implementing [`RouteConfigSource`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use portal_core::Error;
use portal_core::gateway::model::{
    BalancerAlgorithm, DEFAULT_TARGET_WEIGHT, GatewayConfig, HeaderValuePattern, HostPattern,
    MethodPattern, PathPattern, RoutingRule, RuleTimeouts, ServiceEndpoint, ServiceTarget,
    ServiceTimeouts, TargetOverride, UpgradeProtocol, UpstreamBaseUrl,
};
use portal_core::gateway::normalize_rule_headers;
use portal_core::gateway::ports::RouteConfigSource;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGatewayYaml {
    services: Vec<RawServiceYaml>,
    rules: Vec<RawRuleYaml>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawServiceYaml {
    name: String,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    balancer: Option<String>,
    #[serde(default)]
    targets: Option<Vec<RawServiceTargetYaml>>,
    #[serde(default)]
    upgrades: Vec<String>,
    #[serde(default)]
    timeouts: Option<RawServiceTimeoutsYaml>,
    #[serde(default)]
    grpc_web: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawServiceTimeoutsYaml {
    #[serde(default)]
    connect: Option<u64>,
    #[serde(default)]
    request: Option<u64>,
    #[serde(default)]
    idle: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawServiceTargetYaml {
    url: String,
    #[serde(default)]
    weight: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum RawMatcherYaml {
    Exact(String),
    Regex(String),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRuleYaml {
    name: String,
    #[serde(default)]
    priority: Option<i64>,
    #[serde(default)]
    hosts: Vec<RawMatcherYaml>,
    #[serde(default)]
    paths: Vec<RawMatcherYaml>,
    #[serde(default)]
    methods: Vec<String>,
    #[serde(default)]
    headers: BTreeMap<String, RawMatcherYaml>,
    service: String,
    #[serde(default)]
    target: Option<RawTargetYaml>,
    #[serde(default)]
    upgrades: Option<Vec<String>>,
    #[serde(default)]
    timeouts: Option<RawRuleTimeoutsYaml>,
    #[serde(default)]
    grpc_web: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRuleTimeoutsYaml {
    #[serde(default)]
    request: Option<u64>,
    #[serde(default)]
    idle: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTargetYaml {
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    path: Option<String>,
}

/// Loads [`GatewayConfig`] from a YAML file on disk.
#[derive(Debug, Clone)]
pub struct YamlRouteConfigSource {
    path: PathBuf,
}

impl YamlRouteConfigSource {
    /// Creates a new loader reading from `path`.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Returns the configured manifest file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Parses and validates a YAML string into [`GatewayConfig`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::Validation`] if the YAML syntax, schema, or domain fields are invalid.
    pub fn parse_str(yaml: &str) -> Result<GatewayConfig, Error> {
        let raw: RawGatewayYaml = serde_saphyr::from_str(yaml)
            .map_err(|err| Error::Validation(format!("invalid gateway YAML: {err}")))?;

        let services = raw
            .services
            .into_iter()
            .map(convert_service)
            .collect::<Result<Vec<_>, Error>>()?;

        let rules = raw
            .rules
            .into_iter()
            .map(convert_rule)
            .collect::<Result<Vec<_>, Error>>()?;

        Ok(GatewayConfig { services, rules })
    }
}

fn convert_service(raw: RawServiceYaml) -> Result<ServiceTarget, Error> {
    let balancer = raw
        .balancer
        .as_deref()
        .map(BalancerAlgorithm::parse)
        .transpose()?
        .unwrap_or_default();

    let targets = match (raw.url, raw.targets) {
        (Some(_), Some(_)) => {
            return Err(Error::Validation(format!(
                "service {:?} must specify either `url` or `targets`, not both",
                raw.name
            )));
        }
        (None, None) => {
            return Err(Error::Validation(format!(
                "service {:?} must specify `url` or `targets`",
                raw.name
            )));
        }
        (Some(url), None) => {
            vec![ServiceEndpoint::with_default_weight(
                UpstreamBaseUrl::parse(&url)?,
            )]
        }
        (None, Some(raw_targets)) => {
            if raw_targets.is_empty() {
                return Err(Error::Validation(format!(
                    "service {:?} `targets` must not be empty",
                    raw.name
                )));
            }
            raw_targets
                .into_iter()
                .map(|target| {
                    let url = UpstreamBaseUrl::parse(&target.url)?;
                    let weight = match target.weight {
                        Some(w) => u32::try_from(w).map_err(|_| {
                            Error::Validation(format!(
                                "service {:?} target weight {w} must be between 1 and {}",
                                raw.name,
                                portal_core::gateway::model::MAX_TARGET_WEIGHT
                            ))
                        })?,
                        None => DEFAULT_TARGET_WEIGHT,
                    };
                    ServiceEndpoint::new(url, weight)
                })
                .collect::<Result<Vec<_>, Error>>()?
        }
    };

    let upgrades = raw
        .upgrades
        .iter()
        .map(|u| UpgradeProtocol::parse(u))
        .collect::<Result<Vec<_>, Error>>()?;

    let timeouts = raw
        .timeouts
        .map_or_else(ServiceTimeouts::default, |t| ServiceTimeouts {
            connect: t.connect,
            request: t.request,
            idle: t.idle,
        });

    Ok(ServiceTarget {
        name: raw.name,
        balancer,
        targets,
        upgrades,
        timeouts,
        grpc_web: raw.grpc_web,
    })
}

fn convert_rule(raw: RawRuleYaml) -> Result<RoutingRule, Error> {
    let hosts = if raw.hosts.is_empty() {
        vec![HostPattern::Any]
    } else {
        raw.hosts
            .into_iter()
            .map(|h| match h {
                RawMatcherYaml::Exact(v) => HostPattern::parse(&v),
                RawMatcherYaml::Regex(r) => Ok(HostPattern::Regex(r)),
            })
            .collect::<Result<Vec<_>, Error>>()?
    };

    let paths = if raw.paths.is_empty() {
        vec![PathPattern::Any]
    } else {
        raw.paths
            .into_iter()
            .map(|p| match p {
                RawMatcherYaml::Exact(v) => PathPattern::parse(&v),
                RawMatcherYaml::Regex(r) => Ok(PathPattern::Regex(r)),
            })
            .collect::<Result<Vec<_>, Error>>()?
    };

    let methods = if raw.methods.is_empty() {
        vec![MethodPattern::Any]
    } else {
        raw.methods
            .iter()
            .map(|m| MethodPattern::parse(m))
            .collect::<Result<Vec<_>, Error>>()?
    };

    let raw_headers = raw
        .headers
        .into_iter()
        .map(|(k, v)| {
            let pat = match v {
                RawMatcherYaml::Exact(s) => HeaderValuePattern::Exact(s),
                RawMatcherYaml::Regex(r) => HeaderValuePattern::Regex(r),
            };
            (k, pat)
        })
        .collect();
    let headers = normalize_rule_headers(&raw.name, raw_headers)?;

    let target = match raw.target {
        Some(t) => TargetOverride::from_raw(t.method.as_deref(), t.path.as_deref())?,
        None => TargetOverride::default(),
    };

    let priority = raw
        .priority
        .map(|p| {
            u32::try_from(p).map_err(|_| {
                Error::Validation(format!(
                    "rule {:?} priority {p} must be between 0 and {}",
                    raw.name,
                    u32::MAX
                ))
            })
        })
        .transpose()?;

    let upgrades = raw
        .upgrades
        .map(|list| {
            list.iter()
                .map(|u| UpgradeProtocol::parse(u))
                .collect::<Result<Vec<_>, Error>>()
        })
        .transpose()?;

    let timeouts = raw
        .timeouts
        .map_or_else(RuleTimeouts::default, |t| RuleTimeouts {
            request: t.request,
            idle: t.idle,
        });

    Ok(RoutingRule {
        name: raw.name,
        priority,
        hosts,
        paths,
        methods,
        headers,
        service: raw.service,
        target,
        upgrades,
        timeouts,
        grpc_web: raw.grpc_web,
    })
}

#[async_trait]
impl RouteConfigSource for YamlRouteConfigSource {
    #[tracing::instrument(name = "yaml_routes.load", skip(self), fields(path = %self.path.display()))]
    async fn load(&self) -> Result<GatewayConfig, Error> {
        let contents = tokio::fs::read_to_string(&self.path).await.map_err(|err| {
            Error::Infrastructure(format!(
                "failed to read gateway config {:?}: {err}",
                self.path.display()
            ))
        })?;
        Self::parse_str(&contents)
    }
}

#[cfg(test)]
mod tests {
    use portal_core::gateway::RoutingTable;
    use portal_core::gateway::model::HttpMethod;

    use super::*;

    #[test]
    fn parses_services_and_rules_with_omitted_fields_and_wildcards() {
        let yaml = r#"
services:
  - name: foo
    url: http://127.0.0.1:9002
rules:
  - name: exact-override
    paths:
      - exact: "/legacy"
    methods: ["GET"]
    service: foo
    target:
      method: "POST"
      path: "/v2/modern"
  - name: catch-all
    service: foo
"#;

        let cfg = YamlRouteConfigSource::parse_str(yaml).unwrap();
        let table = RoutingTable::compile(cfg).unwrap();
        assert_eq!(table.route_count(), 2);

        let exact = table
            .match_request("/legacy", HttpMethod::Get, None, &[])
            .unwrap();
        assert_eq!(exact.rule_name, "exact-override");
        assert_eq!(exact.method, HttpMethod::Post);
        assert_eq!(exact.upstream_path, "/v2/modern");

        let fallback = table
            .match_request("/other", HttpMethod::Patch, None, &[])
            .unwrap();
        assert_eq!(fallback.rule_name, "catch-all");
        assert_eq!(fallback.method, HttpMethod::Patch);
        assert_eq!(fallback.upstream_path, "/other");
    }

    #[test]
    fn rejects_unknown_yaml_fields_such_as_typo_path() {
        let yaml = r#"
services:
  - name: foo
    url: http://127.0.0.1:9002
rules:
  - name: typo-rule
    path: ["/v1/users"]
    service: foo
"#;
        let err = YamlRouteConfigSource::parse_str(yaml).unwrap_err();
        assert!(matches!(err, Error::Validation(_)));
    }

    #[test]
    fn handles_hostile_and_malformed_yaml_without_panicking() {
        for bad in ["", "not: [valid: yaml", "services: 123", "\0\0\0"] {
            let err = YamlRouteConfigSource::parse_str(bad).unwrap_err();
            assert!(matches!(err, Error::Validation(_)));
        }
    }

    #[tokio::test]
    async fn loads_yaml_file_from_disk_and_errors_when_missing() {
        let missing = std::env::temp_dir().join("portal-nonexistent-rules.yaml");
        let source = YamlRouteConfigSource::new(&missing);
        let err = source.load().await.unwrap_err();
        assert!(matches!(err, Error::Infrastructure(_)));

        let temp_file =
            std::env::temp_dir().join(format!("portal-valid-rules-{}.yaml", std::process::id()));
        tokio::fs::write(
            &temp_file,
            "services:\n  - name: foo\n    url: http://127.0.0.1:9002\nrules:\n  - name: all\n    service: foo\n",
        )
        .await
        .unwrap();

        let cfg = YamlRouteConfigSource::new(&temp_file).load().await.unwrap();
        let _ = tokio::fs::remove_file(&temp_file).await;
        assert_eq!(cfg.services.len(), 1);
        assert_eq!(cfg.rules.len(), 1);
    }

    #[test]
    fn parses_hosts_and_case_insensitive_headers() {
        let yaml = r#"
services:
  - name: users-v2
    url: http://127.0.0.1:9002
rules:
  - name: legacy-users-search
    paths:
      - exact: /legacy/users
    hosts:
      - exact: Google.COM
    methods: [GET]
    headers:
      Foo:
        exact: bar
    service: users-v2
    target:
      method: POST
      path: /v2/users/search
"#;

        let cfg = YamlRouteConfigSource::parse_str(yaml).unwrap();
        let table = RoutingTable::compile(cfg).unwrap();

        let matched = table
            .match_request(
                "/legacy/users",
                HttpMethod::Get,
                Some("google.com:8080"),
                &[("fOo".into(), "bar".into())],
            )
            .unwrap();
        assert_eq!(matched.rule_name, "legacy-users-search");
        assert_eq!(matched.method, HttpMethod::Post);
        assert_eq!(matched.upstream_path, "/v2/users/search");

        assert!(
            table
                .match_request(
                    "/legacy/users",
                    HttpMethod::Get,
                    Some("other.com"),
                    &[("foo".into(), "bar".into())],
                )
                .is_err()
        );
        assert!(
            table
                .match_request("/legacy/users", HttpMethod::Get, Some("google.com"), &[])
                .is_err()
        );
    }

    #[test]
    fn rejects_case_colliding_header_keys_in_same_rule() {
        let yaml = r#"
services:
  - name: foo
    url: http://127.0.0.1:9002
rules:
  - name: dup-headers
    headers:
      Foo:
        exact: bar
      foo:
        exact: baz
    service: foo
"#;
        let err = YamlRouteConfigSource::parse_str(yaml).unwrap_err();
        assert!(matches!(err, Error::Validation(_)));
    }

    #[test]
    fn parses_explicit_priority_within_u32_and_rejects_out_of_range() {
        let yaml = r#"
services:
  - name: foo
    url: http://127.0.0.1:9002
rules:
  - name: min-prio
    priority: 0
    service: foo
  - name: max-prio
    priority: 4294967295
    service: foo
"#;
        let cfg = YamlRouteConfigSource::parse_str(yaml).unwrap();
        assert_eq!(cfg.rules[0].priority, Some(0));
        assert_eq!(cfg.rules[1].priority, Some(u32::MAX));

        for bad_prio in ["-1", "4294967296"] {
            let bad_yaml = format!(
                r#"
services:
  - name: foo
    url: http://127.0.0.1:9002
rules:
  - name: bad
    priority: {bad_prio}
    service: foo
"#
            );
            let err = YamlRouteConfigSource::parse_str(&bad_yaml).unwrap_err();
            assert!(
                matches!(err, Error::Validation(_)),
                "expected Validation error for priority {bad_prio}"
            );
        }
    }

    #[test]
    fn parses_strict_exact_and_regex_matchers_and_rejects_plain_strings() {
        let yaml = r#"
services:
  - name: users-v2
    url: http://127.0.0.1:9002
rules:
  - name: users-regex
    hosts:
      - regex: "api-[0-9]+\\.example\\.com"
      - exact: "localhost"
    paths:
      - regex: "/v1/users/([0-9]+)"
    methods: [GET]
    headers:
      x-env:
        exact: "prod"
      x-ver:
        regex: "202[5-7]-[0-9]{2}"
    service: users-v2
    target:
      path: "/v2/users/$1"
"#;

        let cfg = YamlRouteConfigSource::parse_str(yaml).unwrap();
        let table = RoutingTable::compile(cfg).unwrap();
        let matched = table
            .match_request(
                "/v1/users/42",
                HttpMethod::Get,
                Some("api-7.example.com:8443"),
                &[
                    ("X-Env".into(), "prod".into()),
                    ("x-ver".into(), "2027-01".into()),
                ],
            )
            .unwrap();
        assert_eq!(matched.upstream_path, "/v2/users/42");

        // Plain strings without { exact: ... } / { regex: ... } must be rejected.
        for legacy_yaml in [
            "services:\n  - name: s\n    url: http://127.0.0.1:9002\nrules:\n  - name: r\n    paths: [\"/v1/users\"]\n    service: s\n",
            "services:\n  - name: s\n    url: http://127.0.0.1:9002\nrules:\n  - name: r\n    hosts: [\"example.com\"]\n    service: s\n",
            "services:\n  - name: s\n    url: http://127.0.0.1:9002\nrules:\n  - name: r\n    headers:\n      x-env: prod\n    service: s\n",
        ] {
            let err = YamlRouteConfigSource::parse_str(legacy_yaml).unwrap_err();
            assert!(matches!(err, Error::Validation(_)));
        }
    }

    #[test]
    fn parses_optional_service_and_rule_upgrades() {
        let yaml = r#"
services:
  - name: realtime
    url: http://127.0.0.1:9001
    upgrades:
      - WebSocket
  - name: api
    url: http://127.0.0.1:9002
rules:
  - name: inherit-ws
    paths:
      - exact: /ws
    service: realtime
  - name: opt-out
    paths:
      - exact: /status
    upgrades: []
    service: realtime
  - name: opt-in
    paths:
      - exact: /stream
    upgrades:
      - websocket
    service: api
  - name: plain-http
    paths:
      - exact: /users
    service: api
"#;

        let cfg = YamlRouteConfigSource::parse_str(yaml).unwrap();
        let table = RoutingTable::compile(cfg).unwrap();

        let ws = table
            .match_request("/ws", HttpMethod::Get, None, &[])
            .unwrap();
        assert_eq!(ws.allowed_upgrades.len(), 1);

        let status = table
            .match_request("/status", HttpMethod::Get, None, &[])
            .unwrap();
        assert!(status.allowed_upgrades.is_empty());

        let stream = table
            .match_request("/stream", HttpMethod::Get, None, &[])
            .unwrap();
        assert_eq!(stream.allowed_upgrades.len(), 1);

        let users = table
            .match_request("/users", HttpMethod::Get, None, &[])
            .unwrap();
        assert!(users.allowed_upgrades.is_empty());
    }

    #[test]
    fn rejects_unknown_and_hostile_upgrade_protocols() {
        for bad_proto in ["h2c", "", "   ", "*", "ws\0"] {
            let yaml = format!(
                "services:\n  - name: s\n    url: http://127.0.0.1:9001\n    upgrades: [{bad_proto:?}]\nrules:\n  - name: r\n    service: s\n"
            );
            let err = YamlRouteConfigSource::parse_str(&yaml).unwrap_err();
            assert!(matches!(err, Error::Validation(_)));
        }
    }

    #[test]
    fn parses_optional_service_and_rule_timeouts_and_rejects_invalid() {
        let yaml = r#"
services:
  - name: llm
    url: https://api.example.com
    timeouts:
      connect: 2000
      request: 15000
      idle: 30000
rules:
  - name: inherit
    paths: [{ exact: /chat }]
    service: llm
  - name: override
    paths: [{ exact: /batch }]
    timeouts:
      request: 60000
      idle: 120000
    service: llm
"#;
        let cfg = YamlRouteConfigSource::parse_str(yaml).unwrap();
        let table = RoutingTable::compile(cfg).unwrap();

        let hit1 = table
            .match_request("/chat", HttpMethod::Get, None, &[])
            .unwrap();
        assert_eq!(hit1.timeouts.connect, Some(2000));
        assert_eq!(hit1.timeouts.request, Some(15000));
        assert_eq!(hit1.timeouts.idle, Some(30000));

        let hit2 = table
            .match_request("/batch", HttpMethod::Get, None, &[])
            .unwrap();
        assert_eq!(hit2.timeouts.connect, Some(2000));
        assert_eq!(hit2.timeouts.request, Some(60000));
        assert_eq!(hit2.timeouts.idle, Some(120000));

        let bad_field = r#"
services:
  - name: llm
    url: https://api.example.com
rules:
  - name: bad
    timeouts:
      connect: 1000
    service: llm
"#;
        assert!(matches!(
            YamlRouteConfigSource::parse_str(bad_field),
            Err(Error::Validation(_))
        ));
    }

    #[test]
    fn parses_weighted_targets_and_balancer_while_preserving_single_url_compat() {
        use portal_core::gateway::model::BalancerAlgorithm;

        let yaml = r#"
services:
  - name: weighted-api
    balancer: least_requests
    targets:
      - url: http://127.0.0.1:9001
        weight: 200
      - url: http://127.0.0.1:9002
  - name: legacy-api
    url: http://127.0.0.1:9003
rules:
  - name: catch-all
    service: weighted-api
"#;

        let cfg = YamlRouteConfigSource::parse_str(yaml).unwrap();
        assert_eq!(cfg.services.len(), 2);

        let weighted = &cfg.services[0];
        assert_eq!(weighted.name, "weighted-api");
        assert_eq!(weighted.balancer, BalancerAlgorithm::LeastRequests);
        assert_eq!(weighted.targets.len(), 2);
        assert_eq!(weighted.targets[0].url.as_str(), "http://127.0.0.1:9001");
        assert_eq!(weighted.targets[0].weight, 200);
        assert_eq!(weighted.targets[1].url.as_str(), "http://127.0.0.1:9002");
        assert_eq!(weighted.targets[1].weight, 100);

        let legacy = &cfg.services[1];
        assert_eq!(legacy.name, "legacy-api");
        assert_eq!(legacy.balancer, BalancerAlgorithm::RoundRobin);
        assert_eq!(legacy.targets.len(), 1);
        assert_eq!(legacy.targets[0].url.as_str(), "http://127.0.0.1:9003");
        assert_eq!(legacy.targets[0].weight, 100);
    }

    #[test]
    fn rejects_invalid_service_targets_and_balancer_configurations() {
        for invalid_yaml in [
            // Both url and targets specified.
            "services:\n  - name: s\n    url: http://127.0.0.1:9001\n    targets:\n      - url: http://127.0.0.1:9002\nrules: []\n",
            // Neither url nor targets specified.
            "services:\n  - name: s\nrules: []\n",
            // Empty targets list.
            "services:\n  - name: s\n    targets: []\nrules: []\n",
            // Zero weight.
            "services:\n  - name: s\n    targets:\n      - url: http://127.0.0.1:9001\n        weight: 0\nrules: []\n",
            // Negative weight.
            "services:\n  - name: s\n    targets:\n      - url: http://127.0.0.1:9001\n        weight: -5\nrules: []\n",
            // Weight above 65535.
            "services:\n  - name: s\n    targets:\n      - url: http://127.0.0.1:9001\n        weight: 70000\nrules: []\n",
            // Unknown balancer.
            "services:\n  - name: s\n    balancer: consistent_hash\n    targets:\n      - url: http://127.0.0.1:9001\nrules: []\n",
            // Unknown field on target.
            "services:\n  - name: s\n    targets:\n      - url: http://127.0.0.1:9001\n        extra: true\nrules: []\n",
        ] {
            let err = YamlRouteConfigSource::parse_str(invalid_yaml).unwrap_err();
            assert!(
                matches!(err, Error::Validation(_)),
                "expected Validation error for:\n{invalid_yaml}"
            );
        }
    }

    #[test]
    fn parses_optional_service_and_rule_grpc_web() {
        let yaml = r#"
services:
  - name: grpc-svc
    url: h2c://127.0.0.1:50051
    grpc_web: true
rules:
  - name: inherit
    service: grpc-svc
    paths:
      - exact: /pkg.Svc/Inherit
  - name: disable
    service: grpc-svc
    paths:
      - exact: /pkg.Svc/Disable
    grpc_web: false
"#;
        let cfg = YamlRouteConfigSource::parse_str(yaml).unwrap();
        assert!(cfg.services[0].grpc_web);
        assert_eq!(cfg.rules[0].grpc_web, None);
        assert_eq!(cfg.rules[1].grpc_web, Some(false));
    }
}
