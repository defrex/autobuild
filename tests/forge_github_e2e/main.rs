#![cfg(unix)]
//! T-65: offline end-to-end tests of the GitHub forge integration (`docs/design/forge.md`).
//!
//! Real `ab` (`Service` + `Supervisor` in-process, plus the `ab` CLI) drives the real
//! `ab-forge-github` binary, which talks HTTP to a loopback mock GitHub ([`mock_github`]). The
//! adapter runs under `env -i` with only `AB_GITHUB_API_BASE` (the mock) and a dummy
//! `GITHUB_TOKEN`, so no inherited credential, proxy or API base can reach the real GitHub.
//!
//! Waits never sleep a fixed time: [`wait_until`] polls, and [`Harness::settle`] proves every
//! forge event observed after a change has been routed (see its docs).

mod mock_github;
#[path = "../support/mod.rs"]
mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

use autobuild::board::Board;
use autobuild::config::board_db_path;
use autobuild::service::Service;

use mock_github::{BASE, LogEntry, MergeMode, MockGitHub, check_run, comment, pull, review};

const WAIT: Duration = Duration::from_secs(45);
/// The stale PR head the forge reports before the "push".
const STALE: &str = "5a1e5a1e5a1e5a1e5a1e5a1e5a1e5a1e5a1e5a1e";
/// The head a concurrent push moves the PR to between pre-check and PUT (A5b).
const RACE: &str = "ace0ace0ace0ace0ace0ace0ace0ace0ace0ace0";
/// The sentinel build's PR head.
const SENTINEL_SHA: &str = "5e575e575e575e575e575e575e575e575e575e57";

// --- adapter binary ------------------------------------------------------------------------------

/// The `ab-forge-github` binary, built fresh once per test process.
///
/// Root tests cannot use `CARGO_BIN_EXE_ab-forge-github` (core must not depend on the adapter;
/// `tests/workspace_boundaries.rs`), and a sibling `target/debug/ab-forge-github` may be stale
/// for a targeted run. So this always runs one `cargo build` into an isolated target directory
/// (no contention with the outer build directory; cargo's fingerprinting keeps it incremental).
/// `--locked` only forbids lockfile changes; it is not an offline guarantee. The build is tried
/// `--offline` first (dependencies are normally cached by the outer build) and falls back to a
/// networked build only when `CARGO_NET_OFFLINE` is not set to `true`.
fn forge_bin() -> &'static Path {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let src_root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let target_dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("forge-e2e");
        let build = |offline: bool| {
            let mut cmd = Command::new(env!("CARGO"));
            cmd.current_dir(src_root)
                .arg("build")
                .arg("--manifest-path")
                .arg(src_root.join("Cargo.toml"))
                .args([
                    "--locked",
                    "-p",
                    "ab-forge-github",
                    "--bin",
                    "ab-forge-github",
                ])
                .arg("--target-dir")
                .arg(&target_dir);
            if offline {
                cmd.arg("--offline");
            }
            cmd.output().expect("spawn cargo build for ab-forge-github")
        };
        let mut out = build(true);
        let offline_only = std::env::var("CARGO_NET_OFFLINE").is_ok_and(|v| v == "true");
        if !out.status.success() && !offline_only {
            out = build(false);
        }
        assert!(
            out.status.success(),
            "building ab-forge-github failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let bin = target_dir.join("debug").join("ab-forge-github");
        assert!(bin.is_file(), "missing {}", bin.display());
        bin
    })
}

// --- small helpers (mirroring tests/forge_adapter.rs) ---------------------------------------------

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git command failed to spawn");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn git_ok(dir: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap()
        .status
        .success()
}

fn init_temp_repo() -> TempDir {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    run_git(root, &["init", "-b", "main"]);
    run_git(root, &["config", "user.name", "Test User"]);
    run_git(root, &["config", "user.email", "test@example.com"]);
    fs::write(
        root.join(".gitignore"),
        ".autobuild/\n.agents/\n.claude/\nautobuild.toml\n*.sh\n",
    )
    .unwrap();
    fs::write(root.join("README.md"), "# test\n").unwrap();
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-m", "initial"]);
    tmp
}

