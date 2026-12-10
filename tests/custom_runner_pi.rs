//! Custom runner contract smoke test: the shipped reference Pi adapter
//! (`examples/runners/pi-runner`) runs through real `ab up --no-ui` exactly as a customer
//! configures it (`cmd+resume:<path>`), against a stub `pi` on `PATH`.
//!
//! Covers the fresh turn (`AB_MODEL` routing, forwarded `args`, streamed tool events, token
//! telemetry), in-stream failure mapping to a non-zero exit, and interrupted-turn resume through
//! `AB_RESUME_SESSION_ID` → `pi --session <id>`.
#![cfg(unix)]

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;

use autobuild::board::{Board, TurnRun};
use autobuild::config::{artifacts_dir, board_db_path};
use autobuild::service::Service;
use autobuild::stream::{TurnStreamEvent, read_transcript_events_from_offset};

mod support;

const SLUG: &str = "pi-smoke";
const MODEL: &str = "stub/stub-model";

fn pi_runner() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/runners/pi-runner")
}

fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Stub `pi`: records argv and stdin per call, then plays the scenario named in
/// `<side>/scenario` (default `ok`). `--session <id>` always gets the `ok` stream for that id.
fn stub_pi(side: &Path) -> String {
    let d = side.display();
    format!(
        r#"#!/bin/sh
side='{d}'
n=$(( $(cat "$side/count" 2>/dev/null || echo 0) + 1 ))
echo "$n" > "$side/count"
for a in "$@"; do printf '%s\n' "$a"; done > "$side/call-$n.argv"
cat > "$side/call-$n.stdin"
scenario=$(cat "$side/scenario" 2>/dev/null || echo ok)
session=pi-sess-1
resumed=
prev=
for a in "$@"; do
  if [ "$prev" = --session ]; then session=$a; resumed=1; fi
  prev=$a
done
header() {{ printf '{{"type":"session","version":3,"id":"%s","cwd":"/x"}}\n' "$session"; }}
ok() {{
  header
  printf '%s\n' '{{"type":"agent_start"}}'
  printf '%s\n' '{{"type":"message_end","message":{{"role":"user","content":"prompt"}}}}'
  printf '%s\n' '{{"type":"tool_execution_start","toolCallId":"call-1","toolName":"bash","args":{{"command":"ls"}}}}'
  printf '%s\n' '{{"type":"tool_execution_end","toolCallId":"call-1","toolName":"bash","result":{{"content":[{{"type":"text","text":"README.md\n"}}],"details":{{}}}},"isError":false,"durationMs":12}}'
  printf '%s\n' '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"toolCall","id":"call-1"}}],"usage":{{"input":1000,"output":200,"cacheRead":300,"cacheWrite":0,"totalTokens":1500}},"stopReason":"toolUse"}}}}'
  printf '%s\n' 'a stray non-JSON line'
  printf '%s\n' '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"All done."}}],"usage":{{"input":50,"output":10,"cacheRead":0,"cacheWrite":0,"totalTokens":60}},"stopReason":"stop"}}}}'
  printf '%s\n' '{{"type":"agent_settled","aborted":false}}'
}}
case "$scenario" in
  ok) ok ;;
  terminal-error)
    header
    printf '%s\n' '{{"type":"message_end","message":{{"role":"assistant","content":[],"usage":{{"input":10,"output":0,"cacheRead":0,"totalTokens":10}},"stopReason":"error","errorMessage":"403 stub forbidden"}}}}'
    printf '%s\n' '{{"type":"agent_settled","aborted":false}}'
    ;;
  retry-recovered)
    header
    printf '%s\n' '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"partial"}}],"usage":{{"input":10,"output":1,"cacheRead":0,"totalTokens":11}},"stopReason":"error","errorMessage":"529 overloaded"}}}}'
    printf '%s\n' '{{"type":"auto_retry_start","attempt":1,"maxAttempts":3,"delayMs":0,"errorMessage":"529 overloaded"}}'
    printf '%s\n' '{{"type":"auto_retry_end","success":true,"attempt":2}}'
    printf '%s\n' '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"Recovered."}}],"usage":{{"input":20,"output":2,"cacheRead":0,"totalTokens":22}},"stopReason":"stop"}}}}'
    printf '%s\n' '{{"type":"agent_settled","aborted":false}}'
    ;;
  null-text)
    header
    printf '%s\n' '{{"type":"tool_execution_end","toolCallId":"call-1","toolName":"bash","result":{{"content":[{{"type":"text","text":null}},{{"type":"text","text":"out"}},{{"type":"text","text":7}}]}},"isError":false}}'
    printf '%s\n' '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":null}},{{"type":"text"}},{{"type":"text","text":"Fine."}}],"usage":{{"input":5,"output":1,"cacheRead":0,"totalTokens":6}},"stopReason":"stop"}}}}'
    printf '%s\n' '{{"type":"agent_settled","aborted":false}}'
    ;;
  block)
    if [ -n "$resumed" ]; then ok; exit 0; fi
    trap 'exit 143' TERM
    header
    : > "$side/fresh.ready"
    sleep 1000 &
    wait
    ;;
