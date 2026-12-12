use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;

use autobuild::board::{Board, build_channel_id};
use autobuild::config::{Config, ResolvedRoleRunner, artifacts_dir, board_db_path};
use autobuild::runner::{
    AGY_PROMPT_INLINE_MAX_BYTES, PROMPT_MESSAGES_MAX_BYTES, TurnRequest, compose_specialist_prompt,
    run_headless_turn,
};
use autobuild::supervisor::Supervisor;

mod support;

fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("git command failed to spawn");
    assert!(
        out.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_temp_repo(branch: &str) -> TempDir {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    run_git(root, &["init", "-b", branch]);
    run_git(root, &["config", "user.email", "test@autobuild.local"]);
    run_git(root, &["config", "user.name", "Autobuild Test"]);
    fs::write(root.join("README.md"), "# Test Repo\n").unwrap();
    fs::write(root.join(".gitignore"), ".autobuild/\n").unwrap();
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-m", "initial commit"]);
    tmp
}

fn write_config(repo: &Path, body: &str) {
    fs::write(repo.join("autobuild.toml"), body).unwrap();
    run_git(repo, &["add", "autobuild.toml"]);
    run_git(repo, &["commit", "-m", "add autobuild.toml"]);
}

fn stage_init_skills(repo: &Path) {
    run_git(repo, &["add", ".agents"]);
    if fs::symlink_metadata(repo.join(".claude")).is_ok() {
        run_git(repo, &["add", ".claude"]);
    }
}

fn write_executable(path: &Path, body: &str) {
    support::write_exec(path, body);
}

fn wait_until<F: FnMut() -> bool>(timeout: Duration, mut pred: F) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(25));
    }
    pred()
}

struct ChildGuard(Option<Child>);
impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }
}
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

