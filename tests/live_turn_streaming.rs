use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;

use autobuild::board::{Board, TurnUsage};
use autobuild::config::{Config, artifacts_dir, board_db_path};
use autobuild::service::Service;
use autobuild::stream::{TurnStreamEvent, read_transcript_events_from_offset};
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
    fs::write(path, body).unwrap();
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).unwrap();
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

struct FlagReleaseGuard(PathBuf);
impl Drop for FlagReleaseGuard {
    fn drop(&mut self) {
        let _ = fs::write(&self.0, "release\n");
    }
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
fn legacy_db_upgrades_cleanly_under_concurrent_opens_and_service_status() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let db_path = board_db_path(&root);
    fs::create_dir_all(db_path.parent().unwrap()).unwrap();

    // Seed a pre-T-6 turn_runs table lacking the 4 token columns.
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE turn_runs (
                id TEXT PRIMARY KEY,
                actor TEXT NOT NULL,
                build_id TEXT,
                runner TEXT NOT NULL,
                model TEXT,
                started_at TEXT NOT NULL,
                ended_at TEXT,
                exit_code INTEGER,
                duration_ms INTEGER,
                transcript_path TEXT
            );
            INSERT INTO turn_runs (id, actor, build_id, runner, model, started_at, ended_at, exit_code, duration_ms, transcript_path)
            VALUES ('trn_old_0001', 'director', NULL, 'agy', 'gemini', '2026-01-01T00:00:00Z', '2026-01-01T00:00:10Z', 0, 10000, 'runs/trn_old_0001.log');
            "#,
        )
        .unwrap();
    }

    // Simultaneously open from 4 threads to exercise double-checked BEGIN IMMEDIATE migration.
    let barrier = Arc::new(Barrier::new(4));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let p = db_path.clone();
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            b.wait();
            let board = Board::open_and_init(&p).expect("concurrent legacy upgrade");
            let row = board.get_turn_run("trn_old_0001").unwrap().unwrap();
            assert_eq!(row.actor, "director");
            assert_eq!(row.total_tokens, None);
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    // Verify Service::status works seamlessly and new turns persist token counts.
    let svc = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
    let status = svc.status(false).unwrap();
    assert!(status.running_turns.is_empty());

    let mut board = Board::open_and_init(&db_path).unwrap();
    let tr = board
        .start_turn_run(None, "lead:demo", None, "codex", None, None)
        .unwrap();
    assert!(tr.transcript_path.is_some());
    assert!(tr.ended_at.is_none());

    let usage = TurnUsage {
        input_tokens: Some(1200),
        output_tokens: Some(250),
        cached_tokens: Some(600),
        total_tokens: Some(1450),
    };
    board
        .finish_turn_run(&tr.id, Some(0), 900, None, Some(&usage))
        .unwrap();

    let updated = board.get_turn_run(&tr.id).unwrap().unwrap();
    assert_eq!(updated.input_tokens, Some(1200));
    assert_eq!(updated.output_tokens, Some(250));
    assert_eq!(updated.cached_tokens, Some(600));
    assert_eq!(updated.total_tokens, Some(1450));
}

