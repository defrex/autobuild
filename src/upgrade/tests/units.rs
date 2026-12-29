//! Target, lock, package-manager and Homebrew units.

use std::cell::Cell;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use semver::Version;
use tempfile::TempDir;

use super::FakeExec;
use crate::restart::{NpmLaunch, ProbeCommand};
use crate::updates::CachedRelease;
use crate::upgrade::detect::{DepSection, PackageManager};
use crate::upgrade::homebrew::{self, HomebrewOutcome};
use crate::upgrade::lock::{acquire, binary_upgrade_lock_path};
use crate::upgrade::npm::{self, global_install_args, repo_add_args};
use crate::upgrade::target::{TargetSource, parse_version_arg, resolve_target};

fn v(s: &str) -> Version {
    Version::parse(s).unwrap()
}

fn rel(tag: &str) -> CachedRelease {
    CachedRelease {
        tag: tag.to_string(),
        name: None,
        html_url: format!("https://example.test/{tag}"),
        body: String::new(),
        published_at: None,
    }
}

fn list(tags: &[&str]) -> Option<(Vec<CachedRelease>, TargetSource)> {
    Some((
        tags.iter().map(|t| rel(t)).collect(),
        TargetSource::ReleaseCheck,
    ))
}

#[test]
fn version_arg_parsing() {
    assert_eq!(parse_version_arg("2.3.0").unwrap(), v("2.3.0"));
    assert_eq!(
        parse_version_arg("v2.3.0-beta.1").unwrap(),
        v("2.3.0-beta.1")
    );
    assert!(parse_version_arg("2.3").is_err());
    assert!(parse_version_arg("vv2.3.0").is_err());
    assert!(parse_version_arg("latest").is_err());
}

#[test]
fn resolve_target_cases() {
    let cur = v("2.2.0");
    // Explicit newer.
    let c = resolve_target(&cur, Some(&v("2.3.0")), || None).unwrap();
    assert_eq!(
        (c.target, c.source, c.already_current),
        (v("2.3.0"), TargetSource::Flag, false)
    );
    // Explicit older or equal: current, never a downgrade.
    for t in ["2.2.0", "2.1.9"] {
        assert!(
            resolve_target(&cur, Some(&v(t)), || None)
                .unwrap()
                .already_current
        );
    }
    // Latest stable on the track (prereleases ignored from a stable version).
    let c = resolve_target(&cur, None, || list(&["v2.3.0", "v2.4.0-beta.1", "v2.2.0"])).unwrap();
    assert_eq!((c.target.clone(), c.already_current), (v("2.3.0"), false));
    assert_eq!(c.source, TargetSource::ReleaseCheck);
    // Same-track prerelease.
    let c = resolve_target(&v("2.4.0-beta.1"), None, || {
        list(&["v2.4.0-beta.2", "v2.4.0-rc.1"])
    })
    .unwrap();
    assert_eq!(c.target, v("2.4.0-beta.2"));
    // Nothing newer.
    let c = resolve_target(&cur, None, || list(&["v2.2.0", "v2.1.0"])).unwrap();
    assert!(c.already_current);
    assert_eq!(c.target, cur);
    // No list at all.
    let err = resolve_target(&cur, None, || None).unwrap_err();
    assert!(err.to_string().contains("pass --version <ver>"), "{err}");
    // Build metadata never orders.
    assert!(
        resolve_target(&v("1.0.0+a"), Some(&v("1.0.0+b")), || None)
            .unwrap()
            .already_current
    );
}

#[test]
fn explicit_version_never_fetches() {
    let c = resolve_target(&v("2.2.0"), Some(&v("9.0.0")), || {
        panic!("--version must not touch the network or the cache")
    })
    .unwrap();
    assert_eq!(c.source, TargetSource::Flag);
}

fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + use<> {
    let pairs: Vec<(String, String)> = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    move |k: &str| {
        pairs
            .iter()
            .find(|(pk, _)| pk == k)
            .map(|(_, v)| OsString::from(v))
    }
}

