//! Install-method detection for `ab upgrade` ([ADR 030] §1, runtime.md "Binary upgrade").
//!
//! [`detect`] is pure over its inputs and a [`HostProbe`], so every rule is unit-tested against a
//! fake filesystem. It never guesses: anything it cannot attribute to one supported install
//! method is [`InstallMethod::Manual`] with the exact command to run instead.
//!
//! [ADR 030]: ../../docs/decisions/030-tiered-deterministic-upgrades.md

use std::path::{Component, Path, PathBuf};

use serde::Serialize;

use super::npm;
use crate::restart::NpmLaunch;

/// The npm wrapper package.
pub const NPM_PACKAGE: &str = "@defrex/autobuild";
/// The binaries a release tarball ships next to `ab`.
pub const COMPANIONS: [&str; 3] = ["ab-tickets-github", "ab-tickets-linear", "ab-forge-github"];
/// Placeholder for the target version in hints rendered before the target is known.
pub const VERSION_PLACEHOLDER: &str = "<version>";
/// Where GitHub Release assets are downloaded from (overridable with `AB_UPGRADE_DOWNLOAD_URL`).
pub const DEFAULT_DOWNLOAD_URL: &str = "https://github.com/defrex/autobuild/releases/download";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PackageManager {
    Bun,
    Npm,
    Pnpm,
    Yarn,
}

impl PackageManager {
    /// The program name on `PATH`.
    pub fn program(self) -> &'static str {
        match self {
            Self::Bun => "bun",
            Self::Npm => "npm",
            Self::Pnpm => "pnpm",
            Self::Yarn => "yarn",
        }
    }
}

/// The `package.json` section declaring `@defrex/autobuild`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum DepSection {
    #[serde(rename = "dependencies")]
    Dependencies,
    #[serde(rename = "devDependencies")]
    DevDependencies,
    #[serde(rename = "optionalDependencies")]
    OptionalDependencies,
}

impl DepSection {
    pub const ALL: [DepSection; 3] = [
        Self::Dependencies,
        Self::DevDependencies,
        Self::OptionalDependencies,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::Dependencies => "dependencies",
            Self::DevDependencies => "devDependencies",
            Self::OptionalDependencies => "optionalDependencies",
        }
    }
}

/// A dependency pinned in a repository's `package.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RepoPinnedNpm {
    pub pm: PackageManager,
    /// The install anchor (the package directory holding `node_modules`).
    pub anchor: PathBuf,
    /// The package directory whose `package.json` declares the dependency.
    pub package_dir: PathBuf,
    /// `package_dir` relative to the matched repository root (`""` at the root).
    pub package_dir_rel: PathBuf,
    pub package_json: PathBuf,
    pub dep_section: DepSection,
    /// The declared spec is an exact version (starts with a digit).
    pub exact: bool,
    /// The matched repository root (main checkout or build worktree).
    pub repo_root: PathBuf,
}

/// How the running `ab` was installed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InstallMethod {
    RepoPinnedNpm(RepoPinnedNpm),
    GlobalNpm {
        pm: PackageManager,
        anchor: PathBuf,
        /// The program that runs the global install.
        pm_program: PathBuf,
    },
    Homebrew {
        exe: PathBuf,
        resolved: PathBuf,
    },
    Standalone {
        exe: PathBuf,
        /// The directory of the resolved binary (symlinks are followed).
        install_dir: PathBuf,
        /// The release target triple.
        target: String,
    },
    Manual {
        exe: Option<PathBuf>,
        reason: String,
        /// May contain [`VERSION_PLACEHOLDER`] until the target is known.
        command_hint: String,
    },
}

impl InstallMethod {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::RepoPinnedNpm(_) => "repo_pinned_npm",
            Self::GlobalNpm { .. } => "global_npm",
            Self::Homebrew { .. } => "homebrew",
            Self::Standalone { .. } => "standalone",
            Self::Manual { .. } => "manual",
        }
    }

    /// Global npm, Homebrew and standalone installs share one binary across repositories and
    /// take the cross-repository lock.
    pub fn is_locked(&self) -> bool {
        matches!(
            self,
            Self::GlobalNpm { .. } | Self::Homebrew { .. } | Self::Standalone { .. }
        )
    }
}