esac
exit 0
"#
    )
}

struct Fixture {
    _repo: TempDir,
    side: TempDir,
    bin: TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new(scenario: &str) -> Self {
        let repo = TempDir::new().unwrap();
        let side = TempDir::new().unwrap();
        let bin = TempDir::new().unwrap();
        let root = repo.path().canonicalize().unwrap();
        let pi = bin.path().join("pi");
        fs::write(&pi, stub_pi(side.path())).unwrap();
        fs::set_permissions(&pi, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(side.path().join("scenario"), scenario).unwrap();
        Self {
            _repo: repo,
            side,
            bin,
            root,
        }
    }

    fn path_env(&self) -> String {
        format!(
            "{}:{}",
            self.bin.path().display(),
            std::env::var("PATH").unwrap_or_default()
        )
    }

    fn side(&self, name: &str) -> PathBuf {
        self.side.path().join(name)
    }

    /// A repo whose roles all run the shipped adapter, with a started build.
    fn init_board(&self) {
        let config = format!(
            r#"base_branch = "main-v2"

[director]
mode = "interactive"

[runtime]
turn_timeout_seconds = 60
poll_interval_ms = 50

[roles.default]
runner = "cmd+resume:{}"
model = "{MODEL}"
args = ["--thinking", "low"]
"#,
            pi_runner().display()
        );
        let root = &self.root;
        run_git(root, &["init", "-q", "-b", "main-v2"]);
        run_git(root, &["config", "user.email", "t@example.com"]);
        run_git(root, &["config", "user.name", "T"]);
        fs::write(root.join("README.md"), "# t\n").unwrap();
        fs::write(root.join(".gitignore"), ".autobuild/\n").unwrap();
        fs::write(root.join("autobuild.toml"), config).unwrap();
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-q", "-m", "init"]);
        let director = Service::for_repo(root.clone(), "director".into(), None).unwrap();
        director.init(false).unwrap();
        let ticket = director
            .ticket_create("Pi smoke", "custom runner smoke test", "ready", None)
            .unwrap();
        director.build_start(&ticket.id, Some(SLUG), None).unwrap();
    }

    fn ab_up(&self) -> UpGuard {
        let child = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), &self.root)
            .args(["up", "--no-ui"])
            .env("PATH", self.path_env())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn ab up");
        UpGuard(Some(child))
    }

    fn lead_runs(&self) -> Vec<TurnRun> {
        let Ok(board) = Board::open_and_init(&board_db_path(&self.root)) else {
            return Vec::new();
        };
        let mut runs: Vec<TurnRun> = board
            .list_turn_runs(None, 50)
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.actor == format!("lead:{SLUG}"))
            .collect();
        runs.sort_by(|a, b| a.started_at.cmp(&b.started_at).then(a.id.cmp(&b.id)));
        runs
    }

    fn wait_lead_run(&self, what: &str, mut pred: impl FnMut(&TurnRun) -> bool) -> TurnRun {
        let t0 = Instant::now();
        loop {
            if let Some(run) = self.lead_runs().into_iter().find(|r| pred(r)) {
                return run;
            }
            assert!(
                t0.elapsed() < Duration::from_secs(30),
                "timed out waiting for {what}: {:#?}",
                self.lead_runs()
            );
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn transcript_events(&self, run: &TurnRun) -> Vec<TurnStreamEvent> {
        let path = artifacts_dir(&self.root).join(run.transcript_path.as_deref().unwrap());
        read_transcript_events_from_offset(&path, &run.runner, 0)
            .unwrap()
            .0
    }

    /// Runs the adapter directly (outside `ab`) with `prompt` on stdin.
    fn run_adapter(&self, prompt: &str) -> Output {
        let mut child = support::sanitized_command(pi_runner())
            .current_dir(self.side.path())
            .env("PATH", self.path_env())
            .env("AB_MODEL", MODEL)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(prompt.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }
}

struct UpGuard(Option<Child>);

impl UpGuard {
    /// SIGTERMs `ab up` and waits for its drain to finish.
    fn terminate(mut self) {
        let mut child = self.0.take().unwrap();
        let status = Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
        let t0 = Instant::now();
        while child.try_wait().unwrap().is_none() {
            if t0.elapsed() > Duration::from_secs(30) {
                let _ = child.kill();
                panic!("ab up did not exit after SIGTERM");
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for UpGuard {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn lines(s: &str) -> Vec<&str> {
    s.lines().collect()
}

#[test]
fn pi_adapter_executable_matches_guide_walkthrough() {
    let adapter = fs::read_to_string(pi_runner()).unwrap();
    let mode = fs::metadata(pi_runner()).unwrap().permissions().mode();
    assert_eq!(mode & 0o111, 0o111, "pi-runner must be executable");

    let guide = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("skills/guide/references/custom-runners.md"),
    )
    .unwrap();
    let section = guide
        .split_once("## Reference Adapter: Pi")
        .expect("guide has a Reference Adapter: Pi section")
        .1;
    assert_eq!(
        guide.matches("```python\n").count(),
        1,
        "exactly one python fence"
    );
    let body = section
        .split_once("```python\n")
        .expect("python fence under the Pi section")
        .1;
    let body = &body[..body.find("\n```\n").expect("closed python fence") + 1];
    assert_eq!(
        body, adapter,
        "the guide's Pi adapter must match examples/runners/pi-runner byte for byte"
    );
}

#[test]
fn pi_adapter_fresh_turn_streams_events_usage_and_forwards_model_and_args() {
    let fx = Fixture::new("ok");
    fx.init_board();
    let up = fx.ab_up();
    let run = fx.wait_lead_run("lead turn to finish", |r| r.outcome.is_some());
    drop(up);

    let argv = fs::read_to_string(fx.side("call-1.argv")).unwrap();
    assert_eq!(
        lines(&argv),
        ["--mode", "json", "--model", MODEL, "--thinking", "low"]
    );
    let stdin = fs::read_to_string(fx.side("call-1.stdin")).unwrap();
    assert!(stdin.contains("## Current Build State"), "{stdin}");
    assert!(stdin.contains(SLUG), "{stdin}");

    assert_eq!(run.outcome.as_deref(), Some("succeeded"), "{run:#?}");
    assert_eq!(run.exit_code, Some(0));
    assert_eq!(run.model.as_deref(), Some(MODEL));
    assert_eq!(run.runner_session_id.as_deref(), Some("pi-sess-1"));
    assert_eq!(run.input_tokens, Some(1050));
    assert_eq!(run.output_tokens, Some(210));
    assert_eq!(run.cached_tokens, Some(300));
    assert_eq!(run.total_tokens, Some(1560));

    let events = fx.transcript_events(&run);
    assert!(events.iter().any(|e| matches!(
        e,
        TurnStreamEvent::Init { session_id, .. } if session_id.as_deref() == Some("pi-sess-1")
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        TurnStreamEvent::ToolCall { name, call_id, input, summary }
            if name == "bash"
            && call_id.as_deref() == Some("call-1")
            && input.as_ref() == Some(&serde_json::json!({"command": "ls"}))
            && summary.as_deref() == Some("ls")
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        TurnStreamEvent::ToolResult { name, output, is_error, duration_ms, .. }
            if name.as_deref() == Some("bash")
            && output.as_deref() == Some("README.md\n")
            && !*is_error
            && *duration_ms == Some(12)
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        TurnStreamEvent::Text { text, .. } if text == "All done."
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        TurnStreamEvent::Raw { text } if text == "a stray non-JSON line"
    )));
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, TurnStreamEvent::Usage { .. }))
            .count(),
        2
    );

    let board = Board::open_and_init(&board_db_path(&fx.root)).unwrap();
    let build_id = run.build_id.clone().unwrap();
    let telemetry = board.list_build_telemetry().unwrap();
    let t = &telemetry[&build_id];
    assert_eq!(t.input_tokens, Some(1050));
    assert_eq!(t.output_tokens, Some(210));
    assert_eq!(t.cached_tokens, Some(300));
    assert_eq!(t.total_tokens, Some(1560));
}

#[test]
fn pi_adapter_terminal_error_exits_nonzero() {
    let fx = Fixture::new("terminal-error");

    // Pi itself exits 0; the adapter turns the errored final response into exit 1.
    let out = fx.run_adapter("hello");
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("403 stub forbidden"), "{stderr}");

    fx.init_board();
    let up = fx.ab_up();
    let run = fx.wait_lead_run("failed lead turn", |r| r.outcome.is_some());
    drop(up);
    assert_eq!(run.outcome.as_deref(), Some("failed"), "{run:#?}");
    assert_eq!(run.exit_code, Some(1));
    let events = fx.transcript_events(&run);
    assert!(
        events.iter().any(|e| matches!(
            e,
            TurnStreamEvent::Stderr { text } if text.contains("403 stub forbidden")
        )),
        "{events:#?}"
    );
}

#[test]
fn pi_adapter_auto_retried_error_then_stop_exits_zero() {
    let fx = Fixture::new("retry-recovered");
    let out = fx.run_adapter("hello");
    assert_eq!(out.status.code(), Some(0), "{out:?}");

    let stdout = String::from_utf8(out.stdout).unwrap();
    let events: Vec<serde_json::Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let of = |kind: &str| {
        events
            .iter()
            .filter(|e| e["ab_event"] == kind)
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(of("init")[0]["session_id"], "pi-sess-1");
    let texts: Vec<_> = of("text").iter().map(|e| e["text"].clone()).collect();
    assert_eq!(texts, ["partial", "Recovered."]);
    assert_eq!(of("usage").len(), 2);

    let argv = fs::read_to_string(fx.side("call-1.argv")).unwrap();
    assert_eq!(lines(&argv), ["--mode", "json", "--model", MODEL]);
    assert_eq!(
        fs::read_to_string(fx.side("call-1.stdin")).unwrap(),
        "hello"
    );
}

#[test]
fn pi_adapter_skips_null_and_non_string_text_parts() {
    let fx = Fixture::new("null-text");
    let out = fx.run_adapter("hello");
    assert_eq!(out.status.code(), Some(0), "{out:?}");

    let stdout = String::from_utf8(out.stdout).unwrap();
    let events: Vec<serde_json::Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let of = |kind: &str| {
        events
            .iter()
            .filter(|e| e["ab_event"] == kind)
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(of("tool_result")[0]["output"], "out", "{stdout}");
    let texts: Vec<_> = of("text").iter().map(|e| e["text"].clone()).collect();
    assert_eq!(texts, ["Fine."], "{stdout}");
}

#[test]
fn pi_adapter_interrupted_turn_resumes_native_pi_session() {
    let fx = Fixture::new("block");
    fx.init_board();

    // First `ab up`: the lead turn reports its Pi session, then blocks until interrupted.
    let up = fx.ab_up();
    let t0 = Instant::now();
    while !fx.side("fresh.ready").exists() {
        assert!(t0.elapsed() < Duration::from_secs(30), "pi never started");
        thread::sleep(Duration::from_millis(25));
    }
    let first = fx.wait_lead_run("mid-turn session capture", |r| {
        r.runner_session_id.as_deref() == Some("pi-sess-1")
    });
    assert!(first.ended_at.is_none(), "turn still running: {first:#?}");
    up.terminate();
    let first = fx.wait_lead_run("interrupted first turn", |r| r.id == first.id);
    assert_eq!(first.outcome.as_deref(), Some("interrupted"), "{first:#?}");

    // Second `ab up`: the requeued lead wake resumes the Pi session.
    let up = fx.ab_up();
    let resumed = fx.wait_lead_run("resumed turn to finish", |r| {
        r.resumed_from_turn_id.as_deref() == Some(first.id.as_str()) && r.outcome.is_some()
    });
    drop(up);

    let argv = fs::read_to_string(fx.side("call-2.argv")).unwrap();
    assert_eq!(
        lines(&argv),
        [
            "--mode",
            "json",
            "--model",
            MODEL,
            "--session",
            "pi-sess-1",
            "--thinking",
            "low"
        ]
    );
    let stdin = fs::read_to_string(fx.side("call-2.stdin")).unwrap();
    assert!(stdin.contains("session resumed"), "{stdin}");
    assert!(stdin.contains(&first.id), "{stdin}");

    assert_eq!(resumed.session_source.as_deref(), Some("resumed"));
    assert_eq!(
        resumed.outcome.as_deref(),
        Some("succeeded"),
        "{resumed:#?}"
    );
    assert_eq!(resumed.runner_session_id.as_deref(), Some("pi-sess-1"));
    assert_eq!(resumed.total_tokens, Some(1560));
}
