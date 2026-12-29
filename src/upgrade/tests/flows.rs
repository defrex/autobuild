//! `run()` end to end over fakes: lock, re-probe, restart handoff and user-skill refresh.

use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use semver::Version;
use tempfile::TempDir;

use super::{FakeExec, FakeProbe};
use crate::restart::{LaunchContext, NpmLaunch, ProbeCommand};
use crate::updates::CachedRelease;
use crate::upgrade::detect::{HostProbe, RealProbe};
use crate::upgrade::restart_handoff::{RestartHandoff, RestartStatus};
use crate::upgrade::standalone::{Limits, Transport, TransportError};
use crate::upgrade::target::TargetSource;
use crate::upgrade::{Outcome, UpgradeContext, UpgradeDeps, UpgradeOptions, UpgradeReport, run};

fn v(s: &str) -> Version {
    Version::parse(s).unwrap()
}

struct NoNetwork;

impl Transport for NoNetwork {
    fn get(&self, url: &str, _: u64) -> Result<Vec<u8>, TransportError> {
        panic!("unexpected download of {url}")
    }
}

fn launch(exe: &str, npm: Option<NpmLaunch>) -> LaunchContext {
    let mut env: Vec<(String, String)> = Vec::new();
    if let Some(n) = &npm {
        env.push(("AB_NPM_WRAPPER".into(), "1".into()));
        env.push(("AB_NPM_WRAPPER_NODE".into(), n.node.display().to_string()));
        env.push((
            "AB_NPM_WRAPPER_ANCHOR".into(),
            n.anchor.display().to_string(),
        ));
        env.push(("AB_NPM_WRAPPER_PKG".into(), n.pkg.clone()));
    }
    LaunchContext::from_parts(
        vec![OsString::from(exe), OsString::from("upgrade")],
        PathBuf::from("/"),
        None,
        &|k| {
            env.iter()
                .find(|(ek, _)| ek == k)
                .map(|(_, v)| OsString::from(v))
        },
    )
}

fn global_launch() -> LaunchContext {
    launch(
        "/usr/lib/node_modules/.bin/ab",
        Some(NpmLaunch {
            node: PathBuf::from("/usr/bin/node"),
            anchor: PathBuf::from("/usr/lib"),
            pkg: "@defrex/autobuild-linux-x64".into(),
        }),
    )
}

/// A harness: temp `HOME` and cache, a scripted version probe, recorded restart calls.
struct Harness {
    home: TempDir,
    cache: TempDir,
    /// Versions the probe returns, in order (the last one repeats).
    probes: RefCell<Vec<Version>>,
    probe_calls: Cell<usize>,
    restarts: RefCell<Vec<(Option<PathBuf>, bool, String)>>,
    home_value: RefCell<Option<String>>,
}

impl Harness {
    fn new(probes: &[&str]) -> Self {
        let home = TempDir::new().unwrap();
        let cache = TempDir::new().unwrap();
        Self {
            home_value: RefCell::new(Some(home.path().display().to_string())),
            home,
            cache,
            probes: RefCell::new(probes.iter().map(|s| v(s)).collect()),
            probe_calls: Cell::new(0),
            restarts: RefCell::default(),
        }
    }

    fn install_user_skills(&self) {
        std::fs::create_dir_all(self.home.path().join(".agents/skills/ab-guide")).unwrap();
    }

    fn run(
        &self,
        uctx: &UpgradeContext<'_>,
        opts: &UpgradeOptions,
        probe: &dyn HostProbe,
        exec: &FakeExec,
    ) -> anyhow::Result<UpgradeReport> {
        let cache = self.cache.path().display().to_string();
        let env = |k: &str| match k {
            "HOME" => self.home_value.borrow().clone().map(OsString::from),
            "XDG_CACHE_HOME" => self
                .home_value
                .borrow()
                .as_ref()
                .filter(|h| h.starts_with('/'))
                .map(|_| OsString::from(&cache)),
            _ => None,
        };
        let probe_version = |_: &ProbeCommand, _: Duration| {
            let n = self.probe_calls.get();
            self.probe_calls.set(n + 1);
            let p = self.probes.borrow();
            p.get(n).or(p.last()).cloned()
        };
        let npm_bin = |_: &NpmLaunch| Some(PathBuf::from("/new/ab"));
        let fetch = || -> Option<(Vec<CachedRelease>, TargetSource)> {
            panic!("tests always pass --version")
        };
        let restart = |root: Option<&Path>, no_restart: bool, v: &str| {
            self.restarts.borrow_mut().push((
                root.map(Path::to_path_buf),
                no_restart,
                v.to_string(),
            ));
            RestartHandoff {
                status: RestartStatus::Requested,
                note: None,
                warning: None,
            }
        };
        let rename = |a: &Path, b: &Path| std::fs::rename(a, b);
        let note = |_: String| {};
        let deps = UpgradeDeps {
            probe,
            exec,
            transport: &NoNetwork,
            env: &env,
            probe_version: &probe_version,
            npm_bin: &npm_bin,
            fetch_releases: &fetch,
            restart: &restart,
            rename: &rename,
            download_url: "https://example.test/dl".into(),
            limits: Limits::default(),
            os: "linux",
            arch: "x86_64",
            note: &note,
        };
        run(uctx, opts, &deps)
    }
}