#[test]
fn library_api_bounds_200kib_channel_history_and_preserves_oversized_assignment() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();

    write_config(
        &root,
        r#"
base_branch = "main-v2"

[runtime]
max_concurrent_turns = 2
turn_timeout_seconds = 30
poll_interval_ms = 50
"#,
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    stage_init_skills(&root);
    run_git(&root, &["commit", "-m", "commit skills"]);

    let ticket = director
        .ticket_create(
            "Prompt bounds lib test",
            "Exercise >200 KiB history",
            "ready",
            None,
        )
        .unwrap();
    let build = director
        .build_start(&ticket.id, Some("lib-bounds"), None)
        .unwrap();
    let ch = build_channel_id(&build.slug);

    // Seed >200 KiB across 24 messages directly via Board API (total 25 messages with build_start).
    let db_path = board_db_path(&root);
    let mut board = Board::open_and_init(&db_path).unwrap();
    for i in 1..=24 {
        let body = format!(
            "HISTORY-{i:02}-BEGIN {} HISTORY-{i:02}-END",
            "éλ✓🚀".repeat(800) // 9,600 bytes per message -> >230 KiB total
        );
        board
            .post_message(&ch, None, "planner:lib-bounds", &body, &[])
            .unwrap();
    }

    let recent = board.read_recent_messages(Some(&ch), None, 25).unwrap();
    assert_eq!(recent.len(), 25);
    let total_raw_bytes: usize = recent.iter().map(|m| m.body.len()).sum();
    assert!(total_raw_bytes > 200 * 1024);

    // 1. Normal assignment with >200 KiB channel history -> composed prompt stays well under 64 KiB.
    let small_job = board
        .enqueue_specialist_job(
            &build.id,
            "planner",
            None,
            "NORMAL-ASSIGNMENT-MARKER: draft plan",
            false,
            false,
        )
        .unwrap();
    let small_prompt = compose_specialist_prompt(
        &shared_layout(&root),
        &build,
        &small_job,
        Some("PINNED-LIB-MARKER"),
        &recent,
    )
    .unwrap();
    assert!(small_prompt.len() < AGY_PROMPT_INLINE_MAX_BYTES);
    assert!(small_prompt.contains("PINNED-LIB-MARKER"));
    assert!(small_prompt.contains("NORMAL-ASSIGNMENT-MARKER: draft plan"));
    assert!(small_prompt.contains("HISTORY-24-END"));
    assert!(!small_prompt.contains("HISTORY-01-BEGIN"));
    assert!(small_prompt.contains(&format!("ab msg read {ch}")));

    let recent_start = small_prompt.find("## Recent Build Messages\n").unwrap()
        + "## Recent Build Messages\n".len();
    let recent_end = small_prompt
        .find("\n\n## Your Assignment (from Build Lead)\n")
        .unwrap();
    assert!(recent_end - recent_start <= PROMPT_MESSAGES_MAX_BYTES);

    // 2. Oversized (>150 KiB) assignment seeded via Board API -> preserved verbatim while recent
    // messages stay bounded, and stdin-based runner delivers full prompt without creating a prompt file.
    let huge_assignment = format!(
        "HUGE-ASSIGNMENT-START\n{}\nHUGE-ASSIGNMENT-END",
        "detail-line-λ✓\n".repeat(10_000) // ~180 KiB
    );
    assert!(huge_assignment.len() > 150 * 1024);
    let huge_job = board
        .enqueue_specialist_job(&build.id, "coder", None, &huge_assignment, true, false)
        .unwrap();
    let huge_prompt = compose_specialist_prompt(
        &shared_layout(&root),
        &build,
        &huge_job,
        Some("PINNED-LIB-MARKER"),
        &recent,
    )
    .unwrap();
    assert!(huge_prompt.len() > 150 * 1024);
    assert!(huge_prompt.contains("HUGE-ASSIGNMENT-START"));
    assert!(huge_prompt.contains("HUGE-ASSIGNMENT-END"));

    let req = TurnRequest {
        turn_id: "trn_lib_stdin_huge".into(),
        actor: "coder:lib-bounds".into(),
        role: "coder".into(),
        build_slug: Some(build.slug.clone()),
        build_branch: Some(build.branch.clone()),
        target_branch: Some(build.target_branch.clone()),
        workdir: PathBuf::from(&build.worktree_path),
        repo_root: root.clone(),
        prompt: huge_prompt.clone(),
        runner: ResolvedRoleRunner {
            runner: "sh:wc -c".into(),
            model: None,
            args: Vec::new(),
        },
        timeout_seconds: 15,
        override_scope: None,
        process_registry: None,
    };
    let out = run_headless_turn(&req).unwrap();
    assert_eq!(out.exit_code, 0);
    assert_eq!(out.tail_excerpt.trim(), huge_prompt.len().to_string());
    assert!(
        !artifacts_dir(&root)
            .join("prompts/trn_lib_stdin_huge.md")
            .exists(),
        "stdin runner must not create prompt artifact files"
    );
}

