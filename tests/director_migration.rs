//! Existing checkout upgrade recipe, including independent CLI and UI readers.
mod support;
use autobuild::{
    config::Config, context::RuntimeContext, service::Service, tui::data::TuiDataLoader,
};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};
const LEGACY: &str = r#"
[director]
runner="codex"
mode="interactive"
fallback_cooldown_seconds=42 # keep the cooldown
[director.fallback]
runner="claude"
model="fallback"
[roles.default]
runner="codex"
args=["--default"]
model="not-director"
[roles.director]
model="ignored"
[channels.ops]
responder="director"
[schedules.check]
cron="0 10 * * *"
channel="ops"
message="@director please check"
"#;
const FILE: &str = ".autobuild/autobuild.toml";
const JOURNAL: &str = ".autobuild/director-migration.json";
const APPLY: &str = "skills upgrade --migrate-roles";
const UNDO: &str = "skills upgrade --rollback-roles";
fn git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(root)
        .args(["-c", "user.name=test", "-c", "user.email=test@example.org"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}
fn fixture(personal: bool) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-qb", "main"]);
    fs::create_dir(root.join(".autobuild")).unwrap();
    fs::write(root.join(".gitignore"), ".autobuild/\n").unwrap();
    fs::write(
        root.join(if personal { FILE } else { "autobuild.toml" }),
        LEGACY,
    )
    .unwrap();
    fs::write(root.join(".autobuild/local.toml"),"[director.fallback]\nmodel='PRIVATE'\n[roles.director]\nargs=['ignored']\n[channels.ops]\nresponder='director'").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "fixture"]);
    tmp
}
fn ab(root: &Path) -> Command {
    support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), root)
}
fn run(root: &Path, cwd: &Path, args: &str, ok: bool) -> Output {
    let out = ab(root)
        .current_dir(cwd)
        .args(args.split_whitespace())
        .output()
        .unwrap();
    assert_eq!(out.status.success(), ok, "{args}: {out:?}");
    assert!(!String::from_utf8_lossy(&out.stdout).contains("PRIVATE"));
    out
}
fn service(root: &Path) -> Service {
    support::service_for_repo(root.to_owned(), "user".into(), None).unwrap()
}
fn restart(root: &Path) {
    let mut ctx = RuntimeContext::legacy(root).unwrap();
    let _admission = ctx.admit(&[]).unwrap();
}
fn managed(root: &Path, id: &str, actor: &str, ok: bool) {
    let mut cmd = ab(root);
    autobuild::context::legacy_child(&mut cmd, root, root).unwrap();
    let out = cmd
        .env("AB_ACTOR", actor)
        .env("AB_ROLE", "director")
        .env("AB_TURN_ID", id)
        .args(["msg", "post", "general", "still here"])
        .output()
        .unwrap();
    assert_eq!(out.status.success(), ok, "{out:?}");
}
#[test]
fn personal_recovery_and_idempotence() {
    let tmp = fixture(true);
    let root = tmp.path();
    let plan = run(
        root,
        root,
        "skills upgrade --migrate-roles --plan --json",
        true,
    );
    let report: serde_json::Value = serde_json::from_slice(&plan.stdout).unwrap();
    assert_eq!(report["equivalent"], true);
    assert!(!root.join(".autobuild/board.db").exists());
    assert!(!root.join(JOURNAL).exists());
    let skill = root.join(".autobuild/skills/ab-director/SKILL.md");
    fs::create_dir_all(skill.parent().unwrap()).unwrap();
    fs::write(&skill, "custom").unwrap();
    run(root, root, APPLY, true);
    let marked = fs::read_to_string(root.join(FILE)).unwrap();
    assert!(!marked.contains("PRIVATE"));
    assert!(marked.contains("# keep the cooldown"));
    let cfg = Config::load(root).unwrap();
    let lead = cfg
        .roster
        .as_ref()
        .unwrap()
        .get("project-lead")
        .unwrap()
        .project_lead
        .as_ref()
        .unwrap();
    assert_eq!(lead.model, None);
    assert!(lead.args.is_empty());
    assert_eq!(lead.fallback_cooldown_seconds, 42);
    assert_eq!(
        lead.fallback.as_ref().unwrap().model.as_deref(),
        Some("PRIVATE")
    );
    assert!(cfg.uses_claude_runner());
    assert_eq!(cfg.active_channel_responder("ops"), Some("project-lead"));
    // Simulate a crash on either side of the primary rename.
    for bytes in [LEGACY, &marked] {
        let journal = fs::read_to_string(root.join(JOURNAL))
            .unwrap()
            .replace("Applied", "Applying");
        fs::write(root.join(JOURNAL), journal).unwrap();
        fs::write(root.join(FILE), bytes).unwrap();
        run(root, root, APPLY, true);
        assert_eq!(fs::read_to_string(root.join(FILE)).unwrap(), marked);
    }
    restart(root);
    restart(root);
    run(root, root, APPLY, true);
    fs::write(root.join(FILE), "[").unwrap();
    run(root, root, UNDO, false);
    assert_eq!(fs::read_to_string(root.join(FILE)).unwrap(), "[");
    fs::write(root.join(FILE), &marked).unwrap();
    run(root, root, UNDO, true);
    run(root, root, UNDO, true);
    restart(root);
    assert_eq!(fs::read_to_string(root.join(FILE)).unwrap(), LEGACY);
    assert_eq!(fs::read_to_string(skill).unwrap(), "custom");
}
#[test]
fn shared_landing_and_revert_defer_during_live_turns() {
    let tmp = fixture(false);
    let root = tmp.path();
    let wt = root.join(".autobuild/review");
    git(
        root,
        &["worktree", "add", "-qb", "review", wt.to_str().unwrap()],
    );
    run(root, root, APPLY, false);
    run(root, &wt, UNDO, false);
    run(root, &wt, APPLY, true);
    assert_eq!(
        fs::read_to_string(root.join("autobuild.toml")).unwrap(),
        LEGACY
    );
    assert!(!root.join(".autobuild/board.db").exists());
    git(&wt, &["commit", "-qam", "reviewed migration"]);
    restart(root);
    let s = service(root);
    let dm = s.dm_open("director").unwrap();
    let mut b = s.open_board().unwrap();
    b.pin_checkout(root, &s.config).unwrap();
    s.runner_override("director", "codex", None, &[], "1h", Some("test"))
        .unwrap();
    let rev = b.runner_override_rev("director").unwrap();
    let timer = s.timer_set(3600, "wait", None, Some("director")).unwrap();
    let build = b
        .create_build("active", None, "main", "ab/active", "/tmp/active", None, 10)
        .unwrap();
    b.post_message(&dm.id, None, "user", "pending", &[])
        .unwrap();
    drop(s);
    let mut ui = TuiDataLoader::new(root.into());
    for (before, after, revision) in [
        ("director", "project-lead", "review"),
        ("project-lead", "director", "HEAD"),
        ("director", "project-lead", "review"),
    ] {
        let t = b
            .start_turn_run(None, "director", None, "sh:true", None, None)
            .unwrap();
        git(root, &["restore", "--source", revision, "autobuild.toml"]);
        managed(root, &t.id, "director", true);
        restart(root);
        let snap = ui.load_full(None).unwrap();
        assert_eq!(
            snap.channels
                .iter()
                .find(|c| c.id == dm.id)
                .unwrap()
                .peer
                .as_deref(),
            Some(before)
        );
        assert_eq!(b.instance("director").unwrap().unwrap().address, before);
        if before == "project-lead" {
            managed(root, &t.id, "project-lead", false);
        }
        b.finish_turn_run(&t.id, Some(0), 1, None, None).unwrap();
        assert!(b.acquire_lease("director:interactive", "test", 60).unwrap());
        restart(root);
        assert_eq!(b.instance("director").unwrap().unwrap().address, before);
        b.release_lease("director:interactive", None).unwrap();
        assert!(
            b.acquire_lease("director:fallback-hold", "timer:test", 300)
                .unwrap()
        );
        let reader = service(root);
        restart(root);
        assert_eq!(b.instance("director").unwrap().unwrap().address, before);
        drop(reader);
        restart(root);
        let s = service(root);
        let i = b.instance(after).unwrap().unwrap();
        assert_eq!(i.address, after);
        assert_eq!(i.id, "director");
        assert_eq!(s.dm_open(after).unwrap().id, dm.id);
        assert_eq!(b.runner_override_rev(after).unwrap(), rev);
        assert!(
            b.get_active_lease(&format!("{after}:fallback-hold"))
                .unwrap()
                .is_some()
        );
        b.release_lease("director:fallback-hold", None).unwrap();
        assert!(
            s.timer_list(None, Some(after))
                .unwrap()
                .iter()
                .any(|t| t.timer.id == timer.id)
        );
        assert_eq!(
            b.get_build_by_slug(&build.slug)
                .unwrap()
                .unwrap()
                .project_lead_instance_id,
            "director"
        );
        assert!(!b.list_pending_wakes(Some("director")).unwrap().is_empty());
        if after == "project-lead" {
            let mut cfg = s.config.clone();
            cfg.schedules.get_mut("check").unwrap().message =
                Some("@director @project-lead".into());
            let msg = b.run_schedule(&cfg, "check", chrono::Utc::now()).unwrap();
            assert_eq!(
                b.list_pending_wakes(Some("director"))
                    .unwrap()
                    .iter()
                    .filter(|w| w.message_id == Some(msg.id))
                    .count(),
                1
            );
        }
    }
    service(root)
        .runner_override("project-lead", "codex", None, &[], "1h", None)
        .unwrap();
    assert_eq!(b.runner_override_rev("director").unwrap(), rev + 1);
    assert_eq!(b.list_runner_overrides(false).unwrap().len(), 1);
}
#[test]
fn private_structure_and_invalid_combinations_are_refused() {
    let tmp = fixture(true);
    let root = tmp.path();
    fs::write(
        root.join(".autobuild/local.toml"),
        "[roles.PRIVATE]\nkind='reactive'",
    )
    .unwrap();
    for args in [
        "skills upgrade --migrate-roles --plan",
        "skills upgrade --migrate-roles --check",
        "skills upgrade --project-lead lead",
        "skills upgrade --rollback-roles --plan",
    ] {
        run(root, root, args, false);
    }
    assert!(!root.join(JOURNAL).exists());
}