#[test]
fn supervisor_streams_live_transcript_chunks_and_lines_before_runner_exits() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let script_path = root.join("slow_runner.sh");
    let ready_flag = root.join("stage1.ready");
    let proceed_flag = root.join("proceed.flag");
    let _release_guard = FlagReleaseGuard(proceed_flag.clone());

    write_executable(
        &script_path,
        &format!(
            r#"#!/bin/sh
set -eu
cat >/dev/null
printf 'line-one\n'
printf 'err-one\n' >&2
printf 'pending-chunk'
: > '{}'
while [ ! -f '{}' ]; do
    sleep 0.02
done
printf -- '-done\n'
"#,
            ready_flag.display(),
            proceed_flag.display()
        ),
    );
    run_git(&root, &["add", "slow_runner.sh"]);
    run_git(&root, &["commit", "-m", "add slow runner script"]);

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
runner = "cmd:{}"
"#,
            script_path.display()
        ),
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    stage_init_skills(&root);
    run_git(&root, &["commit", "-m", "commit skills"]);

    let ticket = director
        .ticket_create(
            "Live stream test",
            "Test mid-flight transcript",
            "ready",
            None,
        )
        .unwrap();
    let _build = director
        .build_start(&ticket.id, Some("live-stream"), None)
        .unwrap();

    let cfg = Config::load(&root).unwrap();
    let mut sup = Supervisor::new(root.clone(), cfg);
    let launched = sup.tick_once().unwrap();
    assert_eq!(launched, 1);

    // Wait for child to flush line-one + err-one + pending-chunk and signal stage1.ready.
    assert!(
        wait_until(Duration::from_secs(5), || ready_flag.exists()),
        "slow runner never reached stage1.ready"
    );

    // While runner is still mid-flight, turn_runs must show ended_at == None and populated transcript_path.
    let db_path = board_db_path(&root);
    let board = Board::open_and_init(&db_path).unwrap();
    let active = board.list_active_turn_runs().unwrap();
    assert_eq!(active.len(), 1);
    let active_turn = &active[0];
    assert!(active_turn.ended_at.is_none());
    let expected_rel = format!("runs/{}.log", active_turn.id);
    assert_eq!(
        active_turn.transcript_path.as_deref(),
        Some(expected_rel.as_str())
    );

    // Poll transcript file with bounded deadline to confirm header + lines + partial chunk
    // are flushed to disk BEFORE proceed.flag is released.
    let full_log = artifacts_dir(&root).join(&expected_rel);
    assert!(
        wait_until(Duration::from_secs(5), || {
            fs::read_to_string(&full_log)
                .map(|s| {
                    s.contains(&format!("turn_id: {}\n", active_turn.id))
                        && s.contains("actor: lead:live-stream\n")
                        && s.contains("runner: cmd:")
                        && s.contains("started: ")
                        && s.contains("=== STREAM ===\n")
                        && s.contains("out| line-one\n")
                        && s.contains("err| err-one\n")
                        && s.contains("out+ pending-chunk\n")
                })
                .unwrap_or(false)
        }),
        "mid-flight transcript did not contain expected flushed bytes: {:?}",
        fs::read_to_string(&full_log)
    );

    // Offset reader emits complete stdout + stderr lines (in whichever pipe-flush order they
    // arrived) while deferring the incomplete partial stdout chunk.
    let (ev1, off1) =
        read_transcript_events_from_offset(&full_log, &active_turn.runner, 0).unwrap();
    assert_eq!(ev1.len(), 2, "unexpected events: {ev1:?}");
    assert!(ev1.contains(&TurnStreamEvent::Raw {
        text: "line-one".to_string()
    }));
    assert!(ev1.contains(&TurnStreamEvent::Stderr {
        text: "err-one".to_string()
    }));

    // Release child and wait for worker thread to complete.
    fs::write(&proceed_flag, "go\n").unwrap();
    assert!(
        wait_until(Duration::from_secs(5), || sup.active_count() == 0),
        "supervisor worker did not finish after releasing proceed.flag"
    );

    // Incremental read from off1 returns only the newly completed line.
    let (ev2, off2) =
        read_transcript_events_from_offset(&full_log, &active_turn.runner, off1).unwrap();
    assert!(off2 > off1);
    assert_eq!(
        ev2,
        vec![TurnStreamEvent::Raw {
            text: "pending-chunk-done".to_string()
        }]
    );

    let final_raw = fs::read_to_string(&full_log).unwrap();
    assert!(final_raw.contains("=== FOOTER ===\nexit_code: 0 timed_out=false"));

    let done = board.get_turn_run(&active_turn.id).unwrap().unwrap();
    assert!(done.ended_at.is_some());
    assert_eq!(done.exit_code, Some(0));
}

