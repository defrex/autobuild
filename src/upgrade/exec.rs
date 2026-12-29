//! Subprocesses `ab upgrade` runs (package managers, `brew`, the new `ab`), behind a trait so
//! tests never spawn real installers.
//!
//! Every child gets null stdin, its output on stderr for CLI runs or discarded for Mission Control (so `--json` stdout stays one
//! document), and an environment without the launch-only variables and `AB_REPO_ROOT`
//! ([`SCRUBBED_ENV`]), so a child `ab` never inherits this launch's wrapper state or a stale root.

use std::ffi::OsString;
use std::fmt;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::restart::LAUNCH_ENV_VARS;

/// Bound of one package-manager run.
pub const PM_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// Default bound of other runs (`brew info`, `ab skills …`).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Variables removed from every child's environment.
pub fn scrubbed_env() -> Vec<&'static str> {
    let mut v = LAUNCH_ENV_VARS.to_vec();
    v.extend_from_slice(crate::context::MANAGED);
    v.push("AB_REPO_ROOT");
    v
}

/// One subprocess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub cwd: Option<PathBuf>,
    /// Always [`scrubbed_env`]; the real [`Exec`] removes these whatever the caller passes.
    pub env_remove: Vec<&'static str>,
    pub timeout: Duration,
}

impl CommandSpec {
    pub fn new<S: AsRef<std::ffi::OsStr>>(program: impl AsRef<Path>, args: &[S]) -> Self {
        Self {
            program: program.as_ref().to_path_buf(),
            args: args.iter().map(|a| a.as_ref().to_os_string()).collect(),
            cwd: None,
            env_remove: scrubbed_env(),
            timeout: DEFAULT_TIMEOUT,
        }
    }

    pub fn cwd(mut self, cwd: impl AsRef<Path>) -> Self {
        self.cwd = Some(cwd.as_ref().to_path_buf());
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// The command line for display.
    pub fn display(&self) -> String {
        let args: Vec<String> = self
            .args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        super::npm::display(&self.program, &args)
    }
}

/// How a child ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecStatus {
    /// `None`: killed by a signal or the timeout.
    pub code: Option<i32>,
    pub timed_out: bool,
}

impl ExecStatus {
    pub fn code(code: i32) -> Self {
        Self {
            code: Some(code),
            timed_out: false,
        }
    }

    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

impl fmt::Display for ExecStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.timed_out, self.code) {
            (true, _) => write!(f, "timed out"),
            (false, Some(c)) => write!(f, "exit {c}"),
            (false, None) => write!(f, "killed by a signal"),
        }
    }
}

pub trait Exec {
    /// Runs to completion; diagnostics go to stderr or the null device.
    fn run(&self, spec: &CommandSpec) -> Result<ExecStatus>;
    /// Runs to completion, capturing stdout (diagnostics as in run).
    fn output(&self, spec: &CommandSpec) -> Result<(ExecStatus, Vec<u8>)>;
}

/// [`Exec`] over real processes.
pub struct RealExec;
/// Capture machine-readable stdout as usual, keeping the TUI terminal untouched.
pub(crate) struct QuietExec;

fn our_stderr() -> Stdio {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        if let Ok(fd) = std::io::stderr().as_fd().try_clone_to_owned() {
            return Stdio::from(fd);
        }
    }
    Stdio::inherit()
}

impl RealExec {
    fn spawn(spec: &CommandSpec, stdout: Stdio, stderr: Stdio) -> Result<ExecStatus> {
        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args)
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(stderr);
        if let Some(cwd) = &spec.cwd {
            cmd.current_dir(cwd);
        }
        for k in scrubbed_env()
            .into_iter()
            .chain(spec.env_remove.iter().copied())
        {
            cmd.env_remove(k);
        }
        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to run `{}`", spec.display()))?;
        let deadline = Instant::now() + spec.timeout;
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(ExecStatus {
                    code: status.code(),
                    timed_out: false,
                });
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Ok(ExecStatus {
                    code: None,
                    timed_out: true,
                });
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn capture(spec: &CommandSpec, stderr: Stdio) -> Result<(ExecStatus, Vec<u8>)> {
        // A temp file, never a pipe: a chatty child can never block on a full pipe buffer.
        let mut out = tempfile::tempfile()?;
        let status = Self::spawn(spec, Stdio::from(out.try_clone()?), stderr)?;
        out.seek(SeekFrom::Start(0))?;
        let mut buf = Vec::new();
        out.take(64 * 1024 * 1024).read_to_end(&mut buf)?;
        Ok((status, buf))
    }
}

impl Exec for RealExec {
    fn run(&self, spec: &CommandSpec) -> Result<ExecStatus> {
        Self::spawn(spec, our_stderr(), our_stderr())
    }
    fn output(&self, spec: &CommandSpec) -> Result<(ExecStatus, Vec<u8>)> {
        Self::capture(spec, our_stderr())
    }
}

impl Exec for QuietExec {
    fn run(&self, spec: &CommandSpec) -> Result<ExecStatus> {
        RealExec::spawn(spec, Stdio::null(), Stdio::null())
    }
    fn output(&self, spec: &CommandSpec) -> Result<(ExecStatus, Vec<u8>)> {
        RealExec::capture(spec, Stdio::null())
    }
}
