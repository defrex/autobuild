//! The first `ab up` (docs/design/setup.md §2, runtime.md §7, ADR 023): personal setup before the
//! supervisor lease, dispatch or the TUI; cancellation, missing runner, failed health checks and
//! resumption; agent / non-TTY callers; configured, shared-repair and conflicting checkouts; and
//! work plus verification from an external build worktree afterwards.
//!
//! Every `ab` subprocess is hermetic: inherited `AB_*` and harness variables removed, `PATH`
//! limited to a temp bin dir (symlinks to the real `git`, `sh` and `sleep` plus stub coding CLIs)
//! and `HOME` a temp dir. The stub CLIs append each launch to `$STUB_OUT`. The stub `claude`'s
//! setup session (no `AB_ROLE`) creates `$STUB_DIR/in-setup`, waits for `$STUB_DIR/go`, then acts
//! on `$STUB_MODE`; role launches just record and exit.
#![cfg(target_os = "linux")]

mod support;

use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use support::pty::{PtyChild, PtyRun};
use tempfile::TempDir;

const ALT_SCREEN: &str = "\x1b[?1049h";
const PRIMARY: &str = ".autobuild/autobuild.toml";
const CODER_SKILL: &str = ".autobuild/skills/ab-coder/SKILL.md";
const CANCELLED: &str = "Setup was cancelled; nothing was started.";

fn ab_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ab"))
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn host_which(name: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join(name))
        .find(|p| p.is_file())
        .unwrap_or_else(|| panic!("`{name}` must be on the test host's PATH"))
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A hermetic environment: a committed temp repo, a temp bin dir, a temp `HOME` (stub log and
/// handshake files) and an optional private state home.
struct Env {
    repo: TempDir,
    bin: TempDir,
    home: TempDir,
    xdg: Option<PathBuf>,
}

impl Env {
    fn new() -> Self {
        let repo = TempDir::new().unwrap();
        let root = repo.path();
        git(root, &["init", "-q", "-b", "main"]);
        git(root, &["config", "user.name", "Test User"]);
        git(root, &["config", "user.email", "test@example.com"]);
        fs::write(root.join("README.md"), "# test\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-q", "-m", "initial"]);
        let bin = TempDir::new().unwrap();
        for tool in ["git", "sh", "sleep"] {
            std::os::unix::fs::symlink(host_which(tool), bin.path().join(tool)).unwrap();
        }
        Self {
            repo,
            bin,
            home: TempDir::new().unwrap(),
            xdg: None,
        }
    }

    fn root(&self) -> &Path {
        self.repo.path()
    }

    fn stub_out(&self) -> PathBuf {
        self.home.path().join("stub-out.txt")
    }

    fn stub_dir(&self) -> &Path {
        self.home.path()
    }

    /// Lets a parked setup session continue (or never park at all).
    fn go(&self) {
        fs::write(self.stub_dir().join("go"), "").unwrap();
    }

    fn in_setup(&self) -> bool {
        self.stub_dir().join("in-setup").exists()
    }

    /// A stub coding CLI `name` that records each launch; `claude` also runs the setup session.
    fn stub_cli(&self, name: &str) {
        let record = format!(
            "{{ echo \"cli={name}\"; echo \"root=$AB_REPO_ROOT\"; echo \"role=${{AB_ROLE-unset}}\"; echo \"actor=${{AB_ACTOR-unset}}\"; for a in \"$@\"; do printf 'arg=%s\\n' \"$a\"; done; echo '---end'; }} >> \"$STUB_OUT\"\n"
        );
        let setup = r#"if [ -n "${AB_ROLE-}" ]; then exit 0; fi
: > "$STUB_DIR/in-setup"
while [ ! -e "$STUB_DIR/go" ]; do sleep 0.05; done
f="$AB_REPO_ROOT/.autobuild/autobuild.toml"
case "${STUB_MODE-noop}" in
complete)
  out=""
  while IFS= read -r line; do
    if [ "$line" = "commands = []" ]; then line="commands = ${STUB_VERIFY-[\"true\"]}"; fi
    out="$out$line
"
  done < "$f"
  printf '%s' "$out" > "$f"
  exit 0 ;;
edit-cancel)
  echo '# sentinel-config' >> "$f"
  echo 'sentinel-skill-customization' >> "$AB_REPO_ROOT/.autobuild/skills/ab-coder/SKILL.md"
  exit 130 ;;
kill)
  kill -INT $$
  exit 0 ;;
*)
  exit 0 ;;
