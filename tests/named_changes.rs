//! Product regression tests for the one-change compatibility boundary (ADR 031).
use autobuild::board::{Board, BuildCoordination, NewChange, forge::PrLinkUpdate};
use autobuild::context::CheckoutBinding;
use std::{path::Path, process::Command};

fn checkout(path: &Path) -> CheckoutBinding {
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .arg(path)
            .status()
            .unwrap()
            .success()
    );
    CheckoutBinding::new(path).unwrap()
}
fn coord<'a>(slug: &'a str, home: &'a Path) -> BuildCoordination<'a> {
    BuildCoordination {
        slug,
        lead_home: home,
        ticket_id: None,
        owner: None,
        inherited: None,
        turns_budget: 10,
    }
}
fn change<'a>(name: &'a str, binding: &'a CheckoutBinding) -> NewChange<'a> {
    NewChange {
        name,
        checkout: binding,
        worktree_path: &binding.main_root,
        owns_worktree: false,
        branch: "feature",
        target_branch: "main",
        head_sha: Some("same"),
        integration_change_id: None,
    }
}

#[test]
fn independent_homes_and_no_implicit_selection() -> anyhow::Result<()> {
    let d = tempfile::tempdir()?;
    let home = d.path();
    let a = checkout(&home.join("a"));
    let b = checkout(&home.join("b"));
    let mut db = Board::open_and_init(&home.join("board.db"))?;
    let build = db.create_build_with_changes(coord("team", home), &[])?;
    assert!(build.worktree_path.is_none());
    assert!(db.single_change(&build.id).is_err());
    let job = db.enqueue_specialist_job(&build.id, "tester", None, "read", false, false)?;
    let instance = db.instance(&format!("tester:{}", job.id))?.unwrap();
    assert_eq!(Path::new(&instance.home), home);
    assert!(
        db.enqueue_specialist_job(&build.id, "coder", None, "write", true, false)
            .is_err()
    );
    let first = db.add_change(&build.id, change("web", &b))?;
    assert_eq!(db.single_change(&build.id)?.id, first.id);
    let read = db.enqueue_specialist_job(&build.id, "reviewer", None, "read", false, false)?;
    assert_eq!(
        Path::new(&db.instance(&format!("reviewer:{}", read.id))?.unwrap().home),
        b.main_root
    );
    let receipt =
        db.record_verify_receipt(&build.id, "r1", "same", "tree", true, true, &[], "log")?;
    assert_eq!(receipt.change_id, first.id);
    let second = db.add_change(&build.id, change("api", &a))?;
    assert_eq!(db.list_changes(&build.id)?[0].id, second.id);
    assert_eq!(Path::new(&db.instance("lead:team")?.unwrap().home), home);
    assert!(
        db.conn()
            .execute("UPDATE instances SET home='x' WHERE id='lead:team'", [])
            .is_err()
    );
    assert!(
        db.enqueue_specialist_job(&build.id, "coder", None, "write", true, false)
            .is_err()
    );
    assert!(
        !db.conn()
            .prepare("SELECT 1 FROM specialist_jobs WHERE write_access")?
            .exists([])?
    );
    assert!(
        db.record_verify_receipt(&build.id, "r2", "same", "tree", true, true, &[], "log")
            .is_err()
    );
    assert!(db.get_receipt("r2")?.is_none());
    assert!(
        db.latest_clean_passing_receipt(&build.id, "same", "tree")
            .is_err()
    );
    assert!(db.set_build_pr("team", PrLinkUpdate::Clear).is_err());
    assert!(db.abort_build("team", "user", None).is_err());
    let updated = db.update_build_fields("team", None, Some("planning"), None, None, None)?;
    assert!(updated.branch.is_none() && updated.verify_status.is_none());
    db.post_message("team", None, "user", "hello", &[])?;
    assert!(db.conn().prepare("SELECT 1 FROM board_events WHERE source='message' AND build_id=? AND json_type(payload_json,'$.build.branch')='null'")?.exists([&build.id])?);
    db.update_change_head(&second, "different")?;
    assert_eq!(
        db.get_change(&build.id, "web")?
            .unwrap()
            .head_sha
            .as_deref(),
        Some("same")
    );
    assert!(
        db.conn()
            .execute(
                "UPDATE changes SET verify_receipt_id='r1' WHERE id=?",
                [&second.id]
            )
            .is_err()
    );
    assert!(
        db.conn()
            .execute("DELETE FROM verify_receipts WHERE id='r1'", [])
            .is_err()
    );
    assert!(
        db.conn()
            .execute(
                "UPDATE changes SET integration_change_id=? WHERE id=?",
                [&first.id, &second.id]
            )
            .is_err()
    );
    assert!(
        db.create_build_with_changes(coord("bad", home), &[change("web", &b), change("web", &a)])
            .is_err()
    );
    assert!(db.get_build_by_slug("bad")?.is_none());
    assert!(
        db.create_build_with_changes(coord("other", home), &[change("web", &a)])
            .is_err()
    );
    let other_repo = checkout(&home.join("other"));
    let other =
        db.create_build_with_changes(coord("other", home), &[change("web", &other_repo)])?;
    assert!(
        db.latest_clean_passing_receipt(&other.id, "same", "tree")?
            .is_none()
    );
    db.enqueue_specialist_job(&other.id, "coder", None, "write", true, false)?;
    assert!(
        db.add_change(&other.id, change("api", &checkout(&home.join("available"))))
            .is_err()
    );
    Ok(())
}

#[test]
fn event_and_receipt_keys_are_change_scoped() -> anyhow::Result<()> {
    let d = tempfile::tempdir()?;
    let home = d.path();
    let a = checkout(&home.join("a"));
    let b = checkout(&home.join("b"));
    let mut db = Board::open_and_init(&home.join("board.db"))?;
    for (slug, repo) in [("first", &a), ("second", &b)] {
        let build = db.create_build_with_changes(coord(slug, home), &[change("web", repo)])?;
        let c = db.single_change(&build.id)?;
        db.set_build_pr(
            slug,
            PrLinkUpdate::Set {
                number: Some(1),
                url: None,
            },
        )?;
        assert!(!db.forge_event_seen(&c.id, "review:1")?);
        db.record_forge_event_and_post(None, "review:1", &build.id, &[])?;
        assert!(db.forge_event_seen(&c.id, "review:1")?);
        db.record_verify_receipt(&build.id, slug, "same", "tree", true, true, &[], "log")?;
        assert_eq!(
            db.latest_clean_passing_receipt(&build.id, "same", "tree")?
                .unwrap()
                .id,
            slug
        );
    }
    assert!(autobuild::forge::router::match_build(&db, None, Some(1), "feature", false)?.is_none());
    db.conn()
        .execute("DELETE FROM builds WHERE slug='first'", [])?;
    assert!(db.get_receipt("first")?.is_none());
    assert!(db.get_receipt("second")?.is_some());
    Ok(())
}

