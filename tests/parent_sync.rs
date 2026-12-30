#![cfg(unix)]
//! T-63 Phase 8: A6 parent sync for remote child landings (forge.md §5.4). Local bare repos as
//! `origin`; every subprocess is local and controlled.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;

use autobuild::board::Board;
use autobuild::board::finalize::{BuildFinalization, FinalizeStep};
use autobuild::config::board_db_path;
use autobuild::finalize::{
    CliGate, FinalizeCtx, FinalizeEnv, FinalizeHooks, FinalizeOutcome, FinalizePoint, RunStatus,
    run_finalization,
};
use autobuild::service::Service;
use autobuild::worktree_lock::WorktreeLock;

mod support;

const VERIFY_TOML: &str = "base_branch = \"main\"\n[verify]\ncommands = [\"true\"]\n";

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn svc(root: &Path) -> Service {
    support::service_for_repo(root.to_path_buf(), "director".into(), None).unwrap()
}

fn board(root: &Path) -> Board {
    Board::open_and_init(&board_db_path(root)).unwrap()
}

fn journal(root: &Path) -> BuildFinalization {
    let b = board(root);
    let build = b.get_build_by_slug("child").unwrap().unwrap();
    b.get_build_finalization(&build.id).unwrap().unwrap()
}

fn parent_wakes(root: &Path) -> Vec<String> {
    svc(root)
        .msg_read("parent", None, None, 500)
        .unwrap()
        .into_iter()
        .filter(|m| m.body.contains("merged into `ab/parent`"))
        .map(|m| m.body)
        .collect()
}

fn lease_row(root: &Path, resource: &str) -> Option<(String, String, String)> {
    board(root)
        .conn()
        .query_row(
            "SELECT holder, expires_at, acquired_at FROM leases WHERE resource = ?1",
            [resource],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok()
}

fn lock_free_eventually(root: &Path) -> bool {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if WorktreeLock::try_acquire(root, "parent").unwrap().is_some() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn crash_at(point: FinalizePoint) -> FinalizeHooks {
    Arc::new(move |p: &FinalizePoint| {
        if *p == point {
            anyhow::bail!("injected crash at {}", p.name());
        }
        Ok(())
    })
}

/// One executor run (CLI claimant) with optional hooks. `Err` = injected crash.
fn run_exec(root: &Path, hooks: Option<FinalizeHooks>) -> anyhow::Result<FinalizeOutcome> {
    let cfg = autobuild::config::Config::load(root).unwrap();
    let gate = CliGate;
    let mut ctx = FinalizeCtx::cli(&gate);
    ctx.hooks = hooks;
    run_finalization(
        &mut board(root),
        FinalizeEnv {
            repo_root: root,
            config: &cfg,
        },
        "child",
        &ctx,
    )
}

struct Fx {
    _tmp: TempDir,
    _origin_tmp: TempDir,
    root: PathBuf,
    bare: PathBuf,
    parent_wt: PathBuf,
    /// `origin/ab/parent` after the forge landing (= the child head).
    tip: String,
}

/// A parent integration build and a verified child targeting it, both pushed to a bare `origin`,
/// with the child landed on `origin/ab/parent` (fast-forward) "by the forge". The child build is
/// marked merged (`ab merge complete --force`) and finalization stopped right before the parent
/// step, with its claim expired.
fn fixture() -> Fx {
    fixture_with(VERIFY_TOML, false)
}

/// [`fixture`] with an explicit config, optionally with a second verified child (`child2`).
fn fixture_with(config: &str, second_child: bool) -> Fx {
    parent_fixture(config, second_child, false)
}

fn parent_fixture(config: &str, second_child: bool, multi_parent: bool) -> Fx {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().to_path_buf();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "user.name", "Test User"]);
    git(&root, &["config", "user.email", "test@example.com"]);
    fs::write(
        root.join(".gitignore"),
        ".autobuild/\n.agents/\n.claude/\nautobuild.toml\n",
    )
    .unwrap();
    fs::write(root.join("README.md"), "# test\n").unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "initial"]);
    fs::write(root.join("autobuild.toml"), config).unwrap();

    let origin_tmp = TempDir::new().unwrap();
    let bare = origin_tmp.path().join("origin.git");
    git(
        origin_tmp.path(),
        &[
            "clone",
            "-q",
            "--bare",
            root.to_str().unwrap(),
            "origin.git",
        ],
    );
    git(&root, &["remote", "add", "origin", bare.to_str().unwrap()]);

    let d = svc(&root);
    d.init(false).unwrap();
    let tp = d.ticket_create("Parent", "Body", "ready", None).unwrap();
    let parent = d.build_start(&tp.id, Some("parent"), None).unwrap();
    let tc = d
        .ticket_create("Child", "Body", "ready", parent.branch.as_deref())
        .unwrap();
    let child = d
        .build_start(&tc.id, Some("child"), parent.branch.as_deref())
        .unwrap();
    let child_wt = PathBuf::from(child.worktree_path.as_deref().unwrap());
    fs::write(child_wt.join("child.txt"), "feature\n").unwrap();
    git(&child_wt, &["add", "."]);
    git(&child_wt, &["commit", "-q", "-m", "child feature"]);
    let tip = git(&child_wt, &["rev-parse", "HEAD"]);
    // The forge landed the child on the parent branch (fast-forward).
    git(
        &root,
        &[
            "push",
            "-q",
            "origin",
            &format!("{tip}:refs/heads/ab/parent"),
        ],
    );

    if second_child {
        let tc2 = d
            .ticket_create("Child 2", "Body", "ready", parent.branch.as_deref())
            .unwrap();
        let c2 = d
            .build_start(&tc2.id, Some("child2"), parent.branch.as_deref())
            .unwrap();
        let wt2 = PathBuf::from(c2.worktree_path.as_deref().unwrap());
        fs::write(wt2.join("child2.txt"), "feature 2\n").unwrap();
        git(&wt2, &["add", "."]);
        git(&wt2, &["commit", "-q", "-m", "child 2"]);
        let r = d.verify_build(Some("child2")).unwrap();
        assert!(r.clean && r.passed);
    }

    if multi_parent {
        let web = root.join(".autobuild/integration-web");
        autobuild::git::create_worktree(&root, "main", "integration-web", &web).unwrap();
        board(&root)
            .add_change(
                &parent.id,
                autobuild::board::NewChange {
                    name: "web",
                    checkout: &autobuild::context::CheckoutBinding::new(&root).unwrap(),
                    worktree_path: &web,
                    owns_worktree: false,
                    branch: "integration-web",
                    target_branch: "main",
                    head_sha: None,
                    integration_change_id: None,
                },
            )
            .unwrap();
        d.verify_selected(Some("parent"), None, Some("web"), None)
            .unwrap();
    }
    let res = d.merge_complete_with_hooks(
        "child",
        true,
        Some(crash_at(FinalizePoint::BeforeStep(FinalizeStep::Parent))),
    );
    assert!(res.is_err(), "the setup crash stops before the parent step");
    board(&root)
        .expire_lease_for_tests("finalize:child")
        .unwrap();
    assert_eq!(journal(&root).parent_state, "pending");

    Fx {
        _tmp: tmp,
        _origin_tmp: origin_tmp,
        root,
        bare,
        parent_wt: PathBuf::from(parent.worktree_path.as_deref().unwrap()),
        tip,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Case {
    Synced,
    Dirty,
    Diverged,
    GitFailed,
    Busy,
    Held,
    FetchFailed,
    MissingRemote,
    Unsupported,
}

impl Case {
    fn name(self) -> &'static str {
        match self {
            Self::Synced => "synced",
            Self::Dirty => "dirty",
            Self::Diverged => "diverged",
            Self::GitFailed => "git_failed",
            Self::Busy => "busy",
            Self::Held => "held",
            Self::FetchFailed => "fetch_failed",
            Self::MissingRemote => "missing_remote",
            Self::Unsupported => "unsupported",
        }
    }

    fn held_variant(self) -> bool {
        matches!(
            self,
            Self::Synced | Self::Dirty | Self::Diverged | Self::GitFailed
        )
    }

    fn variant(self) -> &'static str {
        if self.held_variant() {
            "p_held"
        } else {
            "p_free"
        }
    }

    fn induce(self, fx: &Fx) {
        let root = &fx.root;
        match self {
            Self::Synced => {}
            Self::Dirty => fs::write(fx.parent_wt.join("dirty.txt"), "x").unwrap(),
            Self::Diverged => {
                git(
                    &fx.parent_wt,
                    &["commit", "-q", "--allow-empty", "-m", "local only"],
                );
            }
            Self::GitFailed => {
                let gitdir = git(&fx.parent_wt, &["rev-parse", "--absolute-git-dir"]);
                fs::write(Path::new(&gitdir).join("index.lock"), "").unwrap();
            }
            Self::Busy => {
                board(root)
                    .conn()
                    .execute(
                        "INSERT INTO leases (resource, holder, expires_at, acquired_at)
                         VALUES ('worktree-write:parent', 'job_other', '9999-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00')",
                        [],
                    )
                    .unwrap();
            }
            Self::Held => {
                let b = board(root);
                let parent = b.get_build_by_slug("parent").unwrap().unwrap();
                b.conn()
                    .execute(
                        "INSERT INTO turn_runs (id, actor, build_id, runner, started_at, transcript_path, reconcile_hold)
                         VALUES ('trn_held', 'coder:parent', ?1, 'cmd:true', '2026-01-01T00:00:00+00:00', 'runs/x.log', 'test hold')",
                        [&parent.id],
                    )
                    .unwrap();
            }
            Self::FetchFailed => {
                git(root, &["remote", "set-url", "origin", "/nonexistent/path"]);
            }
            Self::MissingRemote => {
                git(&fx.bare, &["update-ref", "-d", "refs/heads/ab/parent"]);
            }
            Self::Unsupported => {
                autobuild::finalize::parent::force_parent_sync_unsupported_for_tests(root, true);
            }
        }
    }
}

