use std::collections::HashMap;
use std::fs;
use std::path::Path;

use tempfile::TempDir;

use super::*;
use crate::doctor::render::MIGRATE_1X_POINTER;
use crate::doctor::{Category, Check, Status};

fn mode(flags: (bool, bool, bool), ttys: (bool, bool), vars: &[(&str, &str)]) -> InitMode {
    let map: HashMap<String, String> = vars
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let env = move |k: &str| map.get(k).cloned();
    resolve_mode(&ModeInputs {
        no_agent: flags.0,
        json: flags.1,
        validate: flags.2,
        stdin_tty: ttys.0,
        stdout_tty: ttys.1,
        env: &env,
    })
}

const TTY: (bool, bool) = (true, true);
const NO_FLAGS: (bool, bool, bool) = (false, false, false);

#[test]
fn resolve_mode_interactive_only_when_everything_is_clear() {
    assert_eq!(mode(NO_FLAGS, TTY, &[]), InitMode::Interactive);
    // Human-set `AB_*` variables never imply an agent.
    assert_eq!(
        mode(
            NO_FLAGS,
            TTY,
            &[
                ("AB_REPO_ROOT", "/tmp/x"),
                ("AB_NO_UPDATE_CHECK", "1"),
                ("AB_NPM_WRAPPER", "1")
            ]
        ),
        InitMode::Interactive
    );
}

#[test]
fn resolve_mode_flags_take_precedence_in_order() {
    use AgentReason::*;
    assert_eq!(
        mode((true, true, true), TTY, &[("CLAUDECODE", "1")]),
        InitMode::Agent(NoAgentFlag)
    );
    assert_eq!(mode((false, true, true), TTY, &[]), InitMode::Agent(Json));
    assert_eq!(
        mode((false, false, true), (false, false), &[]),
        InitMode::Agent(Validate)
    );
}

#[test]
fn resolve_mode_detects_every_harness_variable_and_ignores_empty_values() {
    for (var, name) in crate::service::EXTERNAL_AGENT_ENV_DETECTORS {
        assert_eq!(
            mode(NO_FLAGS, TTY, &[(var, "1")]),
            InitMode::Agent(AgentReason::Harness(name)),
            "{var}"
        );
        assert_eq!(mode(NO_FLAGS, TTY, &[(var, "")]), InitMode::Interactive);
    }
    // A harness wins over turn identity.
    assert_eq!(
        mode(NO_FLAGS, TTY, &[("AB_ROLE", "coder"), ("CODEX_CI", "1")]),
        InitMode::Agent(AgentReason::Harness("codex"))
    );
}

#[test]
fn resolve_mode_detects_turn_identity_variables() {
    for var in TURN_ENV_VARS {
        assert_eq!(
            mode(NO_FLAGS, TTY, &[(var, "x")]),
            InitMode::Agent(AgentReason::TurnEnv(var)),
            "{var}"
        );
        assert_eq!(mode(NO_FLAGS, TTY, &[(var, "")]), InitMode::Interactive);
    }
}

#[test]
fn resolve_mode_requires_both_stdin_and_stdout_ttys() {
    for ttys in [(false, true), (true, false), (false, false)] {
        assert_eq!(
            mode(NO_FLAGS, ttys, &[]),
            InitMode::Agent(AgentReason::NotATty),
            "{ttys:?}"
        );
    }
}