#[test]
fn ab_up_handles_200kib_history_and_150kib_agy_assignment_without_e2big() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let fake_bin = TempDir::new().unwrap();
    let record_dir = fake_bin.path().join("records");
    fs::create_dir_all(&record_dir).unwrap();

    // Fake `agy` executable on isolated child PATH:
    // - Records raw `-p=` arg length and value per turn (`$AB_TURN_ID`).
    // - When `-p=` references a prompt file, verifies the file exists from the build worktree cwd
    //   and copies its contents to `$record_dir/$AB_TURN_ID.prompt_file.md`.
    // - Posts completion to `#build-$AB_BUILD` and exits 0.
    let fake_agy = fake_bin.path().join("agy");
    write_executable(
        &fake_agy,
        &format!(
            r#"#!/bin/sh
set -eu
rec_dir='{}'
p_arg=""
for arg in "$@"; do
    case "$arg" in
        -p=*) p_arg="${{arg#-p=}}" ;;
    esac
done
if [ -z "$p_arg" ]; then
    echo "missing -p= argument" >&2
    exit 2
fi
printf '%s' "$p_arg" > "$rec_dir/${{AB_TURN_ID}}.p_arg.txt"
printf '%s' "$(pwd)" > "$rec_dir/${{AB_TURN_ID}}.cwd.txt"
prompt_file=$(printf '%s' "$p_arg" | sed -n 's/.*`\([^`]*\)`.*/\1/p')
if [ -n "$prompt_file" ] && [ -f "$prompt_file" ]; then
    cp "$prompt_file" "$rec_dir/${{AB_TURN_ID}}.prompt_file.md"
    printf '%s' "$prompt_file" > "$rec_dir/${{AB_TURN_ID}}.prompt_path.txt"
fi
echo '{{"event":"result","result":{{"conversation_id":"conv-bounds","status":"SUCCESS","response":"done"}}}}'
ab msg post "build-$AB_BUILD" "fake agy finished $AB_ROLE turn $AB_TURN_ID" >/dev/null
"#,
            record_dir.display()
        ),
    );

    // Fake `codex` executable on isolated child PATH: reads full prompt from stdin and records byte count.
    let fake_codex = fake_bin.path().join("codex");
    write_executable(
        &fake_codex,
        &format!(
            r#"#!/bin/sh
set -eu
rec_dir='{}'
cat > "$rec_dir/${{AB_TURN_ID}}.codex_stdin.md"
echo '{{"type":"turn.completed","usage":{{"input_tokens":10,"output_tokens":5}}}}'
ab msg post "build-$AB_BUILD" "fake codex finished $AB_ROLE turn $AB_TURN_ID" >/dev/null
"#,
            record_dir.display()
        ),
    );

    // Failing `claude` stub on isolated child PATH so host `claude` can never be invoked.
    let fake_claude = fake_bin.path().join("claude");
    write_executable(
        &fake_claude,
        "#!/bin/sh\necho \"ERROR: real CLI runner '$0' invoked unexpectedly during isolated test\" >&2\nexit 97\n",
    );

    write_config(
        &root,
        r#"
base_branch = "main-v2"

[director]
mode = "interactive"

[runtime]
max_concurrent_turns = 2
turn_timeout_seconds = 30
poll_interval_ms = 50

[roles.lead]
runner = "sh:cat >/dev/null"

[roles.planner]
runner = "agy"
model = "gemini-test"

[roles.coder]
runner = "agy"
model = "gemini-test"

[roles.tester]
runner = "codex"
"#,
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    stage_init_skills(&root);
    run_git(&root, &["commit", "-m", "commit skills"]);

    let ticket = director
        .ticket_create(
            "E2E prompt bounds",
            "Verify agy inline bounding and >150 KiB prompt-file fallback without E2BIG",
            "ready",
            None,
        )
        .unwrap();
    let build = director
        .build_start(&ticket.id, Some("e2e-bounds"), None)
        .unwrap();
    let ch = build_channel_id(&build.slug);

    // Seed >200 KiB channel history (24 messages + initial build_start = 25 messages) and queue
    // specialist jobs directly via Board API (never via oversized CLI args).
    let db_path = board_db_path(&root);
    let huge_assignment = format!(
        "E2E-HUGE-ASSIGNMENT-START\n{}\nE2E-HUGE-ASSIGNMENT-END",
        "requirement-row-λ✓🚀\n".repeat(8_000) // ~184 KiB (> 128 KiB MAX_ARG_STRLEN)
    );
    assert!(huge_assignment.len() > 150 * 1024);

    let (planner_job, coder_job, tester_job) = {
        let mut board = Board::open_and_init(&db_path).unwrap();
        for i in 1..=24 {
            let body = format!(
                "CHAN-MSG-{i:02}-START {} CHAN-MSG-{i:02}-END",
                "éλ✓🚀".repeat(800) // 9,600 bytes each -> >230 KiB total
            );
            board.post_message(&ch, None, "user", &body, &[]).unwrap();
        }
        let planner_job = board
            .enqueue_specialist_job(
                &build.id,
                "planner",
                None,
                "PLANNER-SMALL-ASSIGNMENT: summarize bounded context",
                false,
                false,
            )
            .unwrap();
        let coder_job = board
            .enqueue_specialist_job(&build.id, "coder", None, &huge_assignment, true, false)
            .unwrap();
        let tester_job = board
            .enqueue_specialist_job(&build.id, "tester", None, &huge_assignment, false, false)
            .unwrap();
        (planner_job, coder_job, tester_job)
    };

    // Launch real `ab up` binary with isolated child PATH putting fake `agy` and `codex` first.
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let test_path = format!("{}:{orig_path}", fake_bin.path().display());
    let ab_bin = env!("CARGO_BIN_EXE_ab");
    let child = support::ab_command(Path::new(ab_bin), &root)
        .arg("up")
        .env("PATH", test_path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn ab up");
    let _up_guard = ChildGuard::new(child);

    assert!(
        wait_until(Duration::from_secs(20), || {
            let Ok(board) = Board::open_and_init(&db_path) else {
                return false;
            };
            let Ok(jobs) = board.list_specialist_jobs(Some(&build.id), None) else {
                return false;
            };
            let done_count = jobs
                .iter()
                .filter(|j| {
                    (j.id == planner_job.id || j.id == coder_job.id || j.id == tester_job.id)
                        && j.status == "completed"
                })
                .count();
            done_count == 3
        }),
        "timed out waiting for planner, coder, and tester jobs to complete under ab up; jobs={:?}",
        Board::open_and_init(&db_path).and_then(|b| {
            Ok(b.list_specialist_jobs(Some(&build.id), None)?
                .into_iter()
                .map(|j| (j.id, j.role, j.status, j.exit_code))
                .collect::<Vec<_>>())
        })
    );

    drop(_up_guard);

    let board = Board::open_and_init(&db_path).unwrap();
    let runs = board.list_turn_runs(Some(&build.id), 30).unwrap();

    // 1. Planner (`agy` with >200 KiB channel history, normal assignment):
    //    Channel history was bounded <= 32 KiB so assembled prompt stayed <= 64 KiB and ran inline
    //    with zero E2BIG and zero prompt file created.
    let planner_run = runs
        .iter()
        .find(|r| r.actor == "planner:e2e-bounds" && r.ended_at.is_some())
        .expect("completed planner agy turn");
    assert_eq!(planner_run.exit_code, Some(0));
    let planner_p_arg =
        fs::read_to_string(record_dir.join(format!("{}.p_arg.txt", planner_run.id))).unwrap();
    assert!(planner_p_arg.len() <= AGY_PROMPT_INLINE_MAX_BYTES);
    assert!(planner_p_arg.contains("PLANNER-SMALL-ASSIGNMENT: summarize bounded context"));
    assert!(planner_p_arg.contains("CHAN-MSG-24-END"));
    assert!(!planner_p_arg.contains("CHAN-MSG-01-START"));
    assert!(planner_p_arg.contains(&format!("ab msg read {ch}")));
    assert!(
        !artifacts_dir(&root)
            .join(format!("prompts/{}.md", planner_run.id))
            .exists(),
        "inline agy turn must not write a prompt file"
    );

    // 2. Coder (`agy` with >150 KiB assignment -> >180 KiB assembled prompt):
    //    Fell back to `.autobuild/artifacts/prompts/<turn_id>.md`, passed compact `-p=...` with
    //    absolute path, fake `agy` read it cleanly from inside the build worktree, zero E2BIG!
    let coder_run = runs
        .iter()
        .find(|r| r.actor == "coder:e2e-bounds" && r.ended_at.is_some())
        .expect("completed coder agy turn");
    assert_eq!(coder_run.exit_code, Some(0));
    let coder_p_arg =
        fs::read_to_string(record_dir.join(format!("{}.p_arg.txt", coder_run.id))).unwrap();
    assert!(
        coder_p_arg.len() < 1024,
        "fallback agy -p arg should be compact, got {} bytes",
        coder_p_arg.len()
    );
    let coder_prompt_path_str =
        fs::read_to_string(record_dir.join(format!("{}.prompt_path.txt", coder_run.id))).unwrap();
    let expected_prompt_path =
        std::path::absolute(artifacts_dir(&root).join(format!("prompts/{}.md", coder_run.id)))
            .unwrap();
    assert_eq!(PathBuf::from(&coder_prompt_path_str), expected_prompt_path);

    let coder_cwd =
        fs::read_to_string(record_dir.join(format!("{}.cwd.txt", coder_run.id))).unwrap();
    assert_eq!(
        fs::canonicalize(&coder_cwd).unwrap(),
        fs::canonicalize(&build.worktree_path).unwrap(),
        "fake agy should have executed inside the build worktree"
    );

    let coder_prompt_file =
        fs::read_to_string(record_dir.join(format!("{}.prompt_file.md", coder_run.id))).unwrap();
    assert!(coder_prompt_file.len() > 150 * 1024);
    assert!(coder_prompt_file.contains("E2E-HUGE-ASSIGNMENT-START"));
    assert!(coder_prompt_file.contains("E2E-HUGE-ASSIGNMENT-END"));
    assert!(coder_prompt_file.contains("CHAN-MSG-24-END"));
    assert!(!coder_prompt_file.contains("CHAN-MSG-01-START"));
    assert_eq!(
        coder_prompt_file,
        fs::read_to_string(&expected_prompt_path).unwrap()
    );

    // 3. Tester (`codex` with >150 KiB assignment):
    //    Delivered intact via piped stdin with NO prompt artifact file created.
    let tester_run = runs
        .iter()
        .find(|r| r.actor == "tester:e2e-bounds" && r.ended_at.is_some())
        .expect("completed tester codex turn");
    assert_eq!(tester_run.exit_code, Some(0));
    let tester_stdin =
        fs::read_to_string(record_dir.join(format!("{}.codex_stdin.md", tester_run.id))).unwrap();
    assert!(tester_stdin.len() > 150 * 1024);
    assert!(tester_stdin.contains("E2E-HUGE-ASSIGNMENT-START"));
    assert!(tester_stdin.contains("E2E-HUGE-ASSIGNMENT-END"));
    assert!(
        !artifacts_dir(&root)
            .join(format!("prompts/{}.md", tester_run.id))
            .exists(),
        "codex turn must not create a prompt artifact file"
    );
}

/// Drives `Supervisor::tick_once` until the job finishes, returning the prompt the fake runner
/// captured on stdin.
fn run_specialist_and_capture(root: &Path, db_path: &Path, job_id: &str, capture: &Path) -> String {
    let _ = fs::remove_file(capture);
    let config = Config::load(root).unwrap();
    let mut sup = Supervisor::new(root.to_path_buf(), config);
    let done = wait_until(Duration::from_secs(20), || {
        sup.tick_once().expect("tick_once");
        let board = Board::open_and_init(db_path).unwrap();
        board
            .list_specialist_jobs(None, None)
            .unwrap()
            .iter()
            .any(|j| j.id == job_id && j.status == "completed")
    });
    assert!(done, "specialist job {job_id} did not complete");
    fs::read_to_string(capture).unwrap()
}

/// Positions of `markers` in `prompt`, asserting each appears.
fn marker_positions(prompt: &str, markers: impl Iterator<Item = String>) -> Vec<usize> {
    markers
        .map(|m| {
            prompt
                .find(&m)
                .unwrap_or_else(|| panic!("prompt missing {m}:\n{prompt}"))
        })
        .collect()
}

/// A specialist spawned into a build channel (or thread) longer than its 25-message context
/// window gets the 25 *newest* messages, oldest first.
#[test]
fn specialist_prompt_receives_newest_25_channel_and_thread_messages() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let capture = root.join(".autobuild/planner_prompt.txt");
    write_config(
        &root,
        &format!(
            r#"
base_branch = "main-v2"

[director]
mode = "interactive"

[runtime]
max_concurrent_turns = 2
turn_timeout_seconds = 30
poll_interval_ms = 50

[roles.lead]
runner = "sh:cat >/dev/null"

[roles.planner]
runner = "sh:cat > '{}'"
"#,
            capture.display()
        ),
    );
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    stage_init_skills(&root);
    run_git(&root, &["commit", "-m", "commit skills"]);
    let ticket = director
        .ticket_create(
            "Recent window",
            "Newest-25 specialist context",
            "ready",
            None,
        )
        .unwrap();
    let build = director
        .build_start(&ticket.id, Some("recent-window"), None)
        .unwrap();
    let ch = build_channel_id(&build.slug);
    let db_path = board_db_path(&root);

    // Channel window: 40 numbered posts after the build-start message.
    let channel_job = {
        let mut board = Board::open_and_init(&db_path).unwrap();
        for i in 1..=40 {
            board
                .post_message(&ch, None, "user", &format!("[[CH-{i:02}]]"), &[])
                .unwrap();
        }
        board
            .enqueue_specialist_job(&build.id, "planner", None, "plan it", false, false)
            .unwrap()
    };
    let prompt = run_specialist_and_capture(&root, &db_path, &channel_job.id, &capture);
    let pos = marker_positions(&prompt, (16..=40).map(|i| format!("[[CH-{i:02}]]")));
    assert!(pos.windows(2).all(|w| w[0] < w[1]), "chronological order");
    for i in 1..=15 {
        assert!(
            !prompt.contains(&format!("[[CH-{i:02}]]")),
            "oldest CH-{i:02} should be trimmed"
        );
    }

    // Thread window: root + 30 replies interleaved with top-level posts; the thread job sees the
    // 25 newest replies only (the root and the oldest replies fall outside the window).
    let thread_job = {
        let mut board = Board::open_and_init(&db_path).unwrap();
        let root_msg = board
            .post_message(&ch, None, "user", "[[THREAD-ROOT]]", &[])
            .unwrap();
        for i in 1..=30 {
            board
                .post_message(
                    &ch,
                    Some(root_msg.id),
                    "user",
                    &format!("[[TH-{i:02}]]"),
                    &[],
                )
                .unwrap();
            board
                .post_message(&ch, None, "user", &format!("[[TOP-{i:02}]]"), &[])
                .unwrap();
        }
        board
            .enqueue_specialist_job(
                &build.id,
                "planner",
                Some(root_msg.id),
                "thread it",
                false,
                false,
            )
            .unwrap()
    };
    let prompt = run_specialist_and_capture(&root, &db_path, &thread_job.id, &capture);
    let pos = marker_positions(&prompt, (6..=30).map(|i| format!("[[TH-{i:02}]]")));
    assert!(pos.windows(2).all(|w| w[0] < w[1]), "chronological order");
    for i in 1..=5 {
        assert!(
            !prompt.contains(&format!("[[TH-{i:02}]]")),
            "oldest TH-{i:02} should be trimmed"
        );
    }
    assert!(!prompt.contains("[[THREAD-ROOT]]"));
    assert!(
        !prompt.contains("[[TOP-"),
        "thread window excludes top-level posts"
    );
}

fn shared_layout(root: &std::path::Path) -> autobuild::config::Layout {
    autobuild::config::Layout::new(root.to_path_buf(), autobuild::config::LayoutKind::Shared)
}