const ALL: [Case; 9] = [
    Case::Synced,
    Case::Dirty,
    Case::Diverged,
    Case::GitFailed,
    Case::Busy,
    Case::Held,
    Case::FetchFailed,
    Case::MissingRemote,
    Case::Unsupported,
];

fn parent_head(root: &Path) -> Option<String> {
    board(root)
        .get_build_by_slug("parent")
        .unwrap()
        .unwrap()
        .head_sha
}

fn assert_end_state(
    fx: &Fx,
    case: Case,
    head_before: &Option<String>,
    busy_row: &Option<(String, String, String)>,
) {
    let root = &fx.root;
    let tag = case.name();
    let j = journal(root);
    assert_eq!(j.parent_state, "done", "{tag}");
    let result: serde_json::Value =
        serde_json::from_str(j.parent_result.as_deref().unwrap()).unwrap();
    assert_eq!(result["sync"], tag, "{tag}: {result}");
    assert!(j.is_complete(), "{tag}: {j:?}");
    assert!(j.completed_at.is_some(), "{tag}");

    let wakes = parent_wakes(root);
    assert_eq!(wakes.len(), 1, "{tag}: exactly one parent wake: {wakes:?}");
    let parent = board(root).get_build_by_slug("parent").unwrap().unwrap();
    assert_eq!(parent.verify_status.as_deref(), Some("none"), "{tag}");
    if case == Case::Synced {
        assert_eq!(parent.head_sha.as_deref(), Some(fx.tip.as_str()), "{tag}");
        assert_eq!(git(&fx.parent_wt, &["rev-parse", "HEAD"]), fx.tip);
        assert!(
            wakes[0].contains("parent worktree fast-forwarded"),
            "{}",
            wakes[0]
        );
    } else {
        assert_eq!(
            &parent.head_sha, head_before,
            "{tag}: skips never move head_sha"
        );
        assert!(
            wakes[0].contains("git pull --ff-only"),
            "{tag}: {}",
            wakes[0]
        );
        assert!(
            wakes[0].contains("was **not** updated"),
            "{tag}: {}",
            wakes[0]
        );
    }
    let row = lease_row(root, "worktree-write:parent");
    match case {
        Case::Busy => assert_eq!(
            &row, busy_row,
            "P-free never touches another holder's lease"
        ),
        _ => assert_eq!(row, None, "{tag}: no parent lease remains"),
    }
    if case.held_variant() {
        assert!(lock_free_eventually(root), "{tag}: lock released");
    }
}

fn cleanup_case(fx: &Fx, case: Case) {
    if case == Case::Unsupported {
        autobuild::finalize::parent::force_parent_sync_unsupported_for_tests(&fx.root, false);
    }
}

fn run_case(case: Case) {
    let fx = fixture();
    case.induce(&fx);
    let head_before = parent_head(&fx.root);
    let busy_row = lease_row(&fx.root, "worktree-write:parent");
    let out = run_exec(&fx.root, None).unwrap();
    assert_eq!(out.status, RunStatus::Completed, "{}: {out:?}", case.name());
    assert_end_state(&fx, case, &head_before, &busy_row);
    if matches!(
        case,
        Case::Held | Case::FetchFailed | Case::MissingRemote | Case::Unsupported
    ) {
        assert_eq!(lease_row(&fx.root, "worktree-write:parent"), None);
    }
    // A further run makes no writes.
    let again = run_exec(&fx.root, None).unwrap();
    assert!(again.already_finalized, "{}", case.name());
    assert_eq!(parent_wakes(&fx.root).len(), 1);
    cleanup_case(&fx, case);
}