fn stub(dir: &Path, name: &str, executable: bool) {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join(name);
    fs::write(&p, "#!/bin/sh\nexit 0\n").unwrap();
    let mode = if executable { 0o755 } else { 0o644 };
    fs::set_permissions(&p, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn select_setup_cli_follows_the_fixed_order_and_preference() {
    let a = TempDir::new().unwrap();
    let b = TempDir::new().unwrap();
    let path = std::env::join_paths([a.path(), b.path()]).unwrap();

    assert!(select_setup_cli(None, Some(&path)).is_none());
    assert!(select_setup_cli(Some("claude"), None).is_none());

    stub(b.path(), "agy", true);
    let (cli, exe) = select_setup_cli(None, Some(&path)).unwrap();
    assert_eq!((cli, exe), (SetupCli::Agy, b.path().join("agy")));

    stub(a.path(), "codex", true);
    assert_eq!(
        select_setup_cli(None, Some(&path)).unwrap().0,
        SetupCli::Codex
    );
    // A non-executable `claude` is skipped.
    stub(a.path(), "claude", false);
    assert_eq!(
        select_setup_cli(None, Some(&path)).unwrap().0,
        SetupCli::Codex
    );
    stub(b.path(), "claude", true);
    assert_eq!(
        select_setup_cli(None, Some(&path)).unwrap(),
        (SetupCli::Claude, b.path().join("claude"))
    );

    // The configured Director runner wins when present.
    assert_eq!(
        select_setup_cli(Some("agy"), Some(&path)).unwrap().0,
        SetupCli::Agy
    );
    assert_eq!(
        select_setup_cli(Some("codex"), Some(&path)).unwrap().0,
        SetupCli::Codex
    );
    // `sh:` / `cmd:` / unparseable preferences fall back to the fixed order.
    for pref in ["sh:my-agent", "cmd:./bin/agent", "antigravity", ""] {
        assert_eq!(
            select_setup_cli(Some(pref), Some(&path)).unwrap().0,
            SetupCli::Claude,
            "{pref}"
        );
    }
    // A preferred CLI that is missing falls back too.
    fs::remove_file(b.path().join("agy")).unwrap();
    assert_eq!(
        select_setup_cli(Some("agy"), Some(&path)).unwrap().0,
        SetupCli::Claude
    );
}

fn git_init(root: &Path) {
    let out = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

fn shared() -> InitOptions {
    InitOptions {
        shared: true,
        ..Default::default()
    }
}

fn report(state_check: Option<Check>, extra: Vec<Check>) -> DoctorReport {
    let mut checks = vec![Check::new(
        Category::Config,
        "config.verify_commands",
        Status::Error,
        "`[verify].commands` is empty",
    )];
    checks.extend(state_check);
    checks.extend(extra);
    DoctorReport::from_checks(checks)
}

fn legacy_check() -> Check {
    Check::new(
        Category::Config,
        "config.legacy_1x:autobuild.toml:baseBranch",
        Status::Warn,
        "unknown key `baseBranch`",
    )
    .legacy()
}

#[test]
fn setup_prompt_carries_the_report_and_guide_pointers() {
    let root = Path::new("/repo/root");
    let partial = report(None, vec![]);
    assert_eq!(partial.state, RepoState::Partial);
    let prompt = setup_prompt(root, &partial, false);
    assert!(prompt.contains("`/repo/root`"), "{prompt}");
    assert!(prompt.contains(GUIDE_POINTER));
    assert!(!prompt.contains("migrate-1x.md"), "{prompt}");
    assert!(prompt.contains("Autobuild doctor: partial"));
    assert!(prompt.contains("config.verify_commands"));
    assert!(prompt.contains("re-run `ab init`"));

    let legacy = report(Some(legacy_check()), vec![]);
    let prompt = setup_prompt(root, &legacy, false);
    assert!(prompt.contains(MIGRATE_1X_POINTER), "{prompt}");
    assert!(prompt.contains(GUIDE_POINTER));
    assert!(!prompt.contains("still the 1.x guide"));
    // Backticked repo-relative pointers (the `## Autobuild Setup` paths are absolute).
    let migrate_at = prompt.find(&format!("`{MIGRATE_1X_POINTER}`")).unwrap();
    assert!(migrate_at < prompt.find(&format!("`{GUIDE_POINTER}`")).unwrap());

    // A 1.x `ab-guide` that `ab init` did not overwrite: point at the checklist instead.
    let guide_1x = Check::new(
        Category::Skills,
        "skills.ab_guide_1x",
        Status::Error,
        "1.x ab-guide",
    )
    .legacy();
    let prompt = setup_prompt(root, &report(Some(guide_1x), vec![]), false);
    assert!(prompt.contains("still the 1.x guide"), "{prompt}");
    assert!(!prompt.contains("1.x `ab-tickets`"), "{prompt}");

    // A 1.x `ab-tickets`: the legacy branch names it and the checklist section.
    let tickets_1x = Check::new(
        Category::Skills,
        "skills.ab_tickets_1x",
        Status::Error,
        "1.x ab-tickets",
    )
    .legacy();
    let prompt = setup_prompt(root, &report(Some(tickets_1x), vec![]), false);
    assert!(
        prompt.contains(
            "`.agents/skills/ab-tickets/SKILL.md` is still the 1.x `ab-tickets` skill: replace it as the checklist describes (\"Replace a 1.x `ab-tickets`\")."
        ),
        "{prompt}"
    );
    assert!(prompt.contains(MIGRATE_1X_POINTER), "{prompt}");
    // A non-legacy prompt never mentions it, but every prompt carries the `Tickets:` path.
    let prompt = setup_prompt(root, &partial, false);
    assert!(!prompt.contains("1.x `ab-tickets`"), "{prompt}");
    assert!(
        prompt.contains(
            "\n- Tickets: `/repo/root/.agents/skills/ab-tickets/SKILL.md` (not installed)"
        ),
        "{prompt}"
    );
}

#[test]
fn setup_prompt_truncates_a_huge_report() {
    let big = "x".repeat(SETUP_PROMPT_REPORT_MAX_BYTES * 2);
    let huge = report(
        None,
        vec![Check::new(Category::Git, "git.big", Status::Warn, "big").detail(big)],
    );
    let prompt = setup_prompt(Path::new("/r"), &huge, false);
    assert!(prompt.len() < SETUP_PROMPT_REPORT_MAX_BYTES + 4096);
    assert!(prompt.contains("report truncated; run `ab doctor`"));
}

#[test]
fn next_steps_by_state() {
    let healthy = DoctorReport::from_checks(vec![]);
    assert_eq!(healthy.state, RepoState::Healthy);
    assert_eq!(
        next_steps(&healthy),
        vec!["Autobuild is healthy; nothing to set up.".to_string()]
    );
    let partial = next_steps(&report(None, vec![]));
    assert_eq!(partial.len(), 1);
    assert!(partial[0].contains(GUIDE_POINTER));
    let legacy = next_steps(&report(Some(legacy_check()), vec![]));
    assert!(legacy[0].contains(MIGRATE_1X_POINTER));
    assert!(legacy[1].contains(GUIDE_POINTER));
}

const LEGACY_TOML: &str = r#"
baseBranch = "main"
forge = "github"

[tickets]
source = "file"

[hooks.notify]
url = "https://example.com/hook"
"#;

fn assert_all_skills_installed(root: &Path) {
    for skill in skills::SkillDistribution::embedded().skills() {
        assert!(
            root.join(".agents/skills")
                .join(skill)
                .join("SKILL.md")
                .is_file(),
            "{skill}"
        );
        assert!(
            root.join(".agents/skills/.ab-pristine")
                .join(skill)
                .join("SKILL.md")
                .is_file(),
            "{skill} baseline"
        );
    }
    assert!(root.join(MIGRATE_1X_POINTER).is_file());
}

#[test]
fn run_mechanical_installs_everything_despite_a_1x_config() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::write(root.join("autobuild.toml"), LEGACY_TOML).unwrap();
    fs::create_dir_all(root.join(".autobuild")).unwrap();
    fs::write(root.join(".autobuild/local.toml"), "capacity = 2\n").unwrap();
    fs::create_dir_all(root.join(".claude")).unwrap();

    let res = run_mechanical(root, &InitOptions::default()).unwrap();
    assert!(!res.config_created);
    assert_eq!(
        fs::read_to_string(root.join("autobuild.toml")).unwrap(),
        LEGACY_TOML,
        "an existing config is never rewritten"
    );
    assert!(res.config_error.is_some());
    assert_eq!(res.skills_installed.len(), 10);
    assert_all_skills_installed(root);
    assert!(root.join(".autobuild/board.db").is_file());
    assert!(!root.join(".autobuild/worktrees").exists());
    // `.claude` exists, so links are synced even though the config did not load.
    assert_eq!(res.claude_skills_synced.len(), 10);
    assert!(
        fs::symlink_metadata(root.join(".claude/skills/ab-guide"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(res.doctor.is_none() && res.guide.is_empty());
}

#[test]
fn run_mechanical_writes_the_starter_config_next_to_a_1x_local_toml() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join(".autobuild")).unwrap();
    fs::write(root.join(".autobuild/local.toml"), "capacity = 2\n").unwrap();

    let res = run_mechanical(root, &shared()).unwrap();
    assert!(res.config_created);
    assert!(root.join("autobuild.toml").is_file());
    let err = res.config_error.expect("local.toml fails");
    assert!(err.contains("local.toml"), "{err}");
    // No `.claude` and no loaded config: nothing to link.
    assert!(res.claude_skills_synced.is_empty());
    assert!(!root.join(".claude").exists());
    assert_all_skills_installed(root);
}

#[cfg(unix)]
#[test]
fn run_mechanical_never_writes_through_a_dangling_config_symlink() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    std::os::unix::fs::symlink("elsewhere.toml", root.join("autobuild.toml")).unwrap();
    let res = run_mechanical(root, &InitOptions::default()).unwrap();
    assert!(!res.config_created);
    assert!(!root.join("elsewhere.toml").exists());
    // The broken link is reported, never silently treated as a missing config.
    let err = res.config_error.expect("a dangling primary does not load");
    assert!(err.contains("symlink target does not exist"), "{err}");
    assert!(
        fs::symlink_metadata(root.join("autobuild.toml"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

/// Every path under `root` with its kind and (for files) bytes; symlinks are not followed.
fn tree(root: &Path) -> Vec<(std::path::PathBuf, String)> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(std::path::PathBuf, String)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let rel = path.strip_prefix(root).unwrap().to_path_buf();
            let ft = fs::symlink_metadata(&path).unwrap().file_type();
            if ft.is_dir() {
                out.push((rel, "dir".to_string()));
                walk(root, &path, out);
            } else if ft.is_symlink() {
                out.push((rel, format!("link {:?}", fs::read_link(&path).unwrap())));
            } else {
                out.push((
                    rel,
                    String::from_utf8_lossy(&fs::read(&path).unwrap()).into(),
                ));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

#[test]
fn run_mechanical_refuses_a_dual_primary_conflict_before_any_write() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::write(root.join("autobuild.toml"), "base_branch = \"main\"\n").unwrap();
    fs::create_dir_all(root.join(".autobuild")).unwrap();
    fs::write(
        root.join(".autobuild/autobuild.toml"),
        "base_branch = \"main\"\n",
    )
    .unwrap();
    let before = tree(root);
    let err = format!(
        "{:#}",
        run_mechanical(root, &InitOptions::default()).unwrap_err()
    );
    assert!(
        err.contains(&root.join("autobuild.toml").display().to_string())
            && err.contains(&root.join(".autobuild/autobuild.toml").display().to_string())
            && err.contains("ab doctor"),
        "{err}"
    );
    assert_eq!(tree(root), before, "init wrote despite the conflict");
    assert!(!root.join(".autobuild/board.db").exists());
}

#[test]
fn run_mechanical_never_shadows_a_personal_primary() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    git_init(root);
    fs::create_dir_all(root.join(".autobuild")).unwrap();
    fs::write(
        root.join(".autobuild/autobuild.toml"),
        "base_branch = \"personal\"\n",
    )
    .unwrap();
    let res = run_mechanical(root, &InitOptions::default()).unwrap();
    assert!(!res.config_created);
    assert!(!root.join("autobuild.toml").exists());
    assert!(res.config_error.is_none(), "{:?}", res.config_error);
    assert_eq!(
        crate::config::Config::load(root).unwrap().base_branch,
        "personal"
    );
}

#[test]
fn run_mechanical_writes_the_shared_starter_for_a_shared_repair() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join(".agents/skills/ab-guide")).unwrap();
    let res = run_mechanical(root, &InitOptions::default()).unwrap();
    assert!(res.config_created);
    assert!(root.join("autobuild.toml").is_file());
    assert!(res.config_error.is_none(), "{:?}", res.config_error);
}

#[test]
fn run_mechanical_on_a_clean_repo_links_claude_when_a_role_uses_it() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("autobuild.toml"),
        "base_branch = \"main\"\n[roles.default]\nrunner = \"claude\"\n",
    )
    .unwrap();
    let res = run_mechanical(root, &InitOptions::default()).unwrap();
    assert!(res.config_error.is_none());
    assert_eq!(res.claude_skills_synced.len(), 10);
}

#[test]
fn run_with_doctor_sets_guide_pointers_and_gates_legacy_fields() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::write(root.join("autobuild.toml"), LEGACY_TOML).unwrap();
    let env = DoctorEnv {
        path: None,
        var: Box::new(|_| None),
    };
    let res = run_with_doctor(root, &InitOptions::default(), &env).unwrap();
    let report = res.doctor.as_ref().unwrap();
    assert_eq!(report.state, RepoState::Legacy1x);
    assert_eq!(
        res.guide,
        vec![GUIDE_POINTER.to_string(), MIGRATE_1X_POINTER.to_string()]
    );
    assert!(res.ticket_validation.is_none() && res.forge_validation.is_none());

    // A loadable local config: `--validate` fills `ticket_validation`, plain init does not.
    fs::write(
        root.join("autobuild.toml"),
        "base_branch = \"main\"\n[verify]\ncommands = [\"true\"]\n",
    )
    .unwrap();
    let res = run_with_doctor(root, &InitOptions::default(), &env).unwrap();
    assert!(res.ticket_validation.is_none());
    assert_eq!(res.guide, vec![GUIDE_POINTER.to_string()]);
    let opts = InitOptions {
        validate: true,
        ..Default::default()
    };
    let res = run_with_doctor(root, &opts, &env).unwrap();
    assert_eq!(res.ticket_validation.unwrap().source, "local");
}

