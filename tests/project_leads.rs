use autobuild::board::{Board, PostOptions, health::TicketSourceScope};
use autobuild::service::Service;
use std::{fs, path::Path, process::Command};
mod support;
fn checkout_config() -> &'static str {
    include_str!("../skills/guide/references/cookbook.md")
        .split_once("```toml-checkout\n")
        .unwrap()
        .1
        .split_once("```")
        .unwrap()
        .0
}
fn checkout() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("autobuild.toml"), checkout_config()).unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["add", "."],
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "init",
        ],
    ] {
        assert!(
            Command::new("git")
                .current_dir(root)
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    tmp
}
#[test]
fn admission_before_init_does_not_create_a_legacy_director() {
    let tmp = checkout();
    let mut ctx = autobuild::context::RuntimeContext::legacy(tmp.path()).unwrap();
    let _admission = ctx.admit(&[]).unwrap();
    let board = ctx.open_existing().unwrap();
    assert!(board.instance("director").unwrap().is_none());
}
fn setup() -> (tempfile::TempDir, Service) {
    let tmp = checkout();
    let s = support::service_for_repo(tmp.path().to_owned(), "user".into(), None).unwrap();
    s.init(false).unwrap();
    (tmp, s)
}
#[test]
fn assignment_and_delivery_survive_reopen() {
    let (_tmp, s) = setup();
    let mut b = s.open_board().unwrap();
    assert!(b.instance("director").unwrap().is_none());
    assert!(
        b.create_build("ambiguous", None, "main", "ab/a", "/tmp/a", None, 10)
            .is_err()
    );
    let build = b
        .create_build_with_owner(
            "first",
            None,
            "main",
            "ab/first",
            "/tmp/first",
            None,
            10,
            Some("shop-lead"),
            None,
        )
        .unwrap();
    for sql in [
        "UPDATE builds SET project_lead_instance_id=NULL",
        "UPDATE builds SET project_lead_instance_id='docs-lead'",
    ] {
        assert!(b.conn().execute(sql, []).is_err())
    }
    let path = b.path().to_owned();
    drop(b);
    let mut b = Board::open_and_init(&path).unwrap();
    assert!(b.instance("director").unwrap().is_none());
    for _ in 0..102 {
        b.post_message_with_options(
            "merges",
            None,
            "system",
            "shop",
            &[],
            PostOptions {
                build_id: Some(&build.id),
                ..Default::default()
            },
        )
        .unwrap();
    }
    let msg = b
        .post_message_with_options(
            "merges",
            None,
            "user",
            "@docs-lead @shop-lead",
            &[],
            PostOptions {
                build_id: Some(&build.id),
                ..Default::default()
            },
        )
        .unwrap();
    b.post_message("merges", Some(msg.id), "user", "private reply", &[])
        .unwrap();
    let (msgs, more) = b.delivery_page("docs-lead", "merges", 0, 100).unwrap();
    assert_eq!((msgs.len(), more), (1, 0));
    assert_eq!(msgs[0].id, msg.id);
    assert_eq!(b.delivery_page("shop-lead", "merges", 0, 100).unwrap().1, 4);
    assert!(b.list_pending_wakes(Some("intake")).unwrap().is_empty());
    b.conn()
        .execute("UPDATE wakes SET status='done'", [])
        .unwrap();
    let now = chrono::Utc::now() + chrono::Duration::hours(1);
    for (id, due) in [("shop-lead", true), ("docs-lead", false)] {
        assert_eq!(
            b.enqueue_owner_health(now, 10, TicketSourceScope::from_source("local"), id, false)
                .unwrap()
                .is_some(),
            due
        );
    }
}
#[test]
fn cli_owner_selection() {
    let (tmp, s) = setup();
    let t = s
        .ticket_create_with_options(
            "Cart",
            "test",
            "ready",
            None,
            autobuild::board::CreateTicketOptions {
                kind: Some("node".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let run = |args: &[&str]| {
        support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), tmp.path())
            .args(args)
            .output()
            .unwrap()
    };
    assert!(!run(&["build", "start", &t.id]).status.success());
    let out = run(&["build", "start", &t.id, "--project-lead", "shop-lead"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let b = s
        .open_board()
        .unwrap()
        .list_builds(false)
        .unwrap()
        .pop()
        .unwrap();
    let out = run(&["build", "show", &b.slug]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("shop-lead"));
    for actor in ["shop-lead", "docs-lead", "intake", "director", "lead:first"] {
        let other = Service::for_repo(tmp.path().into(), actor.into(), None).unwrap();
        assert!(other.build_budget(&b.slug, 1).is_err());
    }
    for (title, selection, expected) in [
        ("inherited", None, "shop-lead"),
        ("override", Some("docs-lead"), "docs-lead"),
    ] {
        let child = s
            .open_board()
            .unwrap()
            .create_ticket_with_options(
                title,
                "",
                "ready",
                "main",
                &autobuild::board::CreateTicketOptions {
                    parent_id: Some(t.id.clone()),
                    ..Default::default()
                },
            )
            .unwrap();
        let mut args = vec!["build", "start", &child.id, "--slug", title];
        if let Some(name) = selection {
            args.extend(["--project-lead", name]);
        }
        let out = run(&args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            s.open_board()
                .unwrap()
                .get_build_by_slug(title)
                .unwrap()
                .unwrap()
                .project_lead_instance_id,
            expected
        );
        s.build_abort(title, None).unwrap();
    }
    s.build_abort(&b.slug, None).unwrap();
}

#[test]
fn managed_turns_are_checked_against_the_owner() {
    let (tmp, s) = setup();
    let mut b = s.open_board().unwrap();
    let build = b
        .create_build_with_owner(
            "active",
            None,
            "main",
            "ab/active",
            "/tmp/active",
            None,
            10,
            Some("shop-lead"),
            None,
        )
        .unwrap();
    for actor in ["shop-lead", "docs-lead", "intake"] {
        let turn = b
            .start_turn_run(None, actor, None, "sh:true", None, None)
            .unwrap();
        let run = |args: &[&str]| {
            support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), tmp.path())
                .env("AB_ACTOR", actor)
                .env("AB_ROLE", actor)
                .env("AB_TURN_ID", &turn.id)
                .args(args)
                .output()
                .unwrap()
        };
        for cmd in [vec!["restart", "--cancel"], vec!["timezone", "set", "UTC"]] {
            let out = run(&cmd);
            assert_eq!(
                out.status.success(),
                actor == "docs-lead",
                "{actor} {cmd:?} {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        if actor == "docs-lead" {
            for scope in ["intake", "default", "lead", "coder", "shop-lead"] {
                for cmd in [
                    vec![
                        "runner", "override", scope, "--runner", "codex", "--ttl", "30m",
                    ],
                    vec!["runner", "clear", scope],
                ] {
                    let out = run(&cmd);
                    let err = String::from_utf8_lossy(&out.stderr);
                    assert!(
                        !out.status.success() && err.contains("permission denied"),
                        "{cmd:?} {err}"
                    );
                }
                assert!(b.active_runner_override(scope).unwrap().is_none());
            }
            for cmd in [
                vec![
                    "build",
                    "reconcile",
                    "--role",
                    "intake",
                    "--assume-dead",
                    "--reason",
                    "test",
                ],
                vec!["runner", "clear", "--all"],
                vec!["inbox", "--actor", "shop-lead", "--ack"],
            ] {
                let out = run(&cmd);
                let err = String::from_utf8_lossy(&out.stderr);
                assert!(
                    !out.status.success() && err.contains("permission denied"),
                    "{cmd:?} {err}"
                );
            }
            assert!(
                run(&[
                    "runner", "override", actor, "--runner", "codex", "--ttl", "30m"
                ])
                .status
                .success()
            );
            assert!(run(&["runner", "clear", actor]).status.success());
        }
        if actor != "shop-lead" {
            for cmd in [
                vec!["merge", "approve", "active"],
                vec!["merge", "complete", "active", "--force"],
                vec!["runner", "clear", "shop-lead"],
                vec!["build", "abort", "active"],
            ] {
                let out = run(&cmd);
                let err = String::from_utf8_lossy(&out.stderr);
                assert!(
                    !out.status.success() && err.contains("permission denied"),
                    "{actor} {cmd:?} {err}"
                );
            }
        }
        let args = ["build", "budget", "active", "--add", "1"];
        let out = run(&args);
        assert_eq!(
            out.status.success(),
            actor == "shop-lead",
            "{actor} {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let out = run(&["briefing", "set", "--channel", "shop", "FYI"]);
        assert_eq!(
            out.status.success(),
            actor == "shop-lead",
            "{actor} {}",
            String::from_utf8_lossy(&out.stderr)
        );
        b.conn()
            .execute(
                "UPDATE turn_runs SET ended_at=started_at WHERE id=?",
                [&turn.id],
            )
            .unwrap();
        assert!(!run(&args).status.success());
    }
    assert_eq!(
        b.get_build_by_slug(&build.slug)
            .unwrap()
            .unwrap()
            .turns_budget,
        11
    );
}

#[test]
fn interactive_exclusion_and_peer_dispatch() {
    let (tmp, s) = setup();
    let mut b = s.open_board().unwrap();
    assert!(
        b.acquire_lease("shop-lead:interactive", "session", 60)
            .unwrap()
    );
    assert!(
        !b.acquire_lease("shop-lead:interactive", "other", 60)
            .unwrap()
    );
    assert!(!b.acquire_lease("turn:shop-lead", "worker", 60).unwrap());
    b.post_message("general", None, "user", "@shop-lead @docs-lead", &[])
        .unwrap();
    let mut sup = autobuild::supervisor::Supervisor::new(tmp.path().into(), s.config.clone());
    assert_eq!(sup.tick_once().unwrap(), 2);
    for _ in 0..200 {
        if sup.active_count() == 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(sup.active_count(), 0);
    assert_eq!(b.list_pending_wakes(Some("shop-lead")).unwrap().len(), 1);
    assert!(b.list_pending_wakes(Some("docs-lead")).unwrap().is_empty());
    b.release_lease("shop-lead:interactive", Some("session"))
        .unwrap();
    let mut restarted = autobuild::supervisor::Supervisor::new(tmp.path().into(), s.config.clone());
    assert_eq!(restarted.tick_once().unwrap(), 1);
    for _ in 0..200 {
        if restarted.active_count() == 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(restarted.tick_once().unwrap(), 0);
}

#[test]
fn upgrade_fences_instance_only_clients_and_preserves_pending_work() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("board.db");
    let mut board = Board::open_and_init(&path).unwrap();
    board
        .create_build("old", None, "main", "ab/old", "/tmp/old", None, 10)
        .unwrap();
    let msg = board
        .post_message("merges", None, "user", "pending", &[])
        .unwrap();
    // Recreate the relevant schema boundary of an instance-only Board.
    board.conn().execute_batch("DROP TRIGGER owner_update;
        DROP TRIGGER owner_insert;
        DROP INDEX builds_owner;
        DROP INDEX messages_destination;
        ALTER TABLE builds DROP COLUMN project_lead_instance_id;
        ALTER TABLE messages DROP COLUMN destination_instance_id;
        DROP TRIGGER guard_leases_INSERT;
        CREATE TRIGGER guard_leases_INSERT BEFORE INSERT ON leases BEGIN SELECT ab_instance_writer(); END;
        INSERT INTO leases VALUES('supervisor','old','2099-01-01T00:00:00Z','a');").unwrap();
    let old = rusqlite::Connection::open(&path).unwrap();
    old.create_scalar_function(
        "ab_instance_writer",
        0,
        rusqlite::functions::FunctionFlags::SQLITE_INNOCUOUS,
        |_| Ok(1),
    )
    .unwrap();
    assert!(Board::open_and_init(&path).is_err());
    assert!(
        old.prepare("SELECT project_lead_instance_id FROM builds")
            .is_err()
    );
    board.conn().execute("DELETE FROM leases", []).unwrap();
    drop(board);
    for _ in 0..2 {
        let b = Board::open_and_init(&path).unwrap();
        assert_eq!(
            b.get_build_by_slug("old")
                .unwrap()
                .unwrap()
                .project_lead_instance_id,
            "director"
        );
        assert_eq!(
            b.list_pending_wakes(Some("director")).unwrap()[0].message_id,
            Some(msg.id)
        );
        assert_eq!(
            b.conn()
                .query_row(
                    "SELECT destination_instance_id FROM messages WHERE id=?",
                    [msg.id],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
            "director"
        );
        assert!(
            old.execute(
                "INSERT INTO leases VALUES('turn:director','stale','2099','a')",
                []
            )
            .is_err()
        );
    }
}

#[test]
fn intake_is_primary_only_and_owner_is_retained_when_disabled() {
    let (tmp, s) = setup();
    let mut b = s.open_board().unwrap();
    let path = tmp.path().join("autobuild.toml");
    let local = tmp.path().join(".autobuild/local.toml");
    fs::write(&local, "intake_responder='shop-lead'").unwrap();
    assert!(autobuild::config::Config::load(tmp.path()).is_err());
    fs::remove_file(local).unwrap();
    b.post_message("merges", None, "user", "@docs-lead", &[])
        .unwrap();
    b.create_build_with_owner(
        "disabled",
        None,
        "main",
        "ab/disabled",
        "/tmp/disabled",
        None,
        10,
        Some("docs-lead"),
        None,
    )
    .unwrap();
    for enabled in [false, true] {
        fs::write(
            &path,
            checkout_config().replace(
                "[roles.docs-lead]",
                &format!("[roles.docs-lead]\nenabled={enabled}"),
            ),
        )
        .unwrap();
        let cfg = autobuild::config::Config::load(tmp.path()).unwrap();
        b.sync_instances(&cfg, tmp.path()).unwrap();
        assert_eq!(
            b.instance("docs-lead").unwrap().unwrap().lifecycle == "active",
            enabled
        );
        if !enabled {
            assert_eq!(b.list_pending_wakes(Some("docs-lead")).unwrap().len(), 1);
            for channel in ["merges", "escalations"] {
                b.post_message(channel, None, "lead:disabled", "needs attention", &[])
                    .unwrap();
            }
            b.post_message("general", None, "user", "@docs-lead follow up", &[])
                .unwrap();
            let human = support::service_for_repo(tmp.path().into(), "user".into(), None).unwrap();
            human
                .role_reconcile_assume_dead("docs-lead", "cleanup", std::time::Duration::ZERO)
                .unwrap();
            human.role_resume("docs-lead").unwrap();
        }
        assert_eq!(b.list_pending_wakes(Some("docs-lead")).unwrap().len(), 4);
    }
}

#[test]
fn fallback_is_scoped_across_restart() {
    let (tmp, s) = setup();
    let mut b = s.open_board().unwrap();
    let cfg = checkout_config().replace(
        "[roles.shop-lead]",
        "[roles.shop-lead]\nrunner='sh:exit 1'\nfallback.runner='sh:exit 2'",
    );
    fs::write(tmp.path().join("autobuild.toml"), cfg).unwrap();
    b.post_message("shop", None, "user", "@shop-lead", &[])
        .unwrap();
    let tick = |expected| {
        let mut sup = autobuild::supervisor::Supervisor::new(
            tmp.path().into(),
            autobuild::config::Config::load(tmp.path()).unwrap(),
        );
        assert_eq!(sup.tick_once().unwrap(), expected);
        for _ in 0..200 {
            if sup.active_count() == 0 {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!("runner failed to drain")
    };
    tick(1);
    assert_eq!(
        b.delivery_page("shop-lead", "general", 0, 100)
            .unwrap()
            .0
            .len(),
        1
    );
    assert!(
        b.delivery_page("intake", "general", 0, 100)
            .unwrap()
            .0
            .is_empty()
    );
    assert!(
        b.active_runner_override("shop-lead")
            .unwrap()
            .unwrap()
            .is_pending()
    );
    assert!(b.active_runner_override("docs-lead").unwrap().is_none());

    // Simulate an interruption after claiming a peer's health wake but before
    // launching the turn, while shop still has a pending fallback.
    for actor in ["docs-lead", "shop-lead"] {
        b.create_build_with_owner(
            actor,
            None,
            "main",
            &format!("ab/{actor}"),
            &format!("/tmp/{actor}"),
            None,
            10,
            Some(actor),
            None,
        )
        .unwrap();
    }
    let now = chrono::Utc::now() + chrono::Duration::hours(1);
    b.enqueue_owner_health(
        now,
        10,
        TicketSourceScope::from_source("local"),
        "docs-lead",
        false,
    )
    .unwrap()
    .unwrap();
    let orphans: Vec<String> = b.conn().prepare("SELECT b.slug FROM board_events e JOIN builds b ON b.id=e.build_id WHERE e.source='build_orphaned'").unwrap().query_map([],|r|r.get(0)).unwrap().collect::<Result<_,_>>().unwrap();
    assert_eq!(orphans, ["docs-lead"]);
    assert_eq!(b.claim_wakes_for_target("docs-lead").unwrap().len(), 1);
    let path = b.path().to_owned();
    drop(b);
    let config = autobuild::config::Config::load(tmp.path()).unwrap();
    let mut b = Board::open_and_init(&path).unwrap();
    use autobuild::supervisor::{orphan, reconcile::Reconciler};
    let rec = Reconciler {
        profile: None,
        repo_root: tmp.path(),
        config: &config,
        guard: None,
        procfs: &orphan::RealProcFs,
        signaller: &orphan::PidfdSignaller,
        log: &|_| {},
        own_live_turns: vec![],
        reaper_timing: None,
    };
    assert_eq!(rec.startup(&mut b).unwrap().wakes_requeued, 1);
    assert_eq!(rec.startup(&mut b).unwrap().wakes_requeued, 0);
    tick(2);
    tick(0);
    assert!(b.list_pending_wakes(Some("docs-lead")).unwrap().is_empty());
    let lease = "shop-lead:fallback-hold";
    assert!(b.get_active_lease(lease).unwrap().is_some());
    s.runner_clear(Some("docs-lead"), false, None).unwrap();
    assert!(b.get_active_lease(lease).unwrap().is_some());
    s.runner_clear(Some("shop-lead"), false, None).unwrap();
    assert!(b.get_active_lease(lease).unwrap().is_none());
    assert_eq!(b.list_pending_wakes(Some("shop-lead")).unwrap().len(), 1);
}

#[test]
#[cfg(unix)]
fn native_session_authenticates_only_the_selected_project_lead() {
    let (tmp, s) = setup();
    let home = tmp.path().join("shop");
    fs::create_dir(&home).unwrap();
    let cfg = checkout_config().replace(
        "[roles.shop-lead]",
        "[roles.shop-lead]\nhome='shop'\nrunner='codex'",
    );
    fs::write(tmp.path().join("autobuild.toml"), cfg).unwrap();
    let mut ctx = autobuild::context::RuntimeContext::legacy(tmp.path()).unwrap();
    let _admission = ctx.admit(&[]).unwrap();
    let bin = tmp.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let run = || {
        support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), tmp.path())
            .env(
                "PATH",
                format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
            )
            .args(["director", "--project-lead", "shop-lead"])
            .output()
            .unwrap()
    };
    support::write_exec(
        &bin.join("codex"),
        r#"#!/bin/sh
set -eu
test "$PWD" = "$AB_REPO_ROOT/shop"
test "$AB_ACTOR" = shop-lead
test "$AB_ROLE" = shop-lead
test -n "$AB_INTERACTIVE_TOKEN"
test -n "$AB_BOARD_ID"
test "$AB_HOME" = "$PWD"
if AB_HOME="$AB_REPO_ROOT" ab briefing set --channel shop forged; then exit 1; fi
test -z "${AB_TURN_ID:-}"
ab briefing set --channel shop "verified session"
if AB_INTERACTIVE_TOKEN=bad ab briefing set --channel shop forged; then exit 1; fi
if AB_ACTOR=docs-lead AB_ROLE=docs-lead ab briefing set --channel shop forged; then exit 1; fi
"#,
    );
    let out = run();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let b = Board::open_and_init(&autobuild::config::board_db_path(&s.repo_root)).unwrap();
    assert_eq!(
        b.get_channel("shop")
            .unwrap()
            .unwrap()
            .pinned_summary
            .as_deref(),
        Some("verified session")
    );
    assert!(
        b.get_active_lease("shop-lead:interactive")
            .unwrap()
            .is_none()
    );
    support::write_exec(&bin.join("codex"), "#!/nonexistent/ab-test\n");
    assert!(!run().status.success());
    assert!(
        b.get_active_lease("shop-lead:interactive")
            .unwrap()
            .is_none()
    );
}

#[test]
fn explicit_roster_requires_live_internal_authors() {
    let (tmp, s) = setup();
    let mut b = s.open_board().unwrap();
    b.create_build_with_owner(
        "active",
        None,
        "main",
        "ab/active",
        "/tmp/active",
        None,
        10,
        Some("shop-lead"),
        None,
    )
    .unwrap();
    let dm = b.ensure_dm_channel("shop-lead").unwrap();
    s.msg_post(&dm, "pending", None, &[]).unwrap();
    let forged = support::service_for_repo(tmp.path().into(), "shop-lead".into(), None).unwrap();
    assert!(forged.msg_post(&dm, "spoof", None, &[]).is_err());
    assert!(forged.msg_pin_summary(&dm, "spoof").is_err());
    assert!(forged.timer_set(30, "spoof", None, None).is_err());
    assert!(forged.inbox(None, false).is_ok());
    assert!(forged.inbox(None, true).is_err());
    assert_eq!(b.list_pending_wakes(Some("shop-lead")).unwrap().len(), 1);
    assert!(
        b.get_channel(&dm)
            .unwrap()
            .unwrap()
            .pinned_summary
            .is_none()
    );
    let lead = support::service_for_repo(tmp.path().into(), "lead:active".into(), None).unwrap();
    assert!(lead.msg_post("merges", "spoof", None, &[]).is_err());
    let external =
        support::service_for_repo(tmp.path().into(), "external:bot".into(), None).unwrap();
    external.msg_post("general", "hello", None, &[]).unwrap();
}

#[test]
fn independent_intake_must_select_even_for_an_unowned_child() {
    let (tmp, s) = setup();
    let mut board = s.open_board().unwrap();
    fs::write(
        tmp.path().join("autobuild.toml"),
        checkout_config().replace("[roles.docs-lead]", "[roles.docs-lead]\nenabled=false"),
    )
    .unwrap();
    let parent = board
        .create_ticket_with_options(
            "parent",
            "",
            "ready",
            "main",
            &autobuild::board::CreateTicketOptions {
                kind: Some("node".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let child = board
        .create_ticket_with_options(
            "child",
            "",
            "ready",
            "main",
            &autobuild::board::CreateTicketOptions {
                parent_id: Some(parent.id.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    let turn = board
        .start_turn_run(None, "intake", None, "sh:true", None, None)
        .unwrap();
    for id in [parent.id, child.id] {
        let out = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), tmp.path())
            .env("AB_ACTOR", "intake")
            .env("AB_ROLE", "intake")
            .env("AB_TURN_ID", &turn.id)
            .args(["build", "start", &id])
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && err.contains("select --project-lead from shop-lead"),
            "{err}"
        );
    }
    assert!(board.list_builds(true).unwrap().is_empty());
}

#[test]
fn override_notices_reach_the_affected_responder() {
    let (_tmp, s) = setup();
    let mut board = s.open_board().unwrap();
    board.add_instance_alias("intake", "intake:alias").unwrap();
    for scope in ["shop-lead", "intake"] {
        let set = s
            .runner_override(scope, "codex", None, &[], "30m", None)
            .unwrap();
        let clear = s.runner_clear(Some(scope), false, None).unwrap();
        let reader = if scope == "intake" {
            "intake:alias"
        } else {
            scope
        };
        let page = board.delivery_page(reader, "general", 0, 100).unwrap().0;
        assert_eq!(
            page.iter().map(|m| m.id).collect::<Vec<_>>(),
            [set.notice_id, clear.notice_ids[0]]
        );
    }
}

#[test]
fn literal_director_runner_recovery_survives_disabling() {
    let (tmp, _) = setup();
    for enabled in [true, false] {
        let s = literal_director_service(tmp.path(), enabled);
        let mut board = s.open_board().unwrap();
        assert_eq!(
            board.instance("director").unwrap().unwrap().lifecycle,
            if enabled { "active" } else { "disabled" }
        );
        let peer = "shop-lead:fallback-hold";
        let own = "director:fallback-hold";
        s.runner_override("shop-lead", "sh:true", None, &[], "30m", None)
            .unwrap();
        assert!(board.acquire_lease(peer, "test", 600).unwrap());
        s.runner_override("director", "sh:false", None, &[], "30m", None)
            .unwrap();
        assert_eq!(
            board
                .active_runner_override("director")
                .unwrap()
                .unwrap()
                .runner,
            "sh:false"
        );
        assert!(board.acquire_lease(own, "test", 600).unwrap());
        let cleared = s.runner_clear(Some("director"), false, None).unwrap();
        assert!(cleared.hold_lifted);
        assert!(board.get_active_lease(own).unwrap().is_none());
        assert!(board.active_runner_override("director").unwrap().is_none());
        assert_eq!(
            board
                .active_runner_override("shop-lead")
                .unwrap()
                .unwrap()
                .runner,
            "sh:true"
        );
        assert!(board.get_active_lease(peer).unwrap().is_some());
        board.release_lease(peer, Some("test")).unwrap();
    }
}

#[test]
fn unbound_director_runner_scope_requires_a_single_project_lead() {
    let (tmp, s) = setup();
    assert!(
        s.runner_clear(Some("director"), false, None)
            .unwrap_err()
            .to_string()
            .contains("docs-lead, shop-lead")
    );
    fs::write(
        tmp.path().join("autobuild.toml"),
        checkout_config().replace("[roles.docs-lead]", "[roles.docs-lead]\nenabled=false"),
    )
    .unwrap();
    let s = support::service_for_repo(tmp.path().into(), "user".into(), None).unwrap();
    s.runner_override("director", "sh:true", None, &[], "30m", None)
        .unwrap();
    let cleared = s.runner_clear(Some("director"), false, None).unwrap();
    assert_eq!(cleared.cleared[0].scope, "shop-lead");
}

fn hold_turn(board: &mut Board, actor: &str) -> String {
    let turn = board
        .start_turn_run(None, actor, None, "sh:true", None, None)
        .unwrap();
    assert!(board.place_hold(&turn.id, "test orphan", None).unwrap());
    turn.id
}

fn assert_reconcile_target(s: &Service, board: &Board, actor: &str, id: &str) {
    let response = s
        .build_reconcile_assume_dead(None, true, "test", std::time::Duration::ZERO)
        .unwrap();
    assert_eq!(response.target, actor);
    assert_eq!(response.status, autobuild::service::ReconcileStatus::Queued);
    let requests = board.list_reconcile_requests(None).unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].turn_id, id);
}

fn literal_director_service(root: &Path, enabled: bool) -> Service {
    let cfg = checkout_config().replace("docs-lead", "director");
    fs::write(
        root.join("autobuild.toml"),
        cfg.replace(
            "[roles.director]",
            &format!("[roles.director]\nenabled={enabled}"),
        ),
    )
    .unwrap();
    support::service_for_repo(root.into(), "user".into(), None).unwrap()
}

#[test]
fn director_reconcile_targets_only_the_bound_turn_even_when_disabled() {
    for enabled in [true, false] {
        let (tmp, _) = setup();
        let s = literal_director_service(tmp.path(), true);
        let mut board = s.open_board().unwrap();
        let director = hold_turn(&mut board, "director");
        hold_turn(&mut board, "shop-lead");
        let s = literal_director_service(tmp.path(), enabled);
        assert_reconcile_target(&s, &board, "director", &director);
    }
}

#[test]
fn unbound_director_reconcile_requires_one_active_project_lead() {
    let (tmp, s) = setup();
    let mut board = s.open_board().unwrap();
    hold_turn(&mut board, "docs-lead");
    let shop = hold_turn(&mut board, "shop-lead");
    assert!(
        s.build_reconcile_assume_dead(None, true, "test", std::time::Duration::ZERO)
            .unwrap_err()
            .to_string()
            .contains("docs-lead, shop-lead")
    );
    assert!(board.list_reconcile_requests(None).unwrap().is_empty());
    fs::write(
        tmp.path().join("autobuild.toml"),
        checkout_config().replace("[roles.docs-lead]", "[roles.docs-lead]\nenabled=false"),
    )
    .unwrap();
    let s = support::service_for_repo(tmp.path().into(), "user".into(), None).unwrap();
    assert_reconcile_target(&s, &board, "shop-lead", &shop);
}

#[test]
fn managed_director_recovery_is_instance_scoped() {
    let (tmp, _) = setup();
    for (enabled, actor) in [
        (true, "director"),
        (true, "shop-lead"),
        (false, "shop-lead"),
    ] {
        let s = literal_director_service(tmp.path(), enabled);
        let mut board = s.open_board().unwrap();
        let turn = board
            .start_turn_run(None, actor, None, "sh:true", None, None)
            .unwrap();
        let check = |args: &[&str], allowed: bool| {
            let out = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), tmp.path())
                .env("AB_ACTOR", actor)
                .env("AB_ROLE", actor)
                .env("AB_TURN_ID", &turn.id)
                .args(args)
                .output()
                .unwrap();
            let err = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.success(), allowed, "{actor} {args:?} {err}");
            assert!(
                allowed || err.contains("permission denied"),
                "{args:?} {err}"
            );
        };
        let own = actor == "director";
        check(
            &[
                "runner", "override", "director", "--runner", "codex", "--ttl", "30m",
            ],
            own,
        );
        check(&["runner", "clear", "--all"], false);
        assert_eq!(
            board.active_runner_override("director").unwrap().is_some(),
            own
        );
        check(&["runner", "clear", "director"], own);
        assert!(board.active_runner_override("director").unwrap().is_none());
        check(
            &[
                "build",
                "reconcile",
                "--director",
                "--assume-dead",
                "--reason",
                "test",
            ],
            own,
        );
        board
            .finish_turn_run(&turn.id, Some(0), 1, None, None)
            .unwrap();
    }
}

#[test]
fn per_build_clear_validates_director_without_project_lead_selection() {
    let (_tmp, s) = setup();
    s.open_board()
        .unwrap()
        .create_build_with_owner(
            "active",
            None,
            "main",
            "ab/active",
            "/tmp/active",
            None,
            10,
            Some("shop-lead"),
            None,
        )
        .unwrap();
    let err = s
        .runner_clear(Some("director"), false, Some("active"))
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("per-build scope `director` is not supported"),
        "{err}"
    );
}

#[test]
fn admitted_turns_validate_checkout_and_external_homes() {
    let (tmp, _) = setup();
    let root = tmp.path();
    let shop = root.join("shop");
    let outside = tempfile::tempdir().unwrap();
    let intake = outside.path();
    fs::create_dir(&shop).unwrap();
    let cfg = checkout_config()
        .replace("[roles.shop-lead]", "[roles.shop-lead]\nhome='shop'")
        .replace(
            "[roles.intake]",
            &format!("[roles.intake]\nhome='{}'", intake.display()),
        );
    fs::write(root.join("autobuild.toml"), cfg).unwrap();
    let mut ctx = autobuild::context::RuntimeContext::legacy(root).unwrap();
    let _admission = ctx.admit(&[]).unwrap();
    let mut board = support::service_for_repo(root.into(), "user".into(), None)
        .unwrap()
        .open_board()
        .unwrap();
    for (actor, home) in [("shop-lead", shop.as_path()), ("intake", intake)] {
        let turn = board
            .start_turn_run(None, actor, None, "sh:true", None, None)
            .unwrap();
        let run = |cwd: &Path, claimed: &Path, allowed: bool| {
            let mut cmd = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), root);
            autobuild::context::legacy_child(&mut cmd, root, claimed).unwrap();
            let out = cmd
                .current_dir(cwd)
                .env("AB_ACTOR", actor)
                .env("AB_ROLE", actor)
                .env("AB_TURN_ID", &turn.id)
                .args(["msg", "post", "general", "home probe"])
                .output()
                .unwrap();
            assert_eq!(
                out.status.success(),
                allowed,
                "{actor} {cwd:?} {claimed:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(home, home, true);
        run(root, root, false);
        let unassigned = home.join("unassigned");
        fs::create_dir(&unassigned).unwrap();
        run(&unassigned, &unassigned, false);
        run(&unassigned, home, true);
        support::fixture_git(&unassigned, &["init", "-q"]);
        run(&unassigned, home, false);
        if home == intake {
            run(root, home, false);
        }
        board
            .finish_turn_run(&turn.id, Some(0), 1, None, None)
            .unwrap();
    }
}

#[test]
fn unrelated_parent_id_cannot_route_intake_or_supply_build_owner() {
    let (_tmp, s) = setup();
    let mut b = s.open_board().unwrap();
    let parent = b.create_ticket("Parent", "", "ready", "main").unwrap();
    b.create_build_with_owner(
        "parent",
        Some(&parent.id),
        "main",
        "ab/parent",
        "/tmp/parent",
        None,
        10,
        Some("shop-lead"),
        None,
    )
    .unwrap();
    let mut cfg = s.config.tickets.clone();
    cfg.source = "command".into();
    cfg.namespace = Some("docs".into());
    cfg.project_lead = Some("docs-lead".into());
    b.bind_tracker(&cfg, false).unwrap();
    let mut child = parent.clone();
    child.source = cfg.source.clone();
    child.id = "external".into();
    child.parent_id = Some(parent.id.clone());
    let outcome = b
        .apply_mirrored_ticket_upsert(&child, &cfg, "system")
        .unwrap();
    assert!(outcome.intake_announced);
    assert_eq!(
        Board::parent_owner(b.conn(), &child.id, &parent.id).unwrap(),
        None
    );
    assert_eq!(
        b.delivery_page("docs-lead", "intake", 0, 10)
            .unwrap()
            .0
            .len(),
        1
    );
    assert!(
        b.delivery_page("shop-lead", "intake", 0, 10)
            .unwrap()
            .0
            .is_empty()
    );
}

#[test]
fn coordination_only_parent_does_not_select_child_targets() -> anyhow::Result<()> {
    use autobuild::service::BuildStartOptions;
    let (_tmp, svc) = setup();
    let parent = svc.ticket_create_with_options(
        "Coordinate",
        "Spec",
        "ready",
        None,
        autobuild::board::CreateTicketOptions {
            kind: Some("node".into()),
            ..Default::default()
        },
    )?;
    let started = svc.build_start_detailed(
        &parent.id,
        Some("coordinate"),
        None,
        &BuildStartOptions {
            plan_first: true,
            project_lead: Some("shop-lead".into()),
            ..Default::default()
        },
    )?;
    assert_eq!(started.build.completion_mode, "explicit");
    assert!(started.build.branch.is_none());
    assert!(!svc.build_worktrees_root()?.exists());
    let mut channels = std::collections::HashSet::from([started.channel_id]);
    for (name, selection, owner) in [
        ("api", None, "shop-lead"),
        ("docs", Some("docs-lead"), "docs-lead"),
    ] {
        let ticket = svc.ticket_create_with_options(
            name,
            "Spec",
            "ready",
            None,
            autobuild::board::CreateTicketOptions {
                parent_id: Some(parent.id.clone()),
                ..Default::default()
            },
        )?;
        let child = svc.build_start_detailed(
            &ticket.id,
            Some(name),
            None,
            &BuildStartOptions {
                project_lead: selection.map(String::from),
                ..Default::default()
            },
        )?;
        assert!(channels.insert(child.channel_id));
        assert_eq!(child.build.project_lead_instance_id, owner);
        assert_eq!(child.build.completion_mode, "automatic");
        let change = svc.open_board()?.single_change(&child.build.id)?;
        assert!(change.integration_change_id.is_none());
        assert_eq!(change.target_branch, "main");
    }
    // Ticket ancestry does not turn the branchless node into a Git target.
    for (name, target) in [
        ("api-feature", "ab/api"),
        ("docs-feature", "ab/docs"),
        ("direct", "main"),
    ] {
        let ticket = svc.ticket_create_with_options(
            name,
            "Spec",
            "ready",
            Some(target),
            autobuild::board::CreateTicketOptions {
                parent_id: Some(parent.id.clone()),
                ..Default::default()
            },
        )?;
        let child =
            svc.build_start_detailed(&ticket.id, Some(name), Some(target), &Default::default())?;
        let db = svc.open_board()?;
        let change = db.single_change(&child.build.id)?;
        let expected = if target == "main" {
            None
        } else {
            let integration = db
                .get_build_by_slug(target.strip_prefix("ab/").unwrap())?
                .unwrap();
            let error = svc
                .merge_approve(&integration.slug, Some("test"), false)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(name) && error.contains("1 active child"),
                "{error}"
            );
            Some(db.single_change(&integration.id)?.id)
        };
        assert_eq!(change.integration_change_id, expected);
        assert_eq!(change.target_branch, target);
    }
    let board = svc.open_board()?;
    assert_eq!(
        board.get_build_by_slug("coordinate")?.unwrap().change_count,
        0
    );
    assert!(board.list_changes(&started.build.id)?.is_empty());
    Ok(())
}

#[test]
fn interactive_worktree_grants_and_commit_lease_are_checked() -> anyhow::Result<()> {
    use sha2::{Digest, Sha256};
    let (tmp, s) = setup();
    let root = tmp.path();
    let mut ctx = autobuild::context::RuntimeContext::legacy(root)?;
    let _admission = ctx.admit(&[])?;
    let mut board = s.open_board()?;
    let build = board.create_build_with_owner(
        "active",
        None,
        "main",
        "ab/active",
        "/tmp/active",
        None,
        10,
        Some("shop-lead"),
        None,
    )?;
    let holder = format!("{:x}", Sha256::digest(b"session"));
    let lease = "shop-lead:interactive";
    assert!(board.acquire_lease(lease, &holder, 60)?);
    let run = |token: &str, name: &str| {
        let mut cmd = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), root);
        autobuild::context::legacy_child(&mut cmd, root, root)?;
        Ok::<_, anyhow::Error>(
            cmd.env("AB_ACTOR", "shop-lead")
                .env("AB_ROLE", "shop-lead")
                .env("AB_INTERACTIVE_TOKEN", token)
                .args([
                    "worktree", "create", name, "--build", "active", "--target", "main",
                ])
                .output()?,
        )
    };
    assert!(!run("wrong", "bad")?.status.success());
    fs::write(
        root.join("autobuild.toml"),
        checkout_config().replace("\"builds\", \"merge\"", "\"merge\""),
    )?;
    let out = run("session", "bad")?;
    assert!(
        !out.status.success() && String::from_utf8_lossy(&out.stderr).contains("builds required"),
        "{out:?}"
    );
    fs::write(root.join("autobuild.toml"), checkout_config())?;
    let out = run("session", "valid")?;
    assert!(out.status.success(), "{out:?}");
    board.conn().execute_batch("CREATE TRIGGER expire_session AFTER UPDATE OF phase ON change_intents
        WHEN NEW.phase='setup_done' BEGIN UPDATE leases SET expires_at='2000' WHERE resource='shop-lead:interactive'; END;")?;
    let out = run("session", "late")?;
    assert!(
        !out.status.success()
            && String::from_utf8_lossy(&out.stderr).contains("invalid interactive session"),
        "{out:?}"
    );
    assert!(board.get_change(&build.id, "late")?.is_none());
    assert!(
        board
            .conn()
            .prepare("SELECT 1 FROM change_intents WHERE name='late' AND phase='setup_done'")?
            .exists([])?
    );
    Ok(())
}

#[test]
fn worktree_project_lead_needs_assignment_and_turn_grant() -> anyhow::Result<()> {
    let (tmp, s) = setup();
    let mut b = s.open_board()?;
    b.create_build_with_owner(
        "active",
        None,
        "main",
        "ab/active",
        "/tmp/active",
        None,
        10,
        Some("shop-lead"),
        None,
    )?;
    for (actor, grants, allowed) in [
        ("docs-lead", r#"["*"]"#, false),
        ("shop-lead", "[]", false),
        ("shop-lead", r#"["builds"]"#, true),
    ] {
        let turn = b.start_turn_run(None, actor, None, "sh:true", None, None)?;
        b.conn().execute("INSERT INTO turn_bindings(turn_id,home,requested,initial,grants) VALUES(?1,?2,?2,0,?3)",
            rusqlite::params![turn.id,tmp.path().to_str(),grants])?;
        let out = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), tmp.path())
            .env("AB_ACTOR", actor)
            .env("AB_ROLE", actor)
            .env("AB_TURN_ID", &turn.id)
            .args([
                "worktree", "create", "extra", "--build", "active", "--target", "main",
            ])
            .output()?;
        assert_eq!(out.status.success(), allowed, "{out:?}");
        if !allowed {
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("permission denied"),
                "{out:?}"
            );
        }
        b.finish_turn_run(&turn.id, Some(0), 1, None, None)?;
    }
    Ok(())
}

#[test]
fn reactive_worktree_grants_require_a_binding_only_for_pinned_homes() -> anyhow::Result<()> {
    let (tmp, s) = setup();
    let mut board = s.open_board()?;
    let actor = "shop-lead";
    board.create_build_with_owner(
        "active",
        None,
        "main",
        "ab/active",
        "/tmp/active",
        None,
        10,
        Some(actor),
        None,
    )?;
    // Reactive Project Leads normally launch without a home pin or turn binding.
    let turn = board.start_turn_run(None, actor, None, "sh:true", None, None)?;
    let create = |name: &str| {
        support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), tmp.path())
            .env("AB_ACTOR", actor)
            .env("AB_ROLE", actor)
            .env("AB_TURN_ID", &turn.id)
            .args([
                "worktree", "create", name, "--build", "active", "--target", "main",
            ])
            .output()
    };
    let config = tmp.path().join("autobuild.toml");
    fs::write(
        &config,
        checkout_config().replace("\"builds\", \"merge\"", "\"merge\""),
    )?;
    let out = create("denied")?;
    assert!(
        !out.status.success() && String::from_utf8_lossy(&out.stderr).contains("builds required"),
        "{out:?}"
    );

    fs::write(&config, checkout_config())?;
    let out = create("allowed")?;
    assert!(out.status.success(), "{out:?}");
    fs::write(&config, checkout_config().replace("\"builds\"", "\"*\""))?;
    let out = create("wildcard")?;
    assert!(out.status.success(), "{out:?}");

    board.conn().execute(
        "INSERT INTO instance_home_pins(instance_id,requested,home) VALUES(?1,?2,?2)",
        rusqlite::params![actor, tmp.path().to_str()],
    )?;
    let out = create("pinned")?;
    assert!(
        !out.status.success()
            && String::from_utf8_lossy(&out.stderr).contains("builds grant required"),
        "{out:?}"
    );
    board.finish_turn_run(&turn.id, Some(0), 1, None, None)?;
    Ok(())
}