#[test]
fn collision_and_interrupted_board_commit_leave_original_routing() {
    let tmp = fixture(true);
    let root = tmp.path();
    let s = service(root);
    let mut b = s.open_board().unwrap();
    b.pin_checkout(root, &s.config).unwrap();
    drop(s);
    run(root, root, APPLY, true);
    b.conn().execute_batch("CREATE TRIGGER interrupt_transition BEFORE UPDATE OF generation ON director_migration BEGIN SELECT RAISE(ABORT,'test interruption'); END;").unwrap();
    restart(root);
    assert!(b.instance("project-lead").unwrap().is_none());
    assert_eq!(b.instance("director").unwrap().unwrap().address, "director");
    b.conn()
        .execute_batch(
            "DROP TRIGGER interrupt_transition;
        INSERT INTO instances(id,role,kind,address,home,lifecycle,is_default)
        VALUES('project-lead','project-lead','reactive','project-lead','/tmp','disabled',1)",
        )
        .unwrap();
    restart(root);
    assert_eq!(
        b.instance("project-lead").unwrap().unwrap().id,
        "project-lead"
    );
    assert_eq!(b.instance("director").unwrap().unwrap().address, "director");
    run(root, root, UNDO, true);
    run(
        root,
        root,
        "skills upgrade --migrate-roles --project-lead director",
        true,
    );
    restart(root);
    assert_eq!(service(root).config.migrated_name(), Some("director"));
}