/// Homebrew's environment (`HOMEBREW_PREFIX`, `HOMEBREW_CELLAR`, `HOMEBREW_REPOSITORY`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HomebrewEnv {
    pub prefix: Option<PathBuf>,
    pub cellar: Option<PathBuf>,
    pub repository: Option<PathBuf>,
}

/// Everything [`detect`] reads besides the filesystem.
#[derive(Debug, Clone)]
pub struct DetectInput<'a> {
    /// `LaunchContext.exe`.
    pub exe: Option<&'a Path>,
    /// `LaunchContext.npm`.
    pub npm: Option<&'a NpmLaunch>,
    pub main_root: Option<&'a Path>,
    pub worktree_root: Option<&'a Path>,
    /// `$CARGO_HOME`, else `$HOME/.cargo`.
    pub cargo_home: Option<PathBuf>,
    pub homebrew: HomebrewEnv,
    /// `std::env::consts::OS`.
    pub os: &'a str,
    /// `std::env::consts::ARCH`.
    pub arch: &'a str,
}

/// The filesystem and Homebrew queries [`detect`] makes.
pub trait HostProbe {
    fn canonicalize(&self, p: &Path) -> Option<PathBuf>;
    /// A regular file (following symlinks).
    fn is_regular_file(&self, p: &Path) -> bool;
    /// `access(W_OK)`.
    fn is_writable(&self, p: &Path) -> bool;
    fn read_to_string(&self, p: &Path) -> Option<String>;
    fn exists(&self, p: &Path) -> bool;
    fn is_executable(&self, p: &Path) -> bool;
    /// `brew list --formula autobuild` succeeds.
    fn brew_has_formula(&self) -> bool;
}

/// [`HostProbe`] over the real host.
pub struct RealProbe;

impl HostProbe for RealProbe {
    fn canonicalize(&self, p: &Path) -> Option<PathBuf> {
        std::fs::canonicalize(p).ok()
    }

    fn is_regular_file(&self, p: &Path) -> bool {
        std::fs::metadata(p).is_ok_and(|m| m.is_file())
    }

    #[cfg(unix)]
    fn is_writable(&self, p: &Path) -> bool {
        use std::os::unix::ffi::OsStrExt;
        let Ok(c) = std::ffi::CString::new(p.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: `c` is a valid NUL-terminated path for the duration of the call.
        unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 }
    }

    #[cfg(not(unix))]
    fn is_writable(&self, p: &Path) -> bool {
        std::fs::metadata(p).is_ok_and(|m| !m.permissions().readonly())
    }

    fn read_to_string(&self, p: &Path) -> Option<String> {
        std::fs::read_to_string(p).ok()
    }

    fn exists(&self, p: &Path) -> bool {
        p.exists()
    }

    #[cfg(unix)]
    fn is_executable(&self, p: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }

    #[cfg(not(unix))]
    fn is_executable(&self, p: &Path) -> bool {
        p.is_file()
    }