esac
"#;
        let body = if name == "claude" {
            format!("#!/bin/sh\n{record}{setup}")
        } else {
            format!("#!/bin/sh\n{record}exit 0\n")
        };
        support::write_exec(&self.bin.path().join(name), body);
    }

    /// `claude` and `codex` stubs: every runner of the personal starter resolves.
    fn stub_runners(&self) {
        self.stub_cli("claude");
        self.stub_cli("codex");
    }

    /// Every recorded stub launch, in order.
    fn launches(&self) -> Vec<String> {
        fs::read_to_string(self.stub_out())
            .unwrap_or_default()
            .split("---end\n")
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .collect()
    }

    fn command_in(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut cmd = support::ab_command(&ab_bin(), self.root());
        cmd.current_dir(cwd)
            .env("PATH", self.bin.path())
            .env("HOME", self.home.path())
            .env("STUB_OUT", self.stub_out())
            .env("STUB_DIR", self.stub_dir())
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .env_remove("XDG_CONFIG_HOME")
            .args(args);
        if let Some(xdg) = &self.xdg {
            cmd.env("XDG_STATE_HOME", xdg);
        }
        cmd
    }

    fn command(&self, args: &[&str]) -> Command {
        self.command_in(&fs::canonicalize(self.root()).unwrap(), args)
    }

    /// `ab <args>` with stdin closed and stdout / stderr piped (non-TTY).
    fn ab(&self, args: &[&str]) -> Output {
        self.command(args)
            .stdin(Stdio::null())
            .output()
            .expect("run ab")
    }

    fn ab_in(&self, cwd: &Path, args: &[&str]) -> Output {
        self.command_in(cwd, args)
            .stdin(Stdio::null())
            .output()
            .expect("run ab")
    }

    /// `ab <args>` on a pty with extra environment `vars`, still running.
    fn spawn_pty(&self, args: &[&str], vars: &[(&str, &str)]) -> PtyChild {
        let mut cmd = self.command(args);
        cmd.envs(vars.iter().copied());
        PtyChild::spawn(cmd)
    }

    fn run_pty(&self, args: &[&str], vars: &[(&str, &str)]) -> PtyRun {
        self.spawn_pty(args, vars).wait(Duration::from_secs(60))
    }

    fn marker(&self) -> PathBuf {
        self.root().join(".autobuild/first-run.json")
    }

    fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.root().join(rel)).unwrap()
    }

    fn write(&self, rel: &str, body: &str) {
        let p = self.root().join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    }

    /// `SELECT COUNT(*) ...` on the Board (read-only); `0` when there is no Board (schema) yet.
    fn board_count(&self, sql: &str) -> i64 {
        let db = self.root().join(".autobuild/board.db");
        if !db.exists() {
            return 0;
        }
        let conn = rusqlite::Connection::open_with_flags(
            &db,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .unwrap();
        conn.busy_timeout(Duration::from_secs(5)).unwrap();
        match conn.query_row(sql, [], |r| r.get(0)) {
            Ok(n) => n,
            // Polled while init is still creating the schema.
            Err(err) if err.to_string().contains("no such table") => 0,
            Err(err) => panic!("{sql}: {err}"),
        }
    }

    fn supervisor_leases(&self) -> i64 {
        self.board_count("SELECT COUNT(*) FROM leases WHERE resource = 'supervisor'")
    }

    /// Nothing was dispatched: no supervisor lease, turns, builds or wakes.
    fn assert_nothing_dispatched(&self, context: &str) {
        // Mechanical setup creates the database for doctor. Admission must
        // wait until setup is complete, even when a handoff was requested.
        assert_eq!(
            self.board_count("SELECT COUNT(*) FROM board_settings WHERE key='board_identity'"),
            0,
            "{context}: premature Board identity"
        );
        for path in [
            ".autobuild/artifacts/autobuild-supervisor.lock",
            ".git/autobuild-owner.json",
            ".git/autobuild-supervisor.lock",
        ] {
            assert!(
                !self.root().join(path).exists(),
                "{context}: premature {path}"
            );
        }
        assert_eq!(self.supervisor_leases(), 0, "{context}: supervisor lease");
        for table in ["turn_runs", "builds", "wakes", "specialist_jobs"] {
            assert_eq!(
                self.board_count(&format!("SELECT COUNT(*) FROM {table}")),
                0,
                "{context}: {table}"
            );
        }
    }

    fn git_status(&self) -> String {
        git(
            self.root(),
            &["status", "--porcelain", "--untracked-files=all"],
        )
    }
}

/// `ab <args>` in the background without a terminal (stdout / stderr to files), in its own
/// process group. `Drop` kills the group if `ab` is still running (a panicking test).
struct Background {
    child: Child,
    /// The child has been waited on; its pid (and so the process-group id) may be reused.
    reaped: bool,
    out: PathBuf,
    err: PathBuf,
    _dir: TempDir,
}

