use std::ffi::OsString;
use std::fs;
use std::path::Path;

use tempfile::TempDir;

use super::adapters::gh_label_create_commands;
use super::git::sqlite_file_uri;
use super::render::MIGRATE_1X_POINTER;
use super::runners::{
    dotenv_keys, find_on_path, github_env_checks, linear_env_checks, runner_checks,
};
use super::skills::claude_links;
use super::*;

fn check(id: &str, status: Status) -> Check {
    Check::new(Category::Config, id, status, "s")
}

fn env_with(path: Option<&Path>, vars: &[(&str, &str)]) -> DoctorEnv {
    let vars: Vec<(String, String)> = vars
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    DoctorEnv {
        path: path.map(|p| OsString::from(p.as_os_str())),
        var: Box::new(move |key| vars.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())),
    }
}

fn config(toml: &str) -> Config {
    Config::from_toml_bytes(toml.as_bytes(), Path::new("autobuild.toml")).unwrap()
}

#[cfg(unix)]
fn write_exe(dir: &Path, name: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join(name);
    fs::write(&p, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    p
}

fn find<'a>(checks: &'a [Check], id: &str) -> &'a Check {
    checks
        .iter()
        .find(|c| c.id == id)
        .unwrap_or_else(|| panic!("no check `{id}` in {checks:#?}"))
}

#[test]
fn repo_state_serializes_to_exact_adr_strings() {
    for (state, want) in [
        (RepoState::Uninitialized, "\"uninitialized\""),
        (RepoState::Legacy1x, "\"legacy_1x\""),
        (RepoState::Partial, "\"partial\""),
        (RepoState::Healthy, "\"healthy\""),
    ] {
        assert_eq!(serde_json::to_string(&state).unwrap(), want);
        assert_eq!(format!("\"{}\"", state.as_str()), want);
    }
    for (status, want) in [
        (Status::Ok, "\"ok\""),
        (Status::Info, "\"info\""),
        (Status::Warn, "\"warn\""),
        (Status::Error, "\"error\""),
        (Status::Skipped, "\"skipped\""),
    ] {
        assert_eq!(serde_json::to_string(&status).unwrap(), want);
    }
}

#[test]
fn check_json_omits_empty_optional_fields_and_internal_flags() {
    let c = Check::new(Category::Git, "git.x", Status::Ok, "fine").legacy();
    let v = serde_json::to_value(&c).unwrap();
    assert_eq!(
        v,
        serde_json::json!({"id": "git.x", "category": "git", "status": "ok", "summary": "fine"})
    );
    let c = Check::new(Category::Git, "git.y", Status::Warn, "w")
        .detail("d")
        .hint("h")
        .commands(vec!["c".into()]);
    let v = serde_json::to_value(&c).unwrap();
    assert_eq!(v["detail"], "d");
    assert_eq!(v["hint"], "h");
    assert_eq!(v["commands"], serde_json::json!(["c"]));
    // An empty detail is not emitted.
    assert!(
        serde_json::to_value(Check::new(Category::Git, "g", Status::Ok, "s").detail(""))
            .unwrap()
            .get("detail")
            .is_none()
    );
}

#[test]
fn classify_precedence_and_ok_semantics() {
    // Legacy beats everything, even an uninitialized board.
    let checks = vec![
        check("setup.board", Status::Error).uninitialized(),
        check("config.legacy_1x:a:b", Status::Warn).legacy(),
    ];
    assert_eq!(classify(&checks), RepoState::Legacy1x);

    // A legacy repo with only warn-level findings is `ok` but not healthy.
    let report = DoctorReport::from_checks(vec![
        check("config.legacy_1x:a:b", Status::Warn).legacy(),
        check("x", Status::Ok),
    ]);
    assert_eq!(report.state, RepoState::Legacy1x);
    assert!(report.ok);

    let checks = vec![
        check("setup.board", Status::Error).uninitialized(),
        check("config.x", Status::Error),
    ];
    assert_eq!(classify(&checks), RepoState::Uninitialized);

    let report = DoctorReport::from_checks(vec![
        check("config.verify_commands", Status::Error),
        check("y", Status::Warn),
    ]);
    assert_eq!(report.state, RepoState::Partial);
    assert!(!report.ok);

    let report = DoctorReport::from_checks(vec![
        check("a", Status::Ok),
        check("b", Status::Warn),
        check("c", Status::Info),
        check("d", Status::Skipped),
    ]);
    assert_eq!(report.state, RepoState::Healthy);
    assert!(report.ok);
}

#[test]
fn report_orders_checks_by_category_then_emission() {
    let report = DoctorReport::from_checks(vec![
        Check::new(Category::Git, "git.a", Status::Ok, "s"),
        Check::new(Category::Setup, "setup.b", Status::Ok, "s"),
        Check::new(Category::Config, "config.c", Status::Ok, "s"),
        Check::new(Category::Setup, "setup.a", Status::Ok, "s"),
    ]);
    let ids: Vec<&str> = report.checks.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, ["setup.b", "setup.a", "config.c", "git.a"]);
}

