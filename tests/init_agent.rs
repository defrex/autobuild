//! `ab init` end to end: the mechanical phase on a broken 1.x config, agent / non-TTY detection,
//! `--no-agent`, and the interactive setup-agent launcher (ADR 022 §1, docs/design/runtime.md §7).
//!
//! Every `ab` subprocess is hermetic: inherited `AB_*` and harness variables removed, `PATH`
//! limited to a temp bin dir (symlinks to the real `git` and `sh` plus stub coding CLIs), and
//! `HOME` a temp dir. The stub CLIs append their argv and a few environment variables to
//! `$STUB_OUT`, so a test can tell whether (and how) one was launched.

mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;
use tempfile::TempDir;

fn ab_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ab"))
}

fn run_git(dir: &Path, args: &[&str]) {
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
}

fn host_which(name: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join(name))
        .find(|p| p.is_file())
        .unwrap_or_else(|| panic!("`{name}` must be on the test host's PATH"))
}

/// A hermetic environment: a temp repo, a temp bin dir, a temp `HOME` and the stub log.
struct Env {
    repo: TempDir,
    bin: TempDir,
    home: TempDir,
}

impl Env {
    fn new() -> Self {
        let repo = TempDir::new().unwrap();
        let root = repo.path();
        run_git(root, &["init", "-q", "-b", "main"]);
        run_git(root, &["config", "user.name", "Test User"]);
        run_git(root, &["config", "user.email", "test@example.com"]);
        fs::write(root.join("README.md"), "# test\n").unwrap();
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-q", "-m", "initial"]);
        let bin = TempDir::new().unwrap();
        for tool in ["git", "sh"] {
            std::os::unix::fs::symlink(host_which(tool), bin.path().join(tool)).unwrap();
        }
        Self {
            repo,
            bin,
            home: TempDir::new().unwrap(),
        }
    }

    fn root(&self) -> &Path {
        self.repo.path()
    }

    fn stub_out(&self) -> PathBuf {
        self.home.path().join("stub-out.txt")
    }

    /// A stub coding CLI `name` that records each launch in `$STUB_OUT`.
    fn stub_cli(&self, name: &str) {
        let p = self.bin.path().join(name);
        support::write_exec(
            &p,
            format!(
                "#!/bin/sh\n{{ echo \"cli={name}\"; echo \"root=$AB_REPO_ROOT\"; echo \"role=${{AB_ROLE-unset}}\"; echo \"actor=${{AB_ACTOR-unset}}\"; for a in \"$@\"; do printf 'arg=%s\\n' \"$a\"; done; echo '---end'; }} >> \"$STUB_OUT\"\nexit 0\n"
            ),
        );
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

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = support::ab_command(&ab_bin(), self.root());
        cmd.env("PATH", self.bin.path())
            .env("HOME", self.home.path())
            .env("STUB_OUT", self.stub_out())
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .env_remove("XDG_CONFIG_HOME")
            .args(args);
        cmd
    }

    /// `ab <args>` with stdin closed and stdout / stderr piped (non-TTY).
    fn ab(&self, args: &[&str]) -> Output {
        self.command(args)
            .stdin(Stdio::null())
            .output()
            .expect("run ab")
    }