impl Background {
    fn spawn(env: &Env, args: &[&str]) -> Self {
        let dir = TempDir::new().unwrap();
        let (out, err) = (dir.path().join("stdout"), dir.path().join("stderr"));
        let child = env
            .command(args)
            .stdin(Stdio::null())
            .stdout(fs::File::create(&out).unwrap())
            .stderr(fs::File::create(&err).unwrap())
            .process_group(0)
            .spawn()
            .expect("spawn ab");
        Self {
            child,
            reaped: false,
            out,
            err,
            _dir: dir,
        }
    }

    /// `SIGKILL`s `ab`'s process group and reaps it, unless it was already reaped.
    fn kill_group(&mut self) {
        if self.reaped {
            return;
        }
        // SAFETY: plain kill(2) on the process group our unreaped child leads.
        unsafe { libc::kill(-(self.child.id() as libc::pid_t), libc::SIGKILL) };
        let _ = self.child.wait();
        self.reaped = true;
    }

    fn stderr(&self) -> String {
        fs::read_to_string(&self.err).unwrap_or_default()
    }

    fn stdout(&self) -> String {
        fs::read_to_string(&self.out).unwrap_or_default()
    }

    /// Waits for `[ab up] supervising`, then stops `ab up` with `SIGTERM`.
    fn supervise_then_stop(mut self) -> (ExitStatus, String, String) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !self.stderr().contains("[ab up] supervising") {
            if let Some(status) = self.child.try_wait().unwrap() {
                self.reaped = true;
                panic!(
                    "`ab up` exited ({status}) before supervising; stdout:\n{}\nstderr:\n{}",
                    self.stdout(),
                    self.stderr()
                );
            }
            if Instant::now() > deadline {
                self.kill_group();
                panic!("`ab up` never supervised; stderr:\n{}", self.stderr());
            }
            thread::sleep(Duration::from_millis(20));
        }
        // SAFETY: plain kill(2) on our own child's pid.
        unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM) };
        let status = self.child.wait().unwrap();
        self.reaped = true;
        (status, self.stdout(), self.stderr())
    }
}

impl Drop for Background {
    fn drop(&mut self) {
        self.kill_group();
    }
}

/// Starts `ab up` on a pty in `mode`, lets the setup session finish, waits for the supervisor
/// lease and stops it with `SIGTERM`.
fn first_up_to_lease(env: &Env, vars: &[(&str, &str)]) -> PtyRun {
    env.go();
    let mut child = env.spawn_pty(&["up"], vars);
    child.wait_until("the supervisor lease", Duration::from_secs(60), |_| {
        env.supervisor_leases() > 0
    });
    child.signal(libc::SIGTERM);
    child.wait(Duration::from_secs(60))
}

#[test]
fn first_up_prepares_runs_setup_and_starts() {
    let env = Env::new();
    env.stub_runners();
    let mut child = env.spawn_pty(&["up"], &[("STUB_MODE", "complete")]);
    child.wait_until("the setup session", Duration::from_secs(60), |_| {
        env.in_setup()
    });

    // While setup runs: personal files prepared, nothing dispatched, no TUI.
    assert!(env.root().join(PRIMARY).is_file());
    assert!(
        env.root()
            .join(".autobuild/skills/ab-guide/SKILL.md")
            .is_file()
    );
    assert!(env.marker().is_file(), "pending marker while setting up");
    env.assert_nothing_dispatched("during setup");
    let so_far = child.output();
    assert!(!so_far.contains(ALT_SCREEN), "{so_far}");
    assert!(!so_far.contains("[ab up] supervising"), "{so_far}");
    assert!(
        so_far.contains("[ab up] no Autobuild setup found; preparing a personal setup"),
        "{so_far}"
    );
    assert!(
        so_far.contains("Launching claude to finish setup..."),
        "{so_far}"
    );
    let log = env.root().join(".autobuild/supervisor.log");
    assert!(
        !fs::read_to_string(&log)
            .unwrap_or_default()
            .contains("supervising"),
        "supervisor log during setup"
    );

    env.go();
    child.wait_until("the supervisor lease", Duration::from_secs(60), |_| {
        env.supervisor_leases() > 0
    });
    child.wait_until("the TUI", Duration::from_secs(30), |c| {
        c.output().contains(ALT_SCREEN)
    });
    child.signal(libc::SIGTERM);
    let run = child.wait(Duration::from_secs(60));
    assert_eq!(run.code, Some(0), "{}", run.output);

    let done = run
        .output
        .find("[ab up] setup complete; starting Autobuild.")
        .unwrap_or_else(|| panic!("{}", run.output));
    let tui = run.output.find(ALT_SCREEN).expect("TUI started");
    assert!(done < tui, "setup completes before the TUI starts");
    assert!(
        fs::read_to_string(log)
            .unwrap()
            .contains("project-lead=Reactive")
    );
    assert!(!env.marker().exists(), "marker cleared");
    assert!(!env.root().join("autobuild.toml").exists());
    assert!(!env.root().join(".agents").exists());
    assert!(!env.root().join(".claude").exists());
    assert_eq!(env.git_status(), "", "no setup changes in git status");

    let launches = env.launches();
    assert!(!launches.is_empty());
    let setup = &launches[0];
    assert!(setup.starts_with("cli=claude\n"), "{setup}");
    assert!(setup.contains("role=unset"), "{setup}");
    assert!(setup.contains("- Personal setup: edit only"), "{setup}");
    assert!(!setup.contains("This is a repair"), "{setup}");
    for later in &launches[1..] {
        assert!(!later.contains("role=unset"), "one setup session: {later}");
    }
}