fn run_crash_retry_case(case: Case) {
    let fx = fixture();
    case.induce(&fx);
    let head_before = parent_head(&fx.root);
    let busy_row = lease_row(&fx.root, "worktree-write:parent");
    let tag = case.name();

    // Executor A crashes right before its publish tx.
    let err = run_exec(
        &fx.root,
        Some(crash_at(FinalizePoint::BeforeParentPublish(case.variant()))),
    )
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("before_parent_publish"),
        "{tag}: {err:#}"
    );
    assert_eq!(journal(&fx.root).parent_state, "pending", "{tag}");
    assert!(
        parent_wakes(&fx.root).is_empty(),
        "{tag}: nothing published"
    );
    let row = lease_row(&fx.root, "worktree-write:parent");
    if case.held_variant() {
        let (holder, _, _) = row.expect("P-held: A's lease row is still present");
        assert!(holder.starts_with("finalize-parent|"), "{holder}");
    } else {
        assert_eq!(row, busy_row, "{tag}");
    }

    // The claim (and A's parent lease) time out; executor B re-runs the step.
    let mut b = board(&fx.root);
    b.expire_lease_for_tests("finalize:child").unwrap();
    if case.held_variant() {
        b.expire_lease_for_tests("worktree-write:parent").unwrap();
    }
    drop(b);
    let out = run_exec(&fx.root, None).unwrap();
    assert_eq!(out.status, RunStatus::Completed, "{tag}: {out:?}");
    assert_end_state(&fx, case, &head_before, &busy_row);
    let third = run_exec(&fx.root, None).unwrap();
    assert!(third.already_finalized, "{tag}");
    assert_eq!(parent_wakes(&fx.root).len(), 1, "{tag}");
    cleanup_case(&fx, case);
}

#[test]
fn parent_sync_skip_matrix() {
    for case in ALL {
        run_case(case);
    }
}

#[test]
fn parent_sync_skip_matrix_crash_retry() {
    for case in ALL {
        run_crash_retry_case(case);
    }
}

// --- Parent fencing (R3-3), `ParentAfterGit` as the barrier --------------------------------------

fn hook_at(
    point: FinalizePoint,
    f: impl Fn() -> anyhow::Result<()> + Send + Sync + 'static,
) -> FinalizeHooks {
    Arc::new(move |p: &FinalizePoint| if *p == point { f() } else { Ok(()) })
}

fn enqueue_parent_coder(root: &Path) -> String {
    let mut b = board(root);
    let parent = b.get_build_by_slug("parent").unwrap().unwrap();
    b.enqueue_specialist_job(&parent.id, "coder", None, "implement", true, false)
        .unwrap()
        .id
}

/// `launch_turn_captured` for the parent `coder` job with `write_lease = worktree-write:parent`.
fn launch_parent_coder(
    root: &Path,
    job_id: &str,
    turn_id: &str,
) -> Result<(), autobuild::board::lifecycle::LaunchRefusal> {
    use autobuild::board::lifecycle::{LaunchSpec, SpecialistLaunch};
    let mut b = board(root);
    let parent = b.get_build_by_slug("parent").unwrap().unwrap();
    let transcript = format!("runs/{turn_id}.log");
    let spec = LaunchSpec {
        turn_id,
        actor: "coder:parent",
        build_id: Some(&parent.id),
        runner: "cmd:true",
        model: None,
        transcript_path: &transcript,
        supervisor_holder: None,
        lease_holder: None,
        resumed_from_turn_id: None,
        runner_session_id: None,
        session_source: None,
        prompt_delivery: None,
        claimed_wake_ids: &[],
        specialist: Some(SpecialistLaunch {
            job_id,
            write_lease: Some(("worktree-write:parent", 300)),
        }),
        resume: None,
        capture: None,
        review_turns_interval: 0,
    };
    b.launch_turn_captured(&spec).unwrap().map(|_| ())
}

/// Ends a coder turn the way completion would: turn row closed, its write lease released.
fn end_coder_turn(root: &Path, turn_id: &str) {
    let b = board(root);
    b.conn()
        .execute(
            "UPDATE turn_runs SET ended_at = '2026-01-01T00:01:00+00:00', outcome = 'succeeded' WHERE id = ?1",
            [turn_id],
        )
        .unwrap();
    // Model completion of the linked job, including both of its writer claims.
    let released = b
        .conn()
        .execute(
            "DELETE FROM leases WHERE resource LIKE 'worktree-write:%'
         AND holder=(SELECT id FROM specialist_jobs WHERE turn_id=?)",
            [turn_id],
        )
        .unwrap();
    assert_eq!(released, 2);
}

#[test]
fn parent_fence_excludes_parent_writers_until_publish() {
    use autobuild::board::lifecycle::LaunchRefusal;
    let fx = fixture();
    let job = enqueue_parent_coder(&fx.root);
    let seen = Arc::new(std::sync::Mutex::new(None));
    let (root, job2, seen2) = (fx.root.clone(), job.clone(), Arc::clone(&seen));
    let hooks = hook_at(FinalizePoint::ParentAfterGit, move || {
        *seen2.lock().unwrap() = Some(launch_parent_coder(&root, &job2, "trn_refused"));
        Ok(())
    });
    let out = run_exec(&fx.root, Some(hooks)).unwrap();
    assert_eq!(out.status, RunStatus::Completed, "{out:?}");
    assert_eq!(
        seen.lock().unwrap().clone(),
        Some(Err(LaunchRefusal::WriteLeaseBusy)),
        "the parent lease excludes parent writers while the executor holds it"
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(
            journal(&fx.root).parent_result.as_deref().unwrap()
        )
        .unwrap()["sync"],
        "synced"
    );
    assert_eq!(lease_row(&fx.root, "worktree-write:parent"), None);
    launch_parent_coder(&fx.root, &job, "trn_ok").expect("launch succeeds after publish");
}

