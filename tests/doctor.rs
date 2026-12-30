//! `ab doctor [--json]` end to end (ADR 022 §2, docs/design/runtime.md §7).
//!
//! Every `ab` subprocess is hermetic: inherited `AB_*` removed, `PATH` limited to a temp bin dir
//! (symlinks to the real `git`, `sh`, `python3` plus any fakes a test adds), `HOME` a temp dir, and
//! `GITHUB_TOKEN` / `GH_TOKEN` removed, so host CLIs and credentials never change the result.

mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use serde_json::Value;
use tempfile::TempDir;

fn ab_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ab"))
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

/// Fixture `git` with no host config and no detached auto-maintenance (`support::fixture_git`).
fn run_git(dir: &Path, args: &[&str]) {
    support::fixture_git(dir, args);
}

/// Locates `name` on the host `PATH` (test setup only).
fn host_which(name: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join(name))
        .find(|p| p.is_file())
        .unwrap_or_else(|| panic!("`{name}` must be on the test host's PATH"))
}

/// A hermetic environment: a temp repo, a temp bin dir and a temp `HOME`.
struct Env {
    repo: TempDir,
    bin: TempDir,
    home: TempDir,
}

impl Env {
    fn new() -> Self {
        let repo = TempDir::new().unwrap();
        let root = repo.path();
        // Background maintenance off before the first commit: a detached
        // `git maintenance run --auto` would race the snapshot tests (#1654).
        support::init_quiet_git_repo(root);
        run_git(root, &["config", "user.name", "Test User"]);
        run_git(root, &["config", "user.email", "test@example.com"]);
        fs::write(root.join("README.md"), "# test\n").unwrap();
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-q", "-m", "initial"]);
        let bin = TempDir::new().unwrap();
        for tool in ["git", "sh", "python3"] {
            std::os::unix::fs::symlink(host_which(tool), bin.path().join(tool)).unwrap();
        }
        Self {
            repo,
            bin,
            home: TempDir::new().unwrap(),
        }
    }

    fn root(&self) -> &Path {
        self.repo.path()
    }

    /// Adds an executable script `name` to the bin dir.
    fn fake_bin(&self, name: &str, body: &str) {
        support::write_exec(&self.bin.path().join(name), format!("#!/bin/sh\n{body}\n"));
    }

    fn ab(&self, args: &[&str]) -> Output {
        support::ab_command(&ab_bin(), self.root())
            .env("PATH", self.bin.path())
            .env("HOME", self.home.path())
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .env_remove("XDG_CONFIG_HOME")
            .args(args)
            .output()
            .unwrap()
    }

    fn doctor_json(&self) -> (Option<i32>, Value, Output) {
        let out = self.ab(&["--json", "doctor"]);
        let json: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "doctor stdout is not JSON ({e}):\n{}\nstderr: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out.status.code(), json, out)
    }

    fn write_config(&self, body: &str) {
        fs::write(self.root().join("autobuild.toml"), body).unwrap();
    }

    /// `ab init --shared`, then a config whose every runner resolves to fakes on the bin dir.
    fn init_healthy(&self) {
        self.fake_bin("claude", "exit 0");
        self.fake_bin("codex", "exit 0");
        self.write_config(HEALTHY);
        let out = self.ab(&["init", "--shared"]);
        assert!(
            out.status.success(),
            "ab init: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

const HEALTHY: &str = r#"
base_branch = "main"

[director]
runner = "claude"

[verify]
commands = ["true"]

[roles.default]
runner = "claude"

[roles.plan-reviewer]
runner = "codex"
"#;

fn checks(json: &Value) -> &Vec<Value> {
    json["checks"].as_array().expect("checks array")
}

fn check<'a>(json: &'a Value, id: &str) -> &'a Value {
    checks(json)
        .iter()
        .find(|c| c["id"] == id)
        .unwrap_or_else(|| panic!("no check `{id}` in {json:#}"))
}

fn status<'a>(json: &'a Value, id: &str) -> &'a str {
    check(json, id)["status"].as_str().unwrap()
}

