//! AC1: install-method detection over a fake host.

use std::path::{Path, PathBuf};

use super::FakeProbe;
use crate::restart::NpmLaunch;
use crate::upgrade::detect::{
    DepSection, DetectInput, HomebrewEnv, InstallMethod, PackageManager, RepoPinnedNpm, detect,
    is_ephemeral_runner,
};

const PKG: &str = "@defrex/autobuild-linux-x64";

fn npm(anchor: &str) -> NpmLaunch {
    NpmLaunch {
        node: PathBuf::from("/usr/bin/node"),
        anchor: PathBuf::from(anchor),
        pkg: PKG.to_string(),
    }
}

struct Case<'a> {
    exe: Option<&'a str>,
    npm: Option<NpmLaunch>,
    main_root: Option<&'a str>,
    worktree_root: Option<&'a str>,
    homebrew: HomebrewEnv,
    os: &'a str,
    arch: &'a str,
}

impl<'a> Case<'a> {
    fn exe(exe: &'a str) -> Self {
        Self {
            exe: Some(exe),
            npm: None,
            main_root: Some("/repo"),
            worktree_root: None,
            homebrew: HomebrewEnv::default(),
            os: "linux",
            arch: "x86_64",
        }
    }

    fn outside(mut self) -> Self {
        self.main_root = None;
        self.worktree_root = None;
        self
    }

    fn npm(mut self, n: NpmLaunch) -> Self {
        self.npm = Some(n);
        self
    }

    fn run(&self, probe: &FakeProbe) -> InstallMethod {
        let exe = self.exe.map(PathBuf::from);
        let main = self.main_root.map(PathBuf::from);
        let wt = self.worktree_root.map(PathBuf::from);
        detect(
            &DetectInput {
                exe: exe.as_deref(),
                npm: self.npm.as_ref(),
                main_root: main.as_deref(),
                worktree_root: wt.as_deref(),
                cargo_home: Some(PathBuf::from("/home/u/.cargo")),
                homebrew: self.homebrew.clone(),
                os: self.os,
                arch: self.arch,
            },
            probe,
        )
    }
}

fn pinned(m: InstallMethod) -> RepoPinnedNpm {
    match m {
        InstallMethod::RepoPinnedNpm(p) => p,
        other => panic!("expected repo-pinned, got {other:?}"),
    }
}

fn manual(m: InstallMethod) -> (String, String) {
    match m {
        InstallMethod::Manual {
            reason,
            command_hint,
            ..
        } => (reason, command_hint),
        other => panic!("expected manual, got {other:?}"),
    }
}

