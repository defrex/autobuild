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
fn managed_command(root: &Path, id: &str, actor: &str) -> Command {
    let mut cmd = ab(root);
    autobuild::context::legacy_child(&mut cmd, root, root).unwrap();
    cmd.env("AB_ACTOR", actor)
        .env("AB_ROLE", "director")
        .env("AB_TURN_ID", id);
    cmd
}
fn managed(root: &Path, id: &str, actor: &str, ok: bool) {
    let out = managed_command(root, id, actor)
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
        let refused = run(root, root, "init --shared", false);
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains("incomplete personal role migration"),
            "{refused:?}"
        );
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
        let mut app = autobuild::tui::app::App::new(None);
        app.apply_snapshot(snap);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(160, 48)).unwrap();
        terminal
            .draw(|frame| {
                autobuild::tui::ui::render(frame, &app);
            })
            .unwrap();
        let dashboard: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(
            dashboard.contains(&format!("● @{before}")),
            "missing live chat for @{before}"
        );
        assert!(
            app.dm_candidates()
                .iter()
                .any(|c| c.peer == before && c.existing && c.running)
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
        let error = s.dm_open("unknown-peer").unwrap_err().to_string();
        let peers = error
            .split_once("valid peers: ")
            .unwrap()
            .1
            .split(", ")
            .collect::<Vec<_>>();
        assert!(
            peers.contains(&after) && !peers.contains(&before),
            "{error}"
        );
        assert_eq!(s.dm_open("director").unwrap().id, dm.id);
        let agents = b.profile_instances().unwrap();
        assert!(
            agents
                .iter()
                .any(|a| a["instance_id"] == "director" && a["address"] == after)
        );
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

fn director_command(root: &Path, id: &str, args: &str, ok: bool) -> String {
    let out = managed_command(root, id, "director")
        .args(args.split_whitespace())
        .output()
        .unwrap();
    assert_eq!(out.status.success(), ok, "{args}: {out:?}");
    if !ok {
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("permission denied"),
            "{out:?}"
        );
    }
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn migrated_briefings_and_wildcard_authority() {
    let tmp = fixture(true);
    let root = tmp.path();
    fs::write(
        root.join(FILE),
        format!("{LEGACY}\n[roles.feedback]\nkind='reactive'\nprompt='Review'"),
    )
    .unwrap();
    run(root, root, APPLY, true);
    restart(root);
    let mut board = service(root).open_board().unwrap();
    let turn = board
        .start_turn_run(None, "director", None, "sh:true", None, None)
        .unwrap();
    let timer = director_command(
        root,
        &turn.id,
        "--json timer set --in 10m --note reminder --target @project-lead",
        true,
    );
    let timer: serde_json::Value = serde_json::from_str(&timer).unwrap();
    director_command(
        root,
        &turn.id,
        &format!("timer cancel {}", timer["id"].as_str().unwrap()),
        true,
    );
    for channel in ["general", "ops"] {
        let briefing = format!("briefing --channel {channel}");
        director_command(root, &turn.id, &format!("{briefing} set initial"), true);
        let show = format!("{briefing} show");
        assert!(director_command(root, &turn.id, &show, true).contains("initial"));
        director_command(
            root,
            &turn.id,
            &format!("msg pin-summary {channel} updated"),
            true,
        );
        assert!(director_command(root, &turn.id, &show, true).contains("updated"));
    }
    let actions = [
        "role resume feedback",
        "schedule run check",
        "runner clear --all",
    ];
    for args in actions {
        director_command(root, &turn.id, args, true);
    }
    let mut doc = fs::read_to_string(root.join(FILE))
        .unwrap()
        .parse::<toml::Table>()
        .unwrap();
    doc["roles"]["project-lead"]["allow"] = toml::Value::try_from(["briefing"]).unwrap();
    fs::write(root.join(FILE), toml::to_string(&doc).unwrap()).unwrap();
    director_command(root, &turn.id, "briefing show", true);
    for args in actions {
        director_command(root, &turn.id, args, false);
    }
}

#[test]
fn migrated_reply_state_tracks_stored_actor() {
    use autobuild::tui::data::{ChannelReplyState, FeedLoadTarget};
    let tmp = fixture(true);
    let root = tmp.path();
    run(root, root, APPLY, true);
    restart(root);
    let s = service(root);
    let dm = s.dm_open("project-lead").unwrap();
    let mut board = s.open_board().unwrap();
    let mut ui = TuiDataLoader::new(root.into());
    let channels = [dm.id.as_str(), "ops"];
    let mut check = |expected| {
        for channel in channels {
            let snap = ui
                .load_full(Some(&FeedLoadTarget::Channel(channel.into())))
                .unwrap();
            assert_eq!(snap.loaded_channel_reply_state, expected, "{channel}");
            assert_eq!(
                snap.channels
                    .iter()
                    .find(|c| c.id == dm.id)
                    .unwrap()
                    .peer
                    .as_deref(),
                Some("project-lead")
            );
        }
    };
    for channel in channels {
        s.msg_post(channel, "@project-lead hello", None, &[])
            .unwrap();
    }
    check(ChannelReplyState::Queued);
    board.claim_wakes_for_target("director").unwrap();
    board
        .start_turn_run(None, "director", None, "sh:true", None, None)
        .unwrap();
    check(ChannelReplyState::Replying);
    for channel in channels {
        board
            .post_message(channel, None, "director", "reply", &[])
            .unwrap();
    }
    check(ChannelReplyState::Idle);
}

#[test]
fn pending_snapshot_survives_ignore_changes_and_checks_integrity() {
    for ignored in [true, false] {
        let tmp = fixture(false);
        let root = tmp.path();
        let set_ignore = |on| {
            fs::write(
                root.join(".gitignore"),
                if on { ".autobuild/\n" } else { "" },
            )
            .unwrap()
        };
        set_ignore(ignored);
        restart(root);
        let s = service(root);
        s.open_board()
            .unwrap()
            .pin_checkout(root, &s.config)
            .unwrap();
        drop(s);
        let dir = root.join(if ignored {
            ".autobuild/artifacts"
        } else {
            ".git"
        });
        let pin = fs::read_dir(dir)
            .unwrap()
            .flatten()
            .find(|f| f.file_name().to_string_lossy().starts_with("director-"))
            .unwrap()
            .path();
        set_ignore(!ignored);
        fs::write(
            root.join("autobuild.toml"),
            "[director_migration]\nversion = ",
        )
        .unwrap();
        run(root, root, "status --checkout", true);
        assert_eq!(service(root).config.migrated_name(), None);
        fs::write(pin, "corrupted").unwrap();
        let err = run(root, root, "status --checkout", false);
        assert!(
            String::from_utf8_lossy(&err.stderr).contains("role snapshot changed"),
            "{err:?}"
        );
    }
}

#[test]
fn migrated_director_lands_pending_verified_build() {
    for personal in [true, false] {
        for retained in [true, false] {
            upgrade_pending(personal, retained);
        }
    }
}
fn upgrade_pending(personal: bool, retained: bool) {
    let tmp = fixture(personal);
    let root = tmp.path();
    let file = root.join(if personal { FILE } else { "autobuild.toml" });
    let private = fs::read(root.join(".autobuild/local.toml")).unwrap();
    let legacy = if retained {
        LEGACY.to_string()
    } else {
        LEGACY.replace("@director please", "please")
    };
    let initial =
        format!("base_branch='main'\n[verify]\ncommands=['git diff --exit-code']\n{legacy}");
    fs::write(&file, &initial).unwrap();
    let skills = root.join(if personal {
        ".autobuild/skills"
    } else {
        ".agents/skills"
    });
    let custom = skills.join("ab-director/SKILL.md");
    let baseline = skills.join(".ab-pristine/ab-director/SKILL.md");
    for (file, text) in [(&custom, "custom"), (&baseline, "original")] {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }
    if !personal {
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "policy"]);
    }
    git(root, &["config", "user.name", "test"]);
    git(root, &["config", "user.email", "test@example.org"]);
    restart(root);
    let s = service(root);
    let dm = s.dm_open("director").unwrap();
    s.msg_post(&dm.id, "remember this", None, &[]).unwrap();
    let tick = |time: &str| {
        let svc = service(root);
        let mut b = svc.open_board().unwrap();
        b.take_over_supervisor_lease(None, "test", 30).unwrap();
        b.tick_schedules(&svc.config, "test", time.parse().unwrap(), &|| false)
            .unwrap();
        b.release_supervisor_lease("test").unwrap();
        b.list_schedule_states().unwrap()[0].fire_count
    };
    assert_eq!(tick("2030-01-01T09:59:00Z"), 0);
    let ticket = s.ticket_create("Pending", "test", "ready", None).unwrap();
    let build = s.build_start(&ticket.id, Some("pending"), None).unwrap();
    let wt = Path::new(build.worktree_path.as_deref().unwrap());
    fs::write(wt.join("feature"), "ready").unwrap();
    git(wt, &["add", "feature"]);
    git(wt, &["commit", "-qm", "feature"]);
    let receipt = s.verify_build(Some("pending")).unwrap();
    assert!(receipt.clean && receipt.passed);
    s.build_update(
        Some("pending"),
        Some("ready_to_merge"),
        Some("merging"),
        None,
        None,
    )
    .unwrap();
    s.msg_post("merges", "@director merge pending", None, &[])
        .unwrap();
    drop(s);
    let review = root.join(".autobuild/review");
    let cwd = if personal {
        root
    } else {
        git(
            root,
            &["worktree", "add", "-qb", "review", review.to_str().unwrap()],
        );
        &review
    };
    let apply = if retained {
        "skills upgrade --migrate-roles --project-lead director"
    } else {
        APPLY
    };
    run(root, cwd, &format!("{apply} --plan --json"), true);
    assert_eq!(fs::read_to_string(&file).unwrap(), initial);
    run(root, cwd, apply, true);
    if !personal {
        git(cwd, &["commit", "-qam", "reviewed migration"]);
        git(root, &["merge", "--ff-only", "review"]);
    }
    restart(root);
    assert_eq!(tick("2030-01-01T10:00:00Z"), 1);
    restart(root);
    assert_eq!(tick("2030-01-01T10:00:00Z"), 1);
    assert_eq!(fs::read_to_string(custom).unwrap(), "custom");
    assert_eq!(fs::read_to_string(baseline).unwrap(), "original");
    assert_eq!(
        fs::read(root.join(".autobuild/local.toml")).unwrap(),
        private
    );
    let s = service(root);
    let name = s.config.migrated_name().unwrap();
    assert_eq!(name, if retained { "director" } else { "project-lead" });
    let lead = s.config.roster.as_ref().unwrap().get(name).unwrap();
    assert_eq!(lead.launch.runner, "codex");
    assert!(lead.launch.args.is_empty() && lead.launch.model.is_none());
    assert!(lead.allow.iter().any(|g| g == "merge" || g == "*"));
    assert_eq!(
        lead.project_lead
            .as_ref()
            .unwrap()
            .fallback
            .as_ref()
            .unwrap()
            .model
            .as_deref(),
        Some("PRIVATE")
    );
    assert_eq!(s.dm_open(name).unwrap().id, dm.id);
    let mut board = s.open_board().unwrap();
    assert_eq!(board.project_leads().unwrap(), [name]);
    assert_eq!(board.instance(name).unwrap().unwrap().id, "director");
    assert_eq!(
        board
            .list_pending_wakes(Some("director"))
            .unwrap()
            .iter()
            .filter(|w| w.channel_id.as_deref() == Some("ops"))
            .count(),
        1
    );
    assert_eq!(
        board.read_messages(Some(&dm.id), None, None, 10).unwrap()[0].body,
        "remember this"
    );
    assert_eq!(
        board
            .read_messages(Some("ops"), None, None, 10)
            .unwrap()
            .len(),
        1
    );
    let pending = board.get_build_by_slug("pending").unwrap().unwrap();
    assert_eq!(pending.worktree_path, build.worktree_path);
    assert_eq!(pending.target_branch, build.target_branch);
    assert_eq!(pending.status, "ready_to_merge");
    assert_eq!(
        board
            .list_pending_wakes(Some("director"))
            .unwrap()
            .iter()
            .filter(|w| w.channel_id.as_deref() == Some("merges"))
            .count(),
        1
    );
    assert_eq!(pending.verify_receipt_id.as_ref(), Some(&receipt.id));
    assert!(
        board
            .list_pending_wakes(Some("director"))
            .unwrap()
            .iter()
            .any(|w| w.channel_id.as_deref() == Some("merges"))
    );
    let turn = board
        .start_turn_run(None, "director", None, "sh:true", None, None)
        .unwrap();
    director_command(root, &turn.id, "merge approve pending", true);
    assert_eq!(
        board.get_build_by_slug("pending").unwrap().unwrap().status,
        "merged"
    );
    assert_eq!(
        board
            .get_verify_receipt(&receipt.id)
            .unwrap()
            .unwrap()
            .commit_sha,
        receipt.commit_sha
    );
    assert_eq!(fs::read_to_string(root.join("feature")).unwrap(), "ready");
}