#[test]
fn ab_up_persists_token_telemetry_and_structured_events_for_agy_and_codex() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let fake_bin = TempDir::new().unwrap();
    let spawned_marker = fake_bin.path().join("coder_spawned.flag");

    // Fake `agy` binary emitting realistic `stream-json` (with duration_seconds + step/result usage)
    // and spawning a `coder` specialist on its first turn.
    let fake_agy = fake_bin.path().join("agy");
    write_executable(
        &fake_agy,
        &format!(
            r#"#!/bin/sh
set -eu
echo '{{"event":"init","conversation_id":"conv-e2e-1","init":{{"model":"gemini-2.5-pro"}}}}'
echo '{{"event":"step_update","step_update":{{"conversation_id":"conv-e2e-1","step_index":1,"state":"ACTIVE","step_type":"tool","tool_name":"run_command","tool_info":{{"name":"run_command","parameters":{{"CommandLine":"ab spawn coder"}}}}}}}}'
if [ ! -f '{}' ]; then
    : > '{}'
    ab spawn coder --prompt "implement feature" >/dev/null
fi
echo '{{"event":"step_update","step_update":{{"conversation_id":"conv-e2e-1","step_index":1,"state":"DONE","step_type":"tool","tool_name":"run_command","duration_seconds":0.25,"tool_info":{{"name":"run_command","output":"queued coder"}}}}}}'
echo '{{"event":"step_update","step_update":{{"conversation_id":"conv-e2e-1","step_index":2,"state":"DONE","step_type":"agent_response","text_delta":"Dispatched coder.","usage":{{"input_tokens":1000,"output_tokens":200,"cache_read_tokens":500,"total_tokens":1200}}}}}}'
echo '{{"event":"result","result":{{"conversation_id":"conv-e2e-1","status":"SUCCESS","response":"Dispatched coder.","duration_seconds":1.5,"usage":{{"input_tokens":1000,"output_tokens":200,"cache_read_tokens":500,"total_tokens":1200}}}}}}'
"#,
            spawned_marker.display(),
            spawned_marker.display()
        ),
    );

    // Fake `codex` binary emitting realistic `--json` events and token usage.
    let fake_codex = fake_bin.path().join("codex");
    write_executable(
        &fake_codex,
        r#"#!/bin/sh
set -eu
cat >/dev/null
echo '{"type":"thread.started","thread_id":"thr-e2e-1"}'
echo '{"type":"turn.started"}'
echo '{"type":"item.started","item":{"id":"item_1","type":"command_execution","command":"echo hi","aggregated_output":"","exit_code":null,"status":"in_progress"}}'
echo '{"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"echo hi","aggregated_output":"hi\n","exit_code":0,"status":"completed"}}'
echo '{"type":"item.completed","item":{"id":"item_2","type":"agent_message","text":"Implemented feature cleanly."}}'
echo '{"type":"turn.completed","usage":{"input_tokens":3200,"cached_input_tokens":2000,"output_tokens":450}}'
ab msg post "build-$AB_BUILD" "Coder finished implementation." >/dev/null
"#,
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
runner = "agy"
model = "gemini-2.5-pro"

[roles.coder]
runner = "codex"
"#,
    );

    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    stage_init_skills(&root);
    run_git(&root, &["commit", "-m", "commit skills"]);

    let ticket = director
        .ticket_create(
            "Telemetry E2E",
            "Verify agy and codex token telemetry",
            "ready",
            None,
        )
        .unwrap();
    let build = director
        .build_start(&ticket.id, Some("telemetry-e2e"), None)
        .unwrap();

    // Launch real `ab up` binary with isolated PATH putting fake `agy` & `codex` first.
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

    let db_path = board_db_path(&root);
    assert!(
        wait_until(Duration::from_secs(15), || {
            let Ok(board) = Board::open_and_init(&db_path) else {
                return false;
            };
            let Ok(runs) = board.list_turn_runs(Some(&build.id), 20) else {
                return false;
            };
            let has_agy_done = runs
                .iter()
                .any(|r| r.runner == "agy" && r.ended_at.is_some());
            let has_codex_done = runs
                .iter()
                .any(|r| r.runner == "codex" && r.ended_at.is_some());
            has_agy_done && has_codex_done
        }),
        "timed out waiting for agy + codex turns to finish under ab up"
    );

    drop(_up_guard);

    let board = Board::open_and_init(&db_path).unwrap();
    let runs = board.list_turn_runs(Some(&build.id), 20).unwrap();

    let agy_run = runs
        .iter()
        .find(|r| r.runner == "agy" && r.ended_at.is_some())
        .expect("completed agy turn");
    assert_eq!(agy_run.exit_code, Some(0));
    assert_eq!(agy_run.input_tokens, Some(1000));
    assert_eq!(agy_run.output_tokens, Some(200));
    assert_eq!(agy_run.cached_tokens, Some(500));
    assert_eq!(agy_run.total_tokens, Some(1200));

    let agy_log = artifacts_dir(&root).join(agy_run.transcript_path.as_deref().unwrap());
    let (agy_events, _) = read_transcript_events_from_offset(&agy_log, "agy", 0).unwrap();
    assert!(
        agy_events
            .iter()
            .any(|e| matches!(e, TurnStreamEvent::Init { runner, .. } if runner == "agy"))
    );
    assert!(
        agy_events
            .iter()
            .any(|e| matches!(e, TurnStreamEvent::ToolCall { name, .. } if name == "run_command"))
    );
    assert!(agy_events.iter().any(|e| matches!(e, TurnStreamEvent::ToolResult { duration_ms, .. } if *duration_ms == Some(250))));
    assert!(agy_events.iter().any(|e| matches!(e, TurnStreamEvent::Text { text, delta } if text == "Dispatched coder." && *delta)));
    assert!(agy_events.iter().any(|e| matches!(
        e,
        TurnStreamEvent::Usage {
            final_total: true,
            ..
        }
    )));
    assert!(agy_events.iter().any(|e| matches!(e, TurnStreamEvent::Result { duration_ms, is_error: false, .. } if *duration_ms == Some(1500))));

    let codex_run = runs
        .iter()
        .find(|r| r.runner == "codex" && r.ended_at.is_some())
        .expect("completed codex turn");
    assert_eq!(codex_run.exit_code, Some(0));
    assert_eq!(codex_run.input_tokens, Some(3200));
    assert_eq!(codex_run.output_tokens, Some(450));
    assert_eq!(codex_run.cached_tokens, Some(2000));
    assert_eq!(codex_run.total_tokens, Some(3650));

    let codex_log = artifacts_dir(&root).join(codex_run.transcript_path.as_deref().unwrap());
    let (codex_events, _) = read_transcript_events_from_offset(&codex_log, "codex", 0).unwrap();
    assert!(
        codex_events
            .iter()
            .any(|e| matches!(e, TurnStreamEvent::Init { runner, .. } if runner == "codex"))
    );
    assert!(codex_events.iter().any(
        |e| matches!(e, TurnStreamEvent::ToolCall { name, .. } if name == "command_execution")
    ));
    assert!(codex_events.iter().any(|e| matches!(
        e,
        TurnStreamEvent::ToolResult {
            exit_code: Some(0),
            is_error: false,
            ..
        }
    )));
    assert!(codex_events.iter().any(|e| matches!(e, TurnStreamEvent::Text { text, delta: false } if text == "Implemented feature cleanly.")));
    assert!(codex_events.iter().any(|e| matches!(
        e,
        TurnStreamEvent::Usage {
            final_total: false,
            ..
        }
    )));
    assert!(codex_events.iter().any(|e| matches!(e, TurnStreamEvent::Result { status, is_error: false, .. } if status.as_deref() == Some("completed"))));
}

