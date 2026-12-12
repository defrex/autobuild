//! Test-only helpers shared by unit and integration tests. Not used by production code.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// Set in the environment of a test re-executed inside its own PID namespace.
pub const PIDNS_ENV: &str = "AUTOBUILD_TEST_PIDNS";

/// Runs a real-`/proc` recovery scenario inside fresh user + PID + mount namespaces with a
/// freshly mounted namespace `/proc` (T-41 #1026), so unrelated host processes (for example
/// sandboxed browser renderers that refuse `environ`) are invisible to the classifier.
///
/// Call it first in the test as
/// `if !run_in_pid_namespace(module_path!(), "<test fn name>") { return; }`:
/// - **outside** the namespace it re-executes the same test binary filtered to exactly this
///   test under `unshare`, asserts that the inner run executed and passed the test, and returns
///   `false`;
/// - **inside** it asserts the isolation (this process is PID 1 of the namespace and `/proc`
///   is the namespace's) and returns `true`, so the caller runs the scenario.
///
/// The test process is the namespace init, separate from any supervisor the scenario starts
/// or SIGKILLs, and it adopts orphaned descendants. When it exits, the kernel kills every
/// process left in the namespace, so a failing scenario cannot leak processes.
///
/// Unavailable isolation is a verification prerequisite **failure**, never a passing skip.
pub fn run_in_pid_namespace(module_path: &str, test_fn: &str) -> bool {
    if std::env::var_os(PIDNS_ENV).is_some() {
        assert_eq!(
            std::process::id(),
            1,
            "{test_fn}: expected to be the PID namespace init"
        );
        let self_stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
        assert!(
            self_stat.starts_with("1 "),
            "{test_fn}: /proc is not the namespace's own mount: {self_stat}"
        );
        return true;
    }
    // Test names omit the crate segment of `module_path!()`.
    let name = match module_path.split_once("::") {
        Some((_, rest)) => format!("{rest}::{test_fn}"),
        None => test_fn.to_string(),
    };
    let exe = std::env::current_exe().expect("current test binary");
    let out = Command::new("unshare")
        .args([
            "--user",
            "--map-current-user",
            "--pid",
            "--fork",
            "--mount-proc",
            "--kill-child",
        ])
        .arg(&exe)
        .args([name.as_str(), "--exact", "--nocapture", "--test-threads=1"])
        .env(PIDNS_ENV, "1")
        .output()
        .unwrap_or_else(|e| {
            panic!(
                "PID namespace isolation unavailable (verification prerequisite): cannot run unshare: {e}"
            )
        });
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "{name} failed inside its PID namespace (or isolation is unavailable, a verification \
         prerequisite failure): {}\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}",
        out.status
    );
    assert!(
        stdout.contains("test result: ok. 1 passed"),
        "{name} did not run inside its PID namespace:\n{stdout}\n{stderr}"
    );
    false
}

/// Writes `body` to `path` with mode 0755 from a child process (`cat` + `chmod`), so this
/// multi-threaded test process never holds a writable fd to a file it later execs. A test thread
/// forking at the same moment could inherit that fd, and the exec would then fail with ETXTBSY
/// ("Text file busy", rust-lang/rust#114554, cf. #1615). Use it for every script a unit test
/// runs directly.
pub fn write_exec(path: &Path, body: impl AsRef<[u8]>) {
    let mut child = Command::new("sh")
        .args(["-c", "cat > \"$1\" && chmod 755 -- \"$1\"", "_"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn sh to write {}: {e}", path.display()));
    // Taking the handle out and dropping it at the end of this statement closes the pipe, so
    // `cat` sees EOF before `wait`.
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(body.as_ref())
        .unwrap_or_else(|e| panic!("write {} through sh: {e}", path.display()));
    let status = child
        .wait()
        .unwrap_or_else(|e| panic!("wait for sh writing {}: {e}", path.display()));
    assert!(
        status.success(),
        "writing {} failed: {status}",
        path.display()
    );
}