#[test]
fn parent_fence_expired_claim_and_writer_between_git_and_board() {
    let fx = fixture();
    let job = enqueue_parent_coder(&fx.root);
    let head_before = parent_head(&fx.root);
    let (root, wt, job2) = (fx.root.clone(), fx.parent_wt.clone(), job.clone());
    let hooks = hook_at(FinalizePoint::ParentAfterGit, move || {
        let mut b = board(&root);
        b.expire_lease_for_tests("finalize:child").unwrap();
        b.expire_lease_for_tests("worktree-write:parent").unwrap();
        drop(b);
        // The Git child exited, so a parent coder can win both the Board lease and the lock.
        launch_parent_coder(&root, &job2, "trn_coder").expect("coder launches");
        let lock = WorktreeLock::try_acquire(&root, "parent").unwrap();
        assert!(
            lock.is_some(),
            "the finalizer's Git child no longer holds the lock"
        );
        drop(lock);
        git(&wt, &["commit", "-q", "--allow-empty", "-m", "coder work"]);
        Ok(())
    });
    let out = run_exec(&fx.root, Some(hooks)).unwrap();
    assert_eq!(out.status, RunStatus::OwnershipLost, "{out:?}");
    assert_eq!(
        parent_head(&fx.root),
        head_before,
        "A's HEAD is never published"
    );
    assert!(parent_wakes(&fx.root).is_empty());
    assert_eq!(journal(&fx.root).parent_state, "pending");
    let tip10 = &fx.tip[..10];
    assert!(
        svc(&fx.root)
            .msg_read("parent", None, None, 500)
            .unwrap()
            .iter()
            .all(|m| !m.body.contains(tip10)),
        "A's stale HEAD appears nowhere"
    );
    let (holder, _, _) = lease_row(&fx.root, "worktree-write:parent").unwrap();
    assert!(
        !holder.starts_with("finalize-parent|"),
        "A never deletes the coder's lease: {holder}"
    );

    end_coder_turn(&fx.root, "trn_coder");
    let out = run_exec(&fx.root, None).unwrap();
    assert_eq!(out.status, RunStatus::Completed, "{out:?}");
    let j = journal(&fx.root);
    let result: serde_json::Value =
        serde_json::from_str(j.parent_result.as_deref().unwrap()).unwrap();
    assert_eq!(result["sync"], "diverged", "{result}");
    assert_eq!(parent_wakes(&fx.root).len(), 1);
}

fn supervisor_ctx_run(root: &Path, holder: &str, hooks: Option<FinalizeHooks>) -> FinalizeOutcome {
    use autobuild::finalize::Claimant;
    let cfg = autobuild::config::Config::load(root).unwrap();
    let gate = CliGate;
    let mut ctx = FinalizeCtx::cli(&gate);
    ctx.guard = Some(holder.to_string());
    ctx.claimant = Claimant::Supervisor {
        holder: holder.to_string(),
    };
    ctx.hooks = hooks;
    run_finalization(
        &mut board(root),
        FinalizeEnv {
            repo_root: root,
            config: &cfg,
        },
        "child",
        &ctx,
    )
    .unwrap()
}

fn set_supervisor(root: &Path, holder: &str) {
    board(root)
        .conn()
        .execute(
            "INSERT OR REPLACE INTO leases (resource, holder, expires_at, acquired_at)
             VALUES ('supervisor', ?1, '9999-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00')",
            [holder],
        )
        .unwrap();
}

#[test]
fn parent_fence_takeover_between_git_and_board() {
    let fx = fixture();
    set_supervisor(&fx.root, "sup-a");
    let root = fx.root.clone();
    let hooks = hook_at(FinalizePoint::ParentAfterGit, move || {
        set_supervisor(&root, "foreign");
        Ok(())
    });
    let out = supervisor_ctx_run(&fx.root, "sup-a", Some(hooks));
    assert_eq!(out.status, RunStatus::Fenced, "{out:?}");
    assert!(parent_wakes(&fx.root).is_empty());
    assert_eq!(journal(&fx.root).parent_state, "pending");

    set_supervisor(&fx.root, "sup-a");
    let mut b = board(&fx.root);
    b.expire_lease_for_tests("finalize:child").unwrap();
    b.expire_lease_for_tests("worktree-write:parent").unwrap();
    drop(b);
    let out = supervisor_ctx_run(&fx.root, "sup-a", None);
    assert_eq!(out.status, RunStatus::Completed, "{out:?}");
    assert_eq!(parent_wakes(&fx.root).len(), 1);
    let fresh = git(&fx.parent_wt, &["rev-parse", "HEAD"]);
    assert_eq!(parent_head(&fx.root).as_deref(), Some(fresh.as_str()));
}

#[test]
fn parent_fence_two_executors_never_share_a_holder() {
    let fx = fixture();
    let head_before = git(&fx.parent_wt, &["rev-parse", "HEAD"]);
    let root = fx.root.clone();
    let b_status = Arc::new(std::sync::Mutex::new(None));
    let b_status2 = Arc::clone(&b_status);
    let hooks = hook_at(
        FinalizePoint::BeforeDestructiveGit(FinalizeStep::Parent),
        move || {
            // B (another token) cannot run while A's claim is live.
            *b_status2.lock().unwrap() = Some(run_exec(&root, None).unwrap().status);
            // A's claim expires while A's process is still alive.
            board(&root)
                .expire_lease_for_tests("finalize:child")
                .unwrap();
            Ok(())
        },
    );
    let out = run_exec(&fx.root, Some(hooks)).unwrap();
    assert!(
        matches!(
            b_status.lock().unwrap().clone(),
            Some(RunStatus::InProgressElsewhere { .. })
        ),
        "{:?}",
        b_status.lock().unwrap()
    );
    assert_eq!(out.status, RunStatus::OwnershipLost, "{out:?}");
    assert_eq!(
        git(&fx.parent_wt, &["rev-parse", "HEAD"]),
        head_before,
        "A ran no Git after losing its claim"
    );
    assert_eq!(lease_row(&fx.root, "worktree-write:parent"), None);
    assert!(lock_free_eventually(&fx.root));
    assert!(parent_wakes(&fx.root).is_empty());

    let out = run_exec(&fx.root, None).unwrap();
    assert_eq!(out.status, RunStatus::Completed, "{out:?}");
    assert_eq!(parent_wakes(&fx.root).len(), 1);
    assert_eq!(parent_head(&fx.root).as_deref(), Some(fx.tip.as_str()));
}

// --- Stop-aware parent probes (review #1508 finding 2) --------------------------------------------