#[cfg(unix)]
#[test]
fn launch_setup_agent_runs_the_probed_cli_with_a_clean_env() {
    let repo = TempDir::new().unwrap();
    let bin = TempDir::new().unwrap();
    let out = repo.path().join("out.txt");
    let script = bin.path().join("agy");
    crate::test_support::write_exec(
        &script,
        format!(
            "#!/bin/sh\n{{ printf '%s\\n' \"$@\"; echo \"root=$AB_REPO_ROOT\"; echo \"role=${{AB_ROLE-unset}}\"; echo \"pwd=$(pwd)\"; }} > '{}'\nexit 3\n",
            out.display()
        ),
    );
    let code = launch_setup_agent(
        repo.path(),
        SetupCli::Agy,
        &script,
        "hello prompt",
        Some(std::env::join_paths([Path::new("/usr/bin"), Path::new("/bin")]).unwrap()),
    )
    .unwrap();
    assert_eq!(code.code(), Some(3));
    assert!(!code.success());
    let text = fs::read_to_string(&out).unwrap();
    let mut lines = text.lines();
    assert_eq!(lines.next(), Some("-i"));
    assert_eq!(lines.next(), Some("hello prompt"));
    assert!(text.contains(&format!("root={}", repo.path().display())));
    assert!(text.contains("role=unset"), "{text}");
}