#[test]
fn named_landing_requires_both_owner_and_live_merge_grant() -> anyhow::Result<()> {
    let (tmp, s) = setup();
    let mut db = s.open_board()?;
    let build = db.create_build_with_owner(
        "active",
        None,
        "main",
        "ab/active",
        "/tmp/active",
        None,
        10,
        Some("shop-lead"),
        None,
    )?;
    let change = db.single_change(&build.id)?;
    for (actor, reason) in [
        ("docs-lead", "assigned Project Lead"),
        ("shop-lead", "merge grant required"),
    ] {
        let turn = db.start_turn_run(None, actor, None, "sh:true", None, None)?;
        db.conn().execute(r#"INSERT INTO turn_bindings(turn_id,home,requested,initial,grants) VALUES(?1,?2,?2,0,'["*"]')"#,rusqlite::params![turn.id,tmp.path().to_str()])?;
        if actor == "shop-lead" {
            db.conn().execute(
                "UPDATE turn_bindings SET grants='[]' WHERE turn_id=?",
                [&turn.id],
            )?;
        }
        for args in [
            vec!["approve", "active", "--waive-verify", "override"],
            vec!["complete", "active", "--force"],
        ] {
            let out = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), tmp.path())
                .env("AB_ACTOR", actor)
                .env("AB_ROLE", actor)
                .env("AB_TURN_ID", &turn.id)
                .arg("merge")
                .args(args)
                .args(["--change", &change.name])
                .output()?;
            assert!(
                !out.status.success() && String::from_utf8_lossy(&out.stderr).contains(reason),
                "{out:?}"
            );
        }
        db.finish_turn_run(&turn.id, Some(0), 1, None, None)?;
    }
    assert_eq!(db.single_change(&build.id)?.landing_state, "active");
    Ok(())
}