fn wait_until<F: FnMut() -> bool>(timeout: Duration, mut pred: F) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(30));
    }
    pred()
}

fn svc(root: &Path, actor: &str, build: Option<&str>) -> Service {
    support::service_for_repo(root.to_path_buf(), actor.into(), build.map(str::to_string)).unwrap()
}

fn board(root: &Path) -> Board {
    Board::open_and_init(&board_db_path(root)).unwrap()
}

fn build(root: &Path, slug: &str) -> autobuild::board::Build {
    board(root).get_build_by_slug(slug).unwrap().unwrap()
}

fn commit_and_verify(d: &Service, slug: &str) -> String {
    let wt = PathBuf::from(&d.build_show(Some(slug)).unwrap().build.worktree_path);
    fs::write(wt.join(format!("{slug}.txt")), "feature change\n").unwrap();
    run_git(&wt, &["add", "."]);
    run_git(&wt, &["commit", "-m", "implement feature"]);
    let receipt = d.verify_build(Some(slug)).unwrap();
    assert!(receipt.clean && receipt.passed);
    run_git(&wt, &["rev-parse", "HEAD"])
}

fn messages(root: &Path, channel: &str) -> Vec<String> {
    svc(root, "director", None)
        .msg_read(channel, None, None, 1000)
        .unwrap()
        .into_iter()
        .map(|m| m.body)
        .collect()
}

fn count_msgs(root: &Path, channel: &str, needle: &str) -> usize {
    messages(root, channel)
        .iter()
        .filter(|b| b.contains(needle))
        .count()
}

/// Wakes for `target` caused by a message whose body contains `needle`.
fn wakes_from(root: &Path, target: &str, needle: &str) -> i64 {
    board(root)
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM wakes w JOIN messages m ON m.id = w.message_id
             WHERE w.target = ?1 AND instr(m.body, ?2) > 0",
            rusqlite::params![target, needle],
            |r| r.get(0),
        )
        .unwrap()
}

fn scalar(root: &Path, sql: &str, param: &str) -> i64 {
    board(root)
        .conn()
        .query_row(sql, [param], |r| r.get(0))
        .unwrap()
}

fn seen_rows(root: &Path, build_id: &str) -> i64 {
    scalar(
        root,
        "SELECT COUNT(*) FROM forge_events_seen WHERE build_id = ?1",
        build_id,
    )
}

fn seen_key(root: &Path, key: &str) -> bool {
    scalar(
        root,
        "SELECT COUNT(*) FROM forge_events_seen WHERE dedupe_key = ?1",
        key,
    ) == 1
}

fn journal_complete(root: &Path, slug: &str) -> bool {
    let b = board(root);
    let Some(build) = b.get_build_by_slug(slug).unwrap() else {
        return false;
    };
    build.status == "merged"
        && b.get_build_finalization(&build.id)
            .unwrap()
            .is_some_and(|j| j.is_complete())
}

fn ticket_status(root: &Path, slug: &str) -> String {
    let b = board(root);
    let id = build(root, slug).ticket_id.unwrap();
    b.get_ticket(&id).unwrap().unwrap().status
}

fn short(sha: &str) -> &str {
    &sha[..7]
}

fn is_get(e: &LogEntry, route: &str) -> bool {
    e.method == "GET" && e.route() == route
}

/// `ab --json merge approve <slug> [args…]` as the Director, through the real CLI.
fn cli_approve(root: &Path, slug: &str, extra: &[&str]) -> (bool, Value, String) {
    let out = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), root)
        .env("AB_ACTOR", "director")
        .args(["--json", "merge", "approve", slug])
        .args(extra)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let json = serde_json::from_str(stdout.trim()).unwrap_or(Value::Null);
    (out.status.success(), json, format!("{stdout}\n{stderr}"))
}

// --- harness ---------------------------------------------------------------------------------------

struct Harness {
    _tmp: TempDir,
    root: PathBuf,
    mock: MockGitHub,
    /// `feat`'s verified HEAD.
    head: String,
    sup: Option<RunningSupervisor>,
    next_check_id: u64,
}