/// A personal primary with a `claude` runner, a `.claude/` directory and an existing link.
#[cfg(unix)]
fn personal_claude_checkout(root: &Path) {
    fs::create_dir_all(root.join(".autobuild")).unwrap();
    fs::write(
        root.join(".autobuild/autobuild.toml"),
        "base_branch = \"main\"\n[roles.default]\nrunner = \"claude\"\n",
    )
    .unwrap();
    fs::create_dir_all(root.join(".claude/skills")).unwrap();
    std::os::unix::fs::symlink(
        "../../elsewhere/ab-coder",
        root.join(".claude/skills/ab-coder"),
    )
    .unwrap();
}

#[cfg(unix)]
#[test]
fn personal_init_installs_personal_tree_and_never_touches_discovery() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    git_init(root);
    personal_claude_checkout(root);
    let claude_before = tree(&root.join(".claude"));

    let res = run_mechanical(root, &InitOptions::default()).unwrap();
    assert!(res.config_error.is_none(), "{:?}", res.config_error);
    assert!(!res.config_created);
    assert_eq!(res.skills_installed, skills::distributed_skill_names());
    assert!(res.claude_skills_synced.is_empty());
    for role in skills::ALL_ROLES {
        let live = root.join(format!(".autobuild/skills/ab-{role}/SKILL.md"));
        let base = root.join(format!(".autobuild/skills/.ab-pristine/ab-{role}/SKILL.md"));
        let expected = skills::default_skill_content(role).unwrap();
        assert_eq!(fs::read_to_string(live).unwrap(), expected, "{role}");
        assert_eq!(fs::read_to_string(base).unwrap(), expected, "{role}");
    }
    assert!(
        root.join(".autobuild/skills/ab-guide/references/migrate-1x.md")
            .is_file()
    );
    assert!(!root.join(".agents").exists());
    assert!(!root.join("autobuild.toml").exists());
    assert_eq!(tree(&root.join(".claude")), claude_before);
    assert_eq!(
        fs::read_link(root.join(".claude/skills/ab-coder")).unwrap(),
        Path::new("../../elsewhere/ab-coder")
    );

    // A rerun preserves a customized personal skill; `--overwrite-skills` resets the personal
    // tree only and still leaves discovery alone.
    let coder = root.join(".autobuild/skills/ab-coder/SKILL.md");
    fs::write(&coder, "MY CODER\n").unwrap();
    let res = run_mechanical(root, &InitOptions::default()).unwrap();
    assert!(res.skills_installed.is_empty());
    assert_eq!(fs::read_to_string(&coder).unwrap(), "MY CODER\n");
    let opts = InitOptions {
        overwrite_skills: true,
        ..Default::default()
    };
    let res = run_mechanical(root, &opts).unwrap();
    assert!(res.claude_skills_synced.is_empty());
    assert_eq!(
        fs::read_to_string(&coder).unwrap(),
        skills::default_skill_content("coder").unwrap()
    );
    assert!(!root.join(".agents").exists());
    assert_eq!(tree(&root.join(".claude")), claude_before);

    // The doctor-driven pointers name the personal guide.
    let env = DoctorEnv {
        path: None,
        var: Box::new(|_| None),
    };
    let res = run_with_doctor(root, &InitOptions::default(), &env).unwrap();
    assert_eq!(
        res.guide,
        vec![".autobuild/skills/ab-guide/SKILL.md".to_string()]
    );
    let report = res.doctor.unwrap();
    let next = next_steps(&report);
    if report.state != RepoState::Healthy {
        assert!(
            next.last()
                .unwrap()
                .contains(".autobuild/skills/ab-guide/SKILL.md"),
            "{next:?}"
        );
    }
    assert_eq!(
        guide_pointer(&report),
        ".autobuild/skills/ab-guide/SKILL.md"
    );
}