fn has_check(json: &Value, id: &str) -> bool {
    checks(json).iter().any(|c| c["id"] == id)
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// The fixture repo persists "no background maintenance" in its own `.git/config`, so neither
/// fixture `git` nor `ab`'s child `git` can leave a `maintenance.lock` that races a
/// `snapshot_tree` baseline (#1654). `--local` reads only `.git/config`, never `-c` overrides.
#[test]
fn fixture_repo_disables_background_maintenance() {
    let env = Env::new();
    for (key, value) in support::QUIET_GIT_REPO_CONFIG {
        let got = support::fixture_git(env.root(), &["config", "--local", "--get", key]);
        assert_eq!(got.trim(), *value, "{key}");
    }
}

#[test]
fn uninitialized_repo_reports_without_writing_anything() {
    let env = Env::new();
    let before = support::snapshot_tree(env.root());
    let (code, json, _) = env.doctor_json();
    assert_eq!(code, Some(1));
    assert_eq!(json["state"], "uninitialized");
    assert_eq!(json["ok"], false);
    assert_eq!(status(&json, "setup.board"), "error");
    assert_eq!(status(&json, "config.autobuild_toml"), "error");
    assert_eq!(status(&json, "skills.installed"), "error");
    for id in [
        "config.effective",
        "config.verify_commands",
        "runners.cli",
        "tickets.validate",
        "forge.validate",
        "git.base_branch",
    ] {
        assert_eq!(status(&json, id), "skipped", "{id}");
        assert!(!check(&json, id)["summary"].as_str().unwrap().is_empty());
    }
    // Categories come out in a fixed order.
    let cats: Vec<&str> = checks(&json)
        .iter()
        .map(|c| c["category"].as_str().unwrap())
        .collect();
    let mut sorted = cats.clone();
    let order = [
        "setup", "config", "skills", "runners", "tickets", "forge", "git",
    ];
    sorted.sort_by_key(|c| order.iter().position(|o| o == c).unwrap());
    assert_eq!(cats, sorted);

    support::assert_tree_unchanged(env.root(), &before, "ab doctor (uninitialized)");
    assert!(!env.root().join(".autobuild").exists());

    let human = env.ab(&["doctor"]);
    assert_eq!(human.status.code(), Some(1));
    let text = stdout(&human);
    assert!(
        text.starts_with("Autobuild doctor: uninitialized ("),
        "{text}"
    );
    assert!(text.contains("[error] setup.board"), "{text}");
    support::assert_tree_unchanged(env.root(), &before, "ab doctor (human)");
}

#[test]
fn legacy_1x_repo_reports_every_finding_in_one_pass() {
    let env = Env::new();
    let root = env.root();
    env.write_config(
        r#"
baseBranch = "main"
forge = "github"

[tickets]
source = "file"

[[landing]]
when = "always"

[roles.implement]
runner = "claude"
sessionBudgetSeconds = 900
"#,
    );
    fs::create_dir_all(root.join(".autobuild/tickets/ready")).unwrap();
    fs::write(root.join(".autobuild/tickets/ready/x.md"), "# x\n").unwrap();
    fs::write(
        root.join(".autobuild/local.toml"),
        "capacity = 3\nticketScanIntervalSeconds = 20\n",
    )
    .unwrap();
    fs::create_dir_all(root.join(".agents/skills/ab-plan")).unwrap();
    fs::write(root.join(".agents/skills/ab-plan/SKILL.md"), "# plan\n").unwrap();
    fs::create_dir_all(root.join(".agents/skills/ab-guide/references")).unwrap();
    fs::write(
        root.join(".agents/skills/ab-guide/SKILL.md"),
        "---\nname: ab-guide\ndescription: how `ab init` and `ab upgrade` treat skills\n---\n\n# Autobuild system guide\n",
    )
    .unwrap();
    fs::write(root.join(".autobuild/autobuild.sqlite"), "").unwrap();

    let before = support::snapshot_tree(root);
    let (code, json, _) = env.doctor_json();
    assert_eq!(code, Some(1), "{json:#}");
    assert_eq!(json["state"], "legacy_1x");
    assert_eq!(json["ok"], false);

    assert_eq!(status(&json, "config.autobuild_toml"), "error");
    // Both blocking 1.x settings at once, not just the first loader error.
    assert_eq!(
        status(&json, "config.legacy_1x:autobuild.toml:tickets.source"),
        "error"
    );
    assert_eq!(
        status(&json, "config.legacy_1x:autobuild.toml:forge"),
        "error"
    );
    for id in [
        "config.legacy_1x:autobuild.toml:baseBranch",
        "config.legacy_1x:autobuild.toml:landing",
        "config.legacy_1x:autobuild.toml:roles.implement",
        "config.legacy_1x:autobuild.toml:roles.implement.sessionBudgetSeconds",
        "config.legacy_1x:.autobuild/local.toml:capacity",
        "config.legacy_1x:.autobuild/local.toml:ticketScanIntervalSeconds",
    ] {
        assert_eq!(status(&json, id), "warn", "{id}");
    }
    let local = check(&json, "config.local_toml");
    assert_eq!(local["status"], "error");
    assert!(local["detail"].as_str().unwrap().contains("capacity"));
    assert_eq!(status(&json, "skills.legacy_1x"), "warn");
    assert!(
        check(&json, "skills.legacy_1x")["detail"]
            .as_str()
            .unwrap()
            .contains(".agents/skills/ab-plan")
    );
    assert_eq!(status(&json, "skills.ab_guide_1x"), "error");
    assert_eq!(status(&json, "tickets.legacy_dir"), "warn");
    assert_eq!(status(&json, "setup.legacy_1x_store"), "warn");
    for id in [
        "runners.cli",
        "tickets.validate",
        "forge.validate",
        "git.base_branch",
    ] {
        assert_eq!(status(&json, id), "skipped", "{id}");
    }
    // A multi-line hint (the `[forge]` snippet) keeps the summary on one line.
    let forge = check(&json, "config.legacy_1x:autobuild.toml:forge");
    assert!(!forge["summary"].as_str().unwrap().contains('\n'));
    assert!(forge["detail"].as_str().unwrap().contains("[forge]"));

    support::assert_tree_unchanged(root, &before, "ab doctor (legacy_1x)");

    // `skills.check` rules pass but cannot see the 1.x guide: `info`, not a reassuring `ok`.
    let skills_check = check(&json, "skills.check");
    assert_eq!(skills_check["status"], "info", "{skills_check:#}");
    assert!(
        skills_check["summary"]
            .as_str()
            .unwrap()
            .contains("skills.ab_guide_1x"),
        "{skills_check:#}"
    );

    // The 1.x guide has no migration checklist yet: point at `ab init` first.
    let human = stdout(&env.ab(&["doctor"]));
    assert!(
        human.starts_with("Autobuild doctor: legacy_1x ("),
        "{human}"
    );
    assert!(human.contains("[info] skills.check"), "{human}");
    assert!(
        human.contains("run `ab init` first to install the migration checklist"),
        "{human}"
    );
    assert!(human.contains("references/migrate-1x.md"), "{human}");
    assert!(
        !human.contains("follow the migration checklist in"),
        "{human}"
    );

    // `ab init` adds the checklist beside the 1.x guide; the footer then points straight at it.
    let init = env.ab(&["init", "--no-agent"]);
    assert_eq!(init.status.code(), Some(0), "ab init: {}", stderr(&init));
    assert!(
        root.join(".agents/skills/ab-guide/references/migrate-1x.md")
            .is_file()
    );
    let human = stdout(&env.ab(&["doctor"]));
    assert!(
        human.contains(
            "follow the migration checklist in .agents/skills/ab-guide/references/migrate-1x.md, then re-run `ab doctor`"
        ),
        "{human}"
    );
    assert!(!human.contains("run `ab init` first"), "{human}");
}

#[test]
fn json_outside_a_git_repo_is_a_structured_report() {
    let env = Env::new();
    let scratch = TempDir::new().unwrap();
    let dir = fs::canonicalize(scratch.path()).unwrap();
    let ceiling = dir.parent().unwrap().to_path_buf();
    let ab = |args: &[&str], ab_repo_root: Option<&Path>| {
        let mut cmd = support::ab_command(&ab_bin(), &dir);
        cmd.env_remove("AB_REPO_ROOT")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env("GIT_CEILING_DIRECTORIES", &ceiling)
            .env("PATH", env.bin.path())
            .env("HOME", env.home.path())
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .env_remove("XDG_CONFIG_HOME")
            .current_dir(&dir);
        if let Some(r) = ab_repo_root {
            cmd.env("AB_REPO_ROOT", r);
        }
        cmd.args(args).output().unwrap()
    };
    let parse = |out: &Output| -> Value {
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "doctor stdout is not JSON ({e}):\n{}\nstderr: {}",
                stdout(out),
                stderr(out)
            )
        })
    };
    let before = support::snapshot_tree(&dir);

    let out = ab(&["--json", "doctor"], None);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(out.stderr.is_empty(), "stderr: {}", stderr(&out));
    let json = parse(&out);
    assert_eq!(json["state"], "uninitialized", "{json:#}");
    assert_eq!(json["ok"], false);
    assert_eq!(checks(&json).len(), 1, "{json:#}");
    let repo = check(&json, "setup.repo");
    assert_eq!(repo["category"], "setup");
    assert_eq!(repo["status"], "error");
    assert!(
        repo["detail"]
            .as_str()
            .unwrap()
            .contains("not a git repository"),
        "{repo:#}"
    );
    support::assert_tree_unchanged(&dir, &before, "ab --json doctor (outside Git)");

    // An inherited AB_REPO_ROOT naming another repository.
    let out = ab(&["--json", "doctor"], Some(env.root()));
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let json = parse(&out);
    assert_eq!(json["state"], "uninitialized", "{json:#}");
    let repo = check(&json, "setup.repo");
    assert_eq!(repo["status"], "error");
    assert!(
        repo["summary"].as_str().unwrap().contains("AB_REPO_ROOT"),
        "{repo:#}"
    );

    // Human output keeps the plain error.
    let out = ab(&["doctor"], None);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("not a git repository"),
        "stderr: {}",
        stderr(&out)
    );
    support::assert_tree_unchanged(&dir, &before, "ab doctor (outside Git)");
}