#[test]
fn ordinary_explicit_director_does_not_gain_legacy_authority() {
    let tmp = fixture(true);
    let root = tmp.path();
    fs::remove_file(root.join(".autobuild/local.toml")).unwrap();
    fs::write(root.join(FILE), "role_version=1\n[roles.default]\nrunner='codex'\n[roles.director]\nkind='project-lead'\nskill='director'\nallow=['*']").unwrap();
    restart(root);
    let mut board = service(root).open_board().unwrap();
    let turn = board
        .start_turn_run(None, "director", None, "sh:true", None, None)
        .unwrap();
    director_command(root, &turn.id, "runner clear --all", false);
}

#[test]
fn migrated_director_starts_planning_build_as_stored_owner() {
    let tmp = fixture(true);
    let root = tmp.path();
    run(root, root, APPLY, true);
    restart(root);
    let s = service(root);
    let ticket = s.ticket_create("Plan", "test", "ready", None).unwrap();
    let mut board = s.open_board().unwrap();
    assert_eq!(board.project_leads().unwrap(), ["project-lead"]);
    let turn = board
        .start_turn_run(None, "director", None, "sh:true", None, None)
        .unwrap();
    director_command(
        root,
        &turn.id,
        &format!("build start {} --plan-first --slug planning", ticket.id),
        true,
    );
    let build = board.get_build_by_slug("planning").unwrap().unwrap();
    assert_eq!(build.project_lead_instance_id, "director");
    assert!(build.worktree_path.is_none());
    let create = "worktree create extra --build planning --target main";
    director_command(root, &turn.id, create, true);
    assert_eq!(board.list_changes(&build.id).unwrap().len(), 1);
    board.conn().execute(
        "INSERT INTO turn_bindings(turn_id,home,requested,initial,grants) VALUES(?1,?2,?2,0,'[]')",
        rusqlite::params![turn.id, root.to_str()],
    ).unwrap();
    director_command(
        root,
        &turn.id,
        "worktree create denied --build planning --target main",
        false,
    );
}