fn with_layout(mut report: DoctorReport, root: &Path) -> DoctorReport {
    report.layout = Some(crate::config::resolve_layout(root));
    report
}

#[test]
fn setup_prompt_names_the_personal_layout_paths() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join(".autobuild")).unwrap();
    fs::write(root.join(".autobuild/autobuild.toml"), "").unwrap();

    let prompt = setup_prompt(root, &with_layout(report(None, vec![]), root), false);
    assert!(
        prompt.starts_with(&format!(
            "You are helping the user set up Autobuild 2.0 in `{}`.\n\n## Autobuild Setup\n- Layout: `personal`",
            root.display()
        )),
        "{prompt}"
    );
    assert!(prompt.contains(&format!(
        "- Primary config: `{}`\n",
        root.join(".autobuild/autobuild.toml").display()
    )));
    assert!(
        prompt.contains("Read `.autobuild/skills/ab-guide/SKILL.md`"),
        "{prompt}"
    );
    assert!(prompt.contains("Propose and explain each `.autobuild/autobuild.toml` change"));
    assert!(
        prompt.contains("- Re-run `ab doctor` after each fix.\n"),
        "{prompt}"
    );
    assert!(!prompt.contains(".claude/skills"), "{prompt}");
    assert!(!prompt.contains(".agents/skills"), "{prompt}");

    let legacy = with_layout(report(Some(legacy_check()), vec![]), root);
    let prompt = setup_prompt(root, &legacy, false);
    assert!(
        prompt.contains("Read `.autobuild/skills/ab-guide/references/migrate-1x.md` first"),
        "{prompt}"
    );
    assert_eq!(
        next_steps(&legacy)[0],
        "Next: follow the 1.x migration checklist in .autobuild/skills/ab-guide/references/migrate-1x.md first."
    );
}

