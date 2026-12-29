//! ADR 015 boundary: `crates/ab-github` and the `ab-tickets-github` /
//! `ab-tickets-linear` / `ab-forge-github` companions are built and tested with
//! the workspace, but core `ab` never links any of them. The only HTTP client core links is
//! `ureq`, for the update checker alone (ADR 021), confined to `src/updates/`.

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
fn ab_tickets_linear_is_a_default_workspace_member() {
    let manifest = root_manifest();
    let workspace = &manifest["workspace"];
    assert!(has_member(
        &workspace["members"],
        "crates/ab-tickets-linear"
    ));
    assert!(has_member(
        &workspace["default-members"],
        "crates/ab-tickets-linear"
    ));
}

/// The Linear adapter has its own small transport: `ab-github` is GitHub-specific
/// (repo resolution, `gh` auth, ETags, GitHub rate limits), so it is never linked.
#[test]
fn ab_tickets_linear_does_not_depend_on_ab_github() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/crates/ab-tickets-linear/Cargo.toml"
    );
    let manifest: Value = std::fs::read_to_string(path).unwrap().parse().unwrap();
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
        for (dep, spec) in table.as_table().unwrap() {
            let path = spec.get("path").and_then(Value::as_str).unwrap_or("");
            let package = spec.get("package").and_then(Value::as_str).unwrap_or("");
            assert!(
                dep != "ab-github"
                    && package != "ab-github"
                    && !path.trim_end_matches('/').ends_with("ab-github"),
                "ab-tickets-linear `{name}`.{dep} must not resolve to ab-github"
            );
        }
    }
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

const FORBIDDEN_CORE_DEPS: &[&str] = &[
    "ab-github",
    "ab-tickets-github",
    "ab-tickets-linear",
    "ab-forge-github",
];

/// The one core module allowed to use the `ureq` HTTP client (ADR 021 update checker).
const UREQ_ALLOWED_DIR: &str = "src/updates";

#[test]
fn core_does_not_depend_on_github_crates() {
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

/// ADR 021 adds `ureq` to core for the update checker only: no other core source file may use
/// it, so forge and ticket HTTP stays in the companion adapters (ADR 015). `ab upgrade`'s release
/// downloads (ADR 030 §1) go through `updates::Downloader`.
#[test]
fn core_http_client_is_confined_to_the_update_checker() {
    fn visit(dir: &std::path::Path, root: &std::path::Path, offenders: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if path.is_dir() {
                if rel != UREQ_ALLOWED_DIR {
                    visit(&path, root, offenders);
                }
            } else if path.extension().is_some_and(|e| e == "rs") {
                let text = std::fs::read_to_string(&path).unwrap();
                if text.contains("ureq") {
                    offenders.push(rel);
                }
            }
        }
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut offenders = Vec::new();
    visit(&root.join("src"), root, &mut offenders);
    assert!(
        offenders.is_empty(),
        "only {UREQ_ALLOWED_DIR}/ may use ureq in core; found it in {offenders:?}"
    );
    assert!(
        std::fs::read_to_string(root.join(UREQ_ALLOWED_DIR).join("mod.rs"))
            .unwrap()
            .contains("ureq::"),
        "the guard must point at the module that actually uses ureq"
    );
}