    fn write_config(&self, body: &str) {
        fs::write(self.root().join("autobuild.toml"), body).unwrap();
    }
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

const SKILLS: [&str; 9] = [
    "ab-director",
    "ab-lead",
    "ab-planner",
    "ab-plan-reviewer",
    "ab-coder",
    "ab-code-reviewer",
    "ab-tester",
    "ab-reconciler",
    "ab-guide",
];

const MIGRATE_1X: &str = ".agents/skills/ab-guide/references/migrate-1x.md";

const LEGACY_TOML: &str = r#"
baseBranch = "main"
forge = "github"

[tickets]
source = "file"

[hooks.notify]
url = "https://example.com/hook"
"#;

/// A config whose every runner resolves to stubs on the bin dir (`claude` and `codex`).
const HEALTHY: &str = r#"
base_branch = "main"

[director]
runner = "claude"

[verify]
commands = ["true"]

[roles.default]
runner = "claude"

[roles.plan-reviewer]
runner = "codex"
"#;

#[test]
fn init_on_a_1x_config_installs_everything_and_reports_legacy_1x() {
    let env = Env::new();
    env.write_config(LEGACY_TOML);
    run_git(env.root(), &["add", "autobuild.toml"]);
    run_git(env.root(), &["commit", "-q", "-m", "1.x config"]);
    fs::create_dir_all(env.root().join(".autobuild")).unwrap();
    fs::write(env.root().join(".autobuild/local.toml"), "capacity = 2\n").unwrap();
    env.stub_cli("claude");

    let out = env.ab(&["--json", "init"]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    let json: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!("stdout is not one JSON document ({e}): {}", stdout(&out));
    });
    assert_eq!(json["doctor"]["state"], "legacy_1x");
    assert!(
        json["config_error"].as_str().is_some_and(|e| !e.is_empty()),
        "{json:#}"
    );
    let guide: Vec<&str> = json["guide"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(guide, [".agents/skills/ab-guide/SKILL.md", MIGRATE_1X]);
    assert!(json.get("ticket_validation").is_none());
    assert!(json.get("forge_validation").is_none());

    let root = env.root();
    assert!(root.join(MIGRATE_1X).is_file());
    for skill in SKILLS {
        assert!(
            root.join(".agents/skills")
                .join(skill)
                .join("SKILL.md")
                .is_file(),
            "{skill}"
        );
        assert!(
            root.join(".agents/skills/.ab-pristine")
                .join(skill)
                .join("SKILL.md")
                .is_file(),
            "{skill} baseline"
        );
    }
    assert!(root.join(".autobuild/board.db").is_file());
    assert!(!root.join(".autobuild/worktrees").exists());
    assert_eq!(
        fs::read_to_string(root.join("autobuild.toml")).unwrap(),
        LEGACY_TOML
    );

    // Human output: the report and the migration pointer, on stdout.
    let out = env.ab(&["init", "--no-agent"]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("Initialized Autobuild 2.0"), "{text}");
    assert!(text.contains("Autobuild doctor: legacy_1x"), "{text}");
    assert!(text.contains(&format!(
        "Next: follow the 1.x migration checklist in {MIGRATE_1X}"
    )));
    assert!(text.contains("Next: read .agents/skills/ab-guide/SKILL.md"));
    assert!(env.launches().is_empty(), "no agent outside a terminal");

    // `--validate` now succeeds mechanically, then exits 1 on the failing report.
    let out = env.ab(&["--json", "init", "--validate"]);
    assert_eq!(out.status.code(), Some(1), "stderr: {}", stderr(&out));
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["doctor"]["state"], "legacy_1x");
    assert_eq!(json["doctor"]["ok"], false);
}

#[test]
fn skills_upgrade_check_passes_on_a_freshly_initialized_repo() {
    for init in [&["init"][..], &["init", "--shared"][..]] {
        let env = Env::new();
        let out = env.ab(init);
        assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
        let out = env.ab(&["skills", "upgrade", "--check"]);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{init:?}\nstdout: {}\nstderr: {}",
            stdout(&out),
            stderr(&out)
        );
    }
}