#[test]
fn setup_prompt_for_shared_only_adds_the_setup_section() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::write(root.join("autobuild.toml"), "").unwrap();
    let without = setup_prompt(root, &report(None, vec![]), false);
    let with = setup_prompt(root, &with_layout(report(None, vec![]), root), false);
    // Only the report differs: it renders the attached layout.
    let head = |p: &str| {
        p.split("Current `ab doctor` report:")
            .next()
            .unwrap()
            .to_string()
    };
    assert_eq!(head(&with), head(&without));
    assert!(with.contains("layout: shared (shared primary)\n"), "{with}");
    assert!(!without.contains("layout: shared"), "{without}");
    assert!(with.contains("- Layout: `shared`"));
    assert!(with.contains("Propose and explain each `autobuild.toml` change"));
    assert!(with.contains(
        "- Re-run `ab doctor` after each fix; re-run `ab init` after config changes so `.claude/skills` links sync.\n"
    ));
    let section = crate::runner::format_setup_section(&Layout::new(
        root.to_path_buf(),
        crate::config::LayoutKind::Shared,
    ));
    // Removing the section restores the pre-#1666 prompt.
    let before = with.replacen(&format!("{section}\n\n"), "", 1);
    assert!(before.starts_with(&format!(
        "You are helping the user set up Autobuild 2.0 in `{}`.\n\nRead `{GUIDE_POINTER}`",
        root.display()
    )));
}

#[test]
fn target_layout_covers_every_basis_and_flag() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let res = |basis: LayoutBasis| {
        let mut r = crate::config::resolve_layout(root);
        r.basis = basis;
        r
    };
    let kind =
        |basis: LayoutBasis, shared: bool| target_layout(&res(basis), shared).map(|l| l.kind());
    let repair = LayoutBasis::SharedRepair {
        indicators: vec![".agents/skills/ab-guide".into()],
    };
    assert_eq!(kind(LayoutBasis::Fresh, false), Ok(LayoutKind::Personal));
    assert_eq!(kind(LayoutBasis::Fresh, true), Ok(LayoutKind::Shared));
    assert_eq!(
        kind(LayoutBasis::PersonalPrimary, false),
        Ok(LayoutKind::Personal)
    );
    assert!(matches!(
        kind(LayoutBasis::PersonalPrimary, true),
        Err(InitRefusal::PromotionRequired { .. })
    ));
    for shared in [false, true] {
        assert_eq!(
            kind(LayoutBasis::SharedPrimary, shared),
            Ok(LayoutKind::Shared)
        );
        assert_eq!(kind(repair.clone(), shared), Ok(LayoutKind::Shared));
        assert!(matches!(
            kind(LayoutBasis::Conflict, shared),
            Err(InitRefusal::Conflict(_))
        ));
    }
}

#[test]
fn refusal_remedies_name_the_fix() {
    let dir = InitRefusal::UnsafePath {
        path: ".autobuild/skills".into(),
        fault: ".autobuild/skills is a symlink".into(),
        expect_file: false,
    };
    assert!(
        dir.remedy().contains("with a real directory"),
        "{}",
        dir.remedy()
    );
    let file = InitRefusal::UnsafePath {
        path: ".autobuild/board.db".into(),
        fault: ".autobuild/board.db is a symlink".into(),
        expect_file: true,
    };
    assert!(file.remedy().contains("remove .autobuild/board.db"));
    assert!(file.remedy().contains("regular file"));
    assert!(!file.remedy().contains("directory"));

    let named = InitRefusal::NotIgnored {
        paths: vec![".autobuild/autobuild.toml".into()],
        rule: Some(".gitignore:1:!/.autobuild".into()),
    };
    assert!(named.remedy().contains("`.gitignore:1:!/.autobuild`"));
    assert!(
        named
            .message()
            .contains("decided by `.gitignore:1:!/.autobuild`")
    );
    let unnamed = InitRefusal::NotIgnored {
        paths: vec![".autobuild/autobuild.toml".into()],
        rule: None,
    };
    assert!(!unnamed.remedy().contains("``") && !unnamed.remedy().contains("None"));
    assert!(
        unnamed.remedy().contains("`!` rule"),
        "{}",
        unnamed.remedy()
    );
    let not_git = InitRefusal::NotAWorkTree { root: "/s".into() };
    assert!(not_git.remedy().contains("git init") && not_git.remedy().contains("--shared"));
    let tracked = InitRefusal::TrackedDestination {
        paths: vec![".autobuild/board.db".into()],
    };
    assert!(
        tracked
            .remedy()
            .contains("git rm --cached -r .autobuild/board.db")
    );
}