#[test]
fn ab_up_streams_claude_stream_json_live_and_persists_token_telemetry() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let fake_bin = TempDir::new().unwrap();
    let argv_file = fake_bin.path().join("argv.txt");
    let first_marker = fake_bin.path().join("first_turn.started");
    let ready_flag = fake_bin.path().join("stage1.ready");
    let proceed_flag = fake_bin.path().join("proceed.flag");
    let _release_guard = FlagReleaseGuard(proceed_flag.clone());

    // Fake `claude` speaking `stream-json --verbose`: the first invocation records its argv,
    // echoes the preassigned `--session-id` in `system/init`, emits a few events interleaved
    // with control frames, then blocks until released; any later (re-wake) turn ends at once.
    let fake_claude = fake_bin.path().join("claude");
    write_executable(
        &fake_claude,
        &format!(
            r#"#!/bin/sh
set -eu
cat >/dev/null
if [ -f '{first}' ]; then
    echo '{{"type":"result","subtype":"success","is_error":false,"result":"idle"}}'
    exit 0
fi
: > '{first}'
: > '{argv}'
for a in "$@"; do printf '%s\n' "$a" >> '{argv}'; done
sid=""
prev=""
for a in "$@"; do
    if [ "$prev" = "--session-id" ]; then sid="$a"; fi
    prev="$a"
done
echo '{{"type":"system","subtype":"hook_started","hook_name":"SessionStart"}}'
echo '{{"type":"system","subtype":"init","session_id":"'"$sid"'","model":"claude-test","tools":["Bash"]}}'
echo '{{"type":"assistant","message":{{"id":"msg_1","content":[{{"type":"thinking","thinking":"Planning the work"}}],"usage":{{"input_tokens":1200,"output_tokens":300,"cache_read_input_tokens":800}}}}}}'
echo '{{"type":"assistant","message":{{"id":"msg_1","content":[{{"type":"tool_use","id":"tu_1","name":"Bash","input":{{"command":"cargo test"}}}}],"usage":{{"input_tokens":1200,"output_tokens":300,"cache_read_input_tokens":800}}}}}}'
echo '{{"type":"rate_limit_event","rate_limit_info":{{"status":"allowed"}}}}'
: > '{ready}'
while [ ! -f '{proceed}' ]; do
    sleep 0.02
done
echo '{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"tu_1","content":"ok","is_error":false}}]}}}}'
echo '{{"type":"assistant","message":{{"id":"msg_2","content":[{{"type":"text","text":"All green."}}],"usage":{{"input_tokens":1200,"output_tokens":300,"cache_read_input_tokens":800}}}}}}'
echo '{{"type":"result","subtype":"success","is_error":false,"duration_ms":1234,"result":"All green.","session_id":"'"$sid"'","usage":{{"input_tokens":1200,"output_tokens":300,"cache_read_input_tokens":800}}}}'
"#,
            first = first_marker.display(),
            argv = argv_file.display(),
            ready = ready_flag.display(),
            proceed = proceed_flag.display(),
        ),
    );
    // Failing `agy` / `codex` stubs so a host CLI can never be invoked.
    for name in ["agy", "codex"] {
        write_executable(
            &fake_bin.path().join(name),
            "#!/bin/sh\necho \"ERROR: real CLI runner '$0' invoked unexpectedly during isolated test\" >&2\nexit 97\n",
        );
    }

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
runner = "claude"
model = "claude-test"
"#,
    );

    let director = Service::for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    stage_init_skills(&root);
    run_git(&root, &["commit", "-m", "commit skills"]);

    let ticket = director
        .ticket_create(
            "Claude stream-json",
            "Verify live claude stream-json telemetry",
            "ready",
            None,
        )
        .unwrap();
    let build = director
        .build_start(&ticket.id, Some("claude-stream"), None)
        .unwrap();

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
    let up_guard = ChildGuard::new(child);

    assert!(
        wait_until(Duration::from_secs(15), || ready_flag.exists()),
        "fake claude never reached stage1.ready"
    );

    // The fake recorded the headless argv: stream-json flags before the session/model flags.
    let argv: Vec<String> = fs::read_to_string(&argv_file)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(argv.len(), 9, "{argv:?}");
    assert_eq!(
        argv[..5],
        [
            "-p",
            "--dangerously-skip-permissions",
            "--output-format",
            "stream-json",
            "--verbose"
        ],
        "{argv:?}"
    );
    assert_eq!(argv[5], "--session-id", "{argv:?}");
    let session_id = argv[6].clone();
    assert!(
        uuid::Uuid::parse_str(&session_id).is_ok(),
        "--session-id should be a UUID: {session_id}"
    );
    assert_eq!(argv[7..], ["--model", "claude-test"], "{argv:?}");

    // Mid-flight: the turn is still running and its structured events are already on disk.
    let db_path = board_db_path(&root);
    let board = Board::open_and_init(&db_path).unwrap();
    let active = board.list_active_turn_runs().unwrap();
    assert_eq!(active.len(), 1, "{active:?}");
    let turn = active[0].clone();
    assert_eq!(turn.runner, "claude");
    assert!(turn.ended_at.is_none());
    assert_eq!(turn.runner_session_id.as_deref(), Some(session_id.as_str()));
    assert_eq!(turn.session_source.as_deref(), Some("preassigned"));

    let log = artifacts_dir(&root).join(turn.transcript_path.as_deref().unwrap());
    let mut mid = Vec::new();
    assert!(
        wait_until(Duration::from_secs(5), || {
            mid = read_transcript_events_from_offset(&log, "claude", 0)
                .map(|(events, _)| events)
                .unwrap_or_default();
            mid.iter()
                .any(|e| matches!(e, TurnStreamEvent::ToolCall { .. }))
        }),
        "mid-flight transcript never showed the tool call: {mid:?}"
    );
    assert!(mid.iter().any(|e| matches!(
        e,
        TurnStreamEvent::Init { runner, session_id: Some(sid), model }
            if runner == "claude" && *sid == session_id && model.as_deref() == Some("claude-test")
    )));
    assert!(mid.iter().any(
        |e| matches!(e, TurnStreamEvent::Thinking { text, .. } if text == "Planning the work")
    ));
    assert!(mid.iter().any(|e| matches!(
        e,
        TurnStreamEvent::ToolCall { name, summary, .. }
            if name == "Bash" && summary.as_deref() == Some("cargo test")
    )));
    assert!(
        !mid.iter().any(|e| matches!(e, TurnStreamEvent::Raw { .. })),
        "control frames leaked as raw events: {mid:?}"
    );
    assert!(
        board
            .get_turn_run(&turn.id)
            .unwrap()
            .unwrap()
            .ended_at
            .is_none()
    );

    // Release the turn and wait for it to finish.
    fs::write(&proceed_flag, "go\n").unwrap();
    assert!(
        wait_until(Duration::from_secs(15), || {
            board
                .get_turn_run(&turn.id)
                .ok()
                .flatten()
                .is_some_and(|r| r.ended_at.is_some())
        }),
        "claude turn did not finish after release"
    );
    drop(up_guard);

    let done = board.get_turn_run(&turn.id).unwrap().unwrap();
    assert_eq!(done.build_id.as_deref(), Some(build.id.as_str()));
    assert_eq!(done.exit_code, Some(0));
    assert_eq!(done.input_tokens, Some(1200));
    assert_eq!(done.output_tokens, Some(300));
    assert_eq!(done.cached_tokens, Some(800));
    assert_eq!(done.total_tokens, Some(1500));
    assert_eq!(done.runner_session_id.as_deref(), Some(session_id.as_str()));

    let (events, _) = read_transcript_events_from_offset(&log, "claude", 0).unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, TurnStreamEvent::Raw { .. })),
        "{events:?}"
    );
    assert!(events.iter().any(|e| matches!(
        e,
        TurnStreamEvent::ToolResult { call_id, output, is_error: false, .. }
            if call_id.as_deref() == Some("tu_1") && output.as_deref() == Some("ok")
    )));
    assert!(events.iter().any(
        |e| matches!(e, TurnStreamEvent::Text { text, delta: false } if text == "All green.")
    ));
    assert!(events.iter().any(|e| matches!(
        e,
        TurnStreamEvent::Usage {
            final_total: true,
            ..
        }
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        TurnStreamEvent::Result {
            is_error: false,
            duration_ms: Some(1234),
            ..
        }
    )));
}