fn package_json(section: &str, spec: &str) -> String {
    format!(r#"{{"name":"app","{section}":{{"@defrex/autobuild":"{spec}"}}}}"#)
}

#[test]
fn repo_pinned_table() {
    let lockfiles = [
        (Some("bun.lock"), PackageManager::Bun),
        (Some("bun.lockb"), PackageManager::Bun),
        (Some("pnpm-lock.yaml"), PackageManager::Pnpm),
        (Some("yarn.lock"), PackageManager::Yarn),
        (None, PackageManager::Npm),
    ];
    for (lock, pm) in lockfiles {
        for section in DepSection::ALL {
            let mut probe = FakeProbe::default()
                .write("/repo/package.json", &package_json(section.key(), "^2.2.0"))
                .file(&format!("/repo/node_modules/{PKG}/bin/ab"));
            if let Some(l) = lock {
                probe = probe.file(&format!("/repo/{l}"));
            }
            let exe = format!("/repo/node_modules/{PKG}/bin/ab");
            // Through the npm wrapper environment, and without it.
            for with_env in [true, false] {
                let mut case = Case::exe(&exe);
                if with_env {
                    case = case.npm(npm("/repo"));
                }
                let p = pinned(case.run(&probe));
                assert_eq!(p.pm, pm, "{lock:?} {section:?} env={with_env}");
                assert_eq!(p.dep_section, section);
                assert!(!p.exact);
                assert_eq!(p.package_dir, Path::new("/repo"));
                assert_eq!(p.package_dir_rel, Path::new(""));
                assert_eq!(p.repo_root, Path::new("/repo"));
                assert_eq!(p.package_json, Path::new("/repo/package.json"));
            }
        }
    }

    // An exact pin.
    let probe = FakeProbe::default().write(
        "/repo/package.json",
        &package_json("devDependencies", "2.2.0"),
    );
    let p = pinned(
        Case::exe("/repo/node_modules/.bin/ab")
            .npm(npm("/repo"))
            .run(&probe),
    );
    assert!(p.exact);

    // A monorepo sub-package with the lockfile at the root.
    let probe = FakeProbe::default()
        .write(
            "/repo/packages/app/package.json",
            &package_json("devDependencies", "^2.2.0"),
        )
        .file("/repo/bun.lock");
    let p = pinned(
        Case::exe("/repo/packages/app/node_modules/.bin/ab")
            .npm(npm("/repo/packages/app"))
            .run(&probe),
    );
    assert_eq!(p.pm, PackageManager::Bun);
    assert_eq!(p.package_dir_rel, Path::new("packages/app"));

    // A build worktree nested inside the main checkout: the most specific root wins.
    let wt = "/repo/.autobuild/worktrees/b1";
    let probe = FakeProbe::default()
        .write(
            &format!("{wt}/package.json"),
            &package_json("devDependencies", "^2.2.0"),
        )
        .file(&format!("{wt}/pnpm-lock.yaml"));
    let mut case = Case::exe("/x/ab").npm(npm(wt));
    case.worktree_root = Some(wt);
    let p = pinned(case.run(&probe));
    assert_eq!(p.repo_root, Path::new(wt));
    assert_eq!(p.package_dir_rel, Path::new(""));
    assert_eq!(p.pm, PackageManager::Pnpm);

    // Installed in the repository but not declared.
    let probe = FakeProbe::default().write("/repo/package.json", r#"{"name":"app"}"#);
    let (reason, hint) = manual(
        Case::exe("/repo/node_modules/.bin/ab")
            .npm(npm("/repo"))
            .run(&probe),
    );
    assert!(
        reason.contains("does not declare @defrex/autobuild"),
        "{reason}"
    );
    assert!(reason.contains("never adds dependencies"), "{reason}");
    assert_eq!(hint, "npm install --save-dev @defrex/autobuild@<version>");
}

#[test]
fn global_npm_bun_pnpm() {
    let probe = FakeProbe::default().exec("/usr/bin/npm");
    let global = |m: InstallMethod| match m {
        InstallMethod::GlobalNpm { pm, pm_program, .. } => (pm, pm_program),
        other => panic!("expected global, got {other:?}"),
    };
    let exe = "/home/u/.bun/install/global/node_modules/.bin/ab";
    assert_eq!(
        global(
            Case::exe(exe)
                .npm(npm("/home/u/.bun/install/global"))
                .run(&probe)
        ),
        (PackageManager::Bun, PathBuf::from("bun"))
    );
    let mut bun_node = npm("/home/u/.local/share/global");
    bun_node.node = PathBuf::from("/home/u/.bun/bin/bun");
    assert_eq!(
        global(Case::exe(exe).npm(bun_node).run(&probe)),
        (PackageManager::Bun, PathBuf::from("/home/u/.bun/bin/bun"))
    );
    assert_eq!(
        global(
            Case::exe(exe)
                .npm(npm("/home/u/.local/share/pnpm/global/5"))
                .run(&probe)
        ),
        (PackageManager::Pnpm, PathBuf::from("pnpm"))
    );
    // npm's `lib`: the sibling `npm` of `node` when executable, else `npm` on PATH.
    assert_eq!(
        global(Case::exe(exe).npm(npm("/usr/lib")).run(&probe)),
        (PackageManager::Npm, PathBuf::from("/usr/bin/npm"))
    );
    assert_eq!(
        global(
            Case::exe(exe)
                .npm(npm("/usr/lib"))
                .run(&FakeProbe::default())
        ),
        (PackageManager::Npm, PathBuf::from("npm"))
    );
    // Outside any repository.
    assert_eq!(
        global(
            Case::exe(exe)
                .outside()
                .npm(npm("/usr/local/lib"))
                .run(&probe)
        )
        .0,
        PackageManager::Npm
    );
    // Yarn global is manual.
    let (reason, hint) = manual(
        Case::exe(exe)
            .npm(npm("/home/u/.config/yarn/global"))
            .run(&probe),
    );
    assert!(reason.contains("Yarn global"), "{reason}");
    assert_eq!(hint, "yarn global add @defrex/autobuild@<version>");
}

#[test]
fn ephemeral_runner_caches_are_manual() {
    let caches = [
        (
            "/home/u/.npm/_npx/3f2a",
            "/home/u/.npm/_npx/3f2a/node_modules/@defrex/autobuild-linux-x64/bin/ab",
        ),
        (
            "/home/u/.cache/pnpm/dlx/9c1d",
            "/home/u/.cache/pnpm/dlx/9c1d/node_modules/@defrex/autobuild-linux-x64/bin/ab",
        ),
        (
            "/tmp/bunx-1000-@defrex/autobuild@2.2.0",
            "/tmp/bunx-1000-@defrex/autobuild@2.2.0/node_modules/@defrex/autobuild-linux-x64/bin/ab",
        ),
        (
            "/home/u/.bun/install/cache/@defrex/autobuild@2.2.0",
            "/home/u/.bun/install/cache/@defrex/autobuild-linux-x64@2.2.0/bin/ab",
        ),
    ];
    for (anchor, exe) in caches {
        assert!(is_ephemeral_runner(Path::new(exe)), "{exe}");
        let probe = FakeProbe::default().file(exe);
        let (reason, hint) = manual(Case::exe(exe).npm(npm(anchor)).run(&probe));
        assert!(
            reason.contains("ephemeral package-runner cache"),
            "{reason}"
        );
        assert!(
            hint.contains("@defrex/autobuild@<version>` in your repository"),
            "{hint}"
        );
        assert!(
            hint.ends_with("`npm install -g @defrex/autobuild@<version>`"),
            "{hint}"
        );
        // Without the wrapper environment it is still never standalone.
        let (reason, _) = manual(Case::exe(exe).outside().run(&probe));
        assert!(reason.contains("JavaScript package directory"), "{reason}");
    }
    assert!(!is_ephemeral_runner(Path::new("/home/u/.local/bin/ab")));
    assert!(!is_ephemeral_runner(Path::new("/srv/dlx/ab")));
}

#[test]
fn node_modules_without_npm_env_never_standalone() {
    // (a) A global npm install launched directly (no wrapper env), outside any repository.
    let a = "/usr/lib/node_modules/@defrex/autobuild-linux-x64/bin/ab";
    let probe = FakeProbe::default().file(a);
    let (reason, hint) = manual(Case::exe(a).outside().run(&probe));
    assert_eq!(
        reason,
        format!(
            "this `ab` lives in a JavaScript package directory ({a}) that Autobuild cannot attribute to a declared dependency; upgrade it with the package manager that installed it"
        )
    );
    assert_eq!(hint, "npm install -g @defrex/autobuild@<version>");

    // (b) In the repository's node_modules, but package.json lacks the dependency.
    let b = "/repo/node_modules/@defrex/autobuild-linux-x64/bin/ab";
    let probe = FakeProbe::default()
        .file(b)
        .file("/repo/bun.lock")
        .write("/repo/package.json", r#"{"devDependencies":{"other":"1"}}"#);
    let (reason, hint) = manual(Case::exe(b).run(&probe));
    assert!(reason.contains(b), "{reason}");
    assert_eq!(hint, "bun add --dev @defrex/autobuild@<version>");

    // (c) A plain path that resolves into node_modules.
    let c = "/home/u/lib/node_modules/@defrex/autobuild-linux-x64/bin/ab";
    let probe = FakeProbe::default().link("/home/u/bin/ab", c);
    let (reason, hint) = manual(Case::exe("/home/u/bin/ab").outside().run(&probe));
    assert!(reason.contains(c), "{reason}");
    assert_eq!(hint, "npm install -g @defrex/autobuild@<version>");
}

#[test]
fn homebrew_detection() {
    // A regular file in the shared /usr/local prefix is standalone, without asking brew.
    let probe = FakeProbe::default().file("/usr/local/bin/ab").brew(true);
    let mut case = Case::exe("/usr/local/bin/ab");
    case.homebrew.prefix = Some(PathBuf::from("/usr/local"));
    assert!(matches!(
        case.run(&probe),
        InstallMethod::Standalone { ref install_dir, .. } if install_dir == Path::new("/usr/local/bin")
    ));
    assert_eq!(probe.brew_calls.get(), 0, "brew must not be consulted");

    for (exe, resolved) in [
        (
            "/usr/local/bin/ab",
            "/usr/local/Cellar/autobuild/2.2.0/bin/ab",
        ),
        (
            "/opt/homebrew/bin/ab",
            "/opt/homebrew/Cellar/autobuild/2.2.0/bin/ab",
        ),
        (
            "/home/linuxbrew/.linuxbrew/bin/ab",
            "/home/linuxbrew/.linuxbrew/Cellar/autobuild/2.2.0/bin/ab",
        ),
    ] {
        let probe = FakeProbe::default().link(exe, resolved).brew(true);
        let mut case = Case::exe(exe);
        case.homebrew.prefix = Some(PathBuf::from("/usr/local"));
        match case.run(&probe) {
            InstallMethod::Homebrew {
                exe: e,
                resolved: r,
            } => {
                assert_eq!(e, Path::new(exe));
                assert_eq!(r, Path::new(resolved));
            }
            other => panic!("{exe}: expected homebrew, got {other:?}"),
        }
        // The prefix matches, but brew does not list the formula.
        let probe = FakeProbe::default().link(exe, resolved).brew(false);
        let (reason, _) = manual(Case::exe(exe).run(&probe));
        assert!(reason.contains("does not list it"), "{reason}");
    }
}

#[test]
fn standalone_local_bin() {
    let probe = FakeProbe::default().link("/home/u/.local/bin/ab", "/home/u/opt/autobuild/ab");
    match Case::exe("/home/u/.local/bin/ab").outside().run(&probe) {
        InstallMethod::Standalone {
            exe,
            install_dir,
            target,
        } => {
            assert_eq!(exe, Path::new("/home/u/.local/bin/ab"));
            assert_eq!(install_dir, Path::new("/home/u/opt/autobuild"));
            assert_eq!(target, "x86_64-unknown-linux-musl");
        }
        other => panic!("expected standalone, got {other:?}"),
    }
    // `~/.cargo/bin` with every companion (cargo binstall of the release) is standalone.
    let probe = FakeProbe::default()
        .file("/home/u/.cargo/bin/ab")
        .file("/home/u/.cargo/bin/ab-tickets-github")
        .file("/home/u/.cargo/bin/ab-tickets-linear")
        .file("/home/u/.cargo/bin/ab-forge-github");
    let mut case = Case::exe("/home/u/.cargo/bin/ab");
    case.os = "macos";
    case.arch = "aarch64";
    assert!(matches!(
        case.run(&probe),
        InstallMethod::Standalone { ref target, .. } if target == "aarch64-apple-darwin"
    ));
}

#[test]
fn symlink_to_non_ab_name_is_manual() {
    let probe = FakeProbe::default().link("/home/u/bin/ab", "/home/u/bin/ab-2.2.0");
    let (reason, hint) = manual(Case::exe("/home/u/bin/ab").run(&probe));
    assert_eq!(
        reason,
        "/home/u/bin/ab resolves to /home/u/bin/ab-2.2.0; an in-place upgrade writes /home/u/bin/ab and would leave that file unchanged"
    );
    assert_eq!(
        hint,
        "download https://github.com/defrex/autobuild/releases/download/v<version>/autobuild-v<version>-x86_64-unknown-linux-musl.tar.gz and extract it into /home/u/bin"
    );
}

#[test]
fn manual_table() {
    let cargo = "cargo build (or `cargo install --locked --path .`)";
    let system = "upgrade it with the system package manager that installed it";
    let nix = "nix profile upgrade autobuild";
    let tarball = "https://github.com/defrex/autobuild/releases/download/v<version>/autobuild-v<version>-x86_64-unknown-linux-musl.tar.gz";
    let cases: Vec<(&str, FakeProbe, &str, String)> = vec![
        ("/repo/target/debug/ab", FakeProbe::default().file("/repo/target/debug/ab"), "development build", cargo.into()),
        ("/repo/target/release/ab", FakeProbe::default().file("/repo/target/release/ab"), "development build", cargo.into()),
        (
            "/repo/target/x86_64-unknown-linux-musl/release/ab",
            FakeProbe::default().file("/repo/target/x86_64-unknown-linux-musl/release/ab"),
            "development build",
            cargo.into(),
        ),
        (
            "/home/u/.cargo/bin/ab",
            FakeProbe::default().file("/home/u/.cargo/bin/ab").file("/home/u/.cargo/bin/ab-forge-github"),
            "no companion binaries",
            "cargo install --locked --git https://github.com/defrex/autobuild --tag v<version> autobuild".into(),
        ),
        ("/usr/bin/ab", FakeProbe::default().file("/usr/bin/ab"), "system or read-only", system.into()),
        ("/bin/ab", FakeProbe::default().file("/bin/ab"), "system or read-only", system.into()),
        (
            "/nix/store/abc-autobuild-2.2.0/bin/ab",
            FakeProbe::default().file("/nix/store/abc-autobuild-2.2.0/bin/ab"),
            "system or read-only",
            nix.into(),
        ),
        (
            "/home/u/.nix-profile/bin/ab",
            FakeProbe::default().link("/home/u/.nix-profile/bin/ab", "/nix/store/abc-autobuild-2.2.0/bin/ab"),
            "system or read-only",
            nix.into(),
        ),
        (
            "/opt/ab/ab",
            FakeProbe::default().file("/opt/ab/ab").readonly("/opt/ab"),
            "not a writable regular file",
            format!("download {tarball} and extract it into /opt/ab (with `sudo` if the directory needs it)"),
        ),
        (
            "/opt/ab/ab",
            FakeProbe::default().file("/opt/ab/ab").readonly("/opt/ab/ab"),
            "not a writable regular file",
            format!("download {tarball} and extract it into /opt/ab (with `sudo` if the directory needs it)"),
        ),
        (
            "/opt/ab/ab",
            FakeProbe::default(),
            "not a writable regular file",
            format!("download {tarball} and extract it into /opt/ab (with `sudo` if the directory needs it)"),
        ),
    ];
    for (exe, probe, reason_part, hint) in cases {
        let (reason, got) = manual(Case::exe(exe).run(&probe));
        assert!(reason.contains(reason_part), "{exe}: {reason}");
        assert_eq!(got, hint, "{exe}");
    }

    // No resolvable executable.
    let mut case = Case::exe("/x");
    case.exe = None;
    let (reason, hint) = manual(case.run(&FakeProbe::default()));
    assert_eq!(reason, "could not resolve the running `ab`");
    assert!(
        hint.contains("npm install --save-dev @defrex/autobuild@<version>"),
        "{hint}"
    );

    // No release for this platform.
    let mut case = Case::exe("/home/u/bin/ab");
    case.os = "windows";
    let (reason, hint) = manual(case.run(&FakeProbe::default().file("/home/u/bin/ab")));
    assert_eq!(
        reason,
        "no Autobuild release is published for windows/x86_64"
    );
    assert_eq!(
        hint,
        "build from source: cargo install --locked --git https://github.com/defrex/autobuild autobuild"
    );
}