#[test]
fn cancel_keeps_edits_and_resume_completes() {
    let env = Env::new();
    env.stub_runners();
    env.go();
    let run = env.run_pty(&["up"], &[("STUB_MODE", "edit-cancel")]);
    assert_eq!(run.code, Some(1), "{}", run.output);
    assert!(run.output.contains(CANCELLED), "{}", run.output);
    assert!(
        run.output.contains("re-run `ab up` to resume"),
        "{}",
        run.output
    );
    assert!(!run.output.contains(ALT_SCREEN), "{}", run.output);
    assert!(env.marker().is_file(), "marker kept after cancellation");
    env.assert_nothing_dispatched("after cancellation");
    assert!(env.read(PRIMARY).contains("# sentinel-config"));
    assert!(
        env.read(CODER_SKILL)
            .contains("sentinel-skill-customization")
    );

    // A later `ab up` resumes as a repair, keeps both edits, finishes and starts.
    let run = first_up_to_lease(&env, &[("STUB_MODE", "complete")]);
    assert_eq!(run.code, Some(0), "{}", run.output);
    assert!(
        run.output
            .contains("[ab up] resuming unfinished Autobuild setup"),
        "{}",
        run.output
    );
    let launches = env.launches();
    assert!(launches.len() >= 2, "{launches:?}");
    assert!(launches[1].contains("role=unset"), "{}", launches[1]);
    assert!(
        launches[1].contains("This is a repair of an existing setup"),
        "{}",
        launches[1]
    );
    assert!(env.read(PRIMARY).contains("# sentinel-config"));
    assert!(env.read(PRIMARY).contains("commands = [\"true\"]"));
    assert!(
        env.read(CODER_SKILL)
            .contains("sentinel-skill-customization")
    );
    assert!(!env.marker().exists(), "marker cleared on success");
    assert_eq!(env.git_status(), "");
}

#[test]
fn signal_killed_session_is_cancellation() {
    let env = Env::new();
    env.stub_runners();
    env.go();
    let run = env.run_pty(&["up"], &[("STUB_MODE", "kill")]);
    assert_eq!(run.code, Some(1), "{}", run.output);
    assert!(run.output.contains(CANCELLED), "{}", run.output);
    assert!(env.marker().is_file());
    env.assert_nothing_dispatched("after a killed session");
}

#[test]
fn missing_runner_exits_with_next_steps() {
    let env = Env::new();
    let run = env.run_pty(&["up"], &[]);
    assert_up_retry_hint(&run.output);
    assert_eq!(run.code, Some(1), "{}", run.output);
    assert!(
        run.output
            .contains("No supported coding CLI (`claude`, `codex`, `agy`) was found on PATH"),
        "{}",
        run.output
    );
    assert!(run.output.contains("re-run `ab up`"), "{}", run.output);
    assert!(
        run.output
            .contains("Next: read .autobuild/skills/ab-guide/SKILL.md"),
        "{}",
        run.output
    );
    assert!(env.marker().is_file());
    assert!(env.launches().is_empty());
    env.assert_nothing_dispatched("missing runner");
}

#[test]
fn launch_failure_exits_nonzero() {
    let env = Env::new();
    support::write_exec(
        &env.bin.path().join("claude"),
        "#!/nonexistent/interpreter\n",
    );
    let run = env.run_pty(&["up"], &[]);
    assert_up_retry_hint(&run.output);
    assert_eq!(run.code, Some(1), "{}", run.output);
    assert!(
        run.output.contains("warning: failed to launch"),
        "{}",
        run.output
    );
    assert!(
        run.output
            .contains("Next: read .autobuild/skills/ab-guide/SKILL.md"),
        "{}",
        run.output
    );
    assert!(env.marker().is_file());
    env.assert_nothing_dispatched("launch failure");
}