fn opts(version: &str, dry_run: bool) -> UpgradeOptions {
    UpgradeOptions {
        version: Some(v(version)),
        dry_run,
        no_restart: false,
    }
}

fn ctx(launch: &LaunchContext) -> UpgradeContext<'_> {
    UpgradeContext {
        launch,
        main_root: None,
        worktree_root: None,
    }
}

const PRESERVED_REPORT: &str = r#"{"ok":false,"scope":"user","action":"install","files":[
  {"skill":"ab-guide","file":"SKILL.md","outcome":"preserved"},
  {"skill":"ab-guide","file":"references/cli.md","outcome":"updated"}]}"#;

#[test]
fn global_flow_upgrades_restarts_and_refreshes_user_skills() {
    let h = Harness::new(&["2.2.0", "2.2.0", "2.3.0"]);
    h.install_user_skills();
    let launch = global_launch();
    let exec = FakeExec::answering(vec![(0, ""), (1, PRESERVED_REPORT)]);
    let r = h
        .run(
            &ctx(&launch),
            &opts("2.3.0", false),
            &FakeProbe::default(),
            &exec,
        )
        .unwrap();
    assert_eq!(r.outcome, Outcome::Upgraded);
    assert!(r.ok);
    assert_eq!(r.installed_version, "2.3.0");
    assert_eq!(
        exec.shown(),
        [
            "npm install -g @defrex/autobuild@2.3.0",
            "/new/ab --json skills install --user"
        ]
    );
    assert_eq!(*h.restarts.borrow(), [(None, false, "2.3.0".to_string())]);
    let us = r.user_skills.unwrap();
    assert!(us.refreshed);
    assert_eq!(us.ok, Some(false));
    assert_eq!(us.preserved, ["~/.agents/skills/ab-guide/SKILL.md"]);
    assert!(us.warning.is_none());
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    // The lock file exists under the cache dir; nothing else was written there.
    assert!(
        h.cache
            .path()
            .join("autobuild/binary-upgrade.lock")
            .exists()
    );
}

#[test]
fn user_skill_refresh_only_when_installed() {
    let h = Harness::new(&["2.2.0", "2.2.0", "2.3.0"]);
    let launch = global_launch();
    let exec = FakeExec::default();
    let r = h
        .run(
            &ctx(&launch),
            &opts("2.3.0", false),
            &FakeProbe::default(),
            &exec,
        )
        .unwrap();
    assert_eq!(exec.shown(), ["npm install -g @defrex/autobuild@2.3.0"]);
    assert!(!r.user_skills.unwrap().refreshed);
}

#[test]
fn user_skill_refresh_garbage_is_a_warning() {
    let h = Harness::new(&["2.2.0", "2.2.0", "2.3.0"]);
    h.install_user_skills();
    let launch = global_launch();
    let exec = FakeExec::answering(vec![(0, ""), (1, "not json")]);
    let r = h
        .run(
            &ctx(&launch),
            &opts("2.3.0", false),
            &FakeProbe::default(),
            &exec,
        )
        .unwrap();
    assert_eq!(r.outcome, Outcome::Upgraded);
    let us = r.user_skills.unwrap();
    assert!(!us.refreshed);
    assert!(
        us.warning
            .as_deref()
            .unwrap()
            .contains("did not print a JSON report")
    );
    assert_eq!(r.warnings.len(), 1);
    // Exit 2 is a warning too.
    let h = Harness::new(&["2.2.0", "2.2.0", "2.3.0"]);
    h.install_user_skills();
    let exec = FakeExec::answering(vec![(0, ""), (2, "{}")]);
    let r = h
        .run(
            &ctx(&launch),
            &opts("2.3.0", false),
            &FakeProbe::default(),
            &exec,
        )
        .unwrap();
    assert!(r.user_skills.unwrap().warning.unwrap().contains("exit 2"));
}

#[test]
fn reprobe_under_lock_reports_already_current() {
    // Another repository finished the upgrade while we waited for the lock.
    let h = Harness::new(&["2.2.0", "2.3.0"]);
    let launch = global_launch();
    let exec = FakeExec::default();
    let r = h
        .run(
            &ctx(&launch),
            &opts("2.3.0", false),
            &FakeProbe::default(),
            &exec,
        )
        .unwrap();
    assert_eq!(r.outcome, Outcome::AlreadyCurrent);
    assert_eq!(r.installed_version, "2.3.0");
    assert!(exec.shown().is_empty());
    assert!(h.restarts.borrow().is_empty());
}