/// A stop while the parent cleanliness probe (`git status`) is stuck in a clean filter: the probe
/// is bounded and stop-aware, its process group (filter + descendant) dies, the executor returns
/// promptly with the step pending, our lease is released and the worktree lock is free. The
/// configured fsmonitor hook is never invoked by the probe.
#[test]
fn parent_cleanliness_probe_is_stop_aware() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let fx = fixture();
    let root = fx.root.clone();
    let pids = root.join("filter.pids");
    let fsmon_marker = root.join("fsmonitor.ran");
    let filter = root.join("slow-clean.sh");
    support::write_exec(
        &filter,
        format!(
            "#!/bin/sh\necho $$ >> {p}\nsleep 60 &\necho $! >> {p}\nwait\ncat\n",
            p = pids.display()
        ),
    );
    let fsmon = root.join("fsmonitor.sh");
    support::write_exec(
        &fsmon,
        format!("#!/bin/sh\ntouch {}\nexit 1\n", fsmon_marker.display()),
    );
    git(
        &root,
        &["config", "filter.slow.clean", filter.to_str().unwrap()],
    );
    let common = PathBuf::from(git(&root, &["rev-parse", "--git-common-dir"]));
    let common = if common.is_absolute() {
        common
    } else {
        root.join(common)
    };
    fs::create_dir_all(common.join("info")).unwrap();
    fs::write(common.join("info/attributes"), "* filter=slow\n").unwrap();
    // Make a tracked file stat-dirty (same content) so `status` must re-run the clean filter.
    let tracked = git(&fx.parent_wt, &["ls-files"]);
    let tracked = tracked.lines().next().expect("a tracked file").to_string();
    let path = fx.parent_wt.join(&tracked);
    let body = fs::read(&path).unwrap();
    thread::sleep(Duration::from_millis(1100));
    fs::write(&path, &body).unwrap();
    git(
        &root,
        &["config", "core.fsmonitor", fsmon.to_str().unwrap()],
    );

    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let r = root.clone();
    let exec = thread::spawn(move || {
        let cfg = autobuild::config::Config::load(&r).unwrap();
        let gate = CliGate;
        let mut ctx = FinalizeCtx::cli(&gate);
        ctx.stop = Some(flag);
        run_finalization(
            &mut board(&r),
            FinalizeEnv {
                repo_root: &r,
                config: &cfg,
            },
            "child",
            &ctx,
        )
        .unwrap()
    });
    assert!(
        wait_until(Duration::from_secs(30), || fs::read_to_string(&pids)
            .unwrap_or_default()
            .split_whitespace()
            .count()
            >= 2),
        "barrier: the cleanliness probe entered the clean filter"
    );
    let filter_pids: Vec<i32> = fs::read_to_string(&pids)
        .unwrap()
        .split_whitespace()
        .filter_map(|p| p.parse().ok())
        .collect();
    let started = Instant::now();
    stop.store(true, Ordering::SeqCst);
    let out = exec.join().unwrap();
    let took = started.elapsed();
    assert!(
        took < Duration::from_secs(4),
        "executor took {took:?} after stop"
    );
    assert_eq!(out.status, RunStatus::Interrupted, "{out:?}");
    for p in filter_pids {
        assert!(
            wait_until(Duration::from_secs(5), || pid_dead(p)),
            "filter pid {p} survived"
        );
    }
    let j = journal(&root);
    assert_eq!(j.parent_state, "pending");
    assert!(parent_wakes(&root).is_empty());
    assert_eq!(lease_row(&root, "worktree-write:parent"), None);
    assert!(lock_free_eventually(&root));
    assert!(
        !fsmon_marker.exists(),
        "fsmonitor is disabled for the probe"
    );
}

// --- Executor death during the parent Git child (R4-2) --------------------------------------------

fn pid_dead(pid: i32) -> bool {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat
            .rsplit_once(')')
            .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')),
        // SAFETY: signal 0 only probes existence.
        Err(_) => unsafe { libc::kill(pid, 0) != 0 },
    }
}

fn wait_until(within: Duration, mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    f()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Death {
    Kill,
    Stop,
}

/// Interactive Director and a no-op `cmd:true` runner, so `tick_once` launches nothing real.
const SUPERVISED_TOML: &str = "base_branch = \"main\"\n[director]\nmode = \"interactive\"\n[runtime]\npoll_interval_ms = 50\n[roles.default]\nrunner = \"cmd:true\"\n[verify]\ncommands = [\"true\"]\n";

fn coder_turns(root: &Path) -> i64 {
    board(root)
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM turn_runs WHERE actor = 'coder:parent'",
            [],
            |r| r.get(0),
        )
        .unwrap()
}

fn job_status(root: &Path, job: &str) -> String {
    board(root)
        .conn()
        .query_row(
            "SELECT status FROM specialist_jobs WHERE id = ?1",
            [job],
            |r| r.get(0),
        )
        .unwrap()
}

fn escalations(root: &Path, pid: i32) -> usize {
    svc(root)
        .msg_read("escalations", None, None, 500)
        .unwrap()
        .iter()
        .filter(|m| m.body.contains(&format!("pid {pid}")) && m.body.contains("pgid"))
        .count()
}