#[test]
fn non_tty_init_never_launches_an_agent() {
    let env = Env::new();
    env.stub_cli("claude");
    env.stub_cli("codex");
    let out = env.ab(&["init"]);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    let text = stdout(&out);
    // A fresh repository is personal and has no `[verify].commands`.
    assert!(text.contains("Autobuild doctor: partial"), "{text}");
    assert!(text.contains("  layout: personal\n"), "{text}");
    assert!(
        text.contains("  created: .autobuild/autobuild.toml\n"),
        "{text}"
    );
    assert!(text.contains("Next: read .autobuild/skills/ab-guide/SKILL.md"));
    assert!(!text.contains("Launching"), "{text}");
    assert!(env.launches().is_empty());
    assert!(!env.root().join("autobuild.toml").exists());

    // Plain `--json` stays one document with the report, and stderr stays clean.
    let out = env.ab(&["--json", "init"]);
    assert_eq!(out.status.code(), Some(0));
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["doctor"]["state"], "partial");
    assert!(json.get("config_error").is_none());
    assert!(stderr(&out).trim().is_empty(), "{}", stderr(&out));
    assert!(env.launches().is_empty());
    // `layout` is an object of the same shape as the doctor's.
    assert!(json["layout"].is_object(), "{json:#}");
    assert_eq!(json["layout"], json["doctor"]["layout"]);
    assert_eq!(json["layout"]["kind"], "personal");
    assert!(
        json["layout"]["primary"]
            .as_str()
            .unwrap()
            .ends_with(".autobuild/autobuild.toml")
    );
    // The second run repairs what the first created.
    assert_eq!(json["repair"], true);
    assert_eq!(json["config_created"], false);

    let fresh = Env::new();
    let out = fresh.ab(&["--json", "init"]);
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["repair"], false);
    assert_eq!(json["config_created"], true);
}

#[cfg(target_os = "linux")]
mod pty {
    use std::fs::File;
    use std::io::Read;
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;