#[test]
fn personal_init_refuses_outside_a_git_work_tree_without_writing() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let err = run_mechanical(root, &InitOptions::default()).unwrap_err();
    assert!(matches!(
        err.downcast_ref::<InitRefusal>(),
        Some(InitRefusal::NotAWorkTree { .. })
    ));
    assert!(tree(root).is_empty(), "{:?}", tree(root));
    // `--shared` keeps working for a non-Git scratch board (ADR 012 §3).
    let res = run_mechanical(root, &shared()).unwrap();
    assert!(root.join("autobuild.toml").is_file());
    assert_eq!(res.layout.kind, Some(LayoutKind::Shared));
}

fn personal_setup_prompt_report(root: &Path) -> DoctorReport {
    fs::create_dir_all(root.join(".autobuild")).unwrap();
    fs::write(root.join(".autobuild/autobuild.toml"), "").unwrap();
    with_layout(report(None, vec![]), root)
}

#[test]
fn setup_prompt_personal_names_boundary_verify_and_local_defaults() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let prompt = setup_prompt(root, &personal_setup_prompt_report(root), false);
    assert!(
        prompt.contains("- Personal setup: edit only `.autobuild/autobuild.toml`, `.autobuild/local.toml` and `.autobuild/skills/`."),
        "{prompt}"
    );
    assert!(prompt.contains("Never stage, commit or change the Git index."));
    assert!(prompt.contains("`.gitignore`, `AGENTS.md`/`CLAUDE.md`, `.agents/` or `.claude/`"));
    assert!(prompt.contains("existing build, lint and test commands"));
    assert!(prompt.contains("don't add tooling"));
    assert!(prompt.contains("Keep the local ticket source and local forge"));

    // Shared prompts carry the verify and local-default lines, never the personal boundary.
    let shared_tmp = TempDir::new().unwrap();
    let shared_root = shared_tmp.path();
    fs::write(shared_root.join("autobuild.toml"), "").unwrap();
    let prompt = setup_prompt(
        shared_root,
        &with_layout(report(None, vec![]), shared_root),
        false,
    );
    assert!(prompt.contains("Keep the local ticket source and local forge"));
    assert!(prompt.contains("don't add tooling"));
    assert!(!prompt.contains("Personal setup"), "{prompt}");
}

#[test]
fn setup_prompt_offers_discovery_choices_only_when_unconfigured() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let options = [
        "1. `ab skills install --user` (recommended)",
        "2. `ab init --shared`",
        "3. `ab skills install --local`",
        "4. Skip for now",
    ];
    let user_skills = |status| Check::new(Category::Skills, "skills.user_skills", status, "s");

    let base = personal_setup_prompt_report(root);
    let mut info = base.clone();
    info.checks.push(user_skills(Status::Info));
    let prompt = setup_prompt(root, &info, false);
    assert!(
        prompt.contains("run only the command they choose"),
        "{prompt}"
    );
    for option in options {
        assert!(prompt.contains(option), "{option}: {prompt}");
    }
    assert!(prompt.contains("except by running the discovery command the user chooses"));

    for status in [Status::Ok, Status::Warn, Status::Skipped] {
        let mut r = base.clone();
        r.checks.push(user_skills(status));
        let prompt = setup_prompt(root, &r, false);
        assert!(!prompt.contains(options[0]), "{status:?}");
        assert!(prompt.contains("except by running the discovery command the user chooses"));
    }
    let prompt = setup_prompt(root, &base, false);
    assert!(!prompt.contains(options[0]));

    // Shared prompts never ask.
    let shared_tmp = TempDir::new().unwrap();
    let shared_root = shared_tmp.path();
    fs::write(shared_root.join("autobuild.toml"), "").unwrap();
    let mut shared = with_layout(report(None, vec![]), shared_root);
    shared.checks.push(user_skills(Status::Info));
    assert!(!setup_prompt(shared_root, &shared, false).contains(options[0]));
}

#[test]
fn setup_prompt_repair_line_follows_pre_init_basis() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    // After a fresh init the report's layout has a present primary; the prompt still follows
    // `repair`.
    let report = personal_setup_prompt_report(root);
    assert!(report.layout.as_ref().unwrap().primary_present);
    let line = "This is a repair of an existing setup: preserve its settings and skill customizations (`## Repository Customizations`).";
    assert!(!setup_prompt(root, &report, false).contains(line));
    assert!(setup_prompt(root, &report, true).contains(line));
}

#[test]
fn run_mechanical_sets_repair_from_pre_init_basis() {
    let fresh = TempDir::new().unwrap();
    git_init(fresh.path());
    let res = run_mechanical(fresh.path(), &InitOptions::default()).unwrap();
    assert!(!res.repair);
    assert!(res.config_created);
    let res = run_mechanical(fresh.path(), &InitOptions::default()).unwrap();
    assert!(res.repair);
    assert!(!res.config_created);

    let repair = TempDir::new().unwrap();
    fs::create_dir_all(repair.path().join(".agents/skills/ab-guide")).unwrap();
    let res = run_mechanical(repair.path(), &InitOptions::default()).unwrap();
    assert!(res.repair);
    assert_eq!(res.layout.basis, LayoutBasis::SharedPrimary);

    let fresh_shared = TempDir::new().unwrap();
    let res = run_mechanical(fresh_shared.path(), &shared()).unwrap();
    assert!(!res.repair);
}