/// #1640: a Claude `stream-json` turn that times out before its `result` frame persists
/// per-message usage once per `message.id` (Claude repeats it on every content-block frame)
/// and sums distinct messages, instead of multiplying by the frame count.
#[test]
fn ab_up_persists_deduped_claude_usage_for_interrupted_turn() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let fake_bin = TempDir::new().unwrap();
    let first_marker = fake_bin.path().join("first_turn.started");
    let ready_flag = fake_bin.path().join("frames.emitted");

    // The first invocation emits `msg_1` ×3 and `msg_2` ×2 (output growing 50 → 100), then
    // blocks with no `result` until the turn timeout kills it. Later turns end at once.
    let fake_claude = fake_bin.path().join("claude");
    write_executable(
        &fake_claude,
        &format!(
            r#"#!/bin/sh
trap 'exit 143' TERM
cat >/dev/null
if [ -f '{first}' ]; then
    echo '{{"type":"result","subtype":"success","is_error":false,"result":"idle"}}'
    exit 0
fi
: > '{first}'
echo '{{"type":"system","subtype":"init","session_id":"cl_int","model":"claude-test"}}'
echo '{{"type":"assistant","message":{{"id":"msg_1","content":[{{"type":"thinking","thinking":"Planning"}}],"usage":{{"input_tokens":1200,"output_tokens":300,"cache_read_input_tokens":800}}}}}}'
echo '{{"type":"assistant","message":{{"id":"msg_1","content":[{{"type":"text","text":"Running tests."}}],"usage":{{"input_tokens":1200,"output_tokens":300,"cache_read_input_tokens":800}}}}}}'
echo '{{"type":"assistant","message":{{"id":"msg_1","content":[{{"type":"tool_use","id":"tu_1","name":"Bash","input":{{"command":"cargo test"}}}}],"usage":{{"input_tokens":1200,"output_tokens":300,"cache_read_input_tokens":800}}}}}}'
echo '{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"tu_1","content":"ok","is_error":false}}]}}}}'
echo '{{"type":"assistant","message":{{"id":"msg_2","content":[{{"type":"thinking","thinking":"Next"}}],"usage":{{"input_tokens":400,"output_tokens":50,"cache_read_input_tokens":1500}}}}}}'
echo '{{"type":"assistant","message":{{"id":"msg_2","content":[{{"type":"tool_use","id":"tu_2","name":"Bash","input":{{"command":"sleep 1000"}}}}],"usage":{{"input_tokens":400,"output_tokens":100,"cache_read_input_tokens":1500}}}}}}'
: > '{ready}'
sleep 1000 &
wait
"#,
            first = first_marker.display(),
            ready = ready_flag.display(),
        ),
    );
    // Failing `agy` / `codex` stubs so a host CLI can never be invoked.
    for name in ["agy", "codex"] {
        write_executable(
            &fake_bin.path().join(name),
            "#!/bin/sh\necho \"ERROR: real CLI runner '$0' invoked unexpectedly during isolated test\" >&2\nexit 97\n",
        );
    }

    write_config(
        &root,
        r#"
base_branch = "main-v2"

[director]
mode = "interactive"

[runtime]
max_concurrent_turns = 2
turn_timeout_seconds = 2
poll_interval_ms = 50
resume_interrupted = false

[roles.lead]
runner = "claude"
model = "claude-test"
"#,
    );

    let director = Service::for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    stage_init_skills(&root);
    run_git(&root, &["commit", "-m", "commit skills"]);

    let ticket = director
        .ticket_create(
            "Interrupted claude usage",
            "Verify deduped usage on an interrupted claude turn",
            "ready",
            None,
        )
        .unwrap();
    let build = director
        .build_start(&ticket.id, Some("claude-interrupted"), None)
        .unwrap();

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
    let up_guard = ChildGuard::new(child);

    // Wait on the finished first turn rather than catching it while active: with a 2 s
    // timeout a loaded machine can finalize the turn before any "still running" check.
    // `list_turn_runs` is newest first and later lead turns may follow, so take the oldest
    // `claude` row (the one that ran the frame-emitting first invocation).
    let first_claude_turn = |runs: &[autobuild::board::TurnRun]| {
        runs.iter()
            .filter(|r| r.runner == "claude")
            .min_by(|a, b| a.started_at.cmp(&b.started_at))
            .cloned()
    };
    let db_path = board_db_path(&root);
    assert!(
        wait_until(Duration::from_secs(60), || {
            let Ok(board) = Board::open_and_init(&db_path) else {
                return false;
            };
            let Ok(runs) = board.list_turn_runs(Some(&build.id), 1000) else {
                return false;
            };
            first_claude_turn(&runs).is_some_and(|r| r.ended_at.is_some())
        }),
        "interrupted claude turn never ended"
    );
    drop(up_guard);
    assert!(
        ready_flag.exists(),
        "fake claude was cut off before emitting all of its frames"
    );

    let board = Board::open_and_init(&db_path).unwrap();
    let runs = board.list_turn_runs(Some(&build.id), 1000).unwrap();
    let done = first_claude_turn(&runs).expect("first claude turn");
    assert!(done.ended_at.is_some(), "{done:?}");
    assert!(done.resumed_from_turn_id.is_none(), "{done:?}");
    assert_eq!(done.outcome.as_deref(), Some("timed_out"), "{done:?}");
    assert_eq!(done.exit_code, Some(124), "{done:?}");
    // msg_1 (1200/300/800) + msg_2 (400/100/1500), each counted once. Summing every frame
    // would give 4400/1050/5400.
    assert_eq!(done.input_tokens, Some(1600), "{done:?}");
    assert_eq!(done.output_tokens, Some(400), "{done:?}");
    assert_eq!(done.cached_tokens, Some(2300), "{done:?}");
    assert_eq!(done.total_tokens, Some(2000), "{done:?}");
}