#[test]
fn lock_path_xdg_then_home() {
    let env = env_of(&[("XDG_CACHE_HOME", "/c"), ("HOME", "/h")]);
    assert_eq!(
        binary_upgrade_lock_path(&env),
        Some(PathBuf::from("/c/autobuild/binary-upgrade.lock"))
    );
    let env = env_of(&[("HOME", "/h")]);
    assert_eq!(
        binary_upgrade_lock_path(&env),
        Some(PathBuf::from("/h/.cache/autobuild/binary-upgrade.lock"))
    );
}

#[test]
fn lock_path_rejects_relative_or_blank() {
    for pairs in [
        vec![("XDG_CACHE_HOME", "rel"), ("HOME", "  ")],
        vec![("XDG_CACHE_HOME", ""), ("HOME", "home")],
        vec![("HOME", "")],
        vec![],
    ] {
        assert_eq!(binary_upgrade_lock_path(&env_of(&pairs)), None, "{pairs:?}");
    }
    // A relative XDG falls back to an absolute HOME.
    assert_eq!(
        binary_upgrade_lock_path(&env_of(&[("XDG_CACHE_HOME", "rel"), ("HOME", "/h")])),
        Some(PathBuf::from("/h/.cache/autobuild/binary-upgrade.lock"))
    );
}

#[test]
fn lock_excludes_second_holder() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("autobuild/binary-upgrade.lock");
    let notes = std::cell::RefCell::new(Vec::new());
    let held = acquire(&path, Duration::from_secs(1), &mut |n| {
        notes.borrow_mut().push(n)
    })
    .unwrap();
    assert!(notes.borrow().is_empty());
    let err = acquire(&path, Duration::from_millis(250), &mut |n| {
        notes.borrow_mut().push(n)
    })
    .unwrap_err();
    assert!(err.to_string().contains("timed out"), "{err}");
    assert_eq!(notes.borrow().len(), 1, "one waiting note");
    drop(held);
    acquire(&path, Duration::from_secs(1), &mut |_| {}).unwrap();
}

#[test]
fn npm_builder_table() {
    let d = |pm, section, exact| {
        npm::display(pm_program(pm), &repo_add_args(pm, section, exact, "2.3.0"))
    };
    fn pm_program(pm: PackageManager) -> &'static str {
        pm.program()
    }
    use DepSection::*;
    use PackageManager::*;
    let cases = [
        (Bun, Dependencies, false, "bun add @defrex/autobuild@2.3.0"),
        (
            Bun,
            DevDependencies,
            true,
            "bun add --dev --exact @defrex/autobuild@2.3.0",
        ),
        (
            Bun,
            OptionalDependencies,
            false,
            "bun add --optional @defrex/autobuild@2.3.0",
        ),
        (
            Npm,
            DevDependencies,
            false,
            "npm install --save-dev @defrex/autobuild@2.3.0",
        ),
        (
            Npm,
            OptionalDependencies,
            true,
            "npm install --save-optional --save-exact @defrex/autobuild@2.3.0",
        ),
        (
            Pnpm,
            DevDependencies,
            false,
            "pnpm add -D @defrex/autobuild@2.3.0",
        ),
        (
            Pnpm,
            OptionalDependencies,
            true,
            "pnpm add -O --save-exact @defrex/autobuild@2.3.0",
        ),
        (
            Yarn,
            DevDependencies,
            true,
            "yarn add -D --exact @defrex/autobuild@2.3.0",
        ),
        (
            Yarn,
            OptionalDependencies,
            false,
            "yarn add --optional @defrex/autobuild@2.3.0",
        ),
    ];
    for (pm, section, exact, want) in cases {
        assert_eq!(d(pm, section, exact), want);
    }
    let g = |pm| {
        let (p, a) = global_install_args(pm, "2.3.0");
        npm::display(p, &a)
    };
    assert_eq!(g(Bun), "bun add -g @defrex/autobuild@2.3.0");
    assert_eq!(g(Pnpm), "pnpm add -g @defrex/autobuild@2.3.0");
    assert_eq!(g(Npm), "npm install -g @defrex/autobuild@2.3.0");
}

fn launch() -> NpmLaunch {
    NpmLaunch {
        node: PathBuf::from("/usr/bin/node"),
        anchor: PathBuf::from("/usr/lib"),
        pkg: "@defrex/autobuild-linux-x64".into(),
    }
}