#[test]
fn cookbook_automatic_checkout_finishes_on_local_approval() -> anyhow::Result<()> {
    let (tmp, svc) = setup();
    let run = |args: &[&str]| {
        let out = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), tmp.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?} {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let ticket =
        svc.ticket_create_with_options("Single", "test", "ready", None, Default::default())?;
    run(&[
        "build",
        "start",
        &ticket.id,
        "--project-lead",
        "shop-lead",
        "--slug",
        "single",
    ]);
    let db = svc.open_board()?;
    let build = db.get_build_by_slug("single")?.unwrap();
    assert_eq!(build.completion_mode, "automatic");
    let change = db.single_change(&build.id)?;
    assert!(change.owns_worktree);
    let wt = Path::new(&change.worktree_path);
    assert!(wt.is_dir());
    fs::write(wt.join("feature"), "ready")?;
    support::fixture_git(wt, &["add", "feature"]);
    support::fixture_git(
        wt,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.org",
            "commit",
            "-qm",
            "feature",
        ],
    );
    run(&["verify", "--build", "single"]);
    run(&["merge", "approve", "single", "--local"]);
    assert_eq!(db.get_build_by_slug("single")?.unwrap().status, "merged");
    assert!(tmp.path().join("feature").exists());
    assert_eq!(
        db.conn()
            .query_row("SELECT status FROM tickets", [], |r| r.get::<_, String>(0))?,
        "done"
    );
    Ok(())
}