#[test]
fn role_migration_leaves_vendored_policy_and_pristine_files_alone() {
    for personal in [false, true] {
        let tmp = fixture(personal);
        let root = tmp.path();
        let worktree = root.join(".autobuild/review");
        let (cwd, skills) = if personal {
            (root, root.join(".autobuild/skills"))
        } else {
            git(
                root,
                &[
                    "worktree",
                    "add",
                    "-qb",
                    "review",
                    worktree.to_str().unwrap(),
                ],
            );
            (worktree.as_path(), worktree.join(".agents/skills"))
        };
        let live = skills.join("ab-director/SKILL.md");
        let pristine = skills.join(".ab-pristine/ab-director/SKILL.md");
        for path in [&live, &pristine] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
        }
        fs::write(&live, "Local policy").unwrap();
        fs::write(&pristine, "Older default").unwrap();
        for cmd in ["skills upgrade --migrate-roles --plan --json", APPLY] {
            run(root, cwd, cmd, true);
            assert_eq!(fs::read_to_string(&live).unwrap(), "Local policy");
            assert_eq!(fs::read_to_string(&pristine).unwrap(), "Older default");
        }
    }
}

#[test]
fn migrated_health_check_uses_declared_permissions_and_stored_intake() {
    use autobuild::{
        board::restart::RestartMode, supervisor::health_check::build_health_check_snapshot,
    };
    let tmp = fixture(true);
    let root = tmp.path();
    run(root, root, APPLY, true);
    restart(root);
    let mut board = service(root).open_board().unwrap();
    board.create_ticket("waiting", "", "ready", "main").unwrap();
    board.take_over_supervisor_lease(None, "test", 60).unwrap();
    board
        .request_restart(RestartMode::WhenIdle, "user", "test")
        .unwrap()
        .unwrap();
    let mut cfg = Config::load(root).unwrap();
    cfg.tickets.project_lead = Some("project-lead".into());
    let snapshot = build_health_check_snapshot(&board, &cfg, &[]).unwrap();
    assert_eq!(snapshot.queue.len(), 1);
    assert!(snapshot.restart.is_some());
    cfg.roles.get_mut("project-lead").unwrap().allow = Some(vec![]);
    assert!(
        build_health_check_snapshot(&board, &cfg, &[])
            .unwrap()
            .restart
            .is_none()
    );
}