fn executor_death_during_parent_git(death: Death) {
    // Escalation threshold of 1s for this process (only lock-contention paths read it).
    // SAFETY: set once before any thread of this test reads it; other tests never contend.
    unsafe { std::env::set_var("AB_TEST_PARENT_LOCK_ESCALATE_SECS", "1") };
    let cfg_tmp = TempDir::new().unwrap();
    let fx = fixture_with(SUPERVISED_TOML, true);
    let root = fx.root.clone();
    let job = enqueue_parent_coder(&root);
    let head_before = parent_head(&root);

    // The stand-in for `git merge --ff-only`: inherits the lock fd, records pid/pgid and a
    // `sleep 300` descendant, then waits.
    let marker_dir = cfg_tmp.path().join("markers");
    fs::create_dir_all(&marker_dir).unwrap();
    let pids_file = marker_dir.join("parent-git.pids");
    let script = cfg_tmp.path().join("parent-git.sh");
    support::write_exec(
        &script,
        format!(
            "#!/bin/sh\nsleep 300 &\necho \"$$ $(ps -o pgid= -p $$ | tr -d ' ') $!\" > {f}.tmp\nmv {f}.tmp {f}\nwait\n",
            f = pids_file.display()
        ),
    );

    // 1. The CLI executor resumes the journal and reaches the parent Git child.
    let mut cli = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), &root)
        .args(["merge", "complete", "child", "--force"])
        .env("AB_ACTOR", "director")
        .env("AB_TEST_PARENT_GIT_CMD", &script)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    assert!(
        wait_until(Duration::from_secs(30), || pids_file.exists()),
        "stand-in never started"
    );
    let ids: Vec<i32> = fs::read_to_string(&pids_file)
        .unwrap()
        .split_whitespace()
        .map(|p| p.parse().unwrap())
        .collect();
    let (standin, pgid, sleeper) = (ids[0], ids[1], ids[2]);
    assert_eq!(standin, pgid, "the stand-in leads its own process group");

    // 2. Executor death (no Drop, no bounded loop), then the TTLs "elapse".
    let cli_pid = cli.id() as i32;
    match death {
        Death::Kill => {
            cli.kill().unwrap();
            cli.wait().unwrap();
        }
        // SAFETY: plain signal to our own child.
        Death::Stop => unsafe {
            libc::kill(cli_pid, libc::SIGSTOP);
        },
    }
    let mut b = board(&root);
    b.expire_lease_for_tests("finalize:child").unwrap();
    b.expire_lease_for_tests("worktree-write:parent").unwrap();
    drop(b);
    thread::sleep(Duration::from_millis(1100)); // age the lock past the escalation threshold

    // 3. With the stand-in alive, every parent writer is refused.
    let log_path = cfg_tmp.path().join("supervisor.log");
    let buffer = Arc::new(autobuild::supervisor::SupervisorLogBuffer::new(1000));
    let mut sup = autobuild::supervisor::Supervisor::with_log_sink(
        root.clone(),
        autobuild::config::Config::load(&root).unwrap(),
        autobuild::supervisor::SupervisorLogSink::buffered(buffer, log_path.clone()),
    );
    sup.startup().unwrap();
    for _ in 0..3 {
        sup.tick_once().unwrap();
    }
    assert_eq!(coder_turns(&root), 0, "{death:?}: no parent coder turn");
    assert_eq!(job_status(&root, &job), "queued");
    let log = fs::read_to_string(&log_path).unwrap_or_default();
    assert!(
        log.contains(&format!("pid {standin}")),
        "{death:?}: the log names the lock holder: {log}"
    );

    let out = run_exec(&root, None).unwrap();
    assert_eq!(out.status, RunStatus::Pending, "{death:?}: {out:?}");
    let j = journal(&root);
    assert_eq!(j.parent_state, "pending");
    assert!(
        j.last_error
            .as_deref()
            .unwrap_or("")
            .contains("parent worktree lock"),
        "{:?}",
        j.last_error
    );
    assert!(parent_wakes(&root).is_empty());
    assert_eq!(parent_head(&root), head_before);
    assert!(
        lease_row(&root, "worktree-write:parent")
            .is_none_or(|(h, e, _)| !h.starts_with("finalize-parent|") || e.starts_with("1970")),
        "B released the Board lease it took"
    );

    let err = svc(&root)
        .merge_approve_with(
            "child2",
            &autobuild::service::MergeApproveOptions {
                local: true,
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(format!("{err:#}").contains("write lease"), "{err:#}");
    assert_eq!(
        lease_row(&root, "merge:ab/parent"),
        None,
        "merge lease released"
    );
    assert!(
        lease_row(&root, "worktree-write:parent").is_none_or(|(h, _, _)| h != "merge:child2"),
        "parent lease released"
    );
    assert_eq!(escalations(&root, standin), 1, "{death:?}: one escalation");
    sup.tick_once().unwrap();
    let _ = run_exec(&root, None).unwrap();
    assert_eq!(escalations(&root, standin), 1, "{death:?}: never reposted");

    // 4. Kill the stand-in's process group.
    // SAFETY: plain signal to a process group the test created.
    unsafe {
        libc::killpg(pgid, libc::SIGKILL);
    }
    assert!(wait_until(Duration::from_secs(5), || pid_dead(standin)
        && pid_dead(sleeper)));
    assert!(lock_free_eventually(&root));

    if death == Death::Stop {
        // The CLI resumes: its bounded call returns (GitFailed) and its fence fails.
        // SAFETY: plain signal to our own child.
        unsafe {
            libc::kill(cli_pid, libc::SIGCONT);
        }
        let _ = cli.wait().unwrap();
        assert!(
            parent_wakes(&root).is_empty(),
            "the stopped executor publishes nothing"
        );
        assert_eq!(journal(&root).parent_state, "pending");
    }

    // 5. The next pass publishes exactly once from a fresh fetch and HEAD read.
    board(&root)
        .conn()
        .execute("UPDATE build_finalizations SET next_attempt_at = NULL", [])
        .unwrap();
    let out = run_exec(&root, None).unwrap();
    assert_eq!(out.status, RunStatus::Completed, "{death:?}: {out:?}");
    assert_eq!(parent_wakes(&root).len(), 1);
    assert_eq!(parent_head(&root).as_deref(), Some(fx.tip.as_str()));
    sup.tick_once().unwrap();
    assert!(
        wait_until(Duration::from_secs(5), || coder_turns(&root) == 1),
        "the parent coder launches once the lock is free"
    );
}

#[test]
fn executor_sigkill_during_parent_git_keeps_writers_out() {
    executor_death_during_parent_git(Death::Kill);
}

#[test]
fn executor_sigstop_during_parent_git_keeps_writers_out() {
    executor_death_during_parent_git(Death::Stop);
}

// --- T-72: the local-merge CLI killed mid-merge ------------------------------------------------

/// Cleanup for [`local_merge_cli_sigkill_mid_merge_keeps_parent_writers_out`], built right after
/// the CLI is spawned. `Drop` never panics (problems are only logged) and never signals the
/// harness's process group: a group is signalled only after a live `getpgid` check shows it is
/// Git's own group or the test-owned CLI group.
struct MergeGuard {
    cli: Option<std::process::Child>,
    cli_pgid: i32,
    harness_pgid: i32,
    release: PathBuf,
    marker: PathBuf,
}

impl MergeGuard {
    /// Runtime refusal (not only a debug assertion) of the harness group and pgids <= 1.
    fn safe_killpg(&self, pg: i32) -> bool {
        if pg <= 1 || pg == self.harness_pgid {
            eprintln!("MergeGuard: refusing to signal process group {pg}");
            return false;
        }
        // SAFETY: plain signal to a validated, test-created process group.
        unsafe { libc::killpg(pg, libc::SIGKILL) == 0 }
    }
}

impl Drop for MergeGuard {
    fn drop(&mut self) {
        // 1. Release the hook (it also exits on its own after ~120s).
        if let Err(e) = fs::write(&self.release, "") {
            eprintln!("MergeGuard: could not write the release file: {e}");
        }
        // 2. A CLI still owned here is killed by pid and reaped.
        if let Some(mut cli) = self.cli.take() {
            let _ = cli.kill();
            let _ = cli.wait();
        }
        // 3. The Git child (not our child: observed via pid_dead, never reaped here).
        let git_pid = fs::read_to_string(&self.marker)
            .ok()
            .and_then(|s| s.split_whitespace().nth(1)?.parse::<i32>().ok())
            .filter(|p| *p > 1);
        let Some(git_pid) = git_pid else { return };
        if !pid_dead(git_pid) {
            // SAFETY: `getpgid` has no memory-safety preconditions.
            let g = unsafe { libc::getpgid(git_pid) };
            let grouped = g > 1 && (g == git_pid || g == self.cli_pgid) && self.safe_killpg(g);
            if !grouped {
                // SAFETY: plain signal to the fixture's Git pid.
                unsafe {
                    libc::kill(git_pid, libc::SIGKILL);
                }
            }
        }
        if !wait_until(Duration::from_secs(5), || pid_dead(git_pid)) {
            eprintln!("MergeGuard: git pid {git_pid} still alive after cleanup");
        }
    }
}

/// T-72 acceptance: `ab merge approve --local` into an active parent is SIGKILLed while its
/// `git merge` child is mid-merge (blocked in `pre-merge-commit`). The orphaned Git child still
/// holds the parent worktree lock, so write-specialist launch and parent sync stay excluded until
/// it exits, even with every Board lease expired.
#[test]
fn local_merge_cli_sigkill_mid_merge_keeps_parent_writers_out() {
    use std::os::unix::process::CommandExt;

    let aux = TempDir::new().unwrap();
    let fx = fixture_with(SUPERVISED_TOML, true);
    let root = fx.root.clone();

    // 1. A parent-only commit makes child2's merge non-fast-forward (a real merge commit).
    fs::write(fx.parent_wt.join("parent.txt"), "parent\n").unwrap();
    git(&fx.parent_wt, &["add", "parent.txt"]);
    git(&fx.parent_wt, &["commit", "-q", "-m", "parent only"]);
    let job = enqueue_parent_coder(&root);

    // `pre-merge-commit` blocks the first merge mid-merge: it records its own pid, Git's pid
    // (its parent) and Git's pgid, then waits for the release file (self-watchdog ~120s).
    let marker = aux.path().join("hook.marker");
    let release = aux.path().join("hook.release");
    let hooks = aux.path().join("hooks");
    fs::create_dir_all(&hooks).unwrap();
    let hook = hooks.join("pre-merge-commit");
    support::write_exec(
        &hook,
        format!(
            "#!/bin/sh\n[ -e '{m}' ] && exit 0\nexec >>'{out}' 2>&1\n\
             echo \"$$ $PPID $(ps -o pgid= -p $PPID | tr -d ' ')\" > '{m}.tmp' && mv '{m}.tmp' '{m}'\n\
             i=0; until [ -e '{r}' ] || [ $i -ge 2400 ]; do sleep 0.05; i=$((i+1)); done\nexit 0\n",
            m = marker.display(),
            r = release.display(),
            out = aux.path().join("hook.out").display(),
        ),
    );
    git(
        &root,
        &["config", "core.hooksPath", hooks.to_str().unwrap()],
    );

    // 2. The real CLI, in a process group the test owns; the guard exists before any assertion.
    // SAFETY: `getpgrp` has no preconditions.
    let harness_pgid = unsafe { libc::getpgrp() };
    let cli = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), &root)
        .args(["merge", "approve", "child2", "--local"])
        .env("AB_ACTOR", "director")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap();
    let cli_pid = cli.id() as i32;
    let mut guard = MergeGuard {
        cli: Some(cli),
        cli_pgid: cli_pid,
        harness_pgid,
        release: release.clone(),
        marker: marker.clone(),
    };
    assert_ne!(cli_pid, harness_pgid, "the CLI leads a test-owned group");

    // 3. Synchronize (recorded, not asserted yet: the negative control must fail at step 5).
    assert!(
        wait_until(Duration::from_secs(30), || marker.exists()),
        "the merge never reached pre-merge-commit"
    );
    let ids: Vec<i32> = fs::read_to_string(&marker)
        .unwrap()
        .split_whitespace()
        .map(|p| p.parse().unwrap())
        .collect();
    let (git_pid, git_pgid) = (ids[1], ids[2]);
    let diag_switched = wait_until(Duration::from_secs(10), || {
        WorktreeLock::read_diag(&root, "parent").is_some_and(|d| {
            d.pid == git_pid as u32 && d.pgid == git_pid as u32 && d.holder == "merge-local"
        })
    });

    // 4. SIGKILL the CLI by pid only; its Git child survives mid-merge. Then the leases "expire",
    // so only the kernel lock can exclude.
    let mut cli = guard.cli.take().unwrap();
    cli.kill().unwrap();
    cli.wait().unwrap();
    assert!(pid_dead(cli_pid));
    assert!(!pid_dead(git_pid), "git is still mid-merge");
    let mut b = board(&root);
    b.expire_lease_for_tests("merge:ab/parent").unwrap();
    b.expire_lease_for_tests("worktree-write:parent").unwrap();
    drop(b);

    // 5. Exclusion while the orphaned Git child lives.
    assert!(
        WorktreeLock::try_acquire(&root, "parent")
            .unwrap()
            .is_none(),
        "the orphaned git merge must still hold the parent worktree lock"
    );
    let log_path = aux.path().join("supervisor.log");
    let buffer = Arc::new(autobuild::supervisor::SupervisorLogBuffer::new(1000));
    let mut sup = autobuild::supervisor::Supervisor::with_log_sink(
        root.clone(),
        autobuild::config::Config::load(&root).unwrap(),
        autobuild::supervisor::SupervisorLogSink::buffered(buffer, log_path.clone()),
    );
    sup.startup().unwrap();
    for _ in 0..3 {
        sup.tick_once().unwrap();
    }
    assert_eq!(coder_turns(&root), 0, "no parent write specialist launches");
    assert_eq!(job_status(&root, &job), "queued");
    let out = run_exec(&root, None).unwrap();
    assert_eq!(out.status, RunStatus::Pending, "{out:?}");
    let j = journal(&root);
    assert_eq!(j.parent_state, "pending");
    assert!(
        j.last_error
            .as_deref()
            .unwrap_or("")
            .contains("parent worktree lock"),
        "{:?}",
        j.last_error
    );
    assert!(parent_wakes(&root).is_empty());

    // 6. Diagnostics and process groups.
    assert!(
        diag_switched,
        "the lock diagnostics named the Git child while it ran"
    );
    let log = fs::read_to_string(&log_path).unwrap_or_default();
    assert!(
        log.contains(&format!("pid {git_pid}")),
        "the refusal names the Git child: {log}"
    );
    assert_eq!(git_pid, git_pgid, "git leads its own process group");
    assert_ne!(git_pgid, cli_pid);
    assert_ne!(git_pgid, harness_pgid);

    // 7. Release: Git finishes (or dies on SIGPIPE; either way it exits) and the lock frees.
    fs::write(&release, "").unwrap();
    assert!(
        wait_until(Duration::from_secs(30), || pid_dead(git_pid)),
        "git never exited after the release"
    );
    assert!(lock_free_eventually(&root));

    // Parent sync now acquires the lock and decides on the worktree itself (the parent-only
    // commit, plus whatever the orphaned merge recorded, makes it a non-lock skip). The journal's
    // `last_error` still carries the earlier refusal, so assert on the decided outcome instead.
    board(&root)
        .conn()
        .execute("UPDATE build_finalizations SET next_attempt_at = NULL", [])
        .unwrap();
    let out = run_exec(&root, None).unwrap();
    assert_eq!(out.status, RunStatus::Completed, "{out:?}");
    assert!(
        matches!(out.parent_sync.as_deref(), Some("diverged" | "dirty")),
        "{out:?}"
    );
    assert_eq!(journal(&root).parent_state, "done");

    // The queued write specialist launches.
    sup.tick_once().unwrap();
    assert!(
        wait_until(Duration::from_secs(10), || coder_turns(&root) == 1),
        "the parent coder launches once the lock is free"
    );
    drop(guard);
}