#[test]
fn service_keeps_external_worktrees_and_rolls_back_mixed_updates() -> anyhow::Result<()> {
    use autobuild::service::{PrLinkArg, Service};
    let d = tempfile::tempdir()?;
    let home = d.path();
    let binding = checkout(home);
    std::fs::write(
        home.join("autobuild.toml"),
        "base_branch='main'\n[verify]\ncommands=['true']\n",
    )?;
    let svc = Service::for_repo(home.to_owned(), "director".into(), None)?;
    let mut db = svc.open_board()?;
    db.create_build_with_changes(coord("empty", home), &[])?;
    assert!(svc.verify_build(Some("empty")).is_err());
    assert!(!home.join(".autobuild/artifacts/verify").exists());
    assert!(svc.build_abort("empty", None)?.warnings.is_empty());
    let external =
        db.create_build_with_changes(coord("outside", home), &[change("a", &binding)])?;
    db.conn().execute_batch("CREATE TRIGGER fail_stage BEFORE UPDATE OF stage ON builds WHEN NEW.stage='bad' BEGIN SELECT RAISE(ABORT,'stage fault'); END;")?;
    let err = svc
        .build_update_detailed(
            Some("outside"),
            None,
            Some("bad"),
            None,
            None,
            Some(PrLinkArg::Set {
                number: Some(7),
                url: None,
            }),
        )
        .unwrap_err();
    assert!(format!("{err:#}").contains("stage fault"));
    assert_eq!(db.single_change(&external.id)?.pr_number, None);
    let out = svc.build_abort("outside", None)?;
    assert!(!out.branch_deleted && !out.worktree_removed && out.warnings.is_empty());
    let landed = db.create_build_with_changes(coord("land", home), &[change("a", &binding)])?;
    svc.merge_complete("land", true)?;
    assert_eq!(db.get_build_by_slug("land")?.unwrap().status, "active");
    assert_eq!(db.single_change(&landed.id)?.landing_state, "merged");
    assert!(db.list_incomplete_finalizations(false)?.is_empty());
    assert_eq!(
        db.get_build_finalization(&landed.id)?
            .unwrap()
            .cleanup_result
            .as_deref(),
        Some("external")
    );
    assert!(home.join(".git").is_dir());
    Ok(())
}

#[test]
fn writer_and_second_change_cannot_both_win() -> anyhow::Result<()> {
    let d = tempfile::tempdir()?;
    let home = d.path();
    let a = checkout(&home.join("a"));
    let b = checkout(&home.join("b"));
    let path = home.join("board.db");
    let mut db = Board::open_and_init(&path)?;
    let id = db
        .create_build_with_changes(coord("race", home), &[change("a", &a)])?
        .id;
    let mut other = Board::open_and_init(&path)?;
    let gate = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            gate.wait();
            other.enqueue_specialist_job(&id, "coder", None, "write", true, false)
        });
        gate.wait();
        let addition = db.add_change(&id, change("b", &b));
        assert_ne!(writer.join().unwrap().is_ok(), addition.is_ok());
    });
    assert!(!db.conn().prepare("SELECT 1 FROM specialist_jobs j JOIN build_compat b ON j.build_id=b.id WHERE j.write_access AND b.change_count!=1")?.exists([])?);
    Ok(())
}