#[test]
fn failed_health_check_after_session() {
    let env = Env::new();
    env.stub_runners();
    env.go();
    let run = env.run_pty(&["up"], &[("STUB_MODE", "noop")]);
    assert_up_retry_hint(&run.output);
    assert_eq!(run.code, Some(1), "{}", run.output);
    let after = run
        .output
        .rfind("Autobuild doctor: partial")
        .unwrap_or_else(|| panic!("{}", run.output));
    let launched = run.output.find("Launching claude").unwrap();
    assert!(
        after > launched,
        "the report is re-checked after the session"
    );
    assert!(
        run.output.contains("config.verify_commands"),
        "{}",
        run.output
    );
    assert!(
        run.output
            .contains("Setup is not finished; re-run `ab up` to resume setup."),
        "{}",
        run.output
    );
    assert!(env.marker().is_file());
    env.assert_nothing_dispatched("failed health check");
}

#[test]
fn agent_and_non_tty_never_launch_setup() {
    let env = Env::new();
    env.stub_runners();
    env.go();

    let out = env.ab(&["up", "--no-ui"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(env.root().join(PRIMARY).is_file());
    assert!(
        stdout(&out).contains("Autobuild doctor: partial"),
        "{}",
        stdout(&out)
    );
    assert!(
        stdout(&out).contains("Then run `ab up` again"),
        "{}",
        stdout(&out)
    );
    assert!(env.launches().is_empty());
    assert!(env.marker().is_file());
    env.assert_nothing_dispatched("non-TTY");

    for (var, value) in [("CLAUDECODE", "1"), ("AB_ROLE", "lead")] {
        let run = env.run_pty(&["up"], &[(var, value)]);
        assert_eq!(run.code, Some(1), "{var}: {}", run.output);
        assert!(run.output.contains("Then run `ab up` again"), "{var}");
        assert!(!run.output.contains("Launching"), "{var}: {}", run.output);
        assert!(env.launches().is_empty(), "{var}");
    }
    let run = env.run_pty(&["--json", "up"], &[]);
    assert_eq!(run.code, Some(1), "{}", run.output);
    assert!(env.launches().is_empty());

    // `--json` stdout is exactly one `InitResponse`.
    let out = env.ab(&["--json", "up", "--no-ui"]);
    assert_eq!(out.status.code(), Some(1));
    let json: Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", stdout(&out)));
    assert_eq!(json["doctor"]["state"], "partial");
    assert_eq!(json["repair"], true);
    env.assert_nothing_dispatched("agent callers");

    // Fixing the setup by hand lets the next non-TTY `ab up` start.
    let primary = env
        .read(PRIMARY)
        .replace("commands = []", "commands = [\"true\"]");
    env.write(PRIMARY, &primary);
    let (status, _, err) = Background::spawn(&env, &["up", "--no-ui"]).supervise_then_stop();
    assert!(status.success(), "{err}");
    assert!(
        err.contains("[ab up] setup complete; starting Autobuild."),
        "{err}"
    );
    assert!(!env.marker().exists());
    assert!(env.launches().is_empty());
}

#[test]
fn non_tty_fresh_rust_checkout_starts_when_already_healthy() {
    let env = Env::new();
    env.stub_runners();
    env.write(
        "Cargo.toml",
        "[package]\nname = \"x\"\nversion = \"0.1.0\"\n",
    );
    git(env.root(), &["add", "."]);
    git(env.root(), &["commit", "-q", "-m", "cargo"]);
    let (status, out, err) = Background::spawn(&env, &["up", "--no-ui"]).supervise_then_stop();
    assert!(status.success(), "{err}");
    assert!(out.contains("Autobuild doctor: healthy"), "{out}");
    assert!(err.contains("project-lead=Reactive"), "{err}");
    assert!(
        err.contains("[ab up] setup complete; starting Autobuild."),
        "{err}"
    );
    assert!(!env.marker().exists());
    assert!(env.launches().is_empty());
    assert_eq!(env.git_status(), "");
}

const HEALTHY: &str = r#"
base_branch = "main"

[director]
mode = "interactive"
runner = "claude"

[verify]
commands = ["true"]

[roles.default]
runner = "claude"
"#;

#[test]
fn configured_checkouts_start_normally() {
    // Committed shared primary.
    let env = Env::new();
    env.stub_runners();
    env.write("autobuild.toml", HEALTHY);
    git(env.root(), &["add", "."]);
    git(env.root(), &["commit", "-q", "-m", "config"]);
    let (status, _, err) = Background::spawn(&env, &["up", "--no-ui"]).supervise_then_stop();
    assert!(status.success(), "{err}");
    assert!(!err.contains("setup"), "{err}");
    assert!(!env.root().join(PRIMARY).exists());
    assert!(!env.root().join(".autobuild/skills").exists());
    assert!(!env.marker().exists());
    assert!(env.launches().is_empty());

    // Personal primary without a pending marker: no init writes.
    let env = Env::new();
    env.stub_runners();
    let out = env.ab(&["init"]);
    assert!(out.status.success(), "{}", stderr(&out));
    env.write(PRIMARY, HEALTHY);
    env.write(CODER_SKILL, "edited by hand\n");
    let before = support::snapshot_worktree(env.root());
    let (status, _, err) = Background::spawn(&env, &["up", "--no-ui"]).supervise_then_stop();
    assert!(status.success(), "{err}");
    assert!(!err.contains("setup"), "{err}");
    assert_eq!(env.read(CODER_SKILL), "edited by hand\n");
    assert!(!env.marker().exists());
    assert!(env.launches().is_empty());
    let after = support::snapshot_worktree(env.root());
    let changed: Vec<_> = before
        .keys()
        .chain(after.keys())
        .filter(|p| before.get(*p) != after.get(*p))
        .filter(|p| {
            // Board / runtime state changes; setup files do not.
            !(p.starts_with(".autobuild/board.db")
                || p.starts_with(".autobuild/test-state")
                || p.starts_with(".autobuild/artifacts")
                || p.extension().is_some_and(|e| e == "log"))
        })
        .collect();
    assert!(changed.is_empty(), "{changed:?}");
}

#[test]
fn inherited_root_guard_refuses_before_setup() {
    let env = Env::new();
    env.stub_runners();
    let other = Env::new();
    let mut cmd = env.command(&["up", "--no-ui"]);
    cmd.env("AB_REPO_ROOT", fs::canonicalize(other.root()).unwrap());
    let out = cmd.stdin(Stdio::null()).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("refusing to run: inherited AB_REPO_ROOT="),
        "{}",
        stderr(&out)
    );
    for root in [env.root(), other.root()] {
        assert!(!root.join(".autobuild").exists(), "{}", root.display());
    }
    assert!(env.launches().is_empty());
}

#[test]
fn shared_repair_is_directed_to_ab_init() {
    let env = Env::new();
    env.stub_runners();
    env.write(".agents/skills/ab-guide/SKILL.md", "# old guide\n");
    git(env.root(), &["add", "."]);
    git(env.root(), &["commit", "-q", "-m", "shared skills"]);
    let tree = support::snapshot_worktree(env.root());
    let state = support::git_state(env.root());

    let out = env.ab(&["up", "--no-ui"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(err.contains("shared Autobuild files"), "{err}");
    assert!(err.contains(".agents/skills/ab-guide"), "{err}");
    assert!(err.contains("run `ab init` to repair"), "{err}");

    let out = env.ab(&["--json", "up", "--no-ui"]);
    assert_eq!(out.status.code(), Some(1));
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        json["remedy"].as_str().unwrap().contains("ab init"),
        "{json}"
    );
    assert_eq!(json["layout"]["basis"]["kind"], "shared_repair", "{json}");

    // A human terminal is directed the same way: no setup session.
    let run = env.run_pty(&["up"], &[]);
    assert_eq!(run.code, Some(1), "{}", run.output);
    assert!(run.output.contains("run `ab init` to repair"));

    assert!(
        support::snapshot_worktree(env.root()) == tree,
        "shared repair wrote files"
    );
    assert_eq!(support::git_state(env.root()), state);
    assert!(env.launches().is_empty());
}

#[test]
fn dual_primary_refuses_with_doctor_diagnostics() {
    let env = Env::new();
    env.stub_runners();
    env.write("autobuild.toml", HEALTHY);
    git(env.root(), &["add", "."]);
    git(env.root(), &["commit", "-q", "-m", "config"]);
    env.write(PRIMARY, HEALTHY);
    let tree = support::snapshot_worktree(env.root());

    let out = env.ab(&["up", "--no-ui"]);
    assert_eq!(out.status.code(), Some(1));
    let (text, err) = (stdout(&out), stderr(&out));
    assert!(text.contains("layout: conflict"), "{text}");
    let root = fs::canonicalize(env.root()).unwrap();
    for path in [root.join("autobuild.toml"), root.join(PRIMARY)] {
        assert!(err.contains(&path.display().to_string()), "{err}");
    }
    assert!(err.contains("move the unwanted one aside"), "{err}");

    let out = env.ab(&["--json", "up", "--no-ui"]);
    assert_eq!(out.status.code(), Some(1));
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["ok"], false, "{json}");

    assert!(
        support::snapshot_worktree(env.root()) == tree,
        "dual primary wrote files"
    );
    assert!(!env.root().join(".autobuild/board.db").exists());
    assert!(env.launches().is_empty());
}

#[test]
fn first_run_then_external_worktree_work_and_verify() {
    let state = TempDir::new().unwrap();
    let mut env = Env::new();
    env.xdg = Some(fs::canonicalize(state.path()).unwrap());
    env.stub_runners();
    let run = first_up_to_lease(
        &env,
        &[
            ("STUB_MODE", "complete"),
            ("STUB_VERIFY", "[\"test -f hello.txt\"]"),
        ],
    );
    assert_eq!(run.code, Some(0), "{}", run.output);
    assert!(!env.marker().exists());
    let root = fs::canonicalize(env.root()).unwrap();

    // Customize a personal skill and route roles to a recording `cmd:` runner (user edits of
    // ignored personal files, not setup changes).
    let side = TempDir::new().unwrap();
    let side_dir = fs::canonicalize(side.path()).unwrap();
    let script = side_dir.join("agent.sh");
    support::write_exec(
        &script,
        format!(
            "#!/bin/sh\nout=\"{}/${{AB_BUILD:-none}}.$AB_ROLE.prompt\"\ncat > \"$out.tmp\" && mv \"$out.tmp\" \"$out\"\n",
            side_dir.display()
        ),
    );
    let coder = env.read(CODER_SKILL);
    assert!(coder.contains("## Repository Customizations"));
    env.write(
        CODER_SKILL,
        &format!("{coder}\nPERSONAL CODER CUSTOMIZATION\n"),
    );
    assert_eq!(
        env.board_count("SELECT count(*) FROM instances WHERE id='director'"),
        0
    );
    let mut primary = env.read(PRIMARY).parse::<toml::Table>().unwrap();
    primary["roles"]["project-lead"]["mode"] = "interactive".into();
    primary["roles"]["default"]["runner"] = format!("cmd:{}", script.display()).into();
    env.write(PRIMARY, &toml::to_string(&primary).unwrap());

    // A build in an external worktree.
    let out = env.ab(&["--json", "ticket", "create", "Say hello"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let id = serde_json::from_slice::<Value>(&out.stdout).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let out = env.ab(&["build", "start", &id, "--slug", "work"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let out = env.ab(&["--json", "build", "show", "work"]);
    let wt = PathBuf::from(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["build"]["worktree_path"]
            .as_str()
            .unwrap(),
    );
    assert!(
        wt.starts_with(env.xdg.as_ref().unwrap()),
        "{}",
        wt.display()
    );

    // Local work and verification from inside the worktree.
    fs::write(wt.join("hello.txt"), "hello\n").unwrap();
    git(&wt, &["add", "hello.txt"]);
    git(&wt, &["commit", "-q", "-m", "hello"]);
    let out = env.ab_in(&wt, &["--json", "verify"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let receipt: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(receipt["passed"], Value::Bool(true), "{receipt:#}");
    assert_eq!(receipt["clean"], Value::Bool(true), "{receipt:#}");

    // A coder turn in that worktree reads the customized personal skill.
    let out = env.ab_in(
        &wt,
        &["spawn", "coder", "--build", "work", "--prompt", "do it"],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let resolution = autobuild::config::resolve_layout(&root);
    let layout = resolution.layout().unwrap();
    assert_eq!(layout.kind(), autobuild::config::LayoutKind::Personal);
    let mut sup = autobuild::supervisor::Supervisor::new(root.clone(), layout.load().unwrap())
        .with_layout(layout);
    let prompt = side_dir.join("work.coder.prompt");
    let deadline = Instant::now() + Duration::from_secs(90);
    while !prompt.exists() {
        assert!(Instant::now() < deadline, "the coder turn never ran");
        sup.tick_once().unwrap();
        thread::sleep(Duration::from_millis(50));
    }
    let idle = Instant::now() + Duration::from_secs(30);
    while sup.active_count() > 0 && Instant::now() < idle {
        sup.tick_once().unwrap();
        thread::sleep(Duration::from_millis(50));
    }
    drop(sup);
    let text = fs::read_to_string(&prompt).unwrap();
    assert!(text.contains("PERSONAL CODER CUSTOMIZATION"), "{text}");

    // No setup files in Git's view anywhere.
    assert_eq!(env.git_status(), "");
    assert_eq!(
        git(&wt, &["status", "--porcelain", "--untracked-files=all"]),
        ""
    );
    assert!(!wt.join(PRIMARY).exists());
    assert!(!wt.join(".autobuild/skills").exists());
    assert!(!wt.join("autobuild.toml").exists());
    let out = env.ab(&["merge", "approve", "work", "--local"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(env.read("hello.txt"), "hello\n");
    assert_eq!(
        env.board_count("SELECT count(*) FROM builds WHERE status='merged'"),
        1
    );
    assert_eq!(
        env.board_count("SELECT count(*) FROM tickets WHERE status='done'"),
        1
    );
    assert_eq!(env.git_status(), "");
}

#[cfg(feature = "desktop-launcher")]
#[test]
fn desktop_first_run_owns_the_supervisor_and_a_second_window_only_attaches() {
    let env = Env::new();
    env.stub_runners();
    env.go();
    let timeout = Duration::from_secs(30);
    let mut owner = env.spawn_pty(&["up", "--choose=."], &[("STUB_MODE", "complete")]);
    owner.wait_until("first-run setup and foreground supervisor", timeout, |c| {
        c.output().contains("Builds") && env.supervisor_leases() == 1
    });
    assert!(!env.marker().exists());
    assert!(env.root().join(PRIMARY).is_file());
    let db = autobuild::config::board_db_path(env.root());
    let holder = || {
        autobuild::board::read_supervisor_lease(&db)
            .unwrap()
            .unwrap()
            .holder
    };
    let original = holder();
    assert_eq!(
        autobuild::supervisor::lifecycle::SupervisorHolder::parse(&original)
            .unwrap()
            .pid,
        owner.pid()
    );

    // Choose the same folder from history in an independent terminal.
    let mut second = env.spawn_pty(&["up", "--choose"], &[]);
    second.wait_until("repository chooser", timeout, |c| {
        c.output().contains("Open New")
    });
    second.send(b"\r");
    second.wait_until("attached board", timeout, |c| c.output().contains("Builds"));
    second.send(b"q");
    let run = second.wait(timeout);
    assert_eq!(run.code, Some(0), "{}", run.output);
    assert!(!run.output.contains("shutting down"), "{}", run.output);
    assert_eq!(holder(), original);

    owner.send(b"q");
    let run = owner.wait(timeout);
    assert_eq!(run.code, Some(0), "{}", run.output);
    assert_eq!(env.supervisor_leases(), 0);
}

#[cfg(feature = "desktop-launcher")]
#[test]
fn desktop_attaches_to_a_headless_supervisor_and_forces_a_tui_when_starting() {
    let env = Env::new();
    env.stub_runners();
    env.write("autobuild.toml", &format!("{HEALTHY}\n[ui]\ntui = false\n"));
    let timeout = Duration::from_secs(30);
    let mut headless = env.spawn_pty(&["up", "--no-ui"], &[]);
    headless.wait_until("headless supervisor", timeout, |_| {
        env.supervisor_leases() == 1
    });
    let mut attached = env.spawn_pty(&["up", "--choose=."], &[]);
    attached.wait_until("attached board", timeout, |c| c.output().contains("Builds"));
    attached.send(b"q");
    assert_eq!(attached.wait(timeout).code, Some(0));
    assert_eq!(env.supervisor_leases(), 1);
    headless.signal(libc::SIGTERM);
    assert_eq!(headless.wait(timeout).code, Some(0));
    assert_eq!(env.supervisor_leases(), 0);

    let mut owner = env.spawn_pty(&["up", "--choose=."], &[]);
    owner.wait_until("new foreground supervisor", timeout, |c| {
        c.output().contains("Builds") && env.supervisor_leases() == 1
    });
    owner.send(b"q");
    assert_eq!(owner.wait(timeout).code, Some(0));
    assert_eq!(env.supervisor_leases(), 0);
}

fn assert_up_retry_hint(output: &str) {
    let next = output
        .lines()
        .find(|line| line.starts_with("Next: read"))
        .unwrap_or_else(|| panic!("{output}"));
    assert!(next.contains("(re-run `ab up` after fixes or config changes to resume setup and start Autobuild once healthy)"), "{next}");
    assert!(!next.contains("re-run `ab init`"), "{next}");
}

#[test]
fn generic_agent_signal_controls_first_up_on_a_tty() {
    for raw in [
        "", "  ", "0", " FaLsE ", "1", "true", "amp", "no", "off", "bad name", "director",
    ] {
        let env = Env::new();
        env.stub_runners();
        env.go();
        let run = env.run_pty(&["up"], &[("AI_AGENT", raw), ("STUB_MODE", "edit-cancel")]);
        assert_eq!(run.code, Some(1), "{raw:?}: {}", run.output);
        let interactive = ["", "  ", "0", " FaLsE "].contains(&raw);
        assert_eq!(
            !env.launches().is_empty(),
            interactive,
            "{raw:?}: {}",
            run.output
        );
        if !interactive {
            assert_up_retry_hint(&run.output);
        }
        assert!(env.marker().is_file());
        env.assert_nothing_dispatched(raw);
    }
}

#[cfg(not(feature = "desktop-launcher"))]
#[test]
fn desktop_flags_are_rejected_before_setup() {
    let env = Env::new();
    let help = env.ab(&["up", "--help"]);
    assert!(help.status.success(), "{}", stderr(&help));
    assert!(!stdout(&help).contains("--choose"));
    for flag in ["--choose", "--choose=."] {
        let out = env.ab(&["up", flag]);
        assert!(!out.status.success());
        assert!(
            stderr(&out).contains("unexpected argument"),
            "{}",
            stderr(&out)
        );
    }
    assert!(!env.root().join(PRIMARY).exists());
    assert!(!env.root().join(".autobuild/board.db").exists());
}