#[test]
fn init_response_layout_is_the_post_write_resolution() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    git_init(root);
    let res = run_mechanical(root, &InitOptions::default()).unwrap();
    assert_eq!(res.layout.kind, Some(LayoutKind::Personal));
    assert_eq!(res.layout.basis, LayoutBasis::PersonalPrimary);
    assert!(res.layout.primary_present);
    assert_eq!(
        res.layout.primary.as_deref(),
        Some(root.join(".autobuild/autobuild.toml").as_path())
    );
    assert_eq!(
        res.layout.skills_dir.as_deref(),
        Some(root.join(".autobuild/skills").as_path())
    );
    assert_eq!(
        res.layout.guide.as_deref(),
        Some(root.join(".autobuild/skills/ab-guide/SKILL.md").as_path())
    );
    assert_eq!(
        res.layout.tickets.as_deref(),
        Some(root.join(".autobuild/skills/ab-tickets/SKILL.md").as_path())
    );
    assert_eq!(res.git_excludes_added, vec!["/.autobuild/".to_string()]);
    let starter = fs::read_to_string(root.join(".autobuild/autobuild.toml")).unwrap();
    assert!(starter.contains("Personal setup: Git ignores this file"));
    assert!(!root.join("autobuild.toml").exists() && !root.join(".agents").exists());
    let json = serde_json::to_value(&res).unwrap();
    assert_eq!(json["layout"]["kind"], "personal");
    assert_eq!(json["repair"], false);

    // The library entry point reports it too.
    let svc_tmp = TempDir::new().unwrap();
    let svc = crate::service::Service::for_repo(svc_tmp.path().to_path_buf(), "user".into(), None)
        .unwrap();
    let res = svc.init_with(&shared()).unwrap();
    assert_eq!(res.layout.basis, LayoutBasis::SharedPrimary);
    assert_eq!(
        res.layout.skills_dir.as_deref(),
        Some(svc_tmp.path().join(".agents/skills").as_path())
    );
}

#[test]
fn generic_agent_mode_matrix() {
    for raw in ["", "  ", "0", " FaLsE "] {
        assert_eq!(
            mode(NO_FLAGS, TTY, &[("AI_AGENT", raw)]),
            InitMode::Interactive,
            "{raw:?}"
        );
    }
    for raw in [
        "1", "true", "yes", "on", "amp", "no", "off", "bad name", "director",
    ] {
        assert_eq!(
            mode(NO_FLAGS, TTY, &[("AI_AGENT", raw)]),
            InitMode::Agent(AgentReason::Harness("AI_AGENT")),
            "{raw}"
        );
    }
    for (var, name) in crate::service::EXTERNAL_AGENT_ENV_DETECTORS {
        assert_eq!(
            mode(NO_FLAGS, TTY, &[(var, "1"), ("AI_AGENT", "amp")]),
            InitMode::Agent(AgentReason::Harness(name))
        );
    }
    assert_eq!(
        mode((true, false, false), TTY, &[("AI_AGENT", "amp")]),
        InitMode::Agent(AgentReason::NoAgentFlag)
    );
    assert_eq!(
        mode(NO_FLAGS, (false, false), &[("AI_AGENT", "false")]),
        InitMode::Agent(AgentReason::NotATty)
    );
    assert_eq!(
        mode(
            NO_FLAGS,
            TTY,
            &[("AI_AGENT", "false"), ("AB_ACTOR", "user")]
        ),
        InitMode::Agent(AgentReason::TurnEnv("AB_ACTOR"))
    );
}

#[test]
fn retry_hints_follow_command_for_every_state_and_layout() {
    for mut report in [
        report(None, vec![]),
        report(Some(legacy_check()), vec![]),
        DoctorReport::from_checks(vec![]),
    ] {
        for shared in [false, true] {
            let tmp = TempDir::new().unwrap();
            let primary = if shared {
                "autobuild.toml"
            } else {
                ".autobuild/autobuild.toml"
            };
            fs::create_dir_all(tmp.path().join(".autobuild")).unwrap();
            fs::write(tmp.path().join(primary), "").unwrap();
            report.layout = Some(crate::config::resolve_layout(tmp.path()));
            let init = next_steps(&report);
            let up = next_steps_for(&report, SetupCommand::Up);
            if report.state == RepoState::Healthy {
                assert_eq!(init, up);
            } else {
                assert_eq!(init.len(), up.len());
                assert!(
                    init.last()
                        .unwrap()
                        .contains("(re-run `ab init` after config changes)")
                );
                assert!(up.last().unwrap().contains("(re-run `ab up` after fixes or config changes to resume setup and start Autobuild once healthy)"));
                assert!(up.last().unwrap().contains(&guide_pointer(&report)));
                if report.state == RepoState::Legacy1x {
                    assert_eq!(init[0], up[0]);
                }
            }
        }
    }
}