#[test]
fn upgrade_split_board_backfills_mode_once_and_replaces_event_triggers() -> anyhow::Result<()> {
    let d = tempfile::tempdir()?;
    let home = d.path();
    let path = home.join("board.db");
    let binding = checkout(&home.join("api"));
    let mut db = Board::open_and_init(&path)?;
    let team = db.create_build_with_changes(coord("team", home), &[])?;
    db.create_build_with_changes(coord("single", home), &[change("api", &binding)])?;
    db.conn().execute_batch("DROP TRIGGER completion_immutable;
        DROP TRIGGER trg_board_events_messages_v4;
        DROP TRIGGER trg_board_events_builds_update_v4;
        DROP TRIGGER trg_board_events_builds_insert_v4;
        DROP TRIGGER trg_board_events_briefing_v4;
        DROP TABLE start_intents;
        ALTER TABLE builds DROP COLUMN completion_mode;
        CREATE TRIGGER trg_board_events_builds_update_v3 AFTER UPDATE ON builds BEGIN SELECT raise(ABORT,'old event'); END;")?;
    drop(db);
    let mut db = Board::open_and_init(&path)?;
    assert_eq!(
        db.get_build_by_slug("single")?.unwrap().completion_mode,
        "automatic"
    );
    assert_eq!(
        db.get_build_by_slug("team")?.unwrap().completion_mode,
        "explicit"
    );
    assert!(
        !db.conn()
            .prepare("SELECT 1 FROM sqlite_schema WHERE name GLOB 'trg_board_events_*_v3'")?
            .exists([])?
    );
    assert!(
        db.conn()
            .execute(
                "UPDATE builds SET completion_mode='automatic' WHERE slug='team'",
                []
            )
            .is_err()
    );
    assert!(db.add_change(&team.id, change("api", &binding)).is_err());
    db.add_change(&team.id, change("api", &checkout(&home.join("second"))))?;
    drop(db);
    let mut db = Board::open_and_init(&path)?;
    let updated = db.update_build_fields("team", None, Some("research"), None, None, None)?;
    assert_eq!(updated.change_count, 1);
    assert_eq!(updated.completion_mode, "explicit");
    assert!(db.conn().prepare("SELECT 1 FROM board_events WHERE build_id=? AND json_extract(payload_json,'$.build.change_count')=1 AND json_extract(payload_json,'$.build.completion_mode')='explicit'")?.exists([team.id])?);
    Ok(())
}

#[test]
fn v3_upgrade_retains_deleted_history_without_inventing_a_base() -> anyhow::Result<()> {
    let d = tempfile::tempdir()?;
    let path = d.path().join("board.db");
    let binding = checkout(&d.path().join("old"));
    let mut board = Board::open_and_init(&path)?;
    board.create_build_with_changes(coord("old", d.path()), &[change("old", &binding)])?;
    board.abort_build("old", "user", None)?;
    board.conn().execute_batch("DROP TABLE change_origins; DROP TABLE change_intents; DROP TABLE change_history; DROP TRIGGER guard_builds_INSERT;
 CREATE TRIGGER guard_builds_INSERT BEFORE INSERT ON builds BEGIN SELECT ab_change_writer_v3(); END;")?;
    drop(board);
    std::fs::remove_dir_all(&binding.main_root)?;
    let board = Board::open_and_init(&path)?;
    assert!(board.conn().prepare("SELECT 1 FROM change_origins WHERE base IS NULL AND base_sha IS NULL AND physical_path=?")?.exists([binding.main_root.to_str()])?);
    let old = rusqlite::Connection::open(&path)?;
    old.create_scalar_function(
        "ab_change_writer_v3",
        0,
        rusqlite::functions::FunctionFlags::SQLITE_INNOCUOUS,
        |_| Ok(1),
    )?;
    assert!(
        old.execute("UPDATE changes SET head_sha='fake'", [])
            .unwrap_err()
            .to_string()
            .contains("ab_change_writer_v6")
    );
    // Replay the v3 migrator's guard removal and channel backfill. Even a
    // zero-row backfill must fail at prepare time and roll back the DDL.
    {
        let tx = old.unchecked_transaction()?;
        tx.execute_batch(
            "DROP TRIGGER guard_build_channels_INSERT; DROP TRIGGER guard_builds_INSERT;",
        )?;
        let err = tx
            .execute_batch(
                "INSERT INTO build_channels SELECT build_id,id FROM channels
          WHERE kind='build' AND build_id IS NOT NULL
          AND NOT EXISTS(SELECT 1 FROM build_channels WHERE build_id=channels.build_id);",
            )
            .unwrap_err();
        assert!(err.to_string().contains("ab_change_writer_v6"), "{err}");
    }
    assert_eq!(old.query_row("SELECT count(*) FROM sqlite_schema WHERE name IN ('guard_builds_INSERT','guard_build_channels_INSERT')",[],|r|r.get::<_,i64>(0))?,2);
    Ok(())
}

#[test]
fn incomplete_finalization_blocks_reuse_until_settled() -> anyhow::Result<()> {
    use autobuild::board::finalize::FinalizeCommit;
    let d = tempfile::tempdir()?;
    let home = d.path();
    let binding = checkout(&home.join("repo"));
    let mut board = Board::open_and_init(&home.join("board.db"))?;
    // Only automatic singletons schedule asynchronous cleanup.
    let old = board.create_build(
        "old",
        None,
        "main",
        "feature",
        binding.main_root.to_str().unwrap(),
        None,
        10,
    )?;
    let next = board.create_build_with_changes(coord("next", home), &[])?;
    board.commit_build_finalization(
        None,
        &FinalizeCommit::local_merge(&old.id, "director", "sha"),
    )?;
    assert!(
        board
            .get_build_finalization(&old.id)?
            .unwrap()
            .completed_at
            .is_none()
    );
    assert!(
        board
            .add_change(&next.id, change("second", &binding))
            .unwrap_err()
            .to_string()
            .contains("already taken")
    );
    assert_eq!(
        board
            .conn()
            .execute("UPDATE build_finalizations SET completed_at='done'", [])?,
        1
    );
    board.add_change(&next.id, change("second", &binding))?;
    Ok(())
}

#[test]
fn selected_jobs_race_and_retry_only_within_their_change() -> anyhow::Result<()> {
    use autobuild::board::{lifecycle::RetryMode, specialists::Selection};
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let path = root.join("board.db");
    let a = checkout(&root.join("api"));
    let b = checkout(&root.join("web"));
    let mut board = Board::open_and_init(&path)?;
    let build = board
        .create_build_with_changes(coord("shop", root), &[change("api", &a), change("web", &b)])?;
    let enqueue = |board: &mut Board, name: &str, prev: Option<&str>, home: Option<&Path>| {
        board.enqueue_selected(
            &build.id,
            "coder",
            None,
            "edit",
            true,
            prev.is_some(),
            prev.map(|id| (id, RetryMode::FreshContinuation)),
            false,
            None,
            Selection {
                name: Some(name),
                dir: home,
                ..Default::default()
            },
        )
    };
    let race = |prev: Option<&str>| {
        let barrier = std::sync::Barrier::new(2);
        let worker = || {
            let mut b = Board::open(&path).unwrap();
            barrier.wait();
            enqueue(&mut b, "api", prev, None)
        };
        std::thread::scope(|s| {
            let peer = s.spawn(worker);
            let mut jobs = [worker(), peer.join().unwrap()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>();
            assert_eq!(jobs.len(), 1);
            jobs.pop().unwrap()
        })
    };
    let first = race(None);
    board.conn().execute(
        "UPDATE specialist_jobs SET status='interrupted' WHERE id=?",
        [&first.id],
    )?;
    let peer = enqueue(&mut board, "web", None, None)?;
    assert_ne!(peer.instance_id, first.instance_id);
    assert!(enqueue(&mut board, "api", Some(&first.id), Some(root)).is_err());
    assert!(enqueue(&mut board, "web", Some(&first.id), None).is_err());
    let retry = race(Some(&first.id));
    assert_eq!(retry.instance_id, first.instance_id);
    assert_eq!(retry.change_id, first.change_id);
    assert!(
        board
            .conn()
            .execute(
                "UPDATE specialist_jobs SET change_id=? WHERE id=?",
                rusqlite::params![peer.change_id, retry.id]
            )
            .is_err()
    );
    assert_eq!(
        board.job_target(&retry.id)?.instance.home,
        a.main_root.to_str().unwrap()
    );
    Ok(())
}

#[test]
fn upgrade_pins_existing_lineage_without_retargeting_after_addition() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let path = root.join("board.db");
    let mut board = Board::open_and_init(&path)?;
    let api = checkout(&root.join("api"));
    let web = checkout(&root.join("web"));
    let build = board.create_build_with_changes(coord("shop", root), &[change("api", &api)])?;
    let first = board.enqueue_specialist_job(&build.id, "tester", None, "inspect", false, false)?;
    board.conn().execute(
        "UPDATE specialist_jobs SET status='interrupted' WHERE id=?",
        [&first.id],
    )?;
    let next = board.enqueue_specialist_job_with_lineage(
        &build.id,
        "tester",
        None,
        "inspect",
        false,
        false,
        Some((
            &first.id,
            autobuild::board::lifecycle::RetryMode::FreshContinuation,
        )),
        false,
        None,
    )?;
    board.add_change(&build.id, change("web", &web))?;
    let past = checkout(&root.join("past"));
    let finished =
        board.create_build_with_changes(coord("past", root), &[change("past", &past)])?;
    let history = board.enqueue_specialist_job(&finished.id, "coder", None, "old", true, false)?;
    board.conn().execute(
        "UPDATE specialist_jobs SET status='interrupted' WHERE id=?",
        [&history.id],
    )?;
    board.conn().execute(
        "UPDATE builds SET status='aborted' WHERE id=?",
        [&finished.id],
    )?;
    std::fs::remove_dir_all(&past.main_root)?;

    // Keep an existing home pin alongside the unpinned tester lineage.
    let existing =
        board.enqueue_specialist_job(&build.id, "planner", None, "plan", false, false)?;
    board
        .conn()
        .execute_batch(include_str!("fixtures/specialists_v4.sql"))?;
    for trigger in ["instance_job", "instance_job_turn"] {
        assert!(
            board
                .conn()
                .prepare("SELECT 1 FROM sqlite_schema WHERE type='trigger' AND name=?")?
                .exists([trigger])?
        );
    }
    drop(board);
    let mut board = Board::open_and_init(&path)?;
    assert!(board.job_target(&history.id)?.resource.is_none());
    assert!(
        board
            .conn()
            .prepare("SELECT 1 FROM instance_home_pins WHERE instance_id=?")?
            .exists([existing.instance_id])?
    );
    let writer = board.enqueue_selected(
        &build.id,
        "coder",
        None,
        "edit",
        true,
        false,
        None,
        false,
        None,
        autobuild::board::specialists::Selection {
            name: Some("web"),
            dir: Some(root),
            ..Default::default()
        },
    )?;
    let target = board.job_target(&writer.id)?;
    assert_eq!(target.change.unwrap().name, "web");
    assert_eq!(Path::new(&target.instance.home), root);
    let err = board
        .conn()
        .execute(
            "UPDATE specialist_jobs SET turn_id='wrong' WHERE id=?",
            [&writer.id],
        )
        .unwrap_err();
    assert!(
        err.to_string().contains("mismatched specialist turn"),
        "{err}"
    );
    board
        .conn()
        .execute_batch(include_str!("../src/board/instances.sql"))?;
    for id in [&first.id, &next.id] {
        let target = board.job_target(id)?;
        assert_eq!(target.change.unwrap().name, "api");
        assert_eq!(target.instance.id, first.instance_id);
        assert!(target.resource.is_some());
    }
    let old = rusqlite::Connection::open(&path)?;
    old.create_scalar_function(
        "ab_change_writer_v5",
        0,
        rusqlite::functions::FunctionFlags::SQLITE_INNOCUOUS,
        |_| Ok(1),
    )?;
    assert!(
        old.execute("UPDATE specialist_jobs SET status='failed'", [])
            .unwrap_err()
            .to_string()
            .contains("ab_change_writer_v6")
    );
    Ok(())
}

mod support;

#[test]
fn profile_verification_binds_identical_heads_and_keeps_artifacts_in_state() -> anyhow::Result<()> {
    use serde_json::Value;
    use std::fs;
    use support::{fixture_git, sanitized_command};
    let d = tempfile::tempdir()?;
    let root = d.path();
    let api = root.join("api");
    let web = root.join("web");
    fs::create_dir(&api)?;
    fixture_git(&api, &["init", "-q", "-b", "main"]);
    fixture_git(
        &api,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.org",
            "commit",
            "-qm",
            "initial",
            "--allow-empty",
        ],
    );
    fixture_git(root, &["clone", "-q", "api", "web"]);
    for path in [&api, &web] {
        fixture_git(path, &["switch", "-qc", "feature"]);
    }
    let profile = root.join("profile.toml");
    fs::write(
        &profile,
        r#"profile_version=1
state_dir='state'
[checkouts]
api='api'
web='web'
[inline]
role_version=1
[inline.roles.owner]
kind='project-lead'
home='.'
[inline.roles.lead]
kind='build-lead'
assignment_only=true
instantiable=true
runner='claude'
prompt='Coordinate'
[inline.repos.api]
base_branch='main'
[inline.repos.api.verify]
commands=['echo api-sentinel; test "$AB_REPO" = api && test "$PWD" = "$AB_HOME" && test "$AB_REPO_ROOT" = "$(cd "$AB_BOARD_STATE/../api" && pwd)" && test "$AB_BUILD_BRANCH" = "$(git branch --show-current)" && test "$AB_TARGET_BRANCH" = main && test "$AB_BUILD" = shop']
[inline.repos.web]
base_branch='main'
[inline.repos.web.verify]
commands=['echo web-sentinel; exit 12']
"#,
    )?;
    let mut ctx = autobuild::context::RuntimeContext::profile(&profile)?;
    drop(ctx.admit(&[])?);
    let mut db = ctx.open_existing()?;
    let mut setup = coord("shop", root);
    setup.owner = Some("owner");
    let b = db.create_build_with_changes(
        setup,
        &[
            change("api", &ctx.identity.checkouts["api"]),
            change("web", &ctx.identity.checkouts["web"]),
        ],
    )?;
    let run = |args: &[&str], success: bool| {
        let out = sanitized_command(env!("CARGO_BIN_EXE_ab"))
            .current_dir(root)
            .arg("--profile")
            .arg(&profile)
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.success(), success, "{args:?} {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    run(&["build", "pending-start", "shop"], false);
    run(
        &["build", "dismiss-start", "shop", "--attempt", "unknown"],
        false,
    );
    run(&["verify", "--build", "shop"], false);
    run(&["verify", "--build", "shop", "--change", "unknown"], false);
    run(
        &[
            "--repo", "web", "verify", "--build", "shop", "--change", "api",
        ],
        false,
    );
    assert!(!root.join("state/artifacts/verify").exists());
    assert!(run(&["verify", "--build", "shop", "--change", "api"], true).contains("PASSED"));
    let verify = |name: &str, ok| -> Value {
        serde_json::from_str(&run(
            &["--json", "verify", "--build", "shop", "--change", name],
            ok,
        ))
        .unwrap()
    };
    let external = sanitized_command(env!("CARGO_BIN_EXE_ab"))
        .current_dir(&api)
        .env("AB_ACTOR", "external:assistant")
        .arg("--profile")
        .arg(&profile)
        .args(["verify", "--change", "api"])
        .output()?;
    assert!(external.status.success(), "{external:?}");
    let a = verify("api", true);
    let w = verify("web", false);
    assert_eq!(a["commit_sha"], w["commit_sha"]);
    assert_eq!(a["tree_sha"], w["tree_sha"]);
    assert_ne!(a["repository_id"], w["repository_id"]);
    assert_eq!(w["passed"], false);
    let list = || -> Value {
        serde_json::from_str(&run(
            &["--json", "worktree", "list", "--build", "shop"],
            true,
        ))
        .unwrap()
    };
    let entries = list();
    for (index, r, path, other) in [(0, &a, &api, "web"), (1, &w, &web, "api")] {
        let id = r["id"].as_str().unwrap();
        let name = r["repo"].as_str().unwrap();
        let log = root.join(format!("state/artifacts/verify/{id}.log"));
        assert_eq!(r["log_path"], format!("verify/{id}.log"));
        assert_eq!(r["log_file"], log.to_str().unwrap());
        let body = fs::read_to_string(&log)?;
        assert!(
            body.contains(&format!("{name}-sentinel"))
                && !body.contains(&format!("{other}-sentinel"))
        );
        assert_eq!(fixture_git(path, &["status", "--porcelain"]), "");
        assert!(!path.join(".autobuild").exists());
        assert!(
            db.read_messages(Some("shop"), None, None, 50)?
                .iter()
                .any(|m| m.body.contains(log.to_str().unwrap())
                    && m.attachments.iter().any(|a| a.reference == id))
        );
        let evidence = &entries["changes"][index]["evidence"];
        assert_eq!(evidence["receipt_id"], id);
        assert_eq!(evidence["integrity"], "valid");
        assert_eq!(evidence["stale"], false);
        let c = db.get_change(&b.id, name)?.unwrap();
        let receipt = ctx.open_existing()?.get_receipt(id)?.unwrap();
        let (lines, _, error) =
            autobuild::tui::data::read_receipt_log_excerpt(&ctx.identity.state, &receipt.log_path);
        assert_eq!(error, None);
        assert!(
            lines
                .iter()
                .any(|line| line.contains(&format!("{name}-sentinel")))
        );
        assert_eq!(
            db.latest_clean_passing_for(&c, &receipt.commit_sha, &receipt.tree_sha)?
                .is_some(),
            index == 0
        );
    }
    fixture_git(
        &api,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.org",
            "commit",
            "-qm",
            "same tree",
            "--allow-empty",
        ],
    );
    assert_eq!(list()["changes"][0]["evidence"]["stale"], true);
    db.conn().execute(
        "UPDATE verify_receipts SET passed=1 WHERE id=?",
        [w["id"].as_str()],
    )?;
    assert_eq!(list()["changes"][1]["evidence"]["integrity"], "invalid");
    let inspected = db.inspect_build(&b, true)?;
    assert_eq!(inspected["changes"][1]["verify_status"], "invalid");
    assert_eq!(inspected["changes"][0]["verify_status"], "stale");
    assert_eq!(inspected["delivery"]["landed"], 0);
    assert_eq!(list()["changes"][0]["evidence"]["integrity"], "valid");
    fixture_git(
        &api,
        &["worktree", "add", "-qb", "mobile", "../mobile", "feature"],
    );
    let mobile = root.join("mobile");
    let same = db.add_change(
        &b.id,
        NewChange {
            worktree_path: &mobile,
            branch: "mobile",
            ..change("mobile", &ctx.identity.checkouts["api"])
        },
    )?;
    let m = verify("mobile", true);
    assert_eq!(m["repository_id"], a["repository_id"]);
    assert_eq!(m["change_id"], same.id);
    let current = db.get_change(&b.id, "api")?.unwrap();
    assert_eq!(current.verify_receipt_id.as_deref(), a["id"].as_str());
    assert!(
        db.latest_clean_passing_for(
            &current,
            m["commit_sha"].as_str().unwrap(),
            m["tree_sha"].as_str().unwrap()
        )?
        .is_none()
    );
    db.conn().execute(
        "DELETE FROM evidence WHERE kind='receipt' AND subject=?",
        [m["id"].as_str()],
    )?;
    assert!(
        ctx.open_existing()?
            .get_receipt(m["id"].as_str().unwrap())
            .is_err()
    );
    run(&["merge", "approve", "shop"], false);
    run(
        &["build", "update", "--build", "shop", "--change", "api"],
        false,
    );
    run(
        &[
            "--repo", "web", "merge", "complete", "shop", "--change", "api", "--force",
        ],
        false,
    );
    for name in ["api", "web"] {
        run(
            &[
                "build",
                "update",
                "--build",
                "shop",
                "--change",
                name,
                "--pr-number",
                "42",
            ],
            true,
        );
    }
    run(&["merge", "approve", "shop", "--change", "web"], false);
    run(&["merge", "approve", "shop", "--change", "mobile"], false);
    run(
        &[
            "build",
            "update",
            "--build",
            "shop",
            "--change",
            "mobile",
            "--pr-number",
            "42",
        ],
        false,
    );
    let fresh = verify("api", true);
    let target_key = |repo: &str| format!("target:{}:{repo}:main", repo.len());
    let api_key = target_key(&current.repository_id);
    let web_key = target_key(w["repository_id"].as_str().unwrap());
    assert!(db.acquire_lease(&api_key, "other-build", 60)?);
    run(&["merge", "approve", "shop", "--change", "api"], false);
    assert_eq!(
        db.get_active_lease(&api_key)?.unwrap().holder,
        "other-build"
    );
    db.release_lease(&api_key, Some("other-build"))?;
    assert!(db.acquire_lease(&web_key, "independent-build", 60)?);
    let approve = || -> Value {
        serde_json::from_str(&run(
            &["--json", "merge", "approve", "shop", "--change", "api"],
            true,
        ))
        .unwrap()
    };
    let first = approve();
    assert_eq!(
        db.get_active_lease(&web_key)?.unwrap().holder,
        "independent-build"
    );
    db.release_lease(&web_key, Some("independent-build"))?;
    assert_eq!(first["receipt_id"], fresh["id"]);
    assert_eq!(first["change_id"], a["change_id"]);
    assert_eq!(first["landing_state"], "merged");
    assert_eq!(approve()["outcome"], "already_merged");
    assert_eq!(
        db.get_change(&b.id, "web")?.unwrap().landing_state,
        "active"
    );
    assert_eq!(db.get_change(&b.id, "web")?.unwrap().pr_number, Some(42));
    assert_eq!(
        fixture_git(&api, &["rev-parse", "main"]).trim(),
        fresh["commit_sha"]
    );
    assert_eq!(
        fixture_git(&web, &["rev-parse", "main"]).trim(),
        w["commit_sha"]
    );
    run(
        &["merge", "complete", "shop", "--change", "web", "--force"],
        true,
    );
    run(
        &["merge", "complete", "shop", "--change", "mobile", "--force"],
        true,
    );
    assert_eq!(db.get_build_by_slug("shop")?.unwrap().status, "active");
    assert!(db.get_build_finalization(&b.id)?.is_none());
    assert!(db.list_incomplete_finalizations(false)?.is_empty());
    assert_eq!(db.conn().query_row("SELECT count(*) FROM build_finalizations WHERE build_id=? AND cleanup_state='not_applicable'",[&b.id],|r|r.get::<_,i64>(0))?,3);
    fs::remove_file(root.join("state/evidence.key"))?;
    assert_eq!(list()["changes"][0]["evidence"]["integrity"], "invalid");
    run(&["verify", "--change", "api", "--build", "shop"], false);
    assert!(!root.join("state/evidence.key").exists());
    Ok(())
}

#[test]
fn verification_respects_live_specialist_assignments() -> anyhow::Result<()> {
    use autobuild::service::Service;
    use support::{fixture_git, sanitized_command};
    let d = tempfile::tempdir()?;
    let root = d.path();
    let binding = checkout(root);

    std::fs::write(
        root.join("autobuild.toml"),
        "base_branch='main'\n[verify]\ncommands=['true']\n",
    )?;
    std::fs::write(root.join(".gitignore"), ".autobuild/\n")?;
    fixture_git(root, &["add", "."]);
    fixture_git(
        root,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.org",
            "commit",
            "-qm",
            "init",
        ],
    );
    fixture_git(root, &["branch", "-M", "main"]);
    fixture_git(root, &["switch", "-qc", "feature"]);
    let mut db = Service::for_repo(root.into(), "director".into(), None)?.open_board()?;
    let b = db.create_build_with_changes(coord("shop", root), &[change("api", &binding)])?;
    db.create_build_with_changes(coord("other", root), &[])?;
    let launch =
        |db: &mut Board, role: &str, write, name: Option<&str>| -> anyhow::Result<String> {
            let job = db.enqueue_selected(
                &b.id,
                role,
                None,
                "verify",
                write,
                false,
                None,
                false,
                None,
                autobuild::board::specialists::Selection {
                    name,
                    dir: name.map(|_| root),
                    ..Default::default()
                },
            )?;
            let turn = db.start_turn_run(
                None,
                &format!("{role}:shop"),
                Some(&b.id),
                "sh:true",
                None,
                None,
            )?;
            db.conn().execute(
                "UPDATE specialist_jobs SET turn_id=?,status='running' WHERE id=?",
                [&turn.id, &job.id],
            )?;
            Ok(turn.id)
        };
    let run = |role: &str, turn: &str, args: &[&str], error: Option<&str>| {
        let out = sanitized_command(env!("CARGO_BIN_EXE_ab"))
            .current_dir(root)
            .env("AB_ACTOR", format!("{role}:shop"))
            .env("AB_ROLE", role)
            .env("AB_TURN_ID", turn)
            .arg("verify")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.success(), error.is_none(), "{out:?}");
        if let Some(message) = error {
            assert!(
                String::from_utf8_lossy(&out.stderr).contains(message),
                "{out:?}"
            );
        }
    };
    let counts = |db: &Board| -> anyhow::Result<(usize, usize)> {
        let logs = root.join(".autobuild/artifacts/verify");
        Ok((
            if logs.exists() {
                logs.read_dir()?.count()
            } else {
                0
            },
            db.conn()
                .query_row("SELECT count(*) FROM verify_receipts", [], |r| r.get(0))?,
        ))
    };
    let writer = launch(&mut db, "coder", true, None)?;
    run(
        "coder",
        &writer,
        &["--change", "web"],
        Some("conflicting assigned change"),
    );
    run(
        "coder",
        &writer,
        &["--build", "other"],
        Some("another Build"),
    );
    let lead = db.start_turn_run(None, "lead:shop", Some(&b.id), "sh:true", None, None)?;
    run(
        "lead",
        &lead.id,
        &["--build", "other"],
        Some("another Build"),
    );
    assert_eq!(counts(&db)?, (0, 0));
    run("coder", &writer, &[], None);
    assert!(db.single_change(&b.id)?.verify_receipt_id.is_some());
    db.finish_turn_run(&writer, Some(0), 1, None, None)?;
    run("coder", &writer, &[], Some("permission denied"));
    db.conn().execute(
        "UPDATE specialist_jobs SET status='completed' WHERE turn_id=?",
        [&writer],
    )?;
    let web = root.join(".autobuild/web");
    autobuild::git::create_worktree(root, "main", "web", &web)?;
    db.add_change(
        &b.id,
        NewChange {
            worktree_path: &web,
            branch: "web",
            ..change("web", &binding)
        },
    )?;
    let assigned = launch(&mut db, "coder", true, Some("api"))?;
    for (args, success) in [
        (
            vec!["build", "update", "--change", "api", "--pr-number", "42"],
            true,
        ),
        (
            vec!["build", "update", "--change", "web", "--pr-number", "43"],
            false,
        ),
        (
            vec![
                "build",
                "update",
                "--change",
                "api",
                "--pr",
                "https://example.org/pull/44",
                "--status",
                "active",
            ],
            false,
        ),
        (
            vec![
                "merge",
                "approve",
                "shop",
                "--change",
                "api",
                "--waive-verify",
                "override",
            ],
            false,
        ),
        (
            vec!["merge", "complete", "shop", "--change", "api", "--force"],
            false,
        ),
    ] {
        let out = sanitized_command(env!("CARGO_BIN_EXE_ab"))
            .current_dir(root)
            .env("AB_ACTOR", "coder:shop")
            .env("AB_ROLE", "coder")
            .env("AB_BUILD", "shop")
            .env("AB_TURN_ID", &assigned)
            .args(&args)
            .output()?;
        assert_eq!(out.status.success(), success, "{args:?}: {out:?}");
        assert!(
            !String::from_utf8_lossy(&out.stderr).contains("Usage:"),
            "{out:?}"
        );
    }
    assert_eq!(db.get_change(&b.id, "api")?.unwrap().pr_number, Some(42));
    assert_eq!(db.get_change(&b.id, "web")?.unwrap().pr_number, None);
    db.finish_turn_run(&assigned, Some(0), 1, None, None)?;
    db.conn().execute(
        "UPDATE specialist_jobs SET status='completed' WHERE turn_id=?",
        [&assigned],
    )?;
    let reader = launch(&mut db, "tester", false, None)?;
    run("tester", &reader, &[], Some("--change NAME"));
    assert_eq!(counts(&db)?, (1, 1));
    run("tester", &reader, &["--change", "web"], None);
    assert!(
        db.get_change(&b.id, "web")?
            .unwrap()
            .verify_receipt_id
            .is_some()
    );
    assert_eq!(counts(&db)?, (2, 2));
    let previous = db.get_change(&b.id, "web")?.unwrap().verify_receipt_id;
    let selected = launch(&mut db, "reviewer", false, Some("web"))?;
    run(
        "reviewer",
        &selected,
        &["--change", "api"],
        Some("conflicting assigned change"),
    );
    assert_eq!(counts(&db)?, (2, 2));
    run("reviewer", &selected, &[], None);
    assert_ne!(
        db.get_change(&b.id, "web")?.unwrap().verify_receipt_id,
        previous
    );
    Ok(())
}