struct RunningSupervisor {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl RunningSupervisor {
    fn start(root: &Path) -> Self {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let root = root.to_path_buf();
        let handle = thread::spawn(move || {
            let cfg = autobuild::config::Config::load(&root).unwrap();
            let mut sup = autobuild::supervisor::Supervisor::new(root.clone(), cfg);
            sup.set_watch_backoff_for_tests(
                Duration::from_millis(50),
                Duration::from_millis(400),
                Duration::from_secs(2),
            );
            sup.set_forge_poll_interval_for_tests(1);
            let _ = sup.run_until_shutdown(flag);
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }

    fn is_running(&self) -> bool {
        self.handle.as_ref().is_some_and(|h| !h.is_finished())
    }
}

impl Drop for RunningSupervisor {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct Setup<'a> {
    merge_policy: &'a str,
    /// Extra `[forge.github]` lines.
    github_extra: &'a str,
    /// `feat`'s PR head on the mock; `None` = the verified HEAD.
    feat_pr_head: Option<&'a str>,
}

impl Harness {
    /// A repo with builds `feat` (verified, PR #1 on the mock) and `sentinel` (PR #2), neither
    /// linked on the Board yet, and a Supervisor watching through the real adapter.
    fn start(setup: Setup<'_>) -> Self {
        let bin = forge_bin();
        let mock = MockGitHub::start();
        let tmp = init_temp_repo();
        let root = tmp.path().to_path_buf();
        let runner = root.join("noop.sh");
        fs::write(&runner, "#!/bin/sh\nexit 0\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&runner, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let cmd = json!([
            "env",
            "-i",
            format!("AB_GITHUB_API_BASE={}", mock.base),
            format!("GITHUB_TOKEN={}", mock_github::TOKEN),
            bin.to_str().unwrap(),
        ]);
        fs::write(
            root.join("autobuild.toml"),
            format!(
                "base_branch = \"main\"\n\
                 [director]\nmode = \"interactive\"\n\
                 [runtime]\npoll_interval_ms = 50\n\
                 [roles.default]\nrunner = \"cmd:{}\"\n\
                 [verify]\ncommands = [\"true\"]\n\n\
                 [forge]\nprovider = \"github\"\nmerge_policy = \"{}\"\ncommand = {cmd}\n\
                 [forge.github]\nrepo = \"o/r\"\n{}",
                runner.display(),
                setup.merge_policy,
                setup.github_extra,
            ),
        )
        .unwrap();
        let d = svc(&root, "director", None);
        d.init(false).unwrap();
        let t = d.ticket_create("Feature", "Body", "ready", None).unwrap();
        d.build_start(&t.id, Some("feat"), None).unwrap();
        let head = commit_and_verify(&d, "feat");
        let t2 = d.ticket_create("Sentinel", "Body", "ready", None).unwrap();
        d.build_start(&t2.id, Some("sentinel"), None).unwrap();
        {
            let mut st = mock.state();
            let feat_head = setup.feat_pr_head.unwrap_or(&head).to_string();
            st.pulls.insert(1, pull(1, "ab/feat", &feat_head));
            st.pulls.insert(2, pull(2, "ab/sentinel", SENTINEL_SHA));
        }
        Self {
            _tmp: tmp,
            root,
            mock,
            head,
            sup: None,
            next_check_id: 1000,
        }
    }

    fn run(&mut self) {
        self.sup = Some(RunningSupervisor::start(&self.root));
    }

    /// Both PRs auto-attached by branch.
    fn wait_discovered(&self, feat_head: &str) {
        assert!(
            wait_until(WAIT, || {
                let f = build(&self.root, "feat");
                let s = build(&self.root, "sentinel");
                f.pr_number == Some(1)
                    && f.pr_url.as_deref() == Some("https://github.com/o/r/pull/1")
                    && f.pr_state.as_deref() == Some("open")
                    && f.pr_head_sha.as_deref() == Some(feat_head)
                    && s.pr_number == Some(2)
            }),
            "PR discovery never attached: {:?}",
            build(&self.root, "feat")
        );
    }

    /// Barrier: every forge event from a poll cycle that *began* after this call has been
    /// routed to the Board when it returns.
    ///
    /// The adapter polls tracked builds serially each cycle, writes events to stdout in order,
    /// and the Supervisor routes them serially. Three new `GET /pulls/2` (sentinel) requests
    /// mean the cycle containing the second one started after this call and finished before the
    /// third. Then a uniquely named failing check on the sentinel is flipped; once its
    /// `CI failed` post exists, everything published before it (that whole cycle) was routed.
    fn settle(&mut self) {
        let since = self.mock.log_len();
        let pulls2 = format!("{BASE}/pulls/2");
        assert!(
            wait_until(WAIT, || self
                .mock
                .count_since(since, |e| is_get(e, &pulls2))
                >= 3),
            "sentinel PR was not polled"
        );
        self.next_check_id += 1;
        let id = self.next_check_id;
        let name = format!("settle-{id}");
        self.mock.state().checks.insert(
            SENTINEL_SHA.into(),
            vec![check_run(id, &name, "completed", Some("failure"))],
        );
        assert!(
            wait_until(WAIT, || count_msgs(
                &self.root,
                "build-sentinel",
                &format!("CI failed on PR #2 at `{}`: {name}", short(SENTINEL_SHA))
            ) == 1),
            "settle sentinel {name} never routed"
        );
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        // Stop the Supervisor (and its adapter) before the mock and temp repo go away.
        self.sup.take();
    }
}

// --- tests -----------------------------------------------------------------------------------------

/// Ticket scenarios 1–5: discovery, 304 polling, CI failed/passed, human review vs bot comment,
/// and Director landing (stale preflight, atomic PUT race, success).
#[test]
fn pr_lifecycle_discovery_etag_ci_reviews_and_director_merge() {
    let mut h = Harness::start(Setup {
        merge_policy: "director",
        github_extra: "",
        feat_pr_head: Some(STALE),
    });
    let root = h.root.clone();
    let head = h.head.clone();
    {
        let mut st = h.mock.state();
        st.checks.insert(
            STALE.into(),
            vec![check_run(10, "unit", "in_progress", None)],
        );
        st.issue_comments.insert(
            1,
            vec![comment(
                500,
                "pre-existing note",
                "carol",
                "User",
                "2026-01-01T00:00:00Z",
            )],
        );
    }
    h.run();

    // 1. Discovery by branch attaches the PR; the pre-existing comment is baseline only.
    h.wait_discovered(STALE);
    h.settle();
    assert_eq!(count_msgs(&root, "build-feat", "pre-existing note"), 0);
    assert_eq!(
        count_msgs(&root, "build-feat", "CI "),
        0,
        "pending CI is never posted"
    );

    // 2. Conditional re-polls answer 304 and produce nothing new.
    let feat = build(&root, "feat");
    let msgs_before = messages(&root, "build-feat").len();
    let seen_before = seen_rows(&root, &feat.id);
    let since = h.mock.log_len();
    let routes = [
        format!("{BASE}/pulls/1"),
        format!("{BASE}/commits/{STALE}/check-runs"),
        format!("{BASE}/pulls/1/reviews"),
    ];
    assert!(
        wait_until(WAIT, || routes.iter().all(|r| h
            .mock
            .count_since(since, |e| is_get(e, r)
                && e.status == 304
                && e.if_none_match.is_some())
            >= 2)),
        "no conditional 304 re-polls: {:#?}",
        h.mock.log().iter().rev().take(20).collect::<Vec<_>>()
    );
    h.settle();
    assert_eq!(messages(&root, "build-feat").len(), msgs_before);
    assert_eq!(seen_rows(&root, &feat.id), seen_before);

    // 3. CI failure wakes the Lead with the failing check; a rerun pass is posted once too.
    h.mock.state().checks.insert(
        STALE.into(),
        vec![check_run(11, "unit", "completed", Some("failure"))],
    );
    let failed = format!(
        "@lead:feat CI failed on PR #1 at `{}`: unit (https://ci.example/run/11) — inspect with `gh run view --log-failed`.",
        short(STALE)
    );
    assert!(
        wait_until(WAIT, || count_msgs(&root, "build-feat", &failed) == 1),
        "{:#?}",
        messages(&root, "build-feat")
    );
    assert_eq!(wakes_from(&root, "lead:feat", "CI failed"), 1);
    svc(&root, "lead:feat", Some("feat"))
        .build_update(
            Some("feat"),
            Some("ready_to_merge"),
            Some("merging"),
            None,
            None,
        )
        .unwrap();
    h.mock.state().checks.insert(
        STALE.into(),
        vec![
            check_run(11, "unit", "completed", Some("failure")),
            check_run(12, "unit", "completed", Some("success")),
        ],
    );
    let passed = format!("@lead:feat CI passed on PR #1 at `{}`.", short(STALE));
    assert!(wait_until(WAIT, || count_msgs(
        &root,
        "build-feat",
        &passed
    ) == 1));
    assert!(wait_until(WAIT, || count_msgs(
        &root,
        "merges",
        "@director CI passed on PR #1 for `feat` (ready to merge)."
    ) == 1));
    assert_eq!(wakes_from(&root, "lead:feat", "CI passed"), 1);
    h.settle();
    assert_eq!(count_msgs(&root, "build-feat", "CI failed"), 1);
    assert_eq!(count_msgs(&root, "build-feat", "CI passed"), 1);

    // 4. A human review wakes the Lead; a bot comment, and an agent-tagged comment from the
    // human's own login (forge.md §7.1), are recorded but suppressed.
    {
        let mut st = h.mock.state();
        let comments = st.issue_comments.get_mut(&1).unwrap();
        comments.push(comment(
            501,
            "Automated coverage report",
            "ci-bot[bot]",
            "Bot",
            "2026-01-02T00:00:00Z",
        ));
        comments.push(comment(
            502,
            "🤖 Autobuild · lead · feat\nAddressed in abc1234",
            "alice",
            "User",
            "2026-01-02T12:00:00Z",
        ));
        st.reviews.insert(
            1,
            vec![review(
                601,
                "CHANGES_REQUESTED",
                "Please rename foo",
                "alice",
                "2026-01-03T00:00:00Z",
            )],
        );
    }
    assert!(
        wait_until(WAIT, || count_msgs(
            &root,
            "build-feat",
            "@lead:feat New PR #1 review by alice (changes requested): > Please rename foo — https://github.com/o/r/pull/1#review-601"
        ) == 1),
        "{:#?}",
        messages(&root, "build-feat")
    );
    assert_eq!(wakes_from(&root, "lead:feat", "Please rename foo"), 1);
    assert!(wait_until(WAIT, || seen_key(
        &root,
        "review:1:issue_comment:501"
    )));
    assert!(wait_until(WAIT, || seen_key(
        &root,
        "review:1:issue_comment:502"
    )));
    h.settle();
    for ch in ["build-feat", "merges", "escalations", "general"] {
        assert_eq!(count_msgs(&root, ch, "ci-bot"), 0, "{ch}");
        assert_eq!(count_msgs(&root, ch, "coverage report"), 0, "{ch}");
        assert_eq!(count_msgs(&root, ch, "Addressed in"), 0, "{ch}");
    }
    assert_eq!(wakes_from(&root, "lead:feat", "Addressed in"), 0);
    assert_eq!(count_msgs(&root, "build-feat", "Please rename foo"), 1);

    let main_before = run_git(&root, &["rev-parse", "main"]);
    let wt = PathBuf::from(build(&root, "feat").worktree_path);
    let puts = |m: &MockGitHub| {
        m.log()
            .into_iter()
            .filter(|e| e.method == "PUT")
            .collect::<Vec<_>>()
    };

    // 5a. Preflight: the remote head is stale ⇒ a clean, actionable refusal and no PUT.
    let (ok, _, out) = cli_approve(&root, "feat", &[]);
    assert!(!ok, "{out}");
    assert!(out.contains("git push --force-with-lease"), "{out}");
    assert!(out.contains(short(STALE)), "{out}");
    let b = build(&root, "feat");
    assert_ne!(b.status, "merged");
    assert!(wt.exists());
    assert!(
        board(&root)
            .get_active_lease("merge:main")
            .unwrap()
            .is_none()
    );
    assert!(puts(&h.mock).is_empty());

    // 5b. The head moves between the adapter's pre-check GET and its PUT: GitHub's atomic sha
    // guard answers 409 and nothing is merged, deleted or cleaned up.
    h.mock.set_head(1, &head);
    h.mock.race_head_on_put(1, RACE);
    let (ok, _, out) = cli_approve(&root, "feat", &[]);
    assert!(!ok, "{out}");
    assert!(out.contains(short(RACE)), "{out}");
    assert!(out.contains("--force-with-lease"), "{out}");
    let p = puts(&h.mock);
    assert_eq!(p.len(), 1, "{p:#?}");
    assert_eq!(p[0].status, 409);
    assert_eq!(p[0].body.as_ref().unwrap()["sha"], head.as_str());
    assert!(h.mock.state().deleted_refs.is_empty());
    let b = build(&root, "feat");
    assert_ne!(b.status, "merged");
    assert_eq!(b.merge_approved_by, None);
    assert_ne!(ticket_status(&root, "feat"), "done");
    assert!(wt.exists());
    assert!(git_ok(
        &root,
        &["show-ref", "--verify", "refs/heads/ab/feat"]
    ));
    assert!(
        board(&root)
            .get_active_lease("merge:main")
            .unwrap()
            .is_none()
    );
    assert_eq!(run_git(&root, &["rev-parse", "main"]), main_before);
    assert_eq!(count_msgs(&root, "merges", "Merged `feat`"), 0);

    // 5c. The verified head is pushed: the Director lands the PR through the forge. PR reads are
    // frozen so the CLI (not the poller's `pr_merged`) deterministically finalizes.
    h.mock.set_head(1, &head);
    h.mock.freeze_pull_reads(true);
    let (ok, res, out) = cli_approve(&root, "feat", &[]);
    h.mock.freeze_pull_reads(false);
    assert!(ok, "{out}");
    assert_eq!(res["outcome"], "merged", "{res}");
    assert_eq!(res["path"], "forge", "{res}");
    assert_eq!(res["pr_number"], 1, "{res}");
    let p = puts(&h.mock);
    let last = p.last().unwrap();
    assert_eq!(last.status, 200);
    assert_eq!(last.body.as_ref().unwrap()["sha"], head.as_str());
    assert_eq!(h.mock.state().deleted_refs, vec!["ab/feat".to_string()]);
    assert!(
        wait_until(WAIT, || journal_complete(&root, "feat")),
        "finalization never completed"
    );
    let b = build(&root, "feat");
    assert_eq!(b.status, "merged");
    assert_eq!(b.pr_state.as_deref(), Some("merged"));
    assert_eq!(b.merge_approved_by.as_deref(), Some("director"));
    assert!(!wt.exists());
    assert!(!git_ok(
        &root,
        &["show-ref", "--verify", "refs/heads/ab/feat"]
    ));
    assert_eq!(ticket_status(&root, "feat"), "done");
    let bd = board(&root);
    assert!(bd.get_active_lease("merge:main").unwrap().is_none());
    assert!(
        bd.get_active_lease(&format!("ticket:{}", b.ticket_id.as_deref().unwrap()))
            .unwrap()
            .is_none()
    );
    h.settle();
    assert_eq!(count_msgs(&root, "merges", "Merged `feat` (PR #1)"), 1);
    assert_eq!(wakes_from(&root, "director", "Merged `feat`"), 0);
    h.mock.assert_clean();
}

/// Ticket scenario 6 (+ requirement 1): under `merge_policy = "human"` a merge on GitHub
/// auto-finalizes the build without any Director turn.
#[test]
fn external_merge_auto_finalizes_without_director_turn() {
    let mut h = Harness::start(Setup {
        merge_policy: "human",
        github_extra: "",
        feat_pr_head: None,
    });
    let root = h.root.clone();
    let head = h.head.clone();
    h.run();
    h.wait_discovered(&head);

    // Requirement 1, live: the Lead prompt carries the forge policy and the auto-attached PR.
    let cfg = autobuild::config::Config::load(&root).unwrap();
    let ctx = autobuild::forge::prompt_context(&cfg);
    let prompt = autobuild::runner::compose_lead_prompt_with(
        &root,
        &build(&root, "feat"),
        None,
        &[],
        &[],
        &[],
        ctx.as_ref(),
        &[],
    )
    .unwrap();
    assert!(prompt.contains("merge_policy: `human`"), "{prompt}");
    assert!(
        prompt.contains(&format!(
            "- Linked PR: #1 [open] `https://github.com/o/r/pull/1` (forge head `{}`)",
            short(&head)
        )),
        "{prompt}"
    );

    let wt = PathBuf::from(build(&root, "feat").worktree_path);
    h.mock.merge_externally(1, "alice");
    assert!(
        wait_until(WAIT, || journal_complete(&root, "feat")),
        "external merge never finalized: {:?}",
        build(&root, "feat")
    );
    let b = build(&root, "feat");
    let j = board(&root).get_build_finalization(&b.id).unwrap().unwrap();
    assert_eq!(j.source, "forge_event");
    assert_eq!(b.merge_approved_by.as_deref(), Some("forge:alice"));
    assert!(!wt.exists());
    assert!(!git_ok(
        &root,
        &["show-ref", "--verify", "refs/heads/ab/feat"]
    ));
    assert_eq!(ticket_status(&root, "feat"), "done");
    h.settle();
    assert_eq!(count_msgs(&root, "merges", "Merged `feat`"), 1);
    assert_eq!(
        scalar(
            &root,
            "SELECT COUNT(*) FROM wakes WHERE target = ?1",
            "director"
        ),
        0
    );
    assert_eq!(
        scalar(
            &root,
            "SELECT COUNT(*) FROM turn_runs WHERE actor = ?1",
            "director"
        ),
        0
    );
    assert_eq!(h.mock.count(|e| e.method == "PUT"), 0);
    h.mock.assert_clean();
}

/// Ticket scenario 7 (+ 429): rate limiting and an outage surface once in `#escalations`
/// without taking `ab up` down, and `ab merge approve --local` still lands the build.
#[test]
fn rate_limit_and_outage_diagnostics_then_local_fallback() {
    let mut h = Harness::start(Setup {
        merge_policy: "director",
        github_extra: "",
        feat_pr_head: None,
    });
    let root = h.root.clone();
    let head = h.head.clone();
    h.run();
    h.wait_discovered(&head);

    // 429 + Retry-After ⇒ one rate_limited notice, then recovery.
    h.mock.inject("/pulls/1", 429, &[("retry-after", "1")]);
    assert!(
        wait_until(WAIT, || count_msgs(&root, "escalations", "rate_limited")
            >= 1),
        "{:#?}",
        messages(&root, "escalations")
    );
    assert!(wait_until(WAIT, || count_msgs(
        &root,
        "escalations",
        "recovered (rate_limited cleared)"
    ) == 1));
    assert_eq!(
        count_msgs(&root, "escalations", "rate_limited — "),
        1,
        "{:#?}",
        messages(&root, "escalations")
    );

    // A 5xx outage ⇒ exactly one upstream_unreachable notice naming the local fallback.
    h.mock.set_outage(Some(503));
    assert!(
        wait_until(WAIT, || count_msgs(
            &root,
            "escalations",
            "upstream_unreachable"
        ) == 1),
        "{:#?}",
        messages(&root, "escalations")
    );
    let outage: Vec<String> = messages(&root, "escalations")
        .into_iter()
        .filter(|b| b.contains("upstream_unreachable"))
        .collect();
    assert!(
        outage[0].contains("ab merge approve <slug> --local"),
        "{outage:?}"
    );
    // A failed cycle aborts at its first 503, so each 503 is one more backed-off cycle (2s, 4s).
    let since = h.mock.log_len();
    assert!(
        wait_until(WAIT, || h.mock.count_since(since, |e| e.status == 503) >= 2),
        "outage polling stopped"
    );
    assert_eq!(count_msgs(&root, "escalations", "upstream_unreachable"), 1);
    assert!(h.sup.as_ref().unwrap().is_running(), "ab up must survive");
    assert!(
        board(&root)
            .get_active_lease("supervisor")
            .unwrap()
            .is_some(),
        "supervisor lease must still be held"
    );

    // Local fallback lands the build without touching the forge.
    let puts_before = h.mock.count(|e| e.method == "PUT");
    let (ok, res, out) = cli_approve(&root, "feat", &["--local"]);
    assert!(ok, "{out}");
    assert_eq!(res["path"], "local", "{res}");
    assert_eq!(res["outcome"], "merged", "{res}");
    assert_eq!(
        res["merged_sha"].as_str().unwrap(),
        run_git(&root, &["rev-parse", "main"])
    );
    assert_eq!(h.mock.count(|e| e.method == "PUT"), puts_before);
    assert_eq!(puts_before, 0);
    assert!(wait_until(WAIT, || journal_complete(&root, "feat")));
    assert_eq!(ticket_status(&root, "feat"), "done");
    assert!(!git_ok(
        &root,
        &["show-ref", "--verify", "refs/heads/ab/feat"]
    ));

    // Recovery (the sentinel keeps the tracked set non-empty).
    h.mock.set_outage(None);
    assert!(
        wait_until(WAIT, || count_msgs(
            &root,
            "escalations",
            "recovered (unreachable cleared)"
        ) == 1),
        "{:#?}",
        messages(&root, "escalations")
    );
    h.mock.assert_clean();
}

/// A protected branch (405) with `auto_merge = true` queues GitHub auto-merge through GraphQL
/// at the verified head; the build finalizes when the PR lands.
#[test]
fn queued_auto_merge_via_graphql_finalizes_on_land() {
    let mut h = Harness::start(Setup {
        merge_policy: "director",
        github_extra: "auto_merge = true\n",
        feat_pr_head: None,
    });
    let root = h.root.clone();
    let head = h.head.clone();
    h.mock.state().merge_mode = MergeMode::Protected;
    h.run();
    h.wait_discovered(&head);

    let (ok, res, out) = cli_approve(&root, "feat", &[]);
    assert!(ok, "{out}");
    assert_eq!(res["outcome"], "queued", "{res}");
    assert_eq!(res["path"], "forge", "{res}");
    assert!(res["merged_sha"].is_null(), "{res}");
    let puts: Vec<_> = h
        .mock
        .log()
        .into_iter()
        .filter(|e| e.method == "PUT")
        .collect();
    assert_eq!(puts.len(), 1);
    assert_eq!(puts[0].status, 405);
    {
        let st = h.mock.state();
        assert_eq!(st.graphql_calls.len(), 1);
        let call = &st.graphql_calls[0];
        assert_eq!(call["variables"]["oid"], head.as_str(), "{call}");
        assert_eq!(call["variables"]["id"], "PR_node_1", "{call}");
        let query = call["query"].as_str().unwrap();
        assert!(query.contains("enablePullRequestAutoMerge"), "{query}");
        assert!(query.contains("expectedHeadOid:$oid"), "{query}");
        assert!(st.deleted_refs.is_empty(), "no branch deletion on queued");
    }
    let b = build(&root, "feat");
    assert_ne!(b.status, "merged");
    assert_eq!(b.stage, "merging");
    assert!(Path::new(&b.worktree_path).exists());

    h.mock.merge_externally(1, "github-merge-queue");
    assert!(
        wait_until(WAIT, || journal_complete(&root, "feat")),
        "queued merge never finalized"
    );
    let b = build(&root, "feat");
    assert_eq!(b.merge_approved_by.as_deref(), Some("director"));
    assert_eq!(ticket_status(&root, "feat"), "done");
    h.settle();
    assert_eq!(count_msgs(&root, "merges", "Merged `feat`"), 1);
    h.mock.assert_clean();
}