#[test]
fn healthy_repo_exits_zero_and_stays_untouched() {
    let env = Env::new();
    env.init_healthy();
    let before = support::snapshot_tree(env.root());
    let (code, json, out) = env.doctor_json();
    assert_eq!(code, Some(0), "{json:#}\nstderr: {}", stderr(&out));
    assert_eq!(json["state"], "healthy");
    assert_eq!(json["ok"], true);
    assert_eq!(json["layout"]["kind"], "shared", "{json:#}");
    assert_eq!(json["layout"]["basis"]["kind"], "shared_primary");
    for id in [
        "setup.board",
        "config.autobuild_toml",
        "config.local_toml",
        "config.effective",
        "config.verify_commands",
        "skills.installed",
        "skills.drift",
        "skills.check",
        "skills.claude_links",
        "runners.cli:claude",
        "runners.cli:codex",
        "tickets.validate",
        "forge.validate",
        "git.base_branch",
        "git.state_ignored",
    ] {
        assert_eq!(status(&json, id), "ok", "{id}: {json:#}");
    }
    assert!(!has_check(&json, "git.legacy_worktrees"));
    assert!(!has_check(&json, "git.worktrees"));
    assert!(!has_check(&json, "git.stale_branches"));

    let human = env.ab(&["doctor"]);
    assert_eq!(human.status.code(), Some(0));
    assert!(stdout(&human).starts_with("Autobuild doctor: healthy (0 errors, 0 warnings)"));

    // Read-only, including `.autobuild/board.db` (no `-wal` / `-shm` side files appear).
    support::assert_tree_unchanged(env.root(), &before, "ab doctor (healthy)");
}