#[test]
fn unsigned_v5_upgrade_keeps_specialist_binding_and_receipt() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let path = root.join("board.db");
    let api = checkout(&root.join("api"));
    let mut board = Board::open_and_init(&path)?;
    let build = board.create_build_with_changes(coord("shop", root), &[change("api", &api)])?;
    let job = board.enqueue_specialist_job(&build.id, "tester", None, "inspect", false, false)?;
    let receipt =
        board.record_verify_receipt(&build.id, "pass", "same", "tree", true, true, &[], "log")?;
    // Restore the unsigned schema, including the v5 guards and migration fences.
    let db = board.conn();
    db.execute_batch("DROP TABLE evidence; DROP TABLE change_pins;")?;
    let triggers = db.prepare("SELECT name,sql FROM sqlite_schema WHERE type='trigger' AND sql LIKE '%ab_change_writer_v6%'")?
        .query_map([], |row| Ok((row.get::<_,String>(0)?, row.get::<_,String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (name, sql) in triggers {
        db.execute_batch(&format!(
            "DROP TRIGGER {name}; {}",
            sql.replace("ab_change_writer_v6", "ab_change_writer_v5")
        ))?;
    }
    drop(board);
    std::fs::remove_file(root.join("evidence.key"))?;
    let board = Board::open_and_init(&path)?;
    assert_eq!(
        board.job_target(&job.id)?.change.unwrap().id,
        receipt.change_id
    );
    assert_eq!(
        board.get_receipt("pass")?.unwrap().change_id,
        receipt.change_id
    );
    assert!(
        board
            .conn()
            .prepare("SELECT 1 FROM change_pins WHERE change_id=?")?
            .exists([receipt.change_id])?
    );
    let old = rusqlite::Connection::open(&path)?;
    assert!(
        !old.prepare(
            "SELECT 1 FROM sqlite_schema WHERE type='trigger' AND sql LIKE '%ab_change_writer_v5%'"
        )?
        .exists([])?
    );
    old.create_scalar_function(
        "ab_change_writer_v5",
        0,
        rusqlite::functions::FunctionFlags::SQLITE_INNOCUOUS,
        |_| Ok(1),
    )?;
    let err = old
        .execute(
            "INSERT OR IGNORE INTO build_channels SELECT * FROM build_channels",
            [],
        )
        .unwrap_err();
    assert!(err.to_string().contains("ab_change_writer_v6"), "{err}");

    // Repair Boards previously upgraded with only the specialist fence left at v5.
    drop(board);
    old.execute_batch(
        "DROP TRIGGER specialist_migration_fence;
        CREATE TRIGGER specialist_migration_fence BEFORE INSERT ON build_channels
        BEGIN SELECT ab_change_writer_v5(); END;",
    )?;
    let repaired = Board::open_and_init(&path)?;
    assert!(repaired.conn().prepare("SELECT 1 FROM sqlite_schema WHERE name='specialist_migration_fence' AND sql LIKE '%ab_change_writer_v6%'")?.exists([])?);
    Ok(())
}

#[test]
fn upgraded_board_binds_siblings_created_together_in_reverse_order() -> anyhow::Result<()> {
    let d = tempfile::tempdir()?;
    let home = d.path();
    let path = home.join("board.db");
    let db = Board::open_and_init(&path)?;
    // Simulate the previous schema, whose triggers prohibited sibling destinations.
    db.conn().execute_batch(
        "DROP TRIGGER change_check_v2_INSERT;
         DROP TRIGGER change_check_v2_UPDATE;
         CREATE TRIGGER change_check_INSERT BEFORE INSERT ON changes
         WHEN NEW.integration_change_id IS NOT NULL BEGIN SELECT RAISE(ABORT,'old insert'); END;
         CREATE TRIGGER change_check_UPDATE BEFORE UPDATE ON changes
         WHEN NEW.integration_change_id IS NOT NULL BEGIN SELECT RAISE(ABORT,'old update'); END;",
    )?;
    drop(db);
    let mut db = Board::open_and_init(&path)?;
    let repo = checkout(&home.join("repo"));
    assert!(
        Command::new("git")
            .current_dir(&repo.main_root)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.org",
                "commit",
                "--allow-empty",
                "-qm",
                "initial"
            ])
            .status()?
            .success()
    );
    let feature = home.join("feature");
    assert!(
        Command::new("git")
            .current_dir(&repo.main_root)
            .args(["branch", "-M", "core"])
            .status()?
            .success()
    );
    autobuild::git::create_worktree(&repo.main_root, "core", "feature", &feature)?;
    let build = db.create_build_with_changes(
        coord("stack", home),
        &[
            NewChange {
                worktree_path: &feature,
                target_branch: "core",
                ..change("feature", &repo)
            },
            NewChange {
                branch: "core",
                ..change("core", &repo)
            },
        ],
    )?;
    let target = db.get_change(&build.id, "core")?.unwrap();
    let child = db.get_change(&build.id, "feature")?.unwrap();
    assert_eq!(child.integration_change_id, Some(target.id));
    Ok(())
}