#[cfg(unix)]
#[test]
fn runner_resolution_with_temp_path() {
    use std::os::unix::fs::PermissionsExt;
    let repo = TempDir::new().unwrap();
    let bin = TempDir::new().unwrap();
    write_exe(bin.path(), "claude");
    write_exe(bin.path(), "sh");
    write_exe(bin.path(), "my-runner");
    fs::create_dir_all(repo.path().join("tools")).unwrap();
    write_exe(repo.path(), "tools/run.sh");
    let abs = write_exe(bin.path(), "abs-runner");
    // Present but not executable.
    fs::write(repo.path().join("tools/noexec.sh"), "x").unwrap();
    fs::set_permissions(
        repo.path().join("tools/noexec.sh"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();

    let cfg = config(&format!(
        r#"
base_branch = "main"
[director]
runner = "claude"
[director.fallback]
runner = "codex"
[roles.default]
runner = "sh:echo hi"
[roles.planner]
runner = "cmd:my-runner"
[roles.coder]
runner = "cmd:./tools/run.sh"
[roles.tester]
runner = "cmd+resume:{}"
[roles.reconciler]
runner = "cmd:tools/noexec.sh"
[roles.lead]
runner = "cmd:tools/missing.sh"
"#,
        abs.display()
    ));
    let env = env_with(Some(bin.path()), &[]);
    let checks = runner_checks(repo.path(), &cfg, &env);

    assert_eq!(find(&checks, "runners.cli:claude").status, Status::Ok);
    let codex = find(&checks, "runners.cli:codex");
    assert_eq!(codex.status, Status::Error);
    assert!(
        codex
            .detail
            .as_deref()
            .unwrap()
            .contains("director.fallback")
    );
    assert!(
        codex
            .hint
            .as_deref()
            .unwrap()
            .contains("install the `codex` CLI")
    );
    assert_eq!(find(&checks, "runners.cli:my-runner").status, Status::Ok);
    assert_eq!(
        find(&checks, "runners.cli:./tools/run.sh").status,
        Status::Ok
    );
    assert_eq!(
        find(&checks, &format!("runners.cli:{}", abs.display())).status,
        Status::Ok
    );
    let noexec = find(&checks, "runners.cli:tools/noexec.sh");
    assert_eq!(noexec.status, Status::Error);
    assert!(noexec.summary.contains("not an executable"));
    assert_eq!(
        find(&checks, "runners.cli:tools/missing.sh").status,
        Status::Error
    );
    // `sh:` roles collapse to one `sh` check naming every user.
    let sh = find(&checks, "runners.cli:sh");
    assert_eq!(sh.status, Status::Info);
    let used = sh.detail.as_deref().unwrap();
    assert!(used.contains("plan-reviewer") && used.contains("code-reviewer"));
    assert_eq!(
        checks.iter().filter(|c| c.id == "runners.cli:sh").count(),
        1
    );

    // No PATH at all: every PATH lookup fails, nothing panics.
    let checks = runner_checks(repo.path(), &cfg, &env_with(None, &[]));
    assert_eq!(find(&checks, "runners.cli:claude").status, Status::Error);
    assert_eq!(find(&checks, "runners.cli:sh").status, Status::Error);
}

#[test]
fn invalid_runner_specs_are_error_checks_not_panics() {
    let mut cfg = config("base_branch = \"main\"\n");
    cfg.director.runner = "antigravity".to_string();
    cfg.roles.insert(
        "coder".to_string(),
        crate::config::RoleConfig {
            runner: Some("cmd:".to_string()),
            ..Default::default()
        },
    );
    let checks = runner_checks(Path::new("/nonexistent"), &cfg, &env_with(None, &[]));
    let agy = find(&checks, "runners.spec:antigravity");
    assert_eq!(agy.status, Status::Error);
    assert!(agy.hint.as_deref().unwrap().contains("`agy`"));
    assert!(agy.detail.as_deref().unwrap().contains("director"));
    let empty = find(&checks, "runners.spec:cmd:");
    assert_eq!(empty.status, Status::Error);
    assert!(empty.detail.as_deref().unwrap().contains("coder"));
}

#[test]
fn find_on_path_skips_empty_and_missing_entries() {
    let bin = TempDir::new().unwrap();
    #[cfg(unix)]
    write_exe(bin.path(), "tool");
    let path = std::env::join_paths([Path::new("/nonexistent-dir"), bin.path()]).unwrap();
    #[cfg(unix)]
    assert!(find_on_path("tool", Some(&path)).is_some());
    assert!(find_on_path("absent", Some(&path)).is_none());
    assert!(find_on_path("tool", None).is_none());
}

#[test]
fn dotenv_keys_reads_names_only() {
    let keys = dotenv_keys(
        "# comment\nGITHUB_TOKEN=s3cr3t\nexport GH_TOKEN = abc\nFOO_BAR=1\nnot a line\n=x\n bad key=1\n",
    );
    assert_eq!(keys, ["GITHUB_TOKEN", "GH_TOKEN", "FOO_BAR"]);
}

#[test]
fn dotenv_matrix() {
    let repo = TempDir::new().unwrap();
    let github = config("base_branch = \"main\"\n[tickets]\nsource = \"github\"\n");
    let local = config("base_branch = \"main\"\n");
    let none = env_with(None, &[]);

    // No `.env`: only the `gh` check.
    let checks = github_env_checks(repo.path(), &github, &none);
    assert_eq!(find(&checks, "runners.gh").status, Status::Warn);
    assert!(checks.iter().all(|c| c.id != "runners.dotenv"));

    fs::write(repo.path().join(".env"), "GITHUB_TOKEN=s3cr3t\n").unwrap();
    // No GitHub adapter: nothing at all.
    assert!(github_env_checks(repo.path(), &local, &none).is_empty());
    // Token exported: no `.env` notice.
    let set = env_with(None, &[("GH_TOKEN", "x")]);
    assert!(
        github_env_checks(repo.path(), &github, &set)
            .iter()
            .all(|c| c.id != "runners.dotenv")
    );
    // Token only in `.env`: warn, and the value never appears.
    let checks = github_env_checks(repo.path(), &github, &none);
    let dotenv = find(&checks, "runners.dotenv");
    assert_eq!(dotenv.status, Status::Warn);
    assert!(dotenv.summary.contains("GITHUB_TOKEN"));
    let json = serde_json::to_string(&checks).unwrap();
    assert!(!json.contains("s3cr3t"), "{json}");
    // An empty exported token counts as unset.
    let empty = env_with(None, &[("GITHUB_TOKEN", " ")]);
    assert!(
        github_env_checks(repo.path(), &github, &empty)
            .iter()
            .any(|c| c.id == "runners.dotenv")
    );

    // `.env` without a token key: info.
    fs::write(repo.path().join(".env"), "OTHER=1\n").unwrap();
    let checks = github_env_checks(repo.path(), &github, &none);
    assert_eq!(find(&checks, "runners.dotenv").status, Status::Info);
}

#[test]
fn linear_api_key_matrix() {
    let repo = TempDir::new().unwrap();
    let linear = config(
        "base_branch = \"main\"\n[tickets]\nsource = \"linear\"\n[tickets.linear]\nteam_key = \"ENG\"\n",
    );
    let github = config("base_branch = \"main\"\n[tickets]\nsource = \"github\"\n");
    let local = config("base_branch = \"main\"\n");
    let none = env_with(None, &[]);

    // Not on Linear: nothing at all, even with the key set; GitHub checks never mention it.
    let set = env_with(None, &[("LINEAR_API_KEY", "lin_api_s3cr3t")]);
    assert!(linear_env_checks(repo.path(), &local, &set).is_empty());
    assert!(linear_env_checks(repo.path(), &github, &none).is_empty());
    assert!(github_env_checks(repo.path(), &linear, &none).is_empty());

    // Unset, no `.env`: warn with where to create a key.
    let checks = linear_env_checks(repo.path(), &linear, &none);
    assert_eq!(checks.len(), 1);
    let key = find(&checks, "runners.linear_api_key");
    assert_eq!(key.status, Status::Warn);
    assert!(
        key.hint.as_deref().unwrap().contains(
            "export LINEAR_API_KEY (Linear → Settings → Security & access → Personal API keys)"
        ),
        "{key:?}"
    );

    // Set: ok, and the value never appears.
    let checks = linear_env_checks(repo.path(), &linear, &set);
    assert_eq!(find(&checks, "runners.linear_api_key").status, Status::Ok);
    let json = serde_json::to_string(&checks).unwrap();
    assert!(!json.contains("s3cr3t"), "{json}");

    // An empty exported key counts as unset.
    let empty = env_with(None, &[("LINEAR_API_KEY", " ")]);
    assert_eq!(
        find(
            &linear_env_checks(repo.path(), &linear, &empty),
            "runners.linear_api_key"
        )
        .status,
        Status::Warn
    );

    // Only in `.env`: warn with the "2.0 does not load `.env`" hint; the value never appears.
    fs::write(repo.path().join(".env"), "LINEAR_API_KEY=lin_api_s3cr3t\n").unwrap();
    let checks = linear_env_checks(repo.path(), &linear, &none);
    let key = find(&checks, "runners.linear_api_key");
    assert_eq!(key.status, Status::Warn);
    assert!(
        key.summary.contains("`.env` defines LINEAR_API_KEY"),
        "{key:?}"
    );
    assert!(
        key.hint
            .as_deref()
            .unwrap()
            .contains("2.0 does not auto-load `.env`"),
        "{key:?}"
    );
    let json = serde_json::to_string(&checks).unwrap();
    assert!(!json.contains("s3cr3t"), "{json}");

    // `.env` without the key: the plain "not set" warning.
    fs::write(repo.path().join(".env"), "OTHER=1\n").unwrap();
    let checks = linear_env_checks(repo.path(), &linear, &none);
    assert!(
        find(&checks, "runners.linear_api_key")
            .summary
            .contains("LINEAR_API_KEY is not set")
    );
}

#[test]
fn gh_label_create_extraction() {
    let warnings = vec![
        "Autobuild-managed labels missing on o/r: `status: ready`, `b`. Each is created automatically on first use; create them now so they can be applied from GitHub's UI: gh label create 'status: ready' --repo o/r --color 0052cc; gh label create 'b' --repo o/r --color ededed --description 'x; y'".to_string(),
        "[tickets].scope_label `ab` does not exist on o/r; no issue is in scope until it is created; create it: gh label create 'ab' --repo o/r --color ededed".to_string(),
        "unrelated warning".to_string(),
    ];
    assert_eq!(
        gh_label_create_commands(&warnings),
        [
            "gh label create 'status: ready' --repo o/r --color 0052cc",
            "gh label create 'b' --repo o/r --color ededed --description 'x; y'",
            "gh label create 'ab' --repo o/r --color ededed",
        ]
    );
    assert!(gh_label_create_commands(&["nothing".to_string()]).is_empty());
}

#[cfg(unix)]
#[test]
fn claude_links_cases() {
    use crate::skills::{claude_skill_link_target, distributed_skill_names};
    use std::os::unix::fs::symlink;

    let repo = TempDir::new().unwrap();
    let root = repo.path();
    let skills = root.join(".claude/skills");
    fs::create_dir_all(&skills).unwrap();
    for name in distributed_skill_names() {
        fs::create_dir_all(root.join(".agents/skills").join(&name)).unwrap();
    }

    // Nothing linked yet: warn, one line per skill.
    let c = claude_links(root);
    assert_eq!(c.status, Status::Warn);
    assert_eq!(
        c.detail.as_deref().unwrap().lines().count(),
        distributed_skill_names().len()
    );
    assert_eq!(c.commands, ["ab init"]);

    // All managed links: ok.
    for name in distributed_skill_names() {
        symlink(claude_skill_link_target(&name), skills.join(&name)).unwrap();
    }
    let c = claude_links(root);
    assert_eq!(c.status, Status::Ok, "{c:?}");

    // A preserved non-symlink directory: info.
    fs::remove_file(skills.join("ab-coder")).unwrap();
    fs::create_dir(skills.join("ab-coder")).unwrap();
    let c = claude_links(root);
    assert_eq!(c.status, Status::Info);
    assert!(c.detail.as_deref().unwrap().contains("ab-coder"));

    // A wrong target: warn.
    fs::remove_file(skills.join("ab-lead")).unwrap();
    symlink("/somewhere/else", skills.join("ab-lead")).unwrap();
    let c = claude_links(root);
    assert_eq!(c.status, Status::Warn);
    assert!(c.detail.as_deref().unwrap().contains("ab-lead: points to"));

    // Dangling managed link: warn.
    fs::remove_file(skills.join("ab-lead")).unwrap();
    symlink(claude_skill_link_target("ab-lead"), skills.join("ab-lead")).unwrap();
    fs::remove_dir(root.join(".agents/skills/ab-lead")).unwrap();
    let c = claude_links(root);
    assert!(c.detail.as_deref().unwrap().contains("ab-lead: dangling"));

    // `.claude/skills` aliasing `.agents/skills`: ok.
    let alias = TempDir::new().unwrap();
    fs::create_dir_all(alias.path().join(".agents/skills")).unwrap();
    fs::create_dir_all(alias.path().join(".claude")).unwrap();
    symlink("../.agents/skills", alias.path().join(".claude/skills")).unwrap();
    assert_eq!(claude_links(alias.path()).status, Status::Ok);

    // `.claude` a symlink elsewhere: warn.
    let other = TempDir::new().unwrap();
    let elsewhere = TempDir::new().unwrap();
    symlink(elsewhere.path(), other.path().join(".claude")).unwrap();
    assert_eq!(claude_links(other.path()).status, Status::Warn);
}

#[test]
fn render_human_lists_every_check_and_legacy_pointer() {
    let report = DoctorReport::from_checks(vec![
        Check::new(Category::Config, "config.x", Status::Error, "bad")
            .detail("line1\n\nline2")
            .hint("fix it")
            .commands(vec!["do it".into()])
            .legacy(),
        Check::new(Category::Setup, "setup.board", Status::Ok, "fine"),
    ]);
    let root = TempDir::new().unwrap();

    // Checklist not installed yet (1.x `ab-guide`): point at `ab init` first.
    let out = render_human(&report, root.path());
    assert!(out.starts_with("Autobuild doctor: legacy_1x (1 errors, 0 warnings)\n"));
    assert!(out.contains("  [error] config.x  bad\n      line1\n\n      line2\n"));
    assert!(out.contains("      hint: fix it\n      $ do it\n"));
    assert!(out.contains("run `ab init` first to install the migration checklist"));
    assert!(out.contains(MIGRATE_1X_POINTER));
    assert!(!out.contains("follow the migration checklist in"));
    assert!(out.is_ascii());
    assert!(out.find("setup.board").unwrap() < out.find("config.x").unwrap());
    // No resolved layout: no layout block.
    assert!(!out.contains("layout:"), "{out}");

    // Checklist installed: point straight at it.
    let checklist = root.path().join(MIGRATE_1X_POINTER);
    fs::create_dir_all(checklist.parent().unwrap()).unwrap();
    fs::write(&checklist, "# checklist\n").unwrap();
    let out = render_human(&report, root.path());
    assert!(out.contains(&format!(
        "follow the migration checklist in {MIGRATE_1X_POINTER}, then"
    )));
    assert!(!out.contains("run `ab init` first"));
    assert!(out.is_ascii());
}

#[test]
fn unresolved_repo_report_outside_git() {
    let report = unresolved_repo_report(&anyhow::anyhow!(
        "fatal: not a git repository (or any of the parent directories): .git"
    ));
    assert_eq!(report.state, RepoState::Uninitialized);
    assert!(!report.ok);
    assert_eq!(report.checks.len(), 1);
    let check = &report.checks[0];
    assert_eq!(check.id, "setup.repo");
    assert_eq!(check.category, Category::Setup);
    assert_eq!(check.status, Status::Error);
    assert_eq!(check.summary, "not inside a Git repository");
    assert!(
        check
            .detail
            .as_deref()
            .unwrap()
            .contains("not a git repository")
    );
    assert!(check.hint.as_deref().unwrap().contains("git init"));

    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["state"], "uninitialized");
    assert_eq!(json["ok"], false);
    assert_eq!(json["checks"][0]["id"], "setup.repo");
    assert_eq!(json["checks"][0]["category"], "setup");
    assert_eq!(json["checks"][0]["status"], "error");
    assert!(json.get("layout").is_none(), "{json:#}");
}

#[test]
fn unresolved_repo_report_for_mismatched_ab_repo_root() {
    let err: anyhow::Error = crate::git::RepoRootMismatchError {
        env_root: "/nowhere".into(),
        cwd: "/tmp/scratch".into(),
        reason: crate::git::MismatchReason::NotFound,
    }
    .into();
    let report = unresolved_repo_report(&err);
    assert_eq!(report.state, RepoState::Uninitialized);
    assert!(!report.ok);
    let check = &report.checks[0];
    assert_eq!(check.id, "setup.repo");
    assert_eq!(check.status, Status::Error);
    assert!(check.summary.contains("AB_REPO_ROOT"));
    assert!(check.hint.as_deref().unwrap().contains("AB_REPO_ROOT"));
    assert!(
        check
            .detail
            .as_deref()
            .unwrap()
            .contains("AB_REPO_ROOT does not exist")
    );
}

#[test]
fn sqlite_file_uri_cases() {
    let cases: &[(&str, bool, &str)] = &[
        (
            "/home/a b/.autobuild/board.db",
            false,
            "file:/home/a b/.autobuild/board.db",
        ),
        ("/x/50%?#/b.db", false, "file:/x/50%25%3f%23/b.db"),
        (
            r"C:\Users\me\repo\.autobuild\board.db",
            true,
            "file:///C:/Users/me/repo/.autobuild/board.db",
        ),
        ("c:/fwd/b.db", true, "file:///c:/fwd/b.db"),
        (r"\\?\C:\r\b.db", true, "file:///C:/r/b.db"),
        (
            r"\\?\UNC\srv\share\r\b.db",
            true,
            "file:////srv/share/r/b.db",
        ),
        (r"\\srv\share\b.db", true, "file:////srv/share/b.db"),
        (r"C:\50%#\b.db", true, "file:///C:/50%25%23/b.db"),
        // Unconverted device path: only percent-encoded.
        (r"\\?\Volume{1}\b.db", true, r"file:\\%3f\Volume{1}\b.db"),
        // Drive-relative path: never turned into `file:///C:foo`.
        ("C:foo\\b.db", true, "file:C:foo/b.db"),
    ];
    for (input, windows, expected) in cases {
        assert_eq!(
            sqlite_file_uri(input, *windows),
            *expected,
            "input {input:?} (windows: {windows})"
        );
    }
}

#[test]
fn shell_quote_cases() {
    assert_eq!(shell_quote("ab/feat-1"), "ab/feat-1");
    assert_eq!(shell_quote("a b"), "'a b'");
    assert_eq!(shell_quote("it's"), "'it'\\''s'");
    assert_eq!(shell_quote(""), "''");
}

// ---- Layout-aware config checks (docs/design/setup.md §1) ------------------------------------

const PERSONAL_TOML: &str = ".autobuild/autobuild.toml";

fn write_rel(root: &Path, rel: &str, body: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

#[test]
fn config_checks_load_the_personal_primary() {
    let tmp = TempDir::new().unwrap();
    write_rel(
        tmp.path(),
        PERSONAL_TOML,
        "base_branch = \"main\"\n[verify]\ncommands = [\"true\"]\n",
    );
    let out = super::config::checks(tmp.path());
    let base = find(&out.checks, "config.autobuild_toml");
    assert_eq!(base.status, Status::Ok, "{base:?}");
    assert_eq!(
        base.summary,
        ".autobuild/autobuild.toml parses and validates"
    );
    let effective = find(&out.checks, "config.effective");
    assert_eq!(effective.status, Status::Ok);
    assert!(effective.summary.contains(PERSONAL_TOML), "{effective:?}");
    assert_eq!(
        find(&out.checks, "config.verify_commands").status,
        Status::Ok
    );
    assert_eq!(out.layout.kind, Some(crate::config::LayoutKind::Personal));
    assert_eq!(out.config.unwrap().base_branch, "main");
}

#[test]
fn config_checks_report_a_reserved_dm_channel_name() {
    // ADR 025 §1: `dm-*` is reserved for DM channels, like `build-*`.
    let tmp = TempDir::new().unwrap();
    write_rel(tmp.path(), PERSONAL_TOML, "[channels.dm-x]\n");
    let out = super::config::checks(tmp.path());
    let base = find(&out.checks, "config.autobuild_toml");
    assert_eq!(base.status, Status::Error, "{base:?}");
    assert!(
        base.detail
            .as_deref()
            .unwrap()
            .contains("invalid or reserved channel name `dm-x`"),
        "{base:?}"
    );
}

#[test]
fn config_checks_report_a_reserved_chat_agent_role_name() {
    // ADR 027 §2: `<runner>-<n>` is reserved for chat agents.
    let tmp = TempDir::new().unwrap();
    write_rel(
        tmp.path(),
        PERSONAL_TOML,
        "[roles.claude-1]\nkind = \"reactive\"\ndescription = \"x\"\n",
    );
    let out = super::config::checks(tmp.path());
    let base = find(&out.checks, "config.autobuild_toml");
    assert_eq!(base.status, Status::Error, "{base:?}");
    assert!(
        base.detail
            .as_deref()
            .unwrap()
            .contains("invalid or reserved role name claude-1"),
        "{base:?}"
    );
}

#[test]
fn config_checks_name_a_broken_personal_primary() {
    // Invalid value: validation names the personal label.
    let tmp = TempDir::new().unwrap();
    write_rel(
        tmp.path(),
        PERSONAL_TOML,
        "[runtime]\nmax_concurrent_turns = 0\n",
    );
    let out = super::config::checks(tmp.path());
    let base = find(&out.checks, "config.autobuild_toml");
    assert_eq!(base.status, Status::Error);
    assert_eq!(base.summary, ".autobuild/autobuild.toml does not load");
    assert!(
        base.detail
            .as_deref()
            .unwrap()
            .starts_with(".autobuild/autobuild.toml: runtime.max_concurrent_turns"),
        "{base:?}"
    );
    assert!(
        base.hint
            .as_deref()
            .unwrap()
            .contains("fix .autobuild/autobuild.toml")
    );

    // Invalid TOML: the parse error names it too.
    write_rel(tmp.path(), PERSONAL_TOML, "base_branch = [\n");
    let out = super::config::checks(tmp.path());
    let base = find(&out.checks, "config.autobuild_toml");
    assert!(
        base.detail
            .as_deref()
            .unwrap()
            .contains("failed to parse .autobuild/autobuild.toml"),
        "{base:?}"
    );

    // Dangling symlink: unreadable, never "missing".
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join(".autobuild")).unwrap();
    std::os::unix::fs::symlink(tmp.path().join("gone"), tmp.path().join(PERSONAL_TOML)).unwrap();
    let out = super::config::checks(tmp.path());
    let base = find(&out.checks, "config.autobuild_toml");
    assert_eq!(base.status, Status::Error);
    assert_eq!(base.summary, "cannot read .autobuild/autobuild.toml");
    assert!(
        base.detail
            .as_deref()
            .unwrap()
            .contains("symlink target does not exist"),
        "{base:?}"
    );
    assert_eq!(out.layout.kind, Some(crate::config::LayoutKind::Personal));
}

#[test]
fn config_checks_report_a_dual_primary_conflict() {
    let tmp = TempDir::new().unwrap();
    write_rel(tmp.path(), "autobuild.toml", "base_branch = \"main\"\n");
    write_rel(tmp.path(), PERSONAL_TOML, "base_branch = \"main\"\n");
    write_rel(tmp.path(), ".autobuild/local.toml", "base_branch = \"x\"\n");
    let out = super::config::checks(tmp.path());

    let base = find(&out.checks, "config.autobuild_toml");
    assert_eq!(base.status, Status::Error);
    assert_eq!(
        base.summary,
        "two primary configs: autobuild.toml and .autobuild/autobuild.toml"
    );
    let detail = base.detail.as_deref().unwrap();
    assert!(
        detail.contains(&tmp.path().join("autobuild.toml").display().to_string())
            && detail.contains(&tmp.path().join(PERSONAL_TOML).display().to_string()),
        "{detail}"
    );
    assert!(
        base.hint
            .as_deref()
            .unwrap()
            .contains("move the unwanted primary aside")
    );

    // The local layer is still checked, naming either primary.
    let local = find(&out.checks, "config.local_toml");
    assert_eq!(local.status, Status::Error);
    assert!(
        local.detail.as_deref().unwrap().contains(
            "can only be set in autobuild.toml or .autobuild/autobuild.toml (the primary config)"
        ),
        "{local:?}"
    );
    assert!(
        local
            .hint
            .as_deref()
            .unwrap()
            .contains("autobuild.toml or .autobuild/autobuild.toml"),
        "{local:?}"
    );

    let effective = find(&out.checks, "config.effective");
    assert_eq!(effective.status, Status::Skipped);
    assert_eq!(effective.summary, "resolve the dual-primary conflict first");
    assert_eq!(
        find(&out.checks, "config.verify_commands").status,
        Status::Skipped
    );
    assert!(out.config.is_none());
    assert!(out.layout.is_conflict());
    assert!(out.layout.candidates.iter().all(|c| c.present));
}

#[test]
fn render_human_shows_the_personal_layout_block_and_its_checklist() {
    let root = TempDir::new().unwrap();
    fs::create_dir_all(root.path().join(".autobuild")).unwrap();
    fs::write(root.path().join(".autobuild/autobuild.toml"), "").unwrap();
    let report = DoctorReport::from_checks(vec![
        Check::new(Category::Config, "config.x", Status::Warn, "old").legacy(),
    ])
    .with_layout(crate::config::resolve_layout(root.path()));
    let out = render_human(&report, root.path());
    let r = root.path().display();
    assert!(
        out.starts_with(&format!(
            "Autobuild doctor: legacy_1x (0 errors, 1 warnings)\nlayout: personal (personal primary)\n  primary: {r}/.autobuild/autobuild.toml\n  local:   {r}/.autobuild/local.toml (not present)\n  skills:  {r}/.autobuild/skills\n  guide:   {r}/.autobuild/skills/ab-guide/SKILL.md\n  tickets: {r}/.autobuild/skills/ab-tickets/SKILL.md\n\nconfig\n"
        )),
        "{out}"
    );
    // The footer names the personal checklist.
    assert!(
        out.contains("(.autobuild/skills/ab-guide/references/migrate-1x.md;"),
        "{out}"
    );
    assert!(!out.contains(".agents/skills"), "{out}");

    // A fresh checkout: the primary is missing.
    let fresh = TempDir::new().unwrap();
    let report =
        DoctorReport::from_checks(vec![]).with_layout(crate::config::resolve_layout(fresh.path()));
    let out = render_human(&report, fresh.path());
    assert!(out.contains("layout: personal (fresh)\n"), "{out}");
    assert!(
        out.contains("/.autobuild/autobuild.toml (missing)\n"),
        "{out}"
    );
}

#[test]
fn fresh_non_git_initialization_hints_offer_supported_paths_without_writes() {
    let dir = TempDir::new().unwrap();
    assert!(!crate::git::is_inside_work_tree(dir.path()));
    let report = run(dir.path(), &env_with(None, &[])).report;
    let layout = report.layout.as_ref().unwrap();
    assert_eq!(layout.kind, Some(crate::config::LayoutKind::Personal));
    assert_eq!(layout.basis, crate::config::layout::LayoutBasis::Fresh);
    assert!(!layout.primary_present);
    for id in [
        "setup.board",
        "config.autobuild_toml",
        "skills.installed",
        "git.state_ignored",
    ] {
        let check = find(&report.checks, id);
        assert_eq!(check.status, Status::Error);
        let hint = check.hint.as_deref().unwrap();
        assert!(hint.contains("`git init`, then `ab init`"), "{id}: {hint}");
        assert!(hint.contains("ab init --shared"), "{id}: {hint}");
        assert!(!hint.contains("move"), "{id}: {hint}");
        assert!(check.commands.is_empty(), "{id}: {check:?}");
    }
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn non_git_existing_personal_primary_retains_move_aside_remedy_without_writes() {
    let dir = TempDir::new().unwrap();
    let state = dir.path().join(".autobuild");
    fs::create_dir(&state).unwrap();
    let primary = state.join("autobuild.toml");
    // Presence, even with malformed contents, determines the switching remedy.
    let bytes = b"invalid toml [";
    fs::write(&primary, bytes).unwrap();
    let report = run(dir.path(), &env_with(None, &[])).report;
    assert!(report.layout.as_ref().unwrap().primary_present);
    let check = find(&report.checks, "git.state_ignored");
    assert_eq!(check.status, Status::Error);
    let hint = check.hint.as_deref().unwrap();
    assert!(hint.contains("`git init`, then `ab init`"));
    assert!(hint.contains("move .autobuild/autobuild.toml aside"));
    assert!(hint.contains("ab init --shared"));
    assert_eq!(fs::read(primary).unwrap(), bytes);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    assert_eq!(fs::read_dir(state).unwrap().count(), 1);
}

#[test]
fn fresh_git_initialization_hints_keep_init_commands() {
    let dir = TempDir::new().unwrap();
    assert!(
        std::process::Command::new("git")
            .args(["init", "-q"])
            .arg(dir.path())
            .status()
            .unwrap()
            .success()
    );
    let report = run(dir.path(), &env_with(None, &[])).report;
    assert_eq!(
        report.layout.as_ref().unwrap().basis,
        crate::config::layout::LayoutBasis::Fresh
    );
    for id in ["setup.board", "config.autobuild_toml", "skills.installed"] {
        let check = find(&report.checks, id);
        let hint = check.hint.as_deref().unwrap();
        assert!(hint.contains("run `ab init`"));
        assert!(!hint.contains("git init"));
        assert!(!hint.contains("--shared"));
        if id != "config.autobuild_toml" {
            assert_eq!(check.commands, ["ab init"]);
        }
    }
}

// --- External-agent discovery (setup §5) -----------------------------------------------------

fn git_repo() -> TempDir {
    let dir = TempDir::new().unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.name", "Test"],
        &["config", "user.email", "test@example.com"],
        &["config", "commit.gpgsign", "false"],
        &["commit", "-q", "--allow-empty", "-m", "initial"],
    ] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .status()
                .unwrap()
                .success()
        );
    }
    dir
}

