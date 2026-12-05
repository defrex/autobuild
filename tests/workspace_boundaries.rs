//! ADR 015 boundary: `crates/ab-github` and the `ab-tickets-github` /
//! `ab-forge-github` companions are built and tested with the workspace, but
//! core `ab` never links any of them (or any HTTP client such as `ureq`).

use toml::Value;

fn root_manifest() -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
    std::fs::read_to_string(path).unwrap().parse().unwrap()
}

fn has_member(list: &Value, member: &str) -> bool {
    list.as_array()
        .unwrap()
        .iter()
        .any(|m| m.as_str() == Some(member))
}

#[test]
fn ab_github_is_a_default_workspace_member() {
    let manifest = root_manifest();
    let workspace = &manifest["workspace"];
    assert!(has_member(&workspace["members"], "crates/ab-github"));
    assert!(has_member(
        &workspace["default-members"],
        "crates/ab-github"
    ));
}

#[test]
fn ab_tickets_github_is_a_default_workspace_member() {
    let manifest = root_manifest();
    let workspace = &manifest["workspace"];
    assert!(has_member(
        &workspace["members"],
        "crates/ab-tickets-github"
    ));
    assert!(has_member(
        &workspace["default-members"],
        "crates/ab-tickets-github"
    ));
}

#[test]
fn ab_forge_github_is_a_default_workspace_member() {
    let manifest = root_manifest();
    let workspace = &manifest["workspace"];
    assert!(has_member(&workspace["members"], "crates/ab-forge-github"));
    assert!(has_member(
        &workspace["default-members"],
        "crates/ab-forge-github"
    ));
}

/// The forge adapter seeds its review baseline in memory only: it never
/// links core `ab` (and so can never touch the Board database).
#[test]
fn ab_forge_github_does_not_depend_on_core() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/crates/ab-forge-github/Cargo.toml"
    );
    let manifest: Value = std::fs::read_to_string(path).unwrap().parse().unwrap();
    for k in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if let Some(table) = manifest.get(k).and_then(Value::as_table) {
            for forbidden in ["autobuild", "rusqlite"] {
                assert!(
                    !table.contains_key(forbidden),
                    "ab-forge-github `{k}` must not include {forbidden}"
                );
            }
        }
    }
}

const FORBIDDEN_CORE_DEPS: &[&str] = &["ab-github", "ab-tickets-github", "ab-forge-github", "ureq"];

#[test]
fn core_does_not_depend_on_github_crates_or_http_clients() {
    let manifest = root_manifest();
    let mut tables: Vec<(String, &Value)> =
        ["dependencies", "dev-dependencies", "build-dependencies"]
            .into_iter()
            .filter_map(|k| manifest.get(k).map(|t| (k.to_owned(), t)))
            .collect();
    if let Some(targets) = manifest.get("target").and_then(Value::as_table) {
        for (cfg, target) in targets {
            for k in ["dependencies", "dev-dependencies", "build-dependencies"] {
                if let Some(t) = target.get(k) {
                    tables.push((format!("target.{cfg}.{k}"), t));
                }
            }
        }
    }
    assert!(tables.iter().any(|(k, _)| k == "dependencies"));
    for (name, table) in tables {
        let table = table.as_table().unwrap();
        for forbidden in FORBIDDEN_CORE_DEPS {
            assert!(
                !table.contains_key(*forbidden),
                "core `{name}` must not include {forbidden}"
            );
        }
        for (dep, spec) in table {
            let path = spec.get("path").and_then(Value::as_str).unwrap_or("");
            let package = spec.get("package").and_then(Value::as_str).unwrap_or("");
            for forbidden in FORBIDDEN_CORE_DEPS {
                assert!(
                    !path.trim_end_matches('/').ends_with(forbidden) && package != *forbidden,
                    "core `{name}`.{dep} must not resolve to {forbidden}"
                );
            }
        }
    }
}
