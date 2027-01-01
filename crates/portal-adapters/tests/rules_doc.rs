//! Executable verification of YAML examples in `docs/rules.md` and `portal.yaml`.

use std::path::PathBuf;

use portal_adapters::yaml_routes::YamlRouteConfigSource;
use portal_core::Error;
use portal_core::gateway::RoutingTable;
use portal_core::gateway::model::{HttpMethod, RouteMatchError};

#[derive(Debug, Clone, PartialEq, Eq)]
enum ExampleKind {
    Valid { name: Option<String> },
    Invalid,
}

#[derive(Debug)]
struct YamlExample {
    kind: ExampleKind,
    line: usize,
    yaml: String,
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("crate lives two levels under repo root")
        .to_path_buf()
}

fn extract_marked_yaml_blocks(markdown: &str) -> Vec<YamlExample> {
    let mut examples = Vec::new();
    let mut pending_kind: Option<ExampleKind> = None;
    let mut in_yaml = false;
    let mut yaml_start_line = 0;
    let mut current_yaml = String::new();

    for (idx, raw_line) in markdown.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw_line.trim();

        if !in_yaml {
            if let Some(rest) = trimmed.strip_prefix("<!-- portal:valid")
                && rest.ends_with("-->")
            {
                let name = rest
                    .split("name=\"")
                    .nth(1)
                    .and_then(|s| s.split('"').next())
                    .map(ToString::to_string);
                pending_kind = Some(ExampleKind::Valid { name });
                continue;
            }
            if trimmed == "<!-- portal:invalid -->" {
                pending_kind = Some(ExampleKind::Invalid);
                continue;
            }
            if trimmed == "```yaml" {
                if pending_kind.is_some() {
                    in_yaml = true;
                    yaml_start_line = line_no;
                    current_yaml.clear();
                }
                continue;
            }
            if !trimmed.is_empty() {
                pending_kind = None;
            }
        } else if trimmed == "```" {
            if let Some(kind) = pending_kind.take() {
                examples.push(YamlExample {
                    kind,
                    line: yaml_start_line,
                    yaml: std::mem::take(&mut current_yaml),
                });
            }
            in_yaml = false;
        } else {
            current_yaml.push_str(raw_line);
            current_yaml.push('\n');
        }
    }

    assert!(!in_yaml, "unclosed ```yaml fence in docs/rules.md");
    examples
}

fn compile_yaml(yaml: &str) -> Result<RoutingTable, Error> {
    let config = YamlRouteConfigSource::parse_str(yaml)?;
    RoutingTable::compile(config)
}