fn init_repo(shared: bool) -> TempDir {
    let dir = git_repo();
    crate::init::run_mechanical(
        dir.path(),
        &crate::init::InitOptions {
            shared,
            ..Default::default()
        },
    )
    .unwrap();
    dir
}

fn doctor_with_home(root: &Path, home: &Path) -> DoctorReport {
    run(root, &env_with(None, &[("HOME", home.to_str().unwrap())])).report
}

fn try_find<'a>(report: &'a DoctorReport, id: &str) -> Option<&'a Check> {
    report.checks.iter().find(|c| c.id == id)
}

#[test]
fn user_skills_is_info_only_when_unconfigured_in_a_personal_setup() {
    let repo = init_repo(false);
    let home = TempDir::new().unwrap();
    let report = doctor_with_home(repo.path(), home.path());
    let check = find(&report.checks, "skills.user_skills");
    assert_eq!(check.status, Status::Info);
    let hint = check.hint.as_deref().unwrap();
    for option in [
        "ab skills install --user",
        "ab init --shared",
        "ab skills install --local",
    ] {
        assert!(hint.contains(option), "{hint}");
    }
    assert_eq!(check.commands, ["ab skills install --user"]);
    assert!(try_find(&report, "skills.local_links").is_none());

    // Without HOME: skipped.
    let report = run(repo.path(), &env_with(None, &[])).report;
    assert_eq!(
        find(&report.checks, "skills.user_skills").status,
        Status::Skipped
    );
    let report = run(repo.path(), &env_with(None, &[("HOME", "relative")])).report;
    assert_eq!(
        find(&report.checks, "skills.user_skills").status,
        Status::Skipped
    );

    // With `--local` links: not emitted, and `skills.local_links` is ok.
    crate::external_skills::local::install(repo.path(), Some(&Config::default()), false).unwrap();
    let report = doctor_with_home(repo.path(), home.path());
    assert!(try_find(&report, "skills.user_skills").is_none());
    let local = find(&report.checks, "skills.local_links");
    assert_eq!(local.status, Status::Ok, "{local:#?}");

    // Shared and not installed: not emitted.
    let shared = init_repo(true);
    let report = doctor_with_home(shared.path(), home.path());
    assert!(try_find(&report, "skills.user_skills").is_none());
    assert!(try_find(&report, "skills.local_links").is_none());
}

