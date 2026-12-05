//! ADR 015 boundary: `crates/ab-github` is built and tested with the
//! workspace but is never linked into core `ab`.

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
fn core_does_not_depend_on_ab_github() {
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
        assert!(
            !table.contains_key("ab-github"),
            "core `{name}` must not include ab-github"
        );
        for (dep, spec) in table {
            let path = spec.get("path").and_then(Value::as_str).unwrap_or("");
            let package = spec.get("package").and_then(Value::as_str).unwrap_or("");
            assert!(
                !path.contains("ab-github") && package != "ab-github",
                "core `{name}`.{dep} must not resolve to ab-github"
            );
        }
    }
}