#[test]
fn explicit_closure_requires_complete_signed_delivery() -> anyhow::Result<()> {
    use autobuild::service::Service;
    let d = tempfile::tempdir()?;
    let root = d.path();
    let binding = checkout(root);
    std::fs::write(root.join("autobuild.toml"), "base_branch='main'\n")?;
    let svc = Service::for_repo(root.to_owned(), "user".into(), None)?;
    let mut db = svc.open_board()?;
    let b = db.create_build_with_changes(coord("review", root), &[])?;
    let complete = || svc.build_complete("review", "Accepted");
    assert!(svc.build_complete("review", "  ").is_err());
    assert!(
        Service::for_repo(root.to_owned(), "lead:review".into(), None)?
            .build_complete("review", "Accepted")
            .is_err()
    );
    for status in ["merged", "aborted"] {
        assert!(
            db.update_build_fields("review", Some(status), None, None, None, None)
                .is_err()
        );
    }
    db.conn().execute("INSERT INTO change_intents(attempt,token,build_id,name,repository_id,branch,physical_path,request,phase)
        VALUES('attempt','token',?,'extra','repo','branch','path','{}','reserved')",[&b.id])?;
    assert!(complete().is_err());
    db.conn().execute("DELETE FROM change_intents", [])?;
    let c = db.add_change(&b.id, change("one", &binding))?;
    assert!(complete().is_err());
    svc.merge_complete("review", true)?;
    db.conn()
        .execute("UPDATE build_finalizations SET merged_sha='fake'", [])?;
    assert!(complete().is_err());
    assert!(
        !db.conn()
            .prepare("SELECT 1 FROM build_terminals")?
            .exists([])?
    );
    db.conn()
        .execute("UPDATE build_finalizations SET merged_sha=NULL", [])?;
    assert!(db.acquire_lease("merge:main", &format!("landing:{}:token", b.id), 60)?);
    assert!(complete().is_err());
    assert!(svc.build_abort("review", None).is_err());
    db.release_lease("merge:main", None)?;
    let out = complete()?;
    assert_eq!(out.landed[0].change_id, c.id);
    assert!(!out.effects_pending);
    assert_eq!(
        svc.build_complete("review", "retry")?.build.summary,
        "Accepted"
    );
    assert!(
        db.update_build_fields("review", Some("active"), None, None, None, None)
            .is_err()
    );
    assert!(svc.build_abort("review", None).is_err());
    assert!(root.join(".git").exists());
    assert!(!db.conn().prepare("SELECT 1 FROM tickets")?.exists([])?);
    Ok(())
}

#[test]
fn completion_serializes_against_registration_and_abort() -> anyhow::Result<()> {
    use autobuild::service::Service;
    for abort in [false, true] {
        let d = tempfile::tempdir()?;
        let root = d.path();
        let binding = checkout(root);
        std::fs::write(root.join("autobuild.toml"), "base_branch='main'\n")?;
        let user = || Service::for_repo(root.to_owned(), "user".into(), None);
        let svc = user()?;
        let mut db = svc.open_board()?;
        let b = db.create_build_with_changes(coord("race", root), &[])?;
        let barrier = std::sync::Barrier::new(2);
        let (completed, other) = std::thread::scope(|scope| {
            let task = scope.spawn(|| {
                let runner = user().unwrap();
                barrier.wait();
                runner.build_complete("race", "accepted").is_ok()
            });
            barrier.wait();
            let other = if abort {
                svc.build_abort("race", None).is_ok()
            } else {
                db.add_change(&b.id, change("new", &binding)).is_ok()
            };
            (task.join().unwrap(), other)
        });
        assert_ne!(completed, other);
        let current = db.get_build_by_slug("race")?.unwrap();
        assert_eq!(
            current.status,
            if completed {
                "merged"
            } else if abort {
                "aborted"
            } else {
                "active"
            }
        );
        assert_eq!(current.change_count, if !abort && other { 1 } else { 0 });
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn terminal_cleanup_accepts_symlinked_checkout_root() -> anyhow::Result<()> {
    use autobuild::service::Service;
    use support::fixture_git;
    for complete in [true, false] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("repo");
        let binding = checkout(&root);
        let alias = tmp.path().join("alias");
        std::os::unix::fs::symlink(&root, &alias)?;
        std::fs::write(root.join("autobuild.toml"), "base_branch='main'\n")?;
        fixture_git(
            &root,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.org",
                "commit",
                "--allow-empty",
                "-qm",
                "init",
            ],
        );
        fixture_git(&root, &["branch", "-M", "main"]);
        let wt = tmp.path().join("owned");
        autobuild::git::create_worktree(&root, "main", "feature", &wt)?;
        let svc = Service::for_repo(alias, "user".into(), None)?;
        let mut db = svc.open_board()?;
        db.create_build_with_changes(
            coord("review", &root),
            &[NewChange {
                owns_worktree: true,
                worktree_path: &wt,
                ..change("one", &binding)
            }],
        )?;
        if complete {
            svc.merge_complete("review", true)?;
            assert!(!svc.build_complete("review", "Accepted")?.effects_pending);
        } else {
            assert!(!svc.build_abort("review", None)?.effects_pending);
        }
        assert!(!wt.exists());
        assert!(!autobuild::git::branch_exists(&root, "feature")?);
    }
    Ok(())
}