#[test]
fn user_skills_ok_and_warn_states_never_info() {
    use crate::external_skills::user;
    use crate::skills::SkillDistribution;
    let repo = init_repo(false);
    let home = TempDir::new().unwrap();
    let h = home.path();
    fs::create_dir(h.join(".claude")).unwrap();
    user::install(h, &SkillDistribution::non_role(), false, false).unwrap();
    let status = || {
        find(
            &doctor_with_home(repo.path(), h).checks,
            "skills.user_skills",
        )
        .clone()
    };
    assert_eq!(status().status, Status::Ok, "{:#?}", status());

    // Drift: an outdated baseline.
    let base = h.join(".agents/skills/.ab-pristine/ab-tickets/SKILL.md");
    let original = fs::read(&base).unwrap();
    fs::write(&base, "old\n").unwrap();
    let c = status();
    assert_eq!(c.status, Status::Warn);
    assert!(c.detail.as_deref().unwrap().contains("ab-tickets"));
    assert_eq!(c.commands, ["ab skills install --user"]);
    fs::write(&base, original).unwrap();
    assert_eq!(status().status, Status::Ok);

    // A deleted live file with an intact baseline.
    fs::remove_file(h.join(".agents/skills/ab-guide/references/cli.md")).unwrap();
    let c = status();
    assert_eq!(c.status, Status::Warn);
    assert!(
        c.detail
            .as_deref()
            .unwrap()
            .contains("ab-guide/references/cli.md: missing live file"),
        "{c:#?}"
    );
    user::install(h, &SkillDistribution::non_role(), false, false).unwrap();
    assert_eq!(status().status, Status::Ok);

    // A dangling or wrong `~/.claude/skills` link.
    fs::remove_file(h.join(".claude/skills/ab-guide")).unwrap();
    std::os::unix::fs::symlink("/nowhere", h.join(".claude/skills/ab-guide")).unwrap();
    let c = status();
    assert_eq!(c.status, Status::Warn);
    assert_eq!(c.commands, ["ab skills install --user"]);
    fs::remove_file(h.join(".claude/skills/ab-guide")).unwrap();

    // A non-symlink entry: warn, prose only (the command alone cannot fix it).
    fs::create_dir(h.join(".claude/skills/ab-guide")).unwrap();
    let c = status();
    assert_eq!(c.status, Status::Warn);
    assert!(c.commands.is_empty(), "{c:#?}");
    assert!(c.detail.as_deref().unwrap().contains("remove it, then run"));
    fs::remove_dir(h.join(".claude/skills/ab-guide")).unwrap();

    // A non-aliasing symlinked `~/.claude/skills`: links not managed, no command.
    fs::remove_dir_all(h.join(".claude/skills")).unwrap();
    fs::create_dir(h.join("elsewhere")).unwrap();
    std::os::unix::fs::symlink("../elsewhere", h.join(".claude/skills")).unwrap();
    let c = status();
    assert_eq!(c.status, Status::Warn);
    assert!(c.commands.is_empty());
    assert!(c.detail.as_deref().unwrap().contains("not managed"));

    // Aliased: ok.
    fs::remove_file(h.join(".claude/skills")).unwrap();
    std::os::unix::fs::symlink("../.agents/skills", h.join(".claude/skills")).unwrap();
    assert_eq!(status().status, Status::Ok);
}