#[test]
fn roster_writer_can_only_edit_assigned_pr() -> anyhow::Result<()> {
    let tmp = checkout();
    let root = tmp.path();
    fs::write(
        root.join("autobuild.toml"),
        format!(
            "{}\n[roles.publisher]\nkind='specialist'\nassignment_only=true\ninstantiable=true\nwrite_access=true\nprompt='Publish changes'\n",
            checkout_config()
        ),
    )?;
    let svc = support::service_for_repo(root.into(), "user".into(), None)?;
    svc.init(false)?;
    let start = |slug: &str| {
        svc.build_start_detailed(
            &svc.ticket_create(slug, "Spec", "ready", None)?.id,
            Some(slug),
            None,
            &autobuild::service::BuildStartOptions {
                project_lead: Some("shop-lead".into()),
                ..Default::default()
            },
        )
    };
    let build = start("store")?.build;
    let other = start("other")?.build;
    let mut db = svc.open_board()?;
    let job = db.enqueue_specialist_job(&build.id, "publisher", None, "publish", true, false)?;
    let turn = db.start_turn_run(
        None,
        "publisher:store",
        Some(&build.id),
        "sh:true",
        None,
        None,
    )?;
    db.conn().execute(
        "UPDATE specialist_jobs SET turn_id=?,status='running' WHERE id=?",
        [&turn.id, &job.id],
    )?;
    let run = |turn: &str, slug: &str, args: &[&str], ok: bool| {
        let out = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), root)
            .current_dir(build.worktree_path.as_ref().unwrap())
            .env("AB_ACTOR", "publisher:store")
            .env("AB_ROLE", "publisher")
            .env("AB_BUILD", "store")
            .env("AB_TURN_ID", turn)
            .args(["build", "update", "--build", slug])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.success(), ok, "{args:?}: {out:?}");
        assert!(
            !String::from_utf8_lossy(&out.stderr).contains("Usage:"),
            "{out:?}"
        );
    };
    let url = "https://example.org/pull/42";
    run(&turn.id, "store", &["--pr", url], true);
    assert_eq!(db.single_change(&build.id)?.pr_url.as_deref(), Some(url));
    run(&turn.id, "store", &["--pr-number", "43"], true);
    for field in [
        &["--status", "active"][..],
        &["--summary", "new"],
        &["--stage", "coding"],
        &["--blocked", "wait"],
        &["--unblock"],
    ] {
        run(&turn.id, "store", field, false);
        run(&turn.id, "store", &[field, &["--clear-pr"]].concat(), false);
    }
    run(&turn.id, "other", &["--pr", url], false);
    run(&turn.id, "store", &["--change", "web", "--clear-pr"], false);
    run("wrong", "store", &["--clear-pr"], false);
    run("", "store", &["--clear-pr"], false);
    assert_eq!(db.single_change(&build.id)?.pr_number, Some(43));
    assert_eq!(db.single_change(&other.id)?.pr_url, None);
    let config = root.join("autobuild.toml");
    let writer = fs::read_to_string(&config)?;
    fs::write(
        &config,
        writer.replace("write_access=true", "write_access=false"),
    )?;
    Service::for_repo(root.into(), "user".into(), None)?;
    run(&turn.id, "store", &["--clear-pr"], false);
    assert_eq!(db.single_change(&build.id)?.pr_number, Some(43));
    fs::write(&config, writer)?;
    run(&turn.id, "store", &["--clear-pr"], true);
    db.finish_turn_run(&turn.id, Some(0), 1, None, None)?;
    run(&turn.id, "store", &["--pr", url], false);
    assert_eq!(db.single_change(&build.id)?.pr_number, None);
    Ok(())
}

