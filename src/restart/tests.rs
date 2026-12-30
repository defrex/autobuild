use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

use tempfile::TempDir;

use super::*;

fn exe_file(path: &Path, mode: u32) {
    fs::write(path, "#!/bin/sh\n").unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn resolve_exe_bare_name_takes_first_executable_on_path() {
    let tmp = TempDir::new().unwrap();
    let (a, b, c) = (
        tmp.path().join("a"),
        tmp.path().join("b"),
        tmp.path().join("c"),
    );
    for d in [&a, &b, &c] {
        fs::create_dir(d).unwrap();
    }
    exe_file(&a.join("ab"), 0o644); // not executable: skipped
    fs::create_dir(b.join("ab")).unwrap(); // a directory: skipped
    exe_file(&c.join("ab"), 0o755);
    let path = std::env::join_paths([&a, &b, &c]).unwrap();
    assert_eq!(
        resolve_exe(OsStr::new("ab"), Path::new("/"), Some(&path)),
        Some(c.join("ab"))
    );
    assert_eq!(
        resolve_exe(OsStr::new("missing"), Path::new("/"), Some(&path)),
        None
    );
    assert_eq!(resolve_exe(OsStr::new("ab"), Path::new("/"), None), None);
    assert_eq!(
        resolve_exe(OsStr::new(""), Path::new("/"), Some(&path)),
        None
    );

    // Relative and empty PATH entries resolve against cwd.
    let rel = std::env::join_paths([Path::new("c")]).unwrap();
    assert_eq!(
        resolve_exe(OsStr::new("ab"), tmp.path(), Some(&rel)),
        Some(tmp.path().join("c").join("ab"))
    );
    let cwd_entry = OsString::from(":");
    assert_eq!(
        resolve_exe(OsStr::new("ab"), &c, Some(&cwd_entry)),
        Some(c.join("ab"))
    );
}

#[test]
fn resolve_exe_paths_are_lexical() {
    let tmp = TempDir::new().unwrap();
    let real = tmp.path().join("real-ab");
    exe_file(&real, 0o755);
    let link = tmp.path().join("ab");
    symlink(&real, &link).unwrap();
    // Absolute: kept verbatim, symlink not followed.
    assert_eq!(
        resolve_exe(link.as_os_str(), Path::new("/x"), None),
        Some(link.clone())
    );
    // Relative with a slash: absolutized against cwd, not canonicalized.
    assert_eq!(
        resolve_exe(OsStr::new("./ab"), tmp.path(), None),
        Some(tmp.path().join("./ab"))
    );
    // A bare name found through a symlink on PATH stays the symlink.
    let path = tmp.path().as_os_str().to_os_string();
    assert_eq!(
        resolve_exe(OsStr::new("ab"), Path::new("/"), Some(&path)),
        Some(link.clone())
    );
    // Even after the target is replaced, nothing reports `(deleted)`.
    fs::remove_file(&real).unwrap();
    exe_file(&real, 0o755);
    let got = resolve_exe(OsStr::new("ab"), Path::new("/"), Some(&path)).unwrap();
    assert!(!got.to_string_lossy().contains("(deleted)"));
}

fn ctx(env: &[(&str, &str)]) -> LaunchContext {
    let env: Vec<(String, String)> = env
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    LaunchContext::from_parts(
        vec!["/opt/ab/bin/ab".into(), "up".into(), "--no-ui".into()],
        PathBuf::from("/repo"),
        None,
        &move |k| {
            env.iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| OsString::from(v))
        },
    )
}

#[test]
fn launch_context_reads_wrapper_env() {
    let plain = ctx(&[]);
    assert_eq!(plain.exe, Some(PathBuf::from("/opt/ab/bin/ab")));
    assert_eq!(plain.npm, None);
    assert!(!plain.npm_wrapper);
    assert_eq!(plain.restart_count, 0);
    assert_eq!(
        probe_command(&plain),
        Some(ProbeCommand::Native {
            exe: PathBuf::from("/opt/ab/bin/ab")
        })
    );

    // An older ab.js: wrapper flag only, so the probe falls back to the launch path.
    let old = ctx(&[(ENV_NPM_WRAPPER, "1"), (ENV_RESTART_COUNT, "2")]);
    assert!(old.npm_wrapper);
    assert_eq!(old.npm, None);
    assert_eq!(old.restart_count, 2);
    assert!(matches!(
        probe_command(&old),
        Some(ProbeCommand::Native { .. })
    ));

    let full = ctx(&[
        (ENV_NPM_WRAPPER, "1"),
        (ENV_NPM_WRAPPER_NODE, "/usr/bin/node"),
        (ENV_NPM_WRAPPER_ANCHOR, "/proj"),
        (ENV_NPM_WRAPPER_PKG, "@defrex/autobuild-linux-x64"),
        (ENV_RESTART_COUNT, "garbage"),
    ]);
    assert_eq!(full.restart_count, 0);
    assert_eq!(
        probe_command(&full),
        Some(ProbeCommand::Npm {
            node: PathBuf::from("/usr/bin/node"),
            anchor: PathBuf::from("/proj"),
            pkg: "@defrex/autobuild-linux-x64".into(),
        })
    );
    // Partial wrapper variables are ignored.
    let partial = ctx(&[(ENV_NPM_WRAPPER_NODE, "/usr/bin/node")]);
    assert_eq!(partial.npm, None);
}