#[test]
fn user_skills_is_skipped_on_a_conflict() {
    let repo = init_repo(false);
    fs::write(
        repo.path().join("autobuild.toml"),
        "base_branch = \"main\"\n",
    )
    .unwrap();
    let home = TempDir::new().unwrap();
    let report = doctor_with_home(repo.path(), home.path());
    assert_eq!(
        find(&report.checks, "skills.user_skills").status,
        Status::Skipped
    );
}

#[test]
fn local_links_checks_exactness_resolution_and_exclusion() {
    let repo = init_repo(false);
    let root = repo.path();
    let home = TempDir::new().unwrap();
    let status = || {
        find(
            &doctor_with_home(root, home.path()).checks,
            "skills.local_links",
        )
        .clone()
    };
    crate::external_skills::local::install(root, Some(&Config::default()), false).unwrap();
    assert_eq!(status().status, Status::Ok);

    // A removed exclude line.
    let exclude = root.join(".git/info/exclude");
    let text = fs::read_to_string(&exclude).unwrap();
    fs::write(&exclude, text.replace("/.agents/skills/ab-tickets\n", "")).unwrap();
    let c = status();
    assert_eq!(c.status, Status::Warn);
    assert!(
        c.detail
            .as_deref()
            .unwrap()
            .contains(".agents/skills/ab-tickets: not ignored by Git")
    );
    assert_eq!(c.commands, ["ab skills install --local"]);
    fs::write(&exclude, text).unwrap();

    // Incomplete.
    fs::remove_file(root.join(".claude/skills/ab-guide")).unwrap();
    assert_eq!(status().status, Status::Warn);

    // Dangling.
    crate::external_skills::local::install(root, Some(&Config::default()), false).unwrap();
    fs::rename(
        root.join(".autobuild/skills/ab-tickets"),
        root.join(".autobuild/ab-tickets.bak"),
    )
    .unwrap();
    assert!(
        status()
            .detail
            .unwrap()
            .contains("dangling (.autobuild/skills/ab-tickets is missing)")
    );
    fs::rename(
        root.join(".autobuild/ab-tickets.bak"),
        root.join(".autobuild/skills/ab-tickets"),
    )
    .unwrap();
    assert_eq!(status().status, Status::Ok);

    // Gone: not emitted.
    crate::external_skills::local::uninstall(root).unwrap();
    assert!(try_find(&doctor_with_home(root, home.path()), "skills.local_links").is_none());
}