#[test]
fn pending_start_requires_assigned_owner_and_turn_grant() -> anyhow::Result<()> {
    let (tmp, svc) = setup();
    let ticket = svc.ticket_create("Rollback", "Spec", "ready", None)?;
    let mut db = svc.open_board()?;
    let attempt = uuid::Uuid::new_v4().to_string();
    db.conn().execute("INSERT INTO start_intents(ticket_id,attempt,token,slug,request,prior_status,phase)
        VALUES(?,?,'setup:failed','planned',json_object('owner','shop-lead'),'ready','rolling_back')",
        [&ticket.id,&attempt])?;
    assert!(svc.pending_start("planned")?.branch.is_none());
    for (actor, grants, ok) in [
        ("docs-lead", r#"["*"]"#, false),
        ("shop-lead", "[]", false),
        ("shop-lead", r#"["builds"]"#, true),
    ] {
        let turn = db.start_turn_run(None, actor, None, "sh:true", None, None)?;
        db.conn().execute("INSERT INTO turn_bindings(turn_id,home,requested,initial,grants) VALUES(?1,?2,?2,0,?3)",
            rusqlite::params![turn.id,tmp.path().to_str(),grants])?;
        for args in [
            &["pending-start", "planned"][..],
            &["dismiss-start", "planned", "--attempt", &attempt],
        ] {
            let out = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), tmp.path())
                .env("AB_ACTOR", actor)
                .env("AB_ROLE", actor)
                .env("AB_TURN_ID", &turn.id)
                .arg("build")
                .args(args)
                .output()?;
            assert_eq!(out.status.success(), ok, "{actor} {out:?}");
            if !ok {
                assert!(
                    String::from_utf8_lossy(&out.stderr).contains("permission denied")
                        && out.stdout.is_empty(),
                    "{out:?}"
                );
            }
        }
        db.finish_turn_run(&turn.id, Some(0), 1, None, None)?;
    }
    assert!(svc.pending_start("planned").is_err());
    Ok(())
}