/// T-76 fixture for Supervisor admission escalation tests: the child's parent step is completed
/// first (lock free), so no finalizer pass contends for the lock and only admission can escalate.
fn admission_fixture() -> Fx {
    let fx = fixture_with(SUPERVISED_TOML, true);
    let out = run_exec(&fx.root, None).unwrap();
    assert_eq!(out.status, RunStatus::Completed, "{out:?}");
    fx
}

/// Holds `parent`'s worktree lock from this test process with a diagnostic record that is stale by
/// construction (no env var or sleep needed). Returns the lock and the pid named in notices.
fn hold_parent_lock_stale(root: &Path) -> (WorktreeLock, i32) {
    let lock = WorktreeLock::try_acquire(root, "parent")
        .unwrap()
        .expect("the parent lock is free");
    let pid = std::process::id();
    // SAFETY: `getpgrp` has no preconditions.
    let pgid = u32::try_from(unsafe { libc::getpgrp() }).unwrap();
    lock.write_diag(&autobuild::worktree_lock::LockDiag {
        pid,
        pgid,
        started_at: "2000-01-01T00:00:00Z".into(),
        holder: "t76-test".into(),
    })
    .unwrap();
    (lock, pid as i32)
}

/// A second queued parent coder (duplicate writer; `force` bypasses the duplicate-job check).
fn enqueue_parent_coder_forced(root: &Path) -> String {
    let mut b = board(root);
    let parent = b.get_build_by_slug("parent").unwrap().unwrap();
    b.enqueue_specialist_job(&parent.id, "coder", None, "implement", true, true)
        .unwrap()
        .id
}