#[test]
fn local_links_handles_claude_aliases_and_foreign_links() {
    // `.claude/skills` aliases `.agents/skills` with the default claude runner: no `.claude`
    // expectations, ok.
    let repo = init_repo(false);
    let root = repo.path();
    let home = TempDir::new().unwrap();
    fs::create_dir(root.join(".claude")).unwrap();
    std::os::unix::fs::symlink("../.agents/skills", root.join(".claude/skills")).unwrap();
    crate::external_skills::local::install(root, Some(&Config::default()), false).unwrap();
    let c = find(
        &doctor_with_home(root, home.path()).checks,
        "skills.local_links",
    )
    .clone();
    assert_eq!(c.status, Status::Ok, "{c:#?}");

    // A non-aliasing `.claude` link: a note, no `--local` command, ok while `.agents` is healthy.
    let repo = init_repo(false);
    let root = repo.path();
    crate::external_skills::local::install(root, None, false).unwrap();
    fs::create_dir(root.join("elsewhere")).unwrap();
    std::os::unix::fs::symlink("elsewhere", root.join(".claude")).unwrap();
    let c = find(
        &doctor_with_home(root, home.path()).checks,
        "skills.local_links",
    )
    .clone();
    assert_eq!(c.status, Status::Ok, "{c:#?}");
    assert!(c.commands.is_empty());
    assert!(c.detail.as_deref().unwrap().contains("not managed"));

    // Shared layouts never report it.
    let shared = init_repo(true);
    let report = doctor_with_home(shared.path(), home.path());
    assert!(try_find(&report, "skills.local_links").is_none());
}

