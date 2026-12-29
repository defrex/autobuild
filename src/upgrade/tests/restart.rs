//! The restart handoff's pure decisions and its Board-backed build exclusion.

use std::ffi::OsString;

use tempfile::TempDir;

use crate::board::{Board, TurnRun};
use crate::service::Service;
use crate::upgrade::restart_handoff::{
    Decision, RestartStatus, caller_build_id, decide, handoff, may_restart, other_running_turns,
};

#[test]
fn decide_table() {
    assert_eq!(decide(true, true, 0, true, "user"), Decision::Skipped);
    assert_eq!(decide(true, false, 3, false, "user"), Decision::Skipped);
    assert_eq!(
        decide(false, false, 0, true, "user"),
        Decision::NotSupervised
    );
    match decide(false, true, 0, false, "lead:x") {
        Decision::Ready(note) => assert!(note.contains("`lead:x` lacks the `restart` capability")),
        other => panic!("{other:?}"),
    }
    match decide(false, true, 2, true, "user") {
        Decision::Ready(note) => assert!(note.starts_with("2 running turn(s) on other builds")),
        other => panic!("{other:?}"),
    }
    assert_eq!(decide(false, true, 0, true, "user"), Decision::Request);
}

fn svc_with(actor: &str, toml: Option<&str>) -> (TempDir, Service) {
    let dir = TempDir::new().unwrap();
    if let Some(t) = toml {
        std::fs::write(dir.path().join("autobuild.toml"), t).unwrap();
    }
    let svc = Service::for_repo(dir.path().to_path_buf(), actor.into(), None).unwrap();
    (dir, svc)
}

#[test]
fn may_restart_mirrors_require_capability() {
    assert!(may_restart(&svc_with("director", None).1));
    assert!(may_restart(&svc_with("user", None).1));
    assert!(!may_restart(&svc_with("lead:my-build", None).1));
    let toml = "base_branch = \"main\"\n\n[roles.ops]\nkind = \"reactive\"\nprompt = \"Ops.\"\nallow = [\"restart\"]\nrunner = \"sh:cat >/dev/null\"\n";
    let (_d, svc) = svc_with("ops", Some(toml));
    assert!(may_restart(&svc));
    // The predicate agrees with the real gate.
    let (_d, lead) = svc_with("lead:my-build", None);
    assert!(lead.restart(false, false, None).is_err());
}

fn turn(id: &str, build: Option<&str>) -> TurnRun {
    TurnRun {
        id: id.into(),
        build_id: build.map(str::to_string),
        ..TurnRun::default()
    }
}

#[test]
fn other_running_turns_excludes_own_turn_and_build() {
    let turns = [
        turn("t1", Some("bld_own")),
        turn("t2", Some("bld_own")),
        turn("t3", Some("bld_other")),
        turn("t4", None),
    ];
    assert_eq!(other_running_turns(&turns, Some("t1"), Some("bld_own")), 2);
    assert_eq!(other_running_turns(&turns, Some("t4"), None), 3);
    assert_eq!(other_running_turns(&turns, None, None), 4);
}

#[test]
fn board_backed_slug_to_id_exclusion() {
    let dir = TempDir::new().unwrap();
    let mut board = Board::open_and_init(&dir.path().join("board.db")).unwrap();
    let own = board
        .create_build("s-own", None, "main", "ab/s-own", "/tmp/s-own", None, 10)
        .unwrap();
    let other = board
        .create_build(
            "s-other",
            None,
            "main",
            "ab/s-other",
            "/tmp/s-other",
            None,
            10,
        )
        .unwrap();
    assert!(own.id.starts_with("bld_"));
    for (id, build) in [("t1", &own.id), ("t2", &own.id), ("t3", &other.id)] {
        board
            .start_turn_run(Some(id), "coder:x", Some(build), "claude", None, None)
            .unwrap();
    }
    let build_id = caller_build_id(&board, Some("s-own")).unwrap();
    assert_eq!(build_id.as_deref(), Some(own.id.as_str()));
    let turns = board.list_running_turns().unwrap();
    let others = other_running_turns(&turns, Some("t1"), build_id.as_deref());
    assert_eq!(others, 1, "only t3 runs on another build");
    assert!(matches!(
        decide(false, true, others, true, "user"),
        Decision::Ready(_)
    ));

    board
        .finish_turn_run("t3", Some(0), 10, None, None)
        .unwrap();
    let turns = board.list_running_turns().unwrap();
    let others = other_running_turns(&turns, Some("t1"), build_id.as_deref());
    assert_eq!(others, 0);
    assert_eq!(decide(false, true, others, true, "user"), Decision::Request);

    // An unknown slug excludes nothing (conservative).
    assert_eq!(caller_build_id(&board, Some("nope")).unwrap(), None);
    assert_eq!(caller_build_id(&board, None).unwrap(), None);
    assert_eq!(other_running_turns(&turns, None, None), 2);
}

#[test]
fn handoff_without_supervisor_never_creates_a_board() {
    let env = |_: &str| -> Option<OsString> { None };
    assert_eq!(
        handoff(None, false, "2.3.0", &env).status,
        RestartStatus::NotSupervised
    );
    let dir = TempDir::new().unwrap();
    let h = handoff(Some(dir.path()), false, "2.3.0", &env);
    assert_eq!(h.status, RestartStatus::NotSupervised);
    assert!(!crate::config::board_db_path(dir.path()).exists());
    assert_eq!(
        handoff(Some(dir.path()), true, "2.3.0", &env).status,
        RestartStatus::Skipped
    );
}