    fn open_pty() -> (OwnedFd, OwnedFd) {
        let (mut master_fd, mut slave_fd) = (-1, -1);
        let ws = libc::winsize {
            ws_row: 40,
            ws_col: 120,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: openpty writes two fds into the provided out-params.
        let rc = unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                std::ptr::null_mut(),
                std::ptr::null(),
                &ws,
            )
        };
        assert_eq!(rc, 0, "openpty failed");
        // SAFETY: plain fcntl on an fd we own; the child must not inherit the master.
        unsafe { libc::fcntl(master_fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        // SAFETY: both fds were just returned by openpty and are owned here.
        unsafe {
            (
                OwnedFd::from_raw_fd(master_fd),
                OwnedFd::from_raw_fd(slave_fd),
            )
        }
    }

    struct PtyRun {
        code: Option<i32>,
        output: String,
    }

    /// Runs `ab <args>` with stdin, stdout and stderr on a pty slave (a human terminal), with
    /// extra environment `vars`, and drains the master until the child exits.
    fn run_on_pty(env: &Env, args: &[&str], vars: &[(&str, &str)]) -> PtyRun {
        let (master, slave) = open_pty();
        let mut cmd = env.command(args);
        cmd.env("TERM", "xterm-256color")
            .envs(vars.iter().copied())
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave.try_clone().unwrap()));
        // SAFETY: only async-signal-safe libc calls between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn().expect("spawn ab");
        // Drop every parent copy of the slave so the master sees EOF / EIO once the child exits.
        drop(cmd);
        drop(slave);
        let mut master = File::from(master);
        let reader = thread::spawn(move || {
            let mut out = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                match master.read(&mut buf) {
                    // Linux reports EIO on the master once every slave fd is closed.
                    Ok(0) | Err(_) => break,
                    Ok(n) => out.extend_from_slice(&buf[..n]),
                }
            }
            out
        });
        let deadline = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                panic!("`ab {args:?}` did not exit on the pty");
            }
            thread::sleep(Duration::from_millis(20));
        };
        let output = String::from_utf8_lossy(&reader.join().unwrap()).into_owned();
        PtyRun {
            code: status.code(),
            output,
        }
    }

    #[test]
    fn interactive_tty_launches_the_setup_agent_with_the_report() {
        let env = Env::new();
        env.stub_cli("claude");
        let run = run_on_pty(&env, &["init"], &[]);
        assert_eq!(run.code, Some(0), "{}", run.output);
        assert!(
            run.output.contains("Launching claude to finish setup..."),
            "{}",
            run.output
        );
        assert!(run.output.contains("Setup session ended; run `ab doctor`"));
        let launches = env.launches();
        assert_eq!(launches.len(), 1, "{launches:?}");
        let launch = &launches[0];
        assert!(launch.starts_with("cli=claude\n"), "{launch}");
        assert!(launch.contains("arg=You are helping the user set up Autobuild 2.0"));
        assert!(launch.contains("Autobuild doctor: partial"), "{launch}");
        assert!(launch.contains(".autobuild/skills/ab-guide/SKILL.md"));
        assert!(launch.contains("Propose and explain each `.autobuild/autobuild.toml` change"));
        assert!(launch.contains("- Personal setup: edit only"), "{launch}");
        assert!(!launch.contains("This is a repair"), "{launch}");
        assert!(!launch.contains("migrate-1x.md"));
        assert!(launch.contains("role=unset"), "{launch}");
        assert!(launch.contains("actor=unset"), "{launch}");
        let canonical = fs::canonicalize(env.root()).unwrap();
        assert!(
            launch.contains(&format!("root={}", canonical.display())),
            "{launch}"
        );
        // `claude <prompt>`: the prompt is the first argument.
        assert!(
            launch
                .lines()
                .nth(4)
                .unwrap()
                .starts_with("arg=You are helping")
        );
    }

    #[test]
    fn interactive_tty_on_a_1x_repo_points_the_agent_at_the_migration_checklist() {
        let env = Env::new();
        env.write_config(LEGACY_TOML);
        env.stub_cli("claude");
        let run = run_on_pty(&env, &["init"], &[]);
        assert_eq!(run.code, Some(0), "{}", run.output);
        let launches = env.launches();
        assert_eq!(launches.len(), 1, "{}", run.output);
        assert!(launches[0].contains("Autobuild doctor: legacy_1x"));
        assert!(launches[0].contains(MIGRATE_1X));
    }

    #[test]
    fn no_agent_flag_and_agent_environments_skip_the_launch_on_a_tty() {
        let env = Env::new();
        env.stub_cli("claude");
        let run = run_on_pty(&env, &["init", "--no-agent"], &[]);
        assert_eq!(run.code, Some(0), "{}", run.output);
        assert!(
            run.output.contains("Autobuild doctor: partial"),
            "{}",
            run.output
        );
        assert!(
            run.output
                .contains("Next: read .autobuild/skills/ab-guide/SKILL.md")
        );
        assert!(env.launches().is_empty());

        for (var, value) in [
            ("CLAUDECODE", "1"),
            ("CODEX_THREAD_ID", "t"),
            ("AB_ROLE", "coder"),
        ] {
            let run = run_on_pty(&env, &["init"], &[(var, value)]);
            assert_eq!(run.code, Some(0), "{var}: {}", run.output);
            assert!(!run.output.contains("Launching"), "{var}: {}", run.output);
            assert!(env.launches().is_empty(), "{var}");
        }

        let run = run_on_pty(&env, &["--json", "init"], &[]);
        assert_eq!(run.code, Some(0), "{}", run.output);
        assert!(env.launches().is_empty());
    }

    #[test]
    fn fresh_personal_cargo_repo_is_healthy_and_launches_nothing() {
        // The personal starter's runners resolve to stubs and `Cargo.toml` fills
        // `[verify].commands`, so the first `ab init` already ends healthy (#1666 regression).
        let env = Env::new();
        env.stub_cli("claude");
        env.stub_cli("codex");
        fs::write(
            env.root().join("Cargo.toml"),
            "[package]\nname = \"x\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let run = run_on_pty(&env, &["init"], &[]);
        assert_eq!(run.code, Some(0), "{}", run.output);
        assert!(run.output.contains("layout: personal"), "{}", run.output);
        assert!(
            run.output
                .contains("Autobuild is healthy; nothing to set up."),
            "{}",
            run.output
        );
        assert!(env.launches().is_empty());
        assert!(!env.root().join("autobuild.toml").exists());
    }

    #[test]
    fn rerun_on_a_partial_personal_setup_asks_to_preserve_customizations() {
        let env = Env::new();
        let out = env.ab(&["init"]);
        assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
        env.stub_cli("claude");
        let run = run_on_pty(&env, &["init"], &[]);
        assert_eq!(run.code, Some(0), "{}", run.output);
        let launches = env.launches();
        assert_eq!(launches.len(), 1, "{}", run.output);
        assert!(
            launches[0].contains("This is a repair of an existing setup"),
            "{}",
            launches[0]
        );
    }

    #[test]
    fn setup_cli_selection_falls_back_in_order() {
        // Only `codex` and `agy`: `codex` wins.
        let env = Env::new();
        env.stub_cli("codex");
        env.stub_cli("agy");
        let run = run_on_pty(&env, &["init"], &[]);
        assert_eq!(run.code, Some(0), "{}", run.output);
        assert!(run.output.contains("Launching codex"), "{}", run.output);
        let launches = env.launches();
        assert_eq!(launches.len(), 1);
        assert!(launches[0].starts_with("cli=codex\n"));

        // Only `agy`: launched with `-i <prompt>`.
        let env = Env::new();
        env.stub_cli("agy");
        let run = run_on_pty(&env, &["init"], &[]);
        assert_eq!(run.code, Some(0), "{}", run.output);
        let launches = env.launches();
        assert_eq!(launches.len(), 1, "{}", run.output);
        let args: Vec<&str> = launches[0]
            .lines()
            .filter(|l| l.starts_with("arg="))
            .collect();
        assert_eq!(args[0], "arg=-i");
        assert!(args[1].starts_with("arg=You are helping"));

        // No supported CLI: next steps, exit 0.
        let env = Env::new();
        let run = run_on_pty(&env, &["init"], &[]);
        assert_eq!(run.code, Some(0), "{}", run.output);
        assert!(
            run.output
                .contains("No supported coding CLI (`claude`, `codex`, `agy`) was found on PATH"),
            "{}",
            run.output
        );
        assert!(
            run.output
                .contains("Next: read .autobuild/skills/ab-guide/SKILL.md")
        );
    }

    #[test]
    fn configured_director_runner_is_preferred() {
        let env = Env::new();
        env.stub_cli("claude");
        env.stub_cli("codex");
        env.write_config(
            &HEALTHY
                .replace(
                    "[director]\nrunner = \"claude\"",
                    "[director]\nrunner = \"codex\"",
                )
                .replace("commands = [\"true\"]", "commands = []"),
        );
        let run = run_on_pty(&env, &["init"], &[]);
        assert_eq!(run.code, Some(0), "{}", run.output);
        let launches = env.launches();
        assert_eq!(launches.len(), 1, "{}", run.output);
        assert!(launches[0].starts_with("cli=codex\n"), "{}", launches[0]);
    }

    #[test]
    fn healthy_repo_launches_nothing() {
        let env = Env::new();
        // `HEALTHY` uses both `claude` and `codex`; both must resolve or the repo is `partial`.
        env.stub_cli("claude");
        env.stub_cli("codex");
        let out = env.ab(&["init"]);
        assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
        fs::write(env.root().join(".autobuild/autobuild.toml"), HEALTHY).unwrap();
        let run = run_on_pty(&env, &["init"], &[]);
        assert_eq!(run.code, Some(0), "{}", run.output);
        assert!(
            run.output.contains("Autobuild doctor: healthy"),
            "{}",
            run.output
        );
        assert!(
            run.output
                .contains("Autobuild is healthy; nothing to set up."),
            "{}",
            run.output
        );
        assert!(env.launches().is_empty());
    }
}