/// ADR 028: `[channels.<name>]` entries that collide with a build channel.
fn channel_conflicts(root: &Path, toml: &str, board_present: bool) -> Vec<Check> {
    let env = env_with(None, &[]);
    let layout = crate::config::resolve_layout(root);
    let ctx = Ctx {
        root,
        env: &env,
        config: Some(config(toml)),
        board_present,
        layout: &layout,
    };
    super::config::channel_conflict_checks(&ctx)
}

#[test]
fn channel_conflict_checks_report_each_configured_name_that_is_a_build_channel() {
    let tmp = TempDir::new().unwrap();
    let db = crate::config::board_db_path(tmp.path());
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    {
        let mut board = crate::board::Board::open_and_init(&db).unwrap();
        for slug in ["feedback", "ops", "orphan"] {
            board
                .create_build(
                    slug,
                    None,
                    "main",
                    &format!("ab/{slug}"),
                    &format!("/tmp/{slug}"),
                    None,
                    10,
                )
                .unwrap();
        }
        // An orphaned build channel row (no linked build).
        board
            .conn()
            .execute_batch(
                "PRAGMA foreign_keys = OFF;
                 UPDATE channels SET build_id = NULL WHERE id = 'orphan';
                 PRAGMA foreign_keys = ON;",
            )
            .unwrap();
    }
    let toml = "[channels.feedback]\n[channels.ops]\nenabled = false\n[channels.orphan]\n[channels.fine]\n";
    let checks = channel_conflicts(tmp.path(), toml, true);
    assert_eq!(checks.len(), 3, "{checks:#?}");

    let feedback = find(&checks, "config.channel_conflict:feedback");
    assert_eq!(feedback.status, Status::Error);
    assert_eq!(feedback.category, Category::Config);
    assert_eq!(
        feedback.detail.as_deref(),
        Some("[channels.feedback] has the same name as build `feedback`'s channel")
    );
    assert!(
        feedback
            .hint
            .as_deref()
            .unwrap()
            .contains("rename [channels.feedback]")
    );

    // Disabled entries are ignored by sync, so they only warn.
    assert_eq!(
        find(&checks, "config.channel_conflict:ops").status,
        Status::Warn
    );

    let orphan = find(&checks, "config.channel_conflict:orphan");
    assert_eq!(orphan.status, Status::Error);
    assert!(
        orphan
            .detail
            .as_deref()
            .unwrap()
            .contains("an orphaned build channel")
    );
}

#[test]
fn channel_conflict_checks_skip_without_a_board_or_channels() {
    let tmp = TempDir::new().unwrap();
    assert!(channel_conflicts(tmp.path(), "[channels.feedback]\n", false).is_empty());
    // `board_present` but no readable database: skipped silently.
    assert!(channel_conflicts(tmp.path(), "[channels.feedback]\n", true).is_empty());
    assert!(channel_conflicts(tmp.path(), "", true).is_empty());
}
