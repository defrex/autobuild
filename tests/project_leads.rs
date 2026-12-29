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
fn setup() -> (tempfile::TempDir, Service) {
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
    let s = support::service_for_repo(root.to_owned(), "user".into(), None).unwrap();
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
        assert_eq!(b.list_pending_wakes(Some("docs-lead")).unwrap().len(), 1);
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