    fn brew_has_formula(&self) -> bool {
        std::process::Command::new("brew")
            .args(["list", "--formula", "autobuild"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
}

// ---- Path helpers -----------------------------------------------------------------------------

fn normal_names(p: &Path) -> Vec<&str> {
    p.components()
        .filter_map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect()
}

/// Whether any component of `p` is exactly `name`.
pub fn has_component(p: &Path, name: &str) -> bool {
    p.components()
        .any(|c| matches!(c, Component::Normal(s) if s == name))
}

/// Whether `p` contains `seq` as consecutive components.
fn has_component_seq(p: &Path, seq: &[&str]) -> bool {
    let names = normal_names(p);
    names.windows(seq.len()).any(|w| w == seq)
}

/// A package runner's throwaway cache: npx (`_npx`), bunx (`bunx-*` temp dirs or
/// `.bun/install/cache`) or pnpm dlx (`dlx` / `dlx-*` below a `pnpm` directory).
pub fn is_ephemeral_runner(p: &Path) -> bool {
    let names = normal_names(p);
    if names.iter().any(|n| *n == "_npx" || n.starts_with("bunx-")) {
        return true;
    }
    if has_component_seq(p, &[".bun", "install", "cache"]) {
        return true;
    }
    names.iter().enumerate().any(|(i, n)| {
        (*n == "dlx" || n.starts_with("dlx-")) && names[..i].iter().any(|e| e.contains("pnpm"))
    })
}

/// The release target triple for `(os, arch)`, following the release matrix.
pub fn release_target(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("linux", "x86_64") => Some("x86_64-unknown-linux-musl"),
        ("linux", "aarch64") => Some("aarch64-unknown-linux-musl"),
        ("macos", "x86_64") => Some("x86_64-apple-darwin"),
        ("macos", "aarch64") => Some("aarch64-apple-darwin"),
        _ => None,
    }
}

/// `<base>/v<version>/autobuild-v<version>-<target>.tar.gz`.
pub fn tarball_url(base: &str, version: &str, target: &str) -> String {
    format!(
        "{}/v{version}/autobuild-v{version}-{target}.tar.gz",
        base.trim_end_matches('/')
    )
}

/// `<base>/v<version>/SHA256SUMS.txt`.
pub fn sums_url(base: &str, version: &str) -> String {
    format!("{}/v{version}/SHA256SUMS.txt", base.trim_end_matches('/'))
}

// ---- package.json ------------------------------------------------------------------------------

/// The section declaring [`NPM_PACKAGE`] in `package.json` and whether its spec is exact.
pub fn declared_dependency(package_json: &str) -> Option<(DepSection, bool)> {
    let v: serde_json::Value = serde_json::from_str(package_json).ok()?;
    DepSection::ALL.into_iter().find_map(|section| {
        let spec = v.get(section.key())?.get(NPM_PACKAGE)?.as_str()?;
        Some((
            section,
            spec.trim().starts_with(|c: char| c.is_ascii_digit()),
        ))
    })
}

/// The package manager chosen by the first lockfile found walking up from `from` to `stop`
/// (inclusive); `npm` when there is none.
fn lockfile_pm(probe: &dyn HostProbe, from: &Path, stop: &Path) -> PackageManager {
    let mut dir = Some(from);
    while let Some(d) = dir {
        for (file, pm) in [
            ("bun.lock", PackageManager::Bun),
            ("bun.lockb", PackageManager::Bun),
            ("pnpm-lock.yaml", PackageManager::Pnpm),
            ("yarn.lock", PackageManager::Yarn),
        ] {
            if probe.exists(&d.join(file)) {
                return pm;
            }
        }
        if d == stop || !d.starts_with(stop) {
            break;
        }
        dir = d.parent();
    }
    PackageManager::Npm
}

// ---- Detection --------------------------------------------------------------------------------

fn manual(exe: Option<&Path>, reason: impl Into<String>, hint: impl Into<String>) -> InstallMethod {
    InstallMethod::Manual {
        exe: exe.map(Path::to_path_buf),
        reason: reason.into(),
        command_hint: hint.into(),
    }
}

fn global_hint(pm: PackageManager) -> String {
    let (program, args) = npm::global_install_args(pm, VERSION_PLACEHOLDER);
    npm::display(program, &args)
}

fn pinned_dev_hint(pm: PackageManager) -> String {
    let args = npm::repo_add_args(pm, DepSection::DevDependencies, false, VERSION_PLACEHOLDER);
    npm::display(pm.program(), &args)
}

/// The repository roots (canonical where possible), most specific first.
fn roots(input: &DetectInput<'_>, probe: &dyn HostProbe) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = [input.worktree_root, input.main_root]
        .into_iter()
        .flatten()
        .map(|r| probe.canonicalize(r).unwrap_or_else(|| r.to_path_buf()))
        .collect();
    out.sort_by_key(|r| std::cmp::Reverse(r.components().count()));
    out.dedup();
    out
}

/// A declared repo-pinned install at `package_dir` under `root`, or the `Manual` refusal.
fn repo_pinned(
    probe: &dyn HostProbe,
    exe: Option<&Path>,
    anchor: &Path,
    package_dir: &Path,
    root: &Path,
) -> InstallMethod {
    let package_json = package_dir.join("package.json");
    let pm = lockfile_pm(probe, package_dir, root);
    let Some((dep_section, exact)) = probe
        .read_to_string(&package_json)
        .as_deref()
        .and_then(declared_dependency)
    else {
        return manual(
            exe,
            format!(
                "`ab` is installed in this repository ({}) but {} does not declare {NPM_PACKAGE}; Autobuild never adds dependencies",
                anchor.display(),
                package_json.display()
            ),
            pinned_dev_hint(pm),
        );
    };
    InstallMethod::RepoPinnedNpm(RepoPinnedNpm {
        pm,
        anchor: anchor.to_path_buf(),
        package_dir: package_dir.to_path_buf(),
        package_dir_rel: package_dir
            .strip_prefix(root)
            .map(Path::to_path_buf)
            .unwrap_or_default(),
        package_json,
        dep_section,
        exact,
        repo_root: root.to_path_buf(),
    })
}

fn detect_npm(
    input: &DetectInput<'_>,
    probe: &dyn HostProbe,
    npm: &NpmLaunch,
    roots: &[PathBuf],
) -> InstallMethod {
    let anchor = probe
        .canonicalize(&npm.anchor)
        .unwrap_or_else(|| npm.anchor.clone());
    if is_ephemeral_runner(&npm.anchor) || is_ephemeral_runner(&anchor) {
        let pm = if has_component(&anchor, "_npx") {
            PackageManager::Npm
        } else if normal_names(&anchor).iter().any(|n| n.contains("pnpm")) {
            PackageManager::Pnpm
        } else {
            PackageManager::Bun
        };
        return manual(
            input.exe,
            "running from an ephemeral package-runner cache (npx / pnpm dlx / bunx); upgrading it would install a second copy",
            format!(
                "`{}` in your repository (pinned dev dependency, the recommended setup) or `{}`",
                pinned_dev_hint(pm),
                global_hint(PackageManager::Npm)
            ),
        );
    }
    if let Some(root) = roots.iter().find(|r| anchor.starts_with(r)) {
        return repo_pinned(probe, input.exe, &anchor, &anchor, root);
    }
    let node_is_bun = npm
        .node
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("bun"));
    let pm = if has_component(&anchor, ".bun") || node_is_bun {
        PackageManager::Bun
    } else if has_component(&anchor, "pnpm") || has_component(&anchor, ".pnpm") {
        PackageManager::Pnpm
    } else if has_component(&anchor, "yarn") || has_component(&anchor, ".yarn") {
        return manual(
            input.exe,
            format!(
                "`ab` is a Yarn global install ({}); Autobuild does not run Yarn global upgrades",
                anchor.display()
            ),
            format!("yarn global add {NPM_PACKAGE}@{VERSION_PLACEHOLDER}"),
        );
    } else {
        PackageManager::Npm
    };
    let pm_program = match pm {
        PackageManager::Bun if node_is_bun => npm.node.clone(),
        PackageManager::Npm => npm
            .node
            .parent()
            .map(|d| d.join("npm"))
            .filter(|p| probe.is_executable(p))
            .unwrap_or_else(|| PathBuf::from("npm")),
        other => PathBuf::from(other.program()),
    };
    InstallMethod::GlobalNpm {
        pm,
        anchor,
        pm_program,
    }
}

/// Homebrew-exclusive roots (the shared `/usr/local` prefix counts only via `Cellar`/`Homebrew`).
fn brew_roots(env: &HomebrewEnv) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = [
        "/opt/homebrew",
        "/home/linuxbrew/.linuxbrew",
        "/usr/local/Cellar",
        "/usr/local/Homebrew",
    ]
    .into_iter()
    .map(PathBuf::from)
    .collect();
    roots.extend(env.cellar.iter().cloned());
    roots.extend(env.repository.iter().cloned());
    if let Some(prefix) = &env.prefix {
        roots.push(prefix.join("Cellar"));
        roots.push(prefix.join("Homebrew"));
        if prefix.as_path() != Path::new("/usr/local") {
            roots.push(prefix.clone());
        }
    }
    roots.retain(|r| r.is_absolute());
    roots
}