#[test]
fn docs_rules_examples_parse_compile_and_match_as_documented() {
    let rules_path = repo_root().join("docs/rules.md");
    let markdown = std::fs::read_to_string(&rules_path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", rules_path.display()));

    let examples = extract_marked_yaml_blocks(&markdown);
    let mut valid_tables = Vec::new();
    let mut invalid_count = 0usize;

    for example in examples {
        match example.kind {
            ExampleKind::Valid { name } => {
                let table = compile_yaml(&example.yaml).unwrap_or_else(|err| {
                    panic!(
                        "valid YAML example at docs/rules.md:{} failed to compile: {err}",
                        example.line
                    )
                });
                valid_tables.push((name, table));
            }
            ExampleKind::Invalid => {
                invalid_count += 1;
                let result = compile_yaml(&example.yaml);
                assert!(
                    matches!(result, Err(Error::Validation(_))),
                    "invalid YAML example at docs/rules.md:{} unexpectedly succeeded or returned non-validation error: {result:?}",
                    example.line
                );
            }
        }
    }

    assert!(
        valid_tables.len() >= 6,
        "expected at least 6 valid YAML examples in docs/rules.md, found {}",
        valid_tables.len()
    );
    assert!(
        invalid_count >= 5,
        "expected at least 5 invalid YAML examples in docs/rules.md, found {invalid_count}"
    );

    let (_, precedence_table) = valid_tables
        .iter()
        .find(|(name, _)| name.as_deref() == Some("precedence"))
        .expect("docs/rules.md must include a <!-- portal:valid name=\"precedence\" --> example");

    let exact_both = precedence_table
        .match_request("/orders", HttpMethod::Post, None, &[])
        .expect("POST /orders matches exact path + exact method");
    assert_eq!(exact_both.rule_name, "create-order");

    let exact_path_any_method = precedence_table
        .match_request("/orders", HttpMethod::Get, None, &[])
        .expect("GET /orders falls back to exact path + any method");
    assert_eq!(exact_path_any_method.rule_name, "orders-any-method");

    let any_path_exact_method = precedence_table
        .match_request("/other", HttpMethod::Delete, None, &[])
        .expect("DELETE /other matches any path + exact method");
    assert_eq!(any_path_exact_method.rule_name, "delete-audit");

    let catch_all = precedence_table
        .match_request("/other", HttpMethod::Get, None, &[])
        .expect("GET /other falls back to catch-all");
    assert_eq!(catch_all.rule_name, "default-fallback");

    let (_, rewrite_table) = valid_tables
        .iter()
        .find(|(name, _)| name.as_deref() == Some("target-rewrite"))
        .expect(
            "docs/rules.md must include a <!-- portal:valid name=\"target-rewrite\" --> example",
        );

    let rewritten = rewrite_table
        .match_request("/legacy/users", HttpMethod::Get, None, &[])
        .expect("GET /legacy/users matches rewrite rule");
    assert_eq!(rewritten.method, HttpMethod::Post);
    assert_eq!(rewritten.upstream_path, "/v2/users/search");

    let (_, method_restricted_table) = valid_tables
        .iter()
        .find(|(name, _)| name.as_deref() == Some("method-restricted"))
        .expect(
            "docs/rules.md must include a <!-- portal:valid name=\"method-restricted\" --> example",
        );

    assert_eq!(
        method_restricted_table.match_request("/users", HttpMethod::Delete, None, &[]),
        Err(RouteMatchError::MethodNotAllowed {
            allow: vec![HttpMethod::Get, HttpMethod::Post],
        })
    );
    assert_eq!(
        method_restricted_table.match_request("/unknown", HttpMethod::Get, None, &[]),
        Err(RouteMatchError::NotFound)
    );

    let (_, host_headers_table) = valid_tables
        .iter()
        .find(|(name, _)| name.as_deref() == Some("host-and-headers"))
        .expect(
            "docs/rules.md must include a <!-- portal:valid name=\"host-and-headers\" --> example",
        );

    let host_hdr_match = host_headers_table
        .match_request(
            "/legacy/users",
            HttpMethod::Get,
            Some("GOOGLE.COM:8080"),
            &[("Foo".into(), "bar".into())],
        )
        .expect("host + case-insensitive header should match");
    assert_eq!(host_hdr_match.rule_name, "legacy-users-search");
    assert_eq!(host_hdr_match.method, HttpMethod::Post);
    assert_eq!(host_hdr_match.upstream_path, "/v2/users/search");

    let (_, explicit_prio_table) = valid_tables
        .iter()
        .find(|(name, _)| name.as_deref() == Some("explicit-priority"))
        .expect(
            "docs/rules.md must include a <!-- portal:valid name=\"explicit-priority\" --> example",
        );

    let prio_match = explicit_prio_table
        .match_request("/v1/users", HttpMethod::Get, None, &[])
        .expect("explicit higher priority rule should win");
    assert_eq!(prio_match.rule_name, "catch-all-override");

    let (_, regex_table) = valid_tables
        .iter()
        .find(|(name, _)| name.as_deref() == Some("regex-and-captures"))
        .expect(
            "docs/rules.md must include a <!-- portal:valid name=\"regex-and-captures\" --> example",
        );

    let regex_match = regex_table
        .match_request(
            "/v1/users/42",
            HttpMethod::Get,
            Some("API-9.example.com:8443"),
            &[("X-Ver".into(), "2027-01".into())],
        )
        .expect("regex host/path/header should match and expand $1");
    assert_eq!(regex_match.upstream_path, "/v2/users/42");
}

#[test]
fn root_sample_portal_yaml_parses_and_compiles() {
    let sample_path = repo_root().join("portal.yaml");
    let yaml = std::fs::read_to_string(&sample_path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", sample_path.display()));
    let table = compile_yaml(&yaml).expect("root portal.yaml must parse and compile");
    assert!(
        table.route_count() >= 1,
        "root portal.yaml must declare at least one compiled route"
    );
}