fn supervisor(root: &Path) -> autobuild::supervisor::Supervisor {
    let buffer = Arc::new(autobuild::supervisor::SupervisorLogBuffer::new(1000));
    let log_path = root.join(".autobuild").join("t76-supervisor.log");
    let mut sup = autobuild::supervisor::Supervisor::with_log_sink(
        root.to_path_buf(),
        autobuild::config::Config::load(root).unwrap(),
        autobuild::supervisor::SupervisorLogSink::buffered(buffer, log_path),
    );
    sup.startup().unwrap();
    sup
}

/// T-76: a single admission refusal (possibly a sibling thread's fork-to-exec window) never
/// escalates, even when two queued writers of one build are both refused in the same tick; only a
/// refusal in a later tick does, and then exactly once.
#[test]
fn admission_lock_escalation_needs_refusals_in_two_ticks() {
    let fx = admission_fixture();
    let root = fx.root.clone();
    let job_a = enqueue_parent_coder(&root);
    let job_b = enqueue_parent_coder_forced(&root);
    assert_ne!(job_a, job_b, "two distinct writer jobs");
    assert_eq!(job_status(&root, &job_a), "queued");
    assert_eq!(job_status(&root, &job_b), "queued");
    let (_lock, pid) = hold_parent_lock_stale(&root);

    let mut sup = supervisor(&root);
    assert_eq!(escalations(&root, pid), 0, "startup does not escalate");
    sup.tick_once().unwrap();
    assert_eq!(
        escalations(&root, pid),
        0,
        "tick 1: two same-tick refusals never escalate"
    );
    assert_eq!(job_status(&root, &job_a), "queued");
    assert_eq!(job_status(&root, &job_b), "queued");
    assert_eq!(coder_turns(&root), 0);

    sup.tick_once().unwrap();
    assert_eq!(
        escalations(&root, pid),
        1,
        "tick 2: refused again ⇒ one notice"
    );
    for tick in 3..=4 {
        sup.tick_once().unwrap();
        assert_eq!(escalations(&root, pid), 1, "tick {tick}: deduplicated");
    }
    assert_eq!(coder_turns(&root), 0, "no writer launched while held");
}

/// T-76: a successful admission acquisition resets the escalation streak, so the next refusal is
/// again a first strike.
#[test]
fn admission_lock_success_resets_escalation_gate() {
    let fx = admission_fixture();
    let root = fx.root.clone();
    let job_a = enqueue_parent_coder(&root);
    let (lock, pid) = hold_parent_lock_stale(&root);

    let mut sup = supervisor(&root);
    sup.tick_once().unwrap();
    assert_eq!(escalations(&root, pid), 0, "tick 1: first strike");
    assert_eq!(job_status(&root, &job_a), "queued");

    drop(lock);
    sup.tick_once().unwrap();
    assert_ne!(
        job_status(&root, &job_a),
        "queued",
        "tick 2 acquires the lock and launches"
    );
    // Enqueued before any later admission tick, so `begin_tick` pruning (no queued writer) cannot
    // reset the streak by itself: only the tick-2 acquisition may.
    let job_b = enqueue_parent_coder_forced(&root);
    assert!(
        wait_until(Duration::from_secs(10), || job_status(&root, &job_a)
            != "running"),
        "the launched no-op turn finishes"
    );
    assert_eq!(job_status(&root, &job_b), "queued");
    let (_lock, pid2) = hold_parent_lock_stale(&root);
    assert_eq!(pid2, pid);

    sup.tick_once().unwrap();
    assert_eq!(
        escalations(&root, pid),
        0,
        "tick 3: first strike after the reset"
    );
    assert_eq!(job_status(&root, &job_b), "queued");
    sup.tick_once().unwrap();
    assert_eq!(escalations(&root, pid), 1, "tick 4: second-tick refusal");
}

#[test]
fn remote_sync_fast_forwards_only_the_bound_parent_change() -> anyhow::Result<()> {
    let fx = parent_fixture(VERIFY_TOML, false, true);
    let db = board(&fx.root);
    let parent = db.get_build_by_slug("parent")?.unwrap();
    let web = db.get_change(&parent.id, "web")?.unwrap();
    assert!(web.verify_receipt_id.is_some());
    assert_eq!(run_exec(&fx.root, None)?.status, RunStatus::Completed);
    assert_eq!(git(&fx.parent_wt, &["rev-parse", "HEAD"]), fx.tip);
    let api = db
        .list_changes(&parent.id)?
        .into_iter()
        .find(|c| c.branch == "ab/parent")
        .unwrap();
    assert_eq!(api.head_sha, Some(fx.tip));
    assert_eq!(api.verify_status, "none");
    assert_eq!(
        db.get_change(&parent.id, "web")?.unwrap().verify_receipt_id,
        web.verify_receipt_id
    );
    assert_eq!(parent_wakes(&fx.root).len(), 1);
    Ok(())
}