#[test]
fn locked_method_without_lock_path_fails_closed() {
    let h = Harness::new(&["2.2.0"]);
    *h.home_value.borrow_mut() = Some("relative/home".into());
    let launch = global_launch();
    let exec = FakeExec::default();
    let err = h
        .run(
            &ctx(&launch),
            &opts("2.3.0", false),
            &FakeProbe::default(),
            &exec,
        )
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("cannot resolve a lock path for the cross-repository upgrade lock"),
        "{err}"
    );
    assert!(exec.shown().is_empty());
    // A dry run needs no lock.
    let r = h
        .run(
            &ctx(&launch),
            &opts("2.3.0", true),
            &FakeProbe::default(),
            &exec,
        )
        .unwrap();
    assert_eq!(r.outcome, Outcome::Planned);
    assert_eq!(r.actions, ["npm install -g @defrex/autobuild@2.3.0"]);
    assert!(exec.shown().is_empty());
}

#[test]
fn standalone_dry_run_and_lock_fail_closed() {
    let dir = TempDir::new().unwrap();
    let exe = dir.path().join("ab");
    std::fs::write(&exe, "x").unwrap();
    let launch = launch(exe.to_str().unwrap(), None);
    let h = Harness::new(&["2.2.0"]);
    let exec = FakeExec::default();
    let r = h
        .run(&ctx(&launch), &opts("2.3.0", true), &RealProbe, &exec)
        .unwrap();
    assert_eq!(r.outcome, Outcome::Planned);
    assert_eq!(r.install.kind(), "standalone");
    assert!(r.actions[0].contains(
        "https://example.test/dl/v2.3.0/autobuild-v2.3.0-x86_64-unknown-linux-musl.tar.gz"
    ));
    assert!(r.actions[1].contains("https://example.test/dl/v2.3.0/SHA256SUMS.txt"));
    assert!(h.restarts.borrow().is_empty());
    // A real run without a lock path never downloads (NoNetwork panics) and fails closed.
    *h.home_value.borrow_mut() = None;
    let err = h
        .run(&ctx(&launch), &opts("2.3.0", false), &RealProbe, &exec)
        .unwrap_err();
    assert!(
        err.to_string().contains("cannot resolve a lock path"),
        "{err}"
    );
    assert_eq!(std::fs::read(&exe).unwrap(), b"x");
}

#[test]
fn manual_exit_semantics_and_hint_version() {
    let h = Harness::new(&["2.2.0"]);
    let launch = launch("/repo/target/debug/ab", None);
    let exec = FakeExec::default();
    let probe = FakeProbe::default().file("/repo/target/debug/ab");
    let r = h
        .run(&ctx(&launch), &opts("2.3.0", false), &probe, &exec)
        .unwrap();
    assert_eq!(r.outcome, Outcome::ManualRequired);
    assert!(!r.ok, "a real run that needs a manual upgrade fails");
    let r = h
        .run(&ctx(&launch), &opts("2.3.0", true), &probe, &exec)
        .unwrap();
    assert!(r.ok, "a dry run reports manual_required successfully");
    // Hints are rendered with the target version.
    let launch2 = launch_yarn();
    let r = h
        .run(
            &ctx(&launch2),
            &opts("2.3.0", true),
            &FakeProbe::default(),
            &exec,
        )
        .unwrap();
    assert_eq!(
        r.manual_command.as_deref(),
        Some("yarn global add @defrex/autobuild@2.3.0")
    );
    // Already current wins over everything.
    let r = h
        .run(&ctx(&launch), &opts("2.1.0", false), &probe, &exec)
        .unwrap();
    assert_eq!(r.outcome, Outcome::AlreadyCurrent);
    assert!(r.ok);
}

fn launch_yarn() -> LaunchContext {
    launch(
        "/x/ab",
        Some(NpmLaunch {
            node: PathBuf::from("/usr/bin/node"),
            anchor: PathBuf::from("/home/u/.config/yarn/global"),
            pkg: "@defrex/autobuild-linux-x64".into(),
        }),
    )
}

#[test]
fn homebrew_dry_run_prerelease_is_manual() {
    let h = Harness::new(&["2.2.0"]);
    let launch = launch("/opt/homebrew/bin/ab", None);
    let probe = FakeProbe::default()
        .link(
            "/opt/homebrew/bin/ab",
            "/opt/homebrew/Cellar/autobuild/2.2.0/bin/ab",
        )
        .brew(true);
    let exec = FakeExec::default();
    let r = h
        .run(&ctx(&launch), &opts("2.3.0-beta.1", true), &probe, &exec)
        .unwrap();
    assert_eq!(r.outcome, Outcome::ManualRequired);
    assert!(r.ok);
    let r = h
        .run(&ctx(&launch), &opts("2.3.0", true), &probe, &exec)
        .unwrap();
    assert_eq!(r.outcome, Outcome::Planned);
    assert_eq!(r.actions, ["brew upgrade autobuild"]);
    assert!(exec.shown().is_empty(), "a dry run runs nothing");
}