fn in_cargo_target(p: &Path) -> bool {
    let names = normal_names(p);
    let profile = |s: &str| s == "debug" || s == "release";
    names.iter().enumerate().any(|(i, n)| {
        *n == "target"
            && (names.get(i + 1).is_some_and(|s| profile(s))
                || (names.get(i + 2).is_some_and(|s| profile(s))
                    && names.get(i + 1).is_some_and(|t| t.contains('-'))))
    })
}

const SYSTEM_PREFIXES: [&str; 7] = [
    "/usr/bin",
    "/bin",
    "/usr/sbin",
    "/sbin",
    "/nix/store",
    "/snap",
    "/run/current-system",
];

/// Classifies the running `ab` ([ADR 030] §1). See the module docs and runtime.md for the order.
pub fn detect(input: &DetectInput<'_>, probe: &dyn HostProbe) -> InstallMethod {
    let roots = roots(input, probe);

    // 1. Launched by the npm wrapper.
    if let Some(npm) = input.npm {
        return detect_npm(input, probe, npm, &roots);
    }

    // 4 (ahead of 2 and 3 so every later rule has a path).
    let Some(exe) = input.exe else {
        return manual(
            None,
            "could not resolve the running `ab`",
            format!(
                "reinstall Autobuild {VERSION_PLACEHOLDER} with the tool that installed it (for a pinned dev dependency: `{}`)",
                pinned_dev_hint(PackageManager::Npm)
            ),
        );
    };
    let resolved = probe.canonicalize(exe).unwrap_or_else(|| exe.to_path_buf());

    // 2. A repository's `node_modules` without the wrapper environment.
    let raw_roots: Vec<&Path> = [input.worktree_root, input.main_root]
        .into_iter()
        .flatten()
        .collect();
    for root in &roots {
        let nm = root.join("node_modules");
        let lexical = raw_roots.iter().any(|r| {
            probe.canonicalize(r).as_deref() == Some(root.as_path())
                && exe.starts_with(r.join("node_modules"))
        });
        if (lexical || exe.starts_with(&nm) || resolved.starts_with(&nm))
            && let m @ InstallMethod::RepoPinnedNpm(_) =
                repo_pinned(probe, Some(exe), root, root, root)
        {
            return m;
        }
    }

    // 3. Any other JavaScript package directory: terminal, never standalone.
    if has_component(exe, "node_modules")
        || has_component(&resolved, "node_modules")
        || is_ephemeral_runner(exe)
        || is_ephemeral_runner(&resolved)
    {
        let shown = if has_component(&resolved, "node_modules") || is_ephemeral_runner(&resolved) {
            &resolved
        } else {
            exe
        };
        let hint = match roots.first() {
            Some(root) => pinned_dev_hint(lockfile_pm(probe, root, root)),
            None => {
                let pm = if has_component(shown, ".bun") {
                    PackageManager::Bun
                } else if normal_names(shown).iter().any(|n| n.contains("pnpm")) {
                    PackageManager::Pnpm
                } else {
                    PackageManager::Npm
                };
                global_hint(pm)
            }
        };
        return manual(
            Some(exe),
            format!(
                "this `ab` lives in a JavaScript package directory ({}) that Autobuild cannot attribute to a declared dependency; upgrade it with the package manager that installed it",
                shown.display()
            ),
            hint,
        );
    }

    // 5. Homebrew (resolved path only: brew always links into the Cellar).
    if brew_roots(&input.homebrew)
        .iter()
        .any(|r| resolved.starts_with(r))
        || has_component_seq(&resolved, &["Cellar", "autobuild"])
    {
        if probe.brew_has_formula() {
            return InstallMethod::Homebrew {
                exe: exe.to_path_buf(),
                resolved,
            };
        }
        return manual(
            Some(exe),
            format!(
                "`ab` resolves to {} under a Homebrew prefix, but `brew list --formula autobuild` does not list it",
                resolved.display()
            ),
            "upgrade it with the tool that installed it, or `brew install autobuild`",
        );
    }

    // 6. A Cargo build tree.
    if in_cargo_target(exe) || in_cargo_target(&resolved) {
        return manual(
            Some(exe),
            format!(
                "`ab` is a development build in a Cargo target directory ({})",
                resolved.display()
            ),
            "cargo build (or `cargo install --locked --path .`)",
        );
    }

    // 7. A system or read-only store.
    if let Some(prefix) = SYSTEM_PREFIXES
        .iter()
        .find(|p| exe.starts_with(p) || resolved.starts_with(p))
    {
        let nix = prefix.starts_with("/nix") || prefix.starts_with("/run/current-system");
        return manual(
            Some(exe),
            format!(
                "`ab` is in a system or read-only package location ({})",
                resolved.display()
            ),
            if nix {
                "nix profile upgrade autobuild".to_string()
            } else {
                "upgrade it with the system package manager that installed it".to_string()
            },
        );
    }

    let dir = resolved.parent().unwrap_or(Path::new("/")).to_path_buf();

    // 8. `cargo install` without companions.
    if let Some(cargo_home) = &input.cargo_home {
        let bin = cargo_home.join("bin");
        let bin = probe.canonicalize(&bin).unwrap_or(bin);
        if dir == bin && !COMPANIONS.iter().all(|c| probe.exists(&dir.join(c))) {
            return manual(
                Some(exe),
                format!(
                    "`ab` in {} has no companion binaries ({}), so `cargo install` put it there",
                    dir.display(),
                    COMPANIONS.join(", ")
                ),
                format!(
                    "cargo install --locked --git https://github.com/defrex/autobuild --tag v{VERSION_PLACEHOLDER} autobuild"
                ),
            );
        }
    }

    let target = release_target(input.os, input.arch);
    let tarball = tarball_url(
        DEFAULT_DOWNLOAD_URL,
        VERSION_PLACEHOLDER,
        target.unwrap_or("<target>"),
    );

    // 9. In-place writes target `<dir>/ab`; any other name would stay unchanged.
    if resolved.file_name().and_then(|n| n.to_str()) != Some("ab") {
        return manual(
            Some(exe),
            format!(
                "{} resolves to {}; an in-place upgrade writes {} and would leave that file unchanged",
                exe.display(),
                resolved.display(),
                dir.join("ab").display()
            ),
            format!(
                "download {tarball} and extract it into {}",
                exe.parent().unwrap_or(Path::new("/")).display()
            ),
        );
    }

    // 10. Writable regular file in a writable directory.
    if !probe.is_regular_file(&resolved)
        || !probe.is_writable(&resolved)
        || !probe.is_writable(&dir)
    {
        return manual(
            Some(exe),
            format!(
                "{} is not a writable regular file in a writable directory",
                resolved.display()
            ),
            format!(
                "download {tarball} and extract it into {} (with `sudo` if the directory needs it)",
                dir.display()
            ),
        );
    }

    // 11. A published release target.
    let Some(target) = target else {
        return manual(
            Some(exe),
            format!(
                "no Autobuild release is published for {}/{}",
                input.os, input.arch
            ),
            "build from source: cargo install --locked --git https://github.com/defrex/autobuild autobuild",
        );
    };

    // 12. Standalone GitHub Release binary.
    InstallMethod::Standalone {
        exe: exe.to_path_buf(),
        install_dir: dir,
        target: target.to_string(),
    }
}