#[test]
fn unchanged_generation_errors_are_visible() {
    let tmp = fixture(true);
    let root = tmp.path();
    run(root, root, APPLY, true);
    restart(root);
    fs::write(root.join(".autobuild/local.toml"), "broken = [").unwrap();
    run(root, root, "status", false);
    run(root, root, UNDO, true);
    // The marked snapshot remains valid until the rollback can load.
    run(root, root, "status", true);
    restart(root);
    assert_eq!(service(root).config.migrated_name(), Some("project-lead"));
}

#[cfg(unix)]
#[test]
fn interrupted_session_resumes_with_original_identity_and_skill() {
    use autobuild::{runner::CancelReason, supervisor::Supervisor};
    use std::{
        thread,
        time::{Duration, Instant},
    };

    let tmp = fixture(true);
    let root = tmp.path();
    let runner = root.join("runner");
    support::write_exec(
        &runner,
        r#"#!/bin/sh
cat > "prompt-${AB_RESUME_SESSION_ID:-fresh}"
echo "$AB_ACTOR $AB_ROLE $PWD ${AB_RESUME_SESSION_ID:-fresh}" >> launches
if [ -z "$AB_RESUME_SESSION_ID" ]; then
  trap 'exit 143' TERM
  echo 'ab-session-id: existing'
  sleep 1000 &
  wait
fi
"#,
    );
    fs::write(root.join(FILE), "[director]\nrunner='cmd+resume:./runner'\nhealth_check_interval_seconds=0\n[runtime]\npoll_interval_ms=50").unwrap();
    fs::remove_file(root.join(".autobuild/local.toml")).unwrap();
    let skill = root.join(".autobuild/skills/ab-director/SKILL.md");
    fs::create_dir_all(skill.parent().unwrap()).unwrap();
    fs::write(&skill, "Customized Director instructions").unwrap();
    let mut board = service(root).open_board().unwrap();
    board
        .post_message("general", None, "user", "hello", &[])
        .unwrap();
    for fresh in [true, false] {
        let mut supervisor = Supervisor::new(root.to_owned(), Config::load(root).unwrap());
        let shutdown = supervisor.shutdown_signal();
        let worker = thread::spawn(move || supervisor.run());
        let start = Instant::now();
        let ready = loop {
            if (fresh && board.conn().prepare("SELECT 1 FROM turn_runs WHERE actor='director' AND runner_session_id='existing' AND ended_at IS NULL").unwrap().exists([]).unwrap())
                || (!fresh && fs::read_to_string(root.join("launches")).is_ok_and(|s|s.lines().count()>=2)) {break true}
            if worker.is_finished() || start.elapsed() > Duration::from_secs(20) {
                break false;
            }
            thread::sleep(Duration::from_millis(25));
        };
        if fresh && ready {
            run(root, root, APPLY, true);
            assert_eq!(
                board.instance("director").unwrap().unwrap().address,
                "director"
            );
        }
        shutdown.trigger(CancelReason::Shutdown);
        worker.join().unwrap().unwrap();
        assert!(ready);
    }
    assert_eq!(
        board.instance("project-lead").unwrap().unwrap().id,
        "director"
    );
    let home = root.canonicalize().unwrap();
    let home = home.display();
    assert_eq!(
        fs::read_to_string(root.join("launches")).unwrap(),
        format!("director director {home} fresh\ndirector director {home} existing\n")
    );
    assert!(
        fs::read_to_string(root.join("prompt-fresh"))
            .unwrap()
            .contains("Customized Director instructions")
    );
    assert!(
        fs::read_to_string(root.join("prompt-existing"))
            .unwrap()
            .contains("session resumed")
    );
}