#[test]
fn personal_primary_and_dual_primary_conflict_report_the_layout() {
    let env = Env::new();
    env.fake_bin("claude", "exit 0");
    env.fake_bin("codex", "exit 0");
    let personal = env.root().join(".autobuild/autobuild.toml");
    fs::create_dir_all(personal.parent().unwrap()).unwrap();
    fs::write(&personal, HEALTHY).unwrap();

    let (_, json, out) = env.doctor_json();
    assert_eq!(
        json["layout"]["kind"],
        "personal",
        "{json:#}\n{}",
        stderr(&out)
    );
    assert_eq!(json["layout"]["basis"]["kind"], "personal_primary");
    assert_eq!(
        json["layout"]["primary"].as_str().unwrap(),
        personal.display().to_string()
    );
    let base = check(&json, "config.autobuild_toml");
    assert_eq!(base["status"], "ok", "{json:#}");
    assert_eq!(
        base["summary"],
        ".autobuild/autobuild.toml parses and validates"
    );
    assert_eq!(status(&json, "config.effective"), "ok");
    assert!(!env.root().join("autobuild.toml").exists());

    // Both primaries: an error report, never a crash.
    env.write_config(HEALTHY);
    let before = support::snapshot_tree(env.root());
    let (code, json, out) = env.doctor_json();
    assert_eq!(code, Some(1), "{json:#}\n{}", stderr(&out));
    assert_eq!(json["ok"], false);
    assert!(json["layout"]["kind"].is_null(), "{json:#}");
    assert_eq!(json["layout"]["basis"]["kind"], "conflict");
    let candidates = json["layout"]["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 2);
    assert!(candidates.iter().all(|c| c["present"] == true), "{json:#}");
    let base = check(&json, "config.autobuild_toml");
    assert_eq!(base["status"], "error");
    let detail = base["detail"].as_str().unwrap();
    assert!(
        detail.contains(&personal.display().to_string())
            && detail.contains(&env.root().join("autobuild.toml").display().to_string()),
        "{detail}"
    );
    assert_eq!(status(&json, "config.effective"), "skipped");
    support::assert_tree_unchanged(env.root(), &before, "ab doctor (conflict)");

    // Text names both candidates; every `skills.*` check is skipped, not run against a guess.
    let text = stdout(&env.ab(&["doctor"]));
    assert!(
        text.contains("\nlayout: conflict (never merged)\n"),
        "{text}"
    );
    assert!(
        text.contains(&format!("  personal: {} (present)\n", personal.display())),
        "{text}"
    );
    assert!(text.contains(&format!(
        "  shared:   {} (present)\n",
        env.root().join("autobuild.toml").display()
    )));
    for id in [
        "skills.installed",
        "skills.drift",
        "skills.check",
        "skills.legacy_1x",
        "skills.ab_guide_1x",
        "skills.ab_tickets_1x",
        "skills.claude_links",
    ] {
        assert_eq!(status(&json, id), "skipped", "{id}: {json:#}");
        assert_eq!(
            check(&json, id)["summary"],
            "resolve the dual-primary conflict first"
        );
    }

    // Every other command refuses the conflict.
    let out = env.ab(&["status"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("never merges"), "{}", stderr(&out));
}

#[test]
fn partial_repo_names_the_blocking_gap() {
    // A: empty `[verify].commands`.
    let env = Env::new();
    env.init_healthy();
    env.write_config(&HEALTHY.replace("commands = [\"true\"]", "commands = []"));
    let (code, json, _) = env.doctor_json();
    assert_eq!(code, Some(1));
    assert_eq!(json["state"], "partial");
    assert_eq!(status(&json, "config.verify_commands"), "error");

    // B: a role runner whose CLI is missing.
    env.write_config(&format!("{HEALTHY}\n[roles.coder]\nrunner = \"agy\"\n"));
    let (code, json, _) = env.doctor_json();
    assert_eq!(code, Some(1));
    assert_eq!(json["state"], "partial");
    let agy = check(&json, "runners.cli:agy");
    assert_eq!(agy["status"], "error");
    assert!(agy["hint"].as_str().unwrap().contains("`agy`"), "{agy}");
    assert!(agy["detail"].as_str().unwrap().contains("coder"), "{agy}");

    // C: an invalid runner spec is an error check, not a crash.
    env.write_config(&format!(
        "{HEALTHY}\n[roles.tester]\nrunner = \"antigravity\"\n"
    ));
    let (code, json, _) = env.doctor_json();
    assert_eq!(code, Some(1));
    let spec = check(&json, "runners.spec:antigravity");
    assert_eq!(spec["status"], "error");
    assert!(spec["hint"].as_str().unwrap().contains("agy"));
}

#[test]
fn dotenv_token_is_flagged_without_leaking_its_value() {
    let env = Env::new();
    env.init_healthy();
    // A GitHub ticket source; no `gh` on PATH and no token in the environment.
    env.write_config(&format!("{HEALTHY}\n[tickets]\nsource = \"github\"\n"));
    fs::write(env.root().join(".env"), "GITHUB_TOKEN=s3cr3t-value\n").unwrap();

    let (_, json, out) = env.doctor_json();
    assert_eq!(status(&json, "runners.dotenv"), "warn", "{json:#}");
    assert_eq!(status(&json, "runners.gh"), "warn");
    // (Which adapter binary answers depends on the build layout; only the env checks matter.)
    assert!(has_check(&json, "tickets.validate"));
    let human = env.ab(&["doctor"]);
    for text in [stdout(&out), stderr(&out), stdout(&human), stderr(&human)] {
        assert!(!text.contains("s3cr3t"), "token value leaked:\n{text}");
    }
}

#[test]
fn failing_adapters_are_error_checks() {
    let env = Env::new();
    env.init_healthy();
    let ticket_state = env.root().join("ticket-state.json");
    let forge_state = env.root().join("forge-state.json");
    let toml_array = |items: &[String]| {
        format!(
            "[{}]",
            items
                .iter()
                .map(|s| serde_json::to_string(s).unwrap())
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let ticket_cmd = vec![
        "python3".to_string(),
        fixture("fake_ticket_adapter.py").display().to_string(),
        "--state-file".to_string(),
        ticket_state.display().to_string(),
        "--validate-fail".to_string(),
    ];
    let forge_cmd = vec![
        "python3".to_string(),
        fixture("fake_forge_adapter.py").display().to_string(),
        "--state-file".to_string(),
        forge_state.display().to_string(),
        "--validate-fail".to_string(),
    ];
    env.write_config(&format!(
        "{HEALTHY}\n[tickets]\nsource = \"command\"\ncommand = {}\n\n[forge]\nprovider = \"command\"\ncommand = {}\n",
        toml_array(&ticket_cmd),
        toml_array(&forge_cmd)
    ));
    let (code, json, _) = env.doctor_json();
    assert_eq!(code, Some(1));
    assert_eq!(json["state"], "partial");
    let tickets = check(&json, "tickets.validate");
    assert_eq!(tickets["status"], "error", "{json:#}");
    assert!(
        tickets["detail"]
            .as_str()
            .unwrap()
            .contains("token missing repo scope")
    );
    let forge = check(&json, "forge.validate");
    assert_eq!(forge["status"], "error", "{json:#}");
    assert!(
        forge["detail"]
            .as_str()
            .unwrap()
            .contains("token lacks repo scope")
    );
}

#[test]
fn git_checks_distinguish_active_builds_from_leftovers() {
    let env = Env::new();
    env.init_healthy();
    let root = env.root();

    // Missing base branch.
    env.write_config(&HEALTHY.replace("base_branch = \"main\"", "base_branch = \"trunk\""));
    let (_, json, _) = env.doctor_json();
    assert_eq!(status(&json, "git.base_branch"), "error");
    env.write_config(HEALTHY);

    // An active build owns its worktree and branch. New builds live under the state home, so
    // `live` is relocated to the legacy in-repo path (as a build started before the move).
    let svc = support::service_for_repo(root.to_path_buf(), "director".into(), None).unwrap();
    let ticket = svc.ticket_create("Live", "Body", "ready", None).unwrap();
    let build = svc.build_start(&ticket.id, Some("live"), None).unwrap();
    let fresh_ticket = svc.ticket_create("Fresh", "Body", "ready", None).unwrap();
    let fresh = svc
        .build_start(&fresh_ticket.id, Some("fresh"), None)
        .unwrap();
    drop(svc);
    assert!(
        !Path::new(fresh.worktree_path.as_deref().unwrap())
            .starts_with(root.join(".autobuild/worktrees"))
    );
    let legacy = root.join(".autobuild/worktrees/live");
    fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    run_git(
        root,
        &[
            "worktree",
            "move",
            build.worktree_path.as_deref().unwrap(),
            legacy.to_str().unwrap(),
        ],
    );
    let board = autobuild::board::Board::open_and_init(&root.join(".autobuild/board.db")).unwrap();
    let updated = board
        .conn()
        .execute(
            "UPDATE changes SET worktree_path = ?1 WHERE build_id=(SELECT id FROM builds WHERE slug = 'live')",
            rusqlite::params![legacy.to_str().unwrap()],
        )
        .unwrap();
    assert_eq!(updated, 1);
    drop(board);
    let (_, json, _) = env.doctor_json();
    let wt = check(&json, "git.legacy_worktrees");
    assert_eq!(wt["status"], "info", "{json:#}");
    assert!(wt.get("commands").is_none());
    assert!(!has_check(&json, "git.stale_branches"), "{json:#}");
    // `fresh` is an active build in the state home: the normal state, no noise.
    assert!(!has_check(&json, "git.worktrees"), "{json:#}");
    let detail = wt["detail"].as_str().unwrap();
    assert!(detail.contains(".autobuild/worktrees/live"), "{detail}");
    assert!(
        !detail.contains("fresh"),
        "state-home worktrees are not legacy: {detail}"
    );
    assert_eq!(build.branch.as_deref().unwrap(), "ab/live");

    // A leftover branch and a leftover registered worktree that no build owns.
    run_git(root, &["branch", "ab/old"]);
    run_git(
        root,
        &[
            "worktree",
            "add",
            "-q",
            ".autobuild/worktrees/old",
            "-b",
            "ab/old-wt",
        ],
    );
    // State-home leftovers: a registered worktree and an unregistered directory that no build
    // owns, plus registered and unregistered stray temporary merge worktrees.
    let wt_root = autobuild::config::isolated_worktrees_root(root, &support::test_state_home(root));
    let stray = wt_root.join("stray");
    let merge_reg = wt_root.join("_merge-cafe0123");
    for p in [&stray, &merge_reg] {
        run_git(
            root,
            &["worktree", "add", "-q", "--detach", p.to_str().unwrap()],
        );
    }
    fs::create_dir_all(wt_root.join("junk")).unwrap();
    fs::create_dir_all(wt_root.join("_merge-deadbeef")).unwrap();

    let before = support::snapshot_tree(root);
    let (_, json, _) = env.doctor_json();
    let state = check(&json, "git.worktrees");
    assert_eq!(state["status"], "warn", "{json:#}");
    assert_eq!(
        state["summary"].as_str().unwrap(),
        format!(
            "2 leftover worktree(s) and 2 stray temporary merge worktree(s) under {} belong to no active build",
            wt_root.display()
        ),
        "{json:#}"
    );
    assert_eq!(
        state["commands"],
        serde_json::json!([
            format!("git worktree remove {}", stray.display()),
            format!("git worktree remove --force {}", merge_reg.display()),
            "git worktree prune"
        ])
    );
    let detail = state["detail"].as_str().unwrap();
    for line in [
        format!("{} (no active build)", stray.display()),
        format!(
            "{} (no active build; not a registered Git worktree",
            wt_root.join("junk").display()
        ),
        format!("{} (stray temporary merge worktree)", merge_reg.display()),
        format!(
            "{} (stray temporary merge worktree; not a registered Git worktree",
            wt_root.join("_merge-deadbeef").display()
        ),
        format!("{} (active build: keep)", wt_root.join("fresh").display()),
    ] {
        assert!(detail.contains(&line), "missing `{line}` in:\n{detail}");
    }
    assert!(
        state["hint"].as_str().unwrap().contains("_merge-*"),
        "{json:#}"
    );
    let wt = check(&json, "git.legacy_worktrees");
    assert_eq!(wt["status"], "warn", "{json:#}");
    assert_eq!(
        wt["commands"],
        serde_json::json!([
            "git worktree remove .autobuild/worktrees/old",
            "git worktree prune"
        ])
    );
    assert!(
        wt["detail"]
            .as_str()
            .unwrap()
            .contains("live (active build: keep)")
    );
    let branches = check(&json, "git.stale_branches");
    assert_eq!(branches["status"], "warn");
    assert_eq!(
        branches["commands"],
        serde_json::json!(["git branch -d ab/old", "git branch -d ab/old-wt"])
    );
    support::assert_tree_unchanged(root, &before, "ab doctor (git leftovers)");

    // No Board at all (an unmigrated repo): leftovers are warnings.
    fs::remove_file(root.join(".autobuild/board.db")).unwrap();
    let (_, json, _) = env.doctor_json();
    assert_eq!(status(&json, "git.legacy_worktrees"), "warn");
    assert_eq!(status(&json, "git.worktrees"), "warn");
    assert_eq!(status(&json, "git.stale_branches"), "warn");
    assert!(
        check(&json, "git.worktrees")["summary"]
            .as_str()
            .unwrap()
            .starts_with("3 leftover worktree(s)"),
        "without a Board `fresh` is a leftover too: {json:#}"
    );

    // An unreadable Board: downgraded to info, no cleanup commands.
    fs::write(root.join(".autobuild/board.db"), "not a database").unwrap();
    let (_, json, _) = env.doctor_json();
    for id in [
        "git.legacy_worktrees",
        "git.worktrees",
        "git.stale_branches",
    ] {
        assert_eq!(status(&json, id), "info", "{id}: {json:#}");
        assert!(check(&json, id).get("commands").is_none());
    }
    assert!(
        check(&json, "git.worktrees")["detail"]
            .as_str()
            .unwrap()
            .contains(&stray.display().to_string())
    );

    // No state home resolves: the state-home check is skipped, not silently passed.
    let out = support::ab_command(&ab_bin(), root)
        .env("PATH", env.bin.path())
        .env_remove("HOME")
        .env_remove("XDG_STATE_HOME")
        .env_remove("GITHUB_TOKEN")
        .env_remove("GH_TOKEN")
        .env_remove("XDG_CONFIG_HOME")
        .args(["--json", "doctor"])
        .output()
        .unwrap();
    let json: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "doctor stdout is not JSON ({e}): {}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    assert_eq!(status(&json, "git.worktrees"), "skipped", "{json:#}");
}

#[test]
fn init_validate_is_a_deprecated_doctor_alias() {
    let env = Env::new();
    env.init_healthy();

    let out = env.ab(&["--json", "init", "--validate"]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    assert!(stderr(&out).contains("`ab init --validate` is deprecated; use `ab doctor`"));
    let json: Value = serde_json::from_slice(&out.stdout).expect("one JSON document");
    assert_eq!(json["doctor"]["state"], "healthy");
    assert_eq!(json["ticket_validation"]["source"], "local");
    assert_eq!(json["ticket_validation"]["ok"], true);
    assert!(json.get("forge_validation").is_none());

    let out = env.ab(&["init", "--validate"]);
    assert_eq!(out.status.code(), Some(0));
    let text = stdout(&out);
    assert!(text.contains("Initialized Autobuild 2.0"), "{text}");
    assert!(text.contains("Autobuild doctor: healthy"), "{text}");

    // Exit status follows `doctor.ok`.
    env.write_config(&HEALTHY.replace("commands = [\"true\"]", "commands = []"));
    let out = env.ab(&["--json", "init", "--validate"]);
    assert_eq!(out.status.code(), Some(1));
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["doctor"]["ok"], false);
    // Config warnings are reported once (in the report), not also on stderr.
    env.write_config(&format!("mystery = 1\n{HEALTHY}"));
    let out = env.ab(&["init", "--validate"]);
    assert!(
        !stderr(&out).contains("unknown key `mystery`"),
        "{}",
        stderr(&out)
    );
    assert!(stdout(&out).contains("unknown key `mystery`"));
}

#[test]
fn removed_1x_commands_print_their_replacement() {
    let env = Env::new();
    // `ab upgrade` is a 2.0 command again (ADR 030 §1).
    let out = env.ab(&["upgrade", "--help"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("--dry-run"));
    let out = env.ab(&["--json", "dispatch"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("use `ab up`"), "{}", stderr(&out));
    // Unknown commands keep clap's own error.
    let out = env.ab(&["frobnicate"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("unrecognized subcommand"));
}

/// `ab init` on a fresh Rust checkout with stub runners: a healthy personal setup without shared
/// links, discovery files or Git changes; doctor reads it without writing.
fn init_personal_healthy(env: &Env) {
    env.fake_bin("claude", "exit 0");
    env.fake_bin("codex", "exit 0");
    fs::write(
        env.root().join("Cargo.toml"),
        "[package]\nname = \"x\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    run_git(env.root(), &["add", "Cargo.toml"]);
    run_git(env.root(), &["commit", "-q", "-m", "cargo"]);
    let out = env.ab(&["init", "--no-agent"]);
    assert!(out.status.success(), "ab init: {}", stderr(&out));
}

/// Check ids of a healthy shared repository (`Env::init_healthy`); personal drops only
/// `skills.claude_links` and adds `skills.user_skills` (`info`: external-agent discovery is not
/// configured under the temp `HOME`).
const HEALTHY_SHARED_IDS: &[&str] = &[
    "setup.board",
    "config.autobuild_toml",
    "config.local_toml",
    "config.effective",
    "config.verify_commands",
    "skills.installed",
    "skills.drift",
    "skills.check",
    "skills.claude_links",
    "runners.cli:claude",
    "runners.cli:codex",
    "tickets.validate",
    "forge.validate",
    "git.base_branch",
    "git.state_ignored",
];

fn ids(json: &Value) -> Vec<String> {
    let mut ids: Vec<String> = checks(json)
        .iter()
        .map(|c| c["id"].as_str().unwrap().to_string())
        .collect();
    ids.sort();
    ids
}

#[test]
fn healthy_personal_setup_without_shared_links() {
    let env = Env::new();
    fs::create_dir_all(env.root().join(".claude")).unwrap();
    init_personal_healthy(&env);
    let before = support::snapshot_tree(env.root());
    let git_before = support::git_state(env.root());
    let (code, json, out) = env.doctor_json();
    assert_eq!(code, Some(0), "{json:#}\nstderr: {}", stderr(&out));
    assert_eq!(json["state"], "healthy", "{json:#}");
    assert_eq!(json["layout"]["kind"], "personal");
    let installed = check(&json, "skills.installed");
    assert_eq!(installed["status"], "ok");
    assert!(
        installed["summary"]
            .as_str()
            .unwrap()
            .contains(".autobuild/skills/"),
        "{installed}"
    );
    assert!(!has_check(&json, "skills.claude_links"), "{json:#}");
    for id in ["skills.drift", "skills.check", "git.state_ignored"] {
        assert_eq!(status(&json, id), "ok", "{id}: {json:#}");
    }
    assert!(!env.root().join(".claude/skills").exists());
    assert!(!env.root().join(".agents").exists());
    assert!(!env.root().join("autobuild.toml").exists());

    let text = stdout(&env.ab(&["doctor"]));
    let root = env.root().display().to_string();
    assert!(
        text.starts_with(&format!(
            "Autobuild doctor: healthy (0 errors, 0 warnings)\nlayout: personal (personal primary)\n  primary: {root}/.autobuild/autobuild.toml\n  local:   {root}/.autobuild/local.toml (not present)\n  skills:  {root}/.autobuild/skills\n  guide:   {root}/.autobuild/skills/ab-guide/SKILL.md\n  tickets: {root}/.autobuild/skills/ab-tickets/SKILL.md\n"
        )),
        "{text}"
    );

    // Read-only, including the Git view.
    support::assert_tree_unchanged(env.root(), &before, "ab doctor (healthy personal)");
    assert_eq!(support::git_state(env.root()), git_before);
}

#[test]
fn doctor_check_ids_are_stable() {
    let shared = Env::new();
    shared.init_healthy();
    let (_, json, _) = shared.doctor_json();
    let mut expected: Vec<String> = HEALTHY_SHARED_IDS.iter().map(|s| s.to_string()).collect();
    expected.sort();
    assert_eq!(ids(&json), expected, "{json:#}");

    let personal = Env::new();
    init_personal_healthy(&personal);
    let (_, json, _) = personal.doctor_json();
    expected.retain(|id| id != "skills.claude_links");
    expected.push("skills.user_skills".to_string());
    expected.sort();
    assert_eq!(ids(&json), expected, "{json:#}");
    assert_eq!(status(&json, "skills.user_skills"), "info", "{json:#}");
    assert_eq!(json["state"], "healthy", "{json:#}");
}

#[test]
fn personal_state_ignored_errors_when_personal_files_could_be_committed() {
    // The exclude line removed: nothing ignores `.autobuild/`.
    let env = Env::new();
    init_personal_healthy(&env);
    let exclude = env.root().join(".git/info/exclude");
    let kept: String = fs::read_to_string(&exclude)
        .unwrap()
        .lines()
        .filter(|l| *l != "/.autobuild/")
        .map(|l| format!("{l}\n"))
        .collect();
    fs::write(&exclude, kept).unwrap();
    let before = support::snapshot_tree(env.root());
    let (code, json, _) = env.doctor_json();
    assert_eq!(code, Some(1));
    let c = check(&json, "git.state_ignored");
    assert_eq!(c["status"], "error", "{c}");
    assert!(
        c["detail"]
            .as_str()
            .unwrap()
            .contains(".autobuild/autobuild.toml")
    );
    assert!(c["hint"].as_str().unwrap().contains("ab init"));
    support::assert_tree_unchanged(env.root(), &before, "doctor (not ignored)");

    // A force-added primary is tracked even though `.autobuild/` is ignored.
    let env = Env::new();
    init_personal_healthy(&env);
    run_git(env.root(), &["add", "-f", ".autobuild/autobuild.toml"]);
    let before = support::snapshot_tree(env.root());
    let (_, json, _) = env.doctor_json();
    let c = check(&json, "git.state_ignored");
    assert_eq!(c["status"], "error", "{c}");
    assert_eq!(c["detail"], ".autobuild/autobuild.toml");
    assert!(c["hint"].as_str().unwrap().contains("git rm --cached -r"));
    support::assert_tree_unchanged(env.root(), &before, "doctor (tracked)");

    // A negation overrides the exclude: the rule is named.
    let env = Env::new();
    init_personal_healthy(&env);
    fs::write(env.root().join(".gitignore"), "!/.autobuild/\n").unwrap();
    let before = support::snapshot_tree(env.root());
    let (_, json, _) = env.doctor_json();
    let c = check(&json, "git.state_ignored");
    assert_eq!(c["status"], "error", "{c}");
    assert!(
        c["detail"]
            .as_str()
            .unwrap()
            .contains(".gitignore:1:!/.autobuild/"),
        "{c}"
    );
    assert!(
        c["hint"]
            .as_str()
            .unwrap()
            .contains(".gitignore:1:!/.autobuild/")
    );
    let hint = c["hint"].as_str().unwrap();
    assert!(hint.starts_with("remove or adjust the overriding rule"));
    assert!(hint.ends_with("then re-run `ab init`"));
    assert!(!hint.contains("adds"));
    assert!(!hint.contains("info/exclude"));
    let exclude = env.root().join(".git/info/exclude");
    let exclude_before = fs::read(&exclude).unwrap();
    assert!(
        String::from_utf8_lossy(&exclude_before)
            .lines()
            .any(|l| l == "/.autobuild/")
    );
    let index = env.root().join(".git/index");
    let index_before = fs::read(&index).unwrap();
    let out = env.ab(&["doctor"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains(hint));
    assert_eq!(fs::read(&exclude).unwrap(), exclude_before);
    assert_eq!(fs::read(&index).unwrap(), index_before);
    support::assert_tree_unchanged(env.root(), &before, "doctor (negated)");

    fs::remove_file(env.root().join(".gitignore")).unwrap();
    let (_, json, _) = env.doctor_json();
    assert_eq!(status(&json, "git.state_ignored"), "ok");
}

#[test]
fn personal_doctor_scans_only_the_selected_tree_and_names_its_primary() {
    let env = Env::new();
    init_personal_healthy(&env);
    // A stray shared 1.x skill is not part of the personal setup.
    fs::create_dir_all(env.root().join(".agents/skills/ab-implement")).unwrap();
    let (_, json, _) = env.doctor_json();
    assert_eq!(json["layout"]["kind"], "personal");
    assert!(!has_check(&json, "skills.legacy_1x"), "{json:#}");
    assert_ne!(json["state"], "legacy_1x");

    // `git.base_branch` points at the personal primary.
    let primary = env.root().join(".autobuild/autobuild.toml");
    let cfg = fs::read_to_string(&primary)
        .unwrap()
        .replace("base_branch = \"main\"", "base_branch = \"nope\"");
    fs::write(&primary, cfg).unwrap();
    let (_, json, _) = env.doctor_json();
    let c = check(&json, "git.base_branch");
    assert_eq!(c["status"], "error", "{c}");
    assert!(
        c["hint"]
            .as_str()
            .unwrap()
            .contains("in .autobuild/autobuild.toml"),
        "{c}"
    );
}

#[test]
fn unfinished_promotion_is_partial_read_only_and_clears_after_explicit_cleanup() {
    let env = Env::new();
    init_personal_healthy(&env);
    let root = env.root();
    let dir = root.join(".autobuild/promoted/interrupted");
    fs::create_dir_all(&dir).unwrap();
    let journal = serde_json::json!({
        "version": 1, "ab_version": "test", "started_at": "test", "state": "exporting",
        "backup": "autobuild.toml",
        "primary": {"path": "autobuild.toml", "sha256": "0".repeat(64)},
        "files": [], "links": [], "dirs": []
    });
    fs::write(dir.join("promotion.json"), journal.to_string()).unwrap();
    let before = support::snapshot_tree(root);
    let index = fs::read(root.join(".git/index")).unwrap();
    let (code, json, _) = env.doctor_json();
    assert_eq!(code, Some(1));
    assert_eq!(json["state"], "partial");
    assert_eq!(json["ok"], false);
    let check = json["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "setup.promotion")
        .unwrap();
    assert_eq!(check["status"], "error");
    assert_eq!(
        check["commands"],
        serde_json::json!(["rm -r -- .autobuild/promoted/interrupted"])
    );
    let out = env.ab(&["doctor"]);
    assert_eq!(out.status.code(), Some(1));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("journal .autobuild/promoted/interrupted/promotion.json"));
    assert!(text.contains("re-run `ab init --shared`"));
    assert_eq!(support::snapshot_tree(root), before);
    assert_eq!(fs::read(root.join(".git/index")).unwrap(), index);

    fs::remove_dir_all(dir).unwrap();
    let (code, json, _) = env.doctor_json();
    assert_eq!(code, Some(0));
    assert_eq!(json["state"], "healthy");
    assert!(
        !json["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["id"] == "setup.promotion")
    );
}

/// ADR 026 §1: a 1.x `ab-tickets` vendored under the 2.0 name is `skills.ab_tickets_1x`
/// (`error`, `legacy_1x`) in either layout, and `skills.check` is `info` rather than `ok`. A 2.0
/// skill whose customizations mention 1.x paths is never flagged. Read-only.
#[test]
fn ab_tickets_1x_content_is_reported_in_both_layouts() {
    const TICKETS_1X: &str = "---\nname: ab-tickets\ndescription: Work this repo's local ticket tracker.\n---\n\n# /tickets\n\nThe local ticket tracker is `.autobuild/tickets/`; `ab ticket move` changes state.\n";
    for shared in [true, false] {
        let env = Env::new();
        let skills = if shared {
            env.init_healthy();
            ".agents/skills"
        } else {
            init_personal_healthy(&env);
            ".autobuild/skills"
        };
        let live = env.root().join(skills).join("ab-tickets/SKILL.md");

        // 2.0 skill with customizations that mention 1.x paths and commands: not flagged.
        let mut text = fs::read_to_string(&live).unwrap();
        text.push_str(
            "\nWe imported with `ab ticket import .autobuild/tickets/`; 1.x used `ab answer`.\n",
        );
        fs::write(&live, text).unwrap();
        let (_, json, _) = env.doctor_json();
        assert!(!has_check(&json, "skills.ab_tickets_1x"), "{json:#}");
        assert_eq!(json["state"], "healthy", "shared={shared}: {json:#}");
        assert_eq!(
            json["layout"]["tickets"],
            env.root()
                .join(skills)
                .join("ab-tickets/SKILL.md")
                .display()
                .to_string()
        );

        // The 1.x skill.
        fs::write(&live, TICKETS_1X).unwrap();
        let before = support::snapshot_tree(env.root());
        let (code, json, _) = env.doctor_json();
        assert_eq!(code, Some(1), "{json:#}");
        assert_eq!(json["state"], "legacy_1x", "shared={shared}: {json:#}");
        let c = check(&json, "skills.ab_tickets_1x");
        assert_eq!(c["status"], "error", "{c:#}");
        let detail = c["detail"].as_str().unwrap();
        assert!(
            detail.starts_with(&format!("{skills}/ab-tickets (")),
            "{detail}"
        );
        assert!(detail.contains("`# /tickets`"), "{detail}");
        assert!(
            c["hint"]
                .as_str()
                .unwrap()
                .contains("Replace a 1.x `ab-tickets`"),
            "{c:#}"
        );
        let skills_check = check(&json, "skills.check");
        assert_eq!(skills_check["status"], "info", "{skills_check:#}");
        let summary = skills_check["summary"].as_str().unwrap();
        assert!(summary.contains("skills.ab_tickets_1x"), "{summary}");
        assert!(!summary.contains("skills.ab_guide_1x"), "{summary}");
        assert!(!has_check(&json, "skills.ab_guide_1x"), "{json:#}");
        support::assert_tree_unchanged(env.root(), &before, "ab doctor (1.x ab-tickets)");
    }
}

#[test]
fn explicit_project_lead_local_settings_follow_primary_roster() {
    let env = Env::new();
    assert!(env.ab(&["init", "--shared"]).status.success());
    let path = env.root().join(".autobuild/local.toml");
    fs::write(&path, "[roles.project-lead]\nrunner='codex'\nmode='interactive'\nfallback_after_seconds=60\nfallback_cooldown_seconds=120\nhealth_check_interval_seconds=300\n[roles.project-lead.fallback]\nrunner='claude'").unwrap();
    autobuild::config::Config::load(env.root()).unwrap();
    let warnings = autobuild::config::config_warnings(env.root());
    assert!(
        !warnings.iter().any(|w| w.contains("project-lead")),
        "{warnings:?}"
    );
    let (_, json, _) = env.doctor_json();
    for key in ["config.local_toml", "config.effective"] {
        assert_eq!(status(&json, key), "ok", "{}", check(&json, key));
    }
    fs::write(path, "[roles.project-lead]\nallow=['*']").unwrap();
    assert_eq!(status(&env.doctor_json().1, "config.local_toml"), "error");
}