#[test]
fn next_restart_count_table() {
    let rapid = Duration::from_secs(5);
    let healthy = RAPID_RESTART_WINDOW;
    assert_eq!(next_restart_count(0, rapid), Ok(1));
    assert_eq!(next_restart_count(1, rapid), Ok(2));
    assert_eq!(next_restart_count(2, rapid), Ok(3));
    let err = next_restart_count(3, rapid).unwrap_err();
    assert!(err.contains("restart loop detected"), "{err}");
    assert!(next_restart_count(9, rapid).is_err());
    // A healthy run resets.
    assert_eq!(next_restart_count(0, healthy), Ok(1));
    assert_eq!(next_restart_count(3, healthy), Ok(1));
    assert_eq!(next_restart_count(50, Duration::from_secs(3600)), Ok(1));
}

#[test]
fn plan_restart_paths() {
    let rapid = Duration::from_secs(1);
    assert_eq!(
        plan_restart(&ctx(&[]), rapid),
        RestartPlan::Exec {
            exe: PathBuf::from("/opt/ab/bin/ab"),
            count: 1
        }
    );
    assert_eq!(
        plan_restart(&ctx(&[(ENV_RESTART_COUNT, "2")]), rapid),
        RestartPlan::Exec {
            exe: PathBuf::from("/opt/ab/bin/ab"),
            count: 3
        }
    );
    assert!(matches!(
        plan_restart(&ctx(&[(ENV_RESTART_COUNT, "3")]), rapid),
        RestartPlan::Refuse(_)
    ));
    assert_eq!(
        plan_restart(&ctx(&[(ENV_NPM_WRAPPER, "1")]), rapid),
        RestartPlan::ExitForWrapper
    );
    // The guard applies to the wrapper path too.
    assert!(matches!(
        plan_restart(
            &ctx(&[(ENV_NPM_WRAPPER, "1"), (ENV_RESTART_COUNT, "3")]),
            rapid
        ),
        RestartPlan::Refuse(_)
    ));
    let mut none = ctx(&[]);
    none.exe = None;
    assert_eq!(plan_restart(&none, rapid), RestartPlan::Manual);
}

#[test]
fn parse_version_output_cases() {
    use probe::parse_version_output;
    assert_eq!(
        parse_version_output("ab 2.0.0-beta.3\n"),
        Some(semver::Version::parse("2.0.0-beta.3").unwrap())
    );
    assert_eq!(
        parse_version_output("v1.2.3"),
        Some(semver::Version::parse("1.2.3").unwrap())
    );
    assert_eq!(parse_version_output(""), None);
    assert_eq!(parse_version_output("ab garbage"), None);
}

#[test]
fn npm_wrapper_embeds_the_resolver_verbatim() {
    let wrapper = include_str!("../../npm/autobuild/bin/ab.js");
    assert!(
        wrapper.contains(&format!("const RESOLVER_SOURCE = `{NPM_RESOLVE_JS}`;")),
        "npm/autobuild/bin/ab.js RESOLVER_SOURCE drifted from src/restart/npm_resolve.js"
    );
    assert!(wrapper.contains(&format!("const AB_EXIT_RESTART = {AB_EXIT_RESTART};")));
    for var in LAUNCH_ENV_VARS {
        assert!(wrapper.contains(var), "ab.js never sets {var}");
    }
}

#[test]
fn restart_removes_every_grant_only() {
    let args = [
        "up",
        "--handoff-from",
        "/one",
        "--profile",
        "a",
        "--handoff-from=/two",
        "--no-tui",
    ]
    .map(std::ffi::OsString::from);
    assert_eq!(
        super::restart_args(&args),
        ["up", "--profile", "a", "--no-tui"]
    );
}

#[test]
fn admission_rechecks_legacy_restart_primary_under_lock() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let primary = root.join("autobuild.toml");
    fs::write(&primary, "").unwrap();
    let mut ctx = crate::context::RuntimeContext::legacy(root).unwrap();
    drop(ctx.admit(&[]).unwrap());
    ctx.restart_binding = Some(RestartBinding::capture(&ctx.identity).unwrap());
    fs::rename(primary, ctx.identity.state.join("autobuild.toml")).unwrap();
    let err = ctx.admit(&[]).err().expect("changed primary must refuse");
    assert!(err.to_string().contains("changed during restart"));
}