#[test]
fn global_npm_probe_mismatch_errors() {
    let exec = FakeExec::default();
    let probe = |_: &ProbeCommand, _: Duration| Some(v("2.2.0"));
    let err = npm::upgrade_global(
        &exec,
        &probe,
        PackageManager::Npm,
        Path::new("/usr/bin/npm"),
        Some(&launch()),
        Path::new("/usr/lib"),
        &v("2.3.0"),
    )
    .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("still resolves 2.2.0"), "{msg}");
    assert!(msg.contains("different global prefix"), "{msg}");
    assert!(
        msg.ends_with("run: /usr/bin/npm install -g @defrex/autobuild@2.3.0"),
        "{msg}"
    );
    assert_eq!(
        exec.shown(),
        ["/usr/bin/npm install -g @defrex/autobuild@2.3.0"]
    );

    // The probe goes through the npm resolver from the anchor.
    let seen = Cell::new(false);
    let probe = |cmd: &ProbeCommand, _: Duration| {
        seen.set(
            matches!(cmd, ProbeCommand::Npm { anchor, .. } if anchor == Path::new("/usr/lib")),
        );
        Some(v("2.3.0"))
    };
    npm::upgrade_global(
        &FakeExec::default(),
        &probe,
        PackageManager::Npm,
        Path::new("npm"),
        Some(&launch()),
        Path::new("/usr/lib"),
        &v("2.3.0"),
    )
    .unwrap();
    assert!(seen.get());

    // A failing install is an error naming the command.
    let exec = FakeExec::answering(vec![(1, "")]);
    let err = npm::upgrade_global(
        &exec,
        &probe,
        PackageManager::Bun,
        Path::new("bun"),
        Some(&launch()),
        Path::new("/usr/lib"),
        &v("2.3.0"),
    )
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("`bun add -g @defrex/autobuild@2.3.0` failed (exit 1)")
    );
}

const BREW_INFO_230: &str =
    r#"{"formulae":[{"name":"autobuild","versions":{"stable":"2.3.0","head":null}}],"casks":[]}"#;

#[test]
fn homebrew_paths() {
    let exe = Path::new("/opt/homebrew/bin/ab");
    let ok_probe = |_: &ProbeCommand, _: Duration| Some(v("2.3.0"));
    // Prerelease: manual, nothing run.
    let exec = FakeExec::default();
    let out = homebrew::upgrade_homebrew(&exec, &ok_probe, exe, &v("2.3.0-beta.1")).unwrap();
    assert!(
        matches!(out, HomebrewOutcome::Manual { ref reason, .. } if reason.contains("stable releases only"))
    );
    assert!(exec.shown().is_empty());
    // Lagging formula.
    let exec = FakeExec::answering(vec![(0, BREW_INFO_230)]);
    let out = homebrew::upgrade_homebrew(&exec, &ok_probe, exe, &v("2.4.0")).unwrap();
    assert_eq!(
        out,
        HomebrewOutcome::Manual {
            reason: "the Homebrew formula offers 2.3.0, not 2.4.0".into(),
            command: "brew update && brew upgrade autobuild".into(),
        }
    );
    assert_eq!(exec.shown(), ["brew info --json=v2 autobuild"]);
    // Equal: brew upgrade, then the probe.
    let exec = FakeExec::answering(vec![(0, BREW_INFO_230)]);
    let out = homebrew::upgrade_homebrew(&exec, &ok_probe, exe, &v("2.3.0")).unwrap();
    assert_eq!(
        out,
        HomebrewOutcome::Upgraded {
            command: "brew upgrade autobuild".into()
        }
    );
    assert_eq!(
        exec.shown(),
        ["brew info --json=v2 autobuild", "brew upgrade autobuild"]
    );
    // Probe mismatch after the upgrade.
    let exec = FakeExec::answering(vec![(0, BREW_INFO_230)]);
    let stale = |_: &ProbeCommand, _: Duration| Some(v("2.2.0"));
    let err = homebrew::upgrade_homebrew(&exec, &stale, exe, &v("2.3.0")).unwrap_err();
    assert!(
        err.to_string().contains("reports 2.2.0, not 2.3.0"),
        "{err}"
    );
}
