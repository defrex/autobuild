use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value as JsonValue;
use tempfile::TempDir;

mod support;

const PLATFORM_TARGETS: [(&str, &str, &str, &str, &str); 4] = [
    (
        "aarch64-apple-darwin",
        "@defrex/autobuild-darwin-arm64",
        "autobuild-darwin-arm64",
        "darwin",
        "arm64",
    ),
    (
        "x86_64-apple-darwin",
        "@defrex/autobuild-darwin-x64",
        "autobuild-darwin-x64",
        "darwin",
        "x64",
    ),
    (
        "x86_64-unknown-linux-musl",
        "@defrex/autobuild-linux-x64",
        "autobuild-linux-x64",
        "linux",
        "x64",
    ),
    (
        "aarch64-unknown-linux-musl",
        "@defrex/autobuild-linux-arm64",
        "autobuild-linux-arm64",
        "linux",
        "arm64",
    ),
];

/// The companion adapters shipped beside `ab`: the GitHub Issues ticket
/// adapter, the Linear ticket adapter and the GitHub forge (pull request)
/// adapter.
const COMPANIONS: [&str; 3] = ["ab-tickets-github", "ab-tickets-linear", "ab-forge-github"];

/// A stub companion named `name` that prints `<name> 0.0.0-stub` for `--version`.
fn write_stub_companion(path: &Path, name: &str) {
    support::write_exec(
        path,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"{name} 0.0.0-stub\"; exit 0; fi\nexit 2\n"
        ),
    );
}

/// A directory holding a copy of `ab` plus every stub companion, laid out like
/// a build's `target/<triple>/release` directory.
fn bin_dir_with_companion(dir: &Path) -> PathBuf {
    fs::create_dir_all(dir).expect("create bin dir");
    support::copy_exec(&ab_bin(), &dir.join("ab"));
    for name in COMPANIONS {
        write_stub_companion(&dir.join(name), name);
    }
    dir.join("ab")
}

fn assert_mode_0755(path: &Path) {
    let mode = fs::metadata(path)
        .unwrap_or_else(|e| panic!("stat {}: {e}", path.display()))
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o755, "{} mode {:o}", path.display(), mode);
}

/// The dedented `run: |` block of the release.yml step named `step`.
fn workflow_run_block(wf: &str, step: &str) -> String {
    let start = wf
        .find(&format!("- name: {step}"))
        .unwrap_or_else(|| panic!("release.yml step `{step}`"));
    let mut lines = wf[start..].lines().skip(1);
    let run_indent = loop {
        let line = lines.next().expect("run: | line");
        let trimmed = line.trim_start();
        if trimmed.starts_with("run: |") {
            break line.len() - trimmed.len();
        }
    };
    let mut body = Vec::new();
    for line in lines {
        let trimmed = line.trim_start();
        if !trimmed.is_empty() && line.len() - trimmed.len() <= run_indent {
            break;
        }
        body.push(line.get(run_indent + 2..).unwrap_or("").to_string());
    }
    body.join("\n")
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn ab_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ab"))
}

fn cargo_package_version() -> String {
    let raw = fs::read_to_string(repo_root().join("Cargo.toml")).expect("read Cargo.toml");
    let parsed: toml::Value = toml::from_str(&raw).expect("parse Cargo.toml");
    parsed["package"]["version"]
        .as_str()
        .expect("[package].version")
        .to_string()
}

fn host_platform_entry() -> (&'static str, &'static str, &'static str) {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => (
            "aarch64-apple-darwin",
            "@defrex/autobuild-darwin-arm64",
            "autobuild-darwin-arm64",
        ),
        ("macos", "x86_64") => (
            "x86_64-apple-darwin",
            "@defrex/autobuild-darwin-x64",
            "autobuild-darwin-x64",
        ),
        ("linux", "x86_64") => (
            "x86_64-unknown-linux-musl",
            "@defrex/autobuild-linux-x64",
            "autobuild-linux-x64",
        ),
        ("linux", "aarch64") => (
            "aarch64-unknown-linux-musl",
            "@defrex/autobuild-linux-arm64",
            "autobuild-linux-arm64",
        ),
        (os, arch) => panic!("unsupported test host platform: {os}/{arch}"),
    }
}

fn require_node() {
    let output = Command::new("node").arg("--version").output();
    match output {
        Ok(out) if out.status.success() => {}
        Ok(out) => panic!(
            "node is required for distribution tests but failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ),
        Err(err) => panic!("node is required on PATH for distribution tests (error: {err})"),
    }
}

fn has_npm() -> bool {
    Command::new("npm")
        .arg("--version")
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

fn node_cmd() -> Command {
    require_node();
    // The wrapper execs `ab`; start from a baseline with every inherited `AB_*` removed.
    let mut cmd = support::sanitized_command("node");
    cmd.env_remove("NODE_PATH");
    cmd
}

fn isolated_git(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Autobuild Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Autobuild Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    cmd
}

fn isolated_node_for_git(dir: &Path) -> Command {
    let mut cmd = node_cmd();
    cmd.current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Autobuild Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Autobuild Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    cmd
}

fn assert_ok(out: &Output, context: &str) {
    assert!(
        out.status.success(),
        "{context} failed (status: {:?})\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn assert_executable(path: &Path) {
    let mode = fs::metadata(path)
        .unwrap_or_else(|e| panic!("stat {}: {e}", path.display()))
        .permissions()
        .mode();
    assert!(
        mode & 0o111 != 0,
        "expected executable bit on {}, got mode {:o}",
        path.display(),
        mode
    );
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("create dst dir");
    for entry in fs::read_dir(src).expect("read src dir") {
        let entry = entry.expect("dir entry");
        let file_type = entry.file_type().expect("file type");
        let target = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_recursive(&entry.path(), &target);
        } else {
            let perms = fs::metadata(entry.path()).expect("meta").permissions();
            if perms.mode() & 0o111 != 0 {
                // Executables (the staged platform `bin/ab`) are spawned later, so copy them in
                // a child process (ETXTBSY, see `support::copy_exec`); `set_permissions` then
                // restores the source mode and opens no fd.
                support::copy_exec(&entry.path(), &target);
            } else {
                fs::copy(entry.path(), &target).expect("copy file");
            }
            fs::set_permissions(&target, perms).expect("set perms");
        }
    }
}

fn create_isolated_release_repo(initial_version: &str) -> TempDir {
    let tmp = TempDir::new().expect("create temp git repo");
    let root = tmp.path();

    assert_ok(
        &isolated_git(root)
            .args(["init", "-b", "main"])
            .output()
            .expect("git init"),
        "git init",
    );
    assert_ok(
        &isolated_git(root)
            .args(["config", "commit.gpgsign", "false"])
            .output()
            .expect("git config commit.gpgsign"),
        "git config commit.gpgsign",
    );
    assert_ok(
        &isolated_git(root)
            .args(["config", "tag.gpgsign", "false"])
            .output()
            .expect("git config tag.gpgsign"),
        "git config tag.gpgsign",
    );
    assert_ok(
        &isolated_git(root)
            .args(["config", "user.name", "Autobuild Test"])
            .output()
            .expect("git config user.name"),
        "git config user.name",
    );
    assert_ok(
        &isolated_git(root)
            .args(["config", "user.email", "test@example.com"])
            .output()
            .expect("git config user.email"),
        "git config user.email",
    );

    fs::create_dir_all(root.join("src")).expect("create src");
    fs::write(root.join("src/main.rs"), "fn main() {}\n").expect("write src/main.rs");

    let cargo_toml = format!(
        "[package]\nname = \"autobuild\"\nversion = \"{initial_version}\"\nedition = \"2024\"\nlicense = \"Apache-2.0\"\n\n[package.metadata.sentinel]\nversion = \"9.9.9\"\n"
    );
    fs::write(root.join("Cargo.toml"), cargo_toml).expect("write Cargo.toml");

    let lockfile = format!(
        "# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\nversion = 4\n\n[[package]]\nname = \"autobuild\"\nversion = \"{initial_version}\"\n"
    );
    fs::write(root.join("Cargo.lock"), lockfile).expect("write Cargo.lock");

    fs::create_dir_all(root.join("npm/autobuild")).expect("create npm/autobuild");
    let pkg_json = serde_json::json!({
        "name": "@defrex/autobuild",
        "version": initial_version,
        "type": "commonjs",
        "license": "Apache-2.0",
        "bin": { "ab": "./bin/ab.js" },
        "publishConfig": { "access": "public" },
        "optionalDependencies": {
            "@defrex/autobuild-darwin-arm64": initial_version,
            "@defrex/autobuild-darwin-x64": initial_version,
            "@defrex/autobuild-linux-x64": initial_version,
            "@defrex/autobuild-linux-arm64": initial_version,
        }
    });
    fs::write(
        root.join("npm/autobuild/package.json"),
        format!(
            "{}\n",
            serde_json::to_string_pretty(&pkg_json).expect("serialize package.json")
        ),
    )
    .expect("write npm/autobuild/package.json");

    assert_ok(
        &isolated_git(root)
            .args(["add", "."])
            .output()
            .expect("git add"),
        "git add",
    );
    assert_ok(
        &isolated_git(root)
            .args(["commit", "-m", "initial commit"])
            .output()
            .expect("git commit"),
        "git commit",
    );

    tmp
}

#[test]
fn static_manifests_adr_and_workflow_contract() {
    let root = repo_root();
    let version = cargo_package_version();

    // 1. Cargo.toml metadata, release profile, and cargo-binstall config
    let cargo_raw = fs::read_to_string(root.join("Cargo.toml")).expect("read Cargo.toml");
    let cargo: toml::Value = toml::from_str(&cargo_raw).expect("parse Cargo.toml");
    assert_eq!(cargo["package"]["license"].as_str(), Some("Apache-2.0"));
    assert_eq!(
        cargo["package"]["repository"].as_str(),
        Some("https://github.com/defrex/autobuild")
    );
    assert_eq!(
        cargo["package"]["homepage"].as_str(),
        Some("https://www.autobuild.run")
    );

    let release_profile = &cargo["profile"]["release"];
    assert_eq!(release_profile["lto"].as_str(), Some("thin"));
    assert_eq!(release_profile["strip"].as_bool(), Some(true));
    assert_eq!(release_profile["codegen-units"].as_integer(), Some(1));

    let binstall = &cargo["package"]["metadata"]["binstall"];
    assert_eq!(
        binstall["pkg-url"].as_str(),
        Some("{ repo }/releases/download/v{ version }/autobuild-v{ version }-{ target }.tar.gz")
    );
    assert_eq!(binstall["bin-dir"].as_str(), Some("{ bin }{ binary-ext }"));
    assert_eq!(binstall["pkg-fmt"].as_str(), Some("tgz"));

    // 2. ADR 007 OIDC trusted publishing follow-up note
    let adr =
        fs::read_to_string(root.join("docs/decisions/007-distribution.md")).expect("read ADR 007");
    assert!(
        adr.contains("OIDC") && adr.contains("NPM_TOKEN"),
        "ADR 007 should document the NPM_TOKEN -> OIDC trusted publishing follow-up"
    );

    // 3. npm/autobuild/package.json contract
    let pkg_raw = fs::read_to_string(root.join("npm/autobuild/package.json"))
        .expect("read npm/autobuild/package.json");
    let pkg: JsonValue = serde_json::from_str(&pkg_raw).expect("parse npm/autobuild/package.json");
    assert_eq!(pkg["name"].as_str(), Some("@defrex/autobuild"));
    assert_eq!(pkg["version"].as_str(), Some(version.as_str()));
    assert_eq!(pkg["type"].as_str(), Some("commonjs"));
    assert_eq!(pkg["license"].as_str(), Some("Apache-2.0"));
    assert_eq!(pkg["homepage"].as_str(), Some("https://www.autobuild.run"));
    assert_eq!(
        pkg["repository"]["url"].as_str(),
        Some("https://github.com/defrex/autobuild.git")
    );
    assert_eq!(pkg["bin"]["ab"].as_str(), Some("./bin/ab.js"));
    assert_eq!(pkg["publishConfig"]["access"].as_str(), Some("public"));
    assert!(
        pkg.get("scripts").is_none()
            || pkg["scripts"]
                .as_object()
                .map(|m| m.is_empty())
                .unwrap_or(false),
        "npm/autobuild/package.json must have zero scripts/postinstall"
    );
    let opt_deps = pkg["optionalDependencies"]
        .as_object()
        .expect("optionalDependencies object");
    assert_eq!(opt_deps.len(), 4);
    for (_, npm_pkg, _, _, _) in PLATFORM_TARGETS {
        assert_eq!(
            opt_deps.get(npm_pkg).and_then(JsonValue::as_str),
            Some(version.as_str()),
            "optionalDependencies[{npm_pkg}] must exact-pin Cargo.toml version"
        );
    }

    // 4. Executable bits on wrapper and scripts
    assert_executable(&root.join("npm/autobuild/bin/ab.js"));
    assert_executable(&root.join("scripts/stage-npm-packages.mjs"));
    assert_executable(&root.join("scripts/release.mjs"));

    // 5. .github/workflows/release.yml contract
    let wf = fs::read_to_string(root.join(".github/workflows/release.yml"))
        .expect("read .github/workflows/release.yml");

    assert!(wf.contains("group: release-${{ github.ref }}"));
    assert!(wf.contains("cancel-in-progress: ${{ github.ref_type != 'tag' }}"));
    assert!(wf.contains("\"v2.*\""));
    assert!(wf.contains("pull_request:"));
    assert!(wf.contains("\"main\""));
    for required_path in [
        ".github/workflows/release.yml",
        "scripts/**",
        "npm/**",
        "Cargo.toml",
        "Cargo.lock",
    ] {
        assert!(
            wf.contains(required_path),
            "release.yml missing path filter {required_path}"
        );
    }

    // workflow_dispatch must have dry_run (default: true) and NO version input
    let dispatch_idx = wf.find("workflow_dispatch:").expect("workflow_dispatch");
    let perms_idx = wf[dispatch_idx..]
        .find("\npermissions:")
        .map(|i| dispatch_idx + i)
        .expect("permissions after workflow_dispatch");
    let dispatch_section = &wf[dispatch_idx..perms_idx];
    assert!(dispatch_section.contains("dry_run:"));
    assert!(dispatch_section.contains("default: true"));
    assert!(
        !dispatch_section.contains("version:"),
        "workflow_dispatch must NOT accept a version input"
    );

    // Ensure no ${{ inputs.* }} interpolation inside any `run:` block
    let mut in_run_block = false;
    let mut run_indent = 0usize;
    for line in wf.lines() {
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        if in_run_block {
            if !trimmed.is_empty() && indent <= run_indent {
                in_run_block = false;
            } else {
                assert!(
                    !line.contains("${{ inputs."),
                    "release.yml must not interpolate inputs directly in run: block: {line}"
                );
            }
        }
        if trimmed.starts_with("run:") {
            assert!(
                !trimmed.contains("${{ inputs."),
                "release.yml must not interpolate inputs directly in run: line: {line}"
            );
            if trimmed.ends_with('|') || trimmed.ends_with("|+") || trimmed.ends_with("|-") {
                in_run_block = true;
                run_indent = indent;
            }
        }
    }

    // Prepare safety and publish gates
    assert!(wf.contains("INPUT_DRY_RUN: ${{ inputs.dry_run }}"));
    assert!(wf.contains("REF_TYPE: ${{ github.ref_type }}"));
    assert!(wf.contains("REF_NAME: ${{ github.ref_name }}"));
    assert!(
        wf.matches("needs.prepare.outputs.dry_run == 'false' && github.ref_type == 'tag'")
            .count()
            >= 2,
        "both GitHub Release and npm publish steps must gate on dry_run == 'false' && github.ref_type == 'tag'"
    );

    // No Web UI build in 2.0 (T-68): binaries build straight from the Rust sources.
    assert!(
        !wf.contains("build-web"),
        "release.yml must not build a Web UI"
    );
    assert!(
        !wf.contains("web/dist"),
        "release.yml must not embed web/dist"
    );
    assert!(
        !wf.contains("build*.rs"),
        "no build scripts remain to path-filter"
    );

    // 4 targets + toolchain + cache gate + musl env + checks
    for (target, _, _, _, _) in PLATFORM_TARGETS {
        assert!(wf.contains(target), "release.yml missing target {target}");
    }
    assert!(wf.contains("dtolnay/rust-toolchain@stable"));
    assert!(wf.contains("targets: ${{ matrix.target }}"));
    assert!(wf.contains("Swatinem/rust-cache@v2"));
    assert!(wf.contains("if: ${{ needs.prepare.outputs.dry_run == 'true' }}"));
    assert!(wf.contains("CC_x86_64_unknown_linux_musl=musl-gcc"));
    assert!(wf.contains("CC_aarch64_unknown_linux_musl=musl-gcc"));
    assert!(
        !wf.contains("CARGO_TARGET_") || !wf.contains("_LINKER"),
        "release.yml must not override CARGO_TARGET_*_LINKER"
    );
    // `ab` and its companion adapters are verified, packaged and extracted together.
    assert!(
        wf.contains("for BIN_NAME in ab ab-tickets-github ab-tickets-linear ab-forge-github; do")
    );
    assert!(
        wf.matches("for BIN_NAME in ab ab-tickets-github ab-tickets-linear ab-forge-github; do")
            .count()
            >= 2,
        "both the verify and package steps must loop over ab and every companion adapter"
    );
    assert!(
        workflow_run_block(&wf, "Verify built binary")
            .contains("for BIN_NAME in ab ab-tickets-github ab-tickets-linear ab-forge-github; do"),
        "the verify step must loop over ab and every companion adapter"
    );
    assert!(
        workflow_run_block(&wf, "Package release tarball")
            .contains("for BIN_NAME in ab ab-tickets-github ab-tickets-linear ab-forge-github; do"),
        "the package step must loop over ab and every companion adapter"
    );
    assert!(wf.contains(
        "tar -C \"${STAGE_DIR}\" -czf \"dist/autobuild-v${VERSION}-${TARGET}.tar.gz\" ab ab-tickets-github ab-tickets-linear ab-forge-github"
    ));
    assert!(wf.contains(
        "-C \"staged-binaries/${target}\" ab ab-tickets-github ab-tickets-linear ab-forge-github"
    ));
    assert!(wf.contains(
        "chmod 0755 \"staged-binaries/${target}/ab\" \"staged-binaries/${target}/ab-tickets-github\" \"staged-binaries/${target}/ab-tickets-linear\" \"staged-binaries/${target}/ab-forge-github\""
    ));
    for companion in COMPANIONS {
        assert!(
            wf.contains(&format!("test -x \"${{dir}}/bin/{companion}\"")),
            "release.yml must `test -x` the staged {companion} in every platform package"
        );
    }
    assert!(wf.contains("readelf -l"));
    assert!(wf.contains("INTERP"));
    assert!(wf.contains("lipo -archs"));

    // Release and npm publish contracts
    assert!(wf.contains("GH_TOKEN: ${{ github.token }}"));
    assert!(wf.contains("--clobber"));
    assert!(
        !wf.contains("--generate-notes"),
        "release.yml must use explicit release notes rather than --generate-notes"
    );
    assert!(
        wf.contains("node scripts/release.mjs --render-notes \"${TAG}\""),
        "release.yml must render human-readable release notes via scripts/release.mjs --render-notes"
    );
    for forbidden_boilerplate in [
        "Install via npm",
        "Install via cargo-binstall",
        "Verify standalone tarball checksums",
        "cargo binstall autobuild@",
    ] {
        assert!(
            !wf.contains(forbidden_boilerplate),
            "release.yml must not embed install boilerplate `{forbidden_boilerplate}` in release notes"
        );
    }

    let alpha_wf = fs::read_to_string(root.join(".github/workflows/alpha-release.yml"))
        .expect("read .github/workflows/alpha-release.yml");
    // The alpha workflow ships the same companion set, in the same order, as release.yml.
    for companion_line in [
        "for BIN_NAME in ab ab-tickets-github ab-tickets-linear ab-forge-github; do",
        "-czf \"dist/autobuild-v${VERSION}-${TARGET}.tar.gz\" ab ab-tickets-github ab-tickets-linear ab-forge-github",
        "-C \"staged-binaries/${target}\" ab ab-tickets-github ab-tickets-linear ab-forge-github",
        "chmod 0755 \"staged-binaries/${target}/ab\" \"staged-binaries/${target}/ab-tickets-github\" \"staged-binaries/${target}/ab-tickets-linear\" \"staged-binaries/${target}/ab-forge-github\"",
    ] {
        assert!(
            wf.contains(companion_line) && alpha_wf.contains(companion_line),
            "release.yml and alpha-release.yml must both contain `{companion_line}`"
        );
    }
    for companion in COMPANIONS {
        assert!(
            alpha_wf.contains(&format!("test -x \"${{dir}}/bin/{companion}\"")),
            "alpha-release.yml must `test -x` the staged {companion} in every platform package"
        );
    }
    assert!(
        alpha_wf.contains("node scripts/release.mjs \"${RENDER_ARGS[@]}\""),
        "alpha-release.yml must render release notes via scripts/release.mjs --render-notes"
    );
    for forbidden_boilerplate in [
        "Install via npm",
        "Install via cargo-binstall",
        "Verify standalone tarball checksums",
        "cargo binstall autobuild@",
    ] {
        assert!(
            !alpha_wf.contains(forbidden_boilerplate),
            "alpha-release.yml must not embed install boilerplate `{forbidden_boilerplate}` in release notes"
        );
    }
    assert!(wf.contains("registry-url: \"https://registry.npmjs.org\""));
    assert!(wf.contains("NODE_AUTH_TOKEN: ${{ secrets.NPM_TOKEN }}"));
    assert!(wf.contains("npm view"));
    assert!(wf.contains("--provenance"));
    assert!(wf.contains("id-token: write"));
    assert!(wf.contains("NPM_TAG=\"beta\""));
    assert!(wf.contains("NPM_TAG=\"next\""));
    assert!(wf.contains("NPM_TAG=\"latest\""));

    // Platform packages must be published BEFORE wrapper package
    let wrapper_publish_pos = wf
        .find("publish_if_missing \"dist/npm/autobuild\" \"@defrex/autobuild\"")
        .expect("wrapper publish call");
    for (_, npm_pkg, subdir, _, _) in PLATFORM_TARGETS {
        let needle = format!("publish_if_missing \"dist/npm/{subdir}\" \"{npm_pkg}\"");
        let pos = wf
            .find(&needle)
            .unwrap_or_else(|| panic!("missing publish call for {npm_pkg}"));
        assert!(
            pos < wrapper_publish_pos,
            "{npm_pkg} must be published before @defrex/autobuild"
        );
    }
}

#[test]
fn stage_npm_packages_and_wrapper_end_to_end() {
    let root = repo_root();
    let version = cargo_package_version();
    let stage_script = root.join("scripts/stage-npm-packages.mjs");
    let (host_target, host_pkg, host_subdir) = host_platform_entry();

    // Run staging from an unrelated temp cwd to prove import.meta.url asset resolution
    let work_tmp = TempDir::new().expect("work tempdir");
    let staged_dir = work_tmp.path().join("staged");
    let host_ab = bin_dir_with_companion(&work_tmp.path().join("host-bin"));

    let stage_out = node_cmd()
        .current_dir(work_tmp.path())
        .arg(&stage_script)
        .args(["--version", &version])
        .arg("--host-binary")
        .arg(&host_ab)
        .arg("--dry-run")
        .arg("--out-dir")
        .arg(&staged_dir)
        .output()
        .expect("run stage-npm-packages.mjs");
    assert_ok(&stage_out, "stage-npm-packages.mjs --dry-run");

    // Verify wrapper package
    let wrapper_dir = staged_dir.join("autobuild");
    let wrapper_pkg: JsonValue = serde_json::from_str(
        &fs::read_to_string(wrapper_dir.join("package.json")).expect("read staged wrapper pkg"),
    )
    .expect("parse staged wrapper pkg");
    assert_eq!(wrapper_pkg["name"].as_str(), Some("@defrex/autobuild"));
    assert_eq!(wrapper_pkg["version"].as_str(), Some(version.as_str()));
    assert_eq!(wrapper_pkg["license"].as_str(), Some("Apache-2.0"));
    assert_eq!(
        wrapper_pkg["repository"]["url"].as_str(),
        Some("https://github.com/defrex/autobuild.git")
    );
    assert_eq!(
        wrapper_pkg["homepage"].as_str(),
        Some("https://www.autobuild.run")
    );
    assert!(wrapper_pkg.get("scripts").is_none());
    assert!(wrapper_pkg.get("private").is_none());
    assert!(wrapper_dir.join("LICENSE").is_file());
    assert!(wrapper_dir.join("README.md").is_file());
    assert_executable(&wrapper_dir.join("bin/ab.js"));

    // Verify all 4 platform packages
    for (target, npm_pkg, subdir, os_name, cpu_name) in PLATFORM_TARGETS {
        let pkg_dir = staged_dir.join(subdir);
        let pkg: JsonValue = serde_json::from_str(
            &fs::read_to_string(pkg_dir.join("package.json")).expect("read platform pkg"),
        )
        .expect("parse platform pkg");
        assert_eq!(pkg["name"].as_str(), Some(npm_pkg));
        assert_eq!(pkg["version"].as_str(), Some(version.as_str()));
        assert_eq!(pkg["license"].as_str(), Some("Apache-2.0"));
        assert_eq!(
            pkg["repository"]["url"].as_str(),
            Some("https://github.com/defrex/autobuild.git")
        );
        assert_eq!(pkg["homepage"].as_str(), Some("https://www.autobuild.run"));
        assert_eq!(pkg["os"], serde_json::json!([os_name]));
        assert_eq!(pkg["cpu"], serde_json::json!([cpu_name]));
        assert_eq!(pkg["preferUnplugged"].as_bool(), Some(true));
        assert!(pkg.get("scripts").is_none());
        assert!(pkg.get("bin").is_none());
        assert!(pkg_dir.join("LICENSE").is_file());
        assert!(pkg_dir.join("README.md").is_file());
        assert_executable(&pkg_dir.join("bin/ab"));
        for companion in COMPANIONS {
            assert_executable(&pkg_dir.join("bin").join(companion));
        }
        assert_eq!(
            pkg["files"],
            serde_json::json!([
                "bin/ab",
                "bin/ab-tickets-github",
                "bin/ab-tickets-linear",
                "bin/ab-forge-github",
                "LICENSE",
                "README.md"
            ])
        );
        let readme = fs::read_to_string(pkg_dir.join("README.md")).unwrap();
        for companion in COMPANIONS {
            assert!(
                readme.contains(companion),
                "{subdir} README missing {companion}"
            );
        }
        assert!(
            readme.contains("`bin/ab-tickets-linear` (Linear tickets)"),
            "{subdir} README must describe the Linear adapter: {readme}"
        );

        if target == host_target {
            for companion in COMPANIONS {
                let companion_out = Command::new(pkg_dir.join("bin").join(companion))
                    .arg("--version")
                    .output()
                    .expect("run staged companion");
                assert_ok(&companion_out, &format!("staged {companion} --version"));
                assert_eq!(
                    String::from_utf8_lossy(&companion_out.stdout).trim(),
                    format!("{companion} 0.0.0-stub")
                );
            }
            assert!(
                pkg.get("private").is_none(),
                "host package {npm_pkg} with real binary must NOT set private: true"
            );
        } else {
            assert_eq!(
                pkg["private"].as_bool(),
                Some(true),
                "dry-run placeholder package {npm_pkg} must set private: true"
            );
        }

        assert_eq!(
            wrapper_pkg["optionalDependencies"][npm_pkg].as_str(),
            Some(version.as_str())
        );
    }

    // Direct dry-run execution via sibling staged/node_modules/@defrex/* symlinks
    let version_out = node_cmd()
        .current_dir(work_tmp.path())
        .arg(wrapper_dir.join("bin/ab.js"))
        .arg("--version")
        .output()
        .expect("run staged ab.js --version");
    assert_ok(&version_out, "staged ab.js --version");
    assert_eq!(
        String::from_utf8_lossy(&version_out.stdout).trim(),
        format!("ab {version}")
    );

    // Realistic isolated node_modules/@defrex/{autobuild,autobuild-<host>} layout
    let isolated_tmp = TempDir::new().expect("isolated node_modules tempdir");
    let scope_dir = isolated_tmp.path().join("node_modules/@defrex");
    copy_dir_recursive(&wrapper_dir, &scope_dir.join("autobuild"));
    copy_dir_recursive(&staged_dir.join(host_subdir), &scope_dir.join(host_subdir));

    let iso_ver = node_cmd()
        .current_dir(isolated_tmp.path())
        .arg(scope_dir.join("autobuild/bin/ab.js"))
        .arg("--version")
        .output()
        .expect("run isolated ab.js --version");
    assert_ok(&iso_ver, "isolated ab.js --version");
    assert_eq!(
        String::from_utf8_lossy(&iso_ver.stdout).trim(),
        format!("ab {version}")
    );

    // Non-zero exit code forwarding matches direct `ab` exit code
    let direct_err = support::sanitized_command(ab_bin())
        .current_dir(isolated_tmp.path())
        .arg("--definitely-invalid-flag")
        .output()
        .expect("direct invalid flag");
    assert!(!direct_err.status.success());

    let wrapped_err = node_cmd()
        .current_dir(isolated_tmp.path())
        .arg(scope_dir.join("autobuild/bin/ab.js"))
        .arg("--definitely-invalid-flag")
        .output()
        .expect("wrapped invalid flag");
    assert_eq!(
        wrapped_err.status.code(),
        direct_err.status.code(),
        "wrapper must forward exact non-zero exit code"
    );

    // Strict CI mode: fails when only 1 target is provided
    let strict_fail_dir = work_tmp.path().join("strict-fail");
    let strict_fail = node_cmd()
        .current_dir(work_tmp.path())
        .arg(&stage_script)
        .args(["--version", &version])
        .arg("--host-binary")
        .arg(&host_ab)
        .arg("--out-dir")
        .arg(&strict_fail_dir)
        .output()
        .expect("strict mode missing targets");
    assert!(!strict_fail.status.success());
    let fail_stderr = String::from_utf8_lossy(&strict_fail.stderr);
    for (target, _, _, _, _) in PLATFORM_TARGETS {
        if target != host_target {
            assert!(
                fail_stderr.contains(target),
                "strict mode error should list missing target {target}; stderr: {fail_stderr}"
            );
        }
    }

    // Strict CI mode: fails when any companion is missing, naming each
    // missing (companion, target) pair. Each companion goes missing for a
    // different target: ab-tickets-github for PLATFORM_TARGETS[1],
    // ab-tickets-linear for PLATFORM_TARGETS[2] and ab-forge-github for
    // PLATFORM_TARGETS[3].
    let artifacts_dir = work_tmp.path().join("artifacts");
    for (target, _, _, _, _) in PLATFORM_TARGETS {
        let dir = artifacts_dir.join(target);
        fs::create_dir_all(&dir).expect("create artifact target dir");
        support::copy_exec(&ab_bin(), &dir.join("ab"));
        for companion in COMPANIONS {
            write_stub_companion(&dir.join(companion), companion);
        }
    }
    let missing_pairs: Vec<(&str, &str)> = COMPANIONS
        .iter()
        .enumerate()
        .map(|(i, companion)| (*companion, PLATFORM_TARGETS[i + 1].0))
        .collect();

    // One missing companion at a time: strict mode fails and names that pair.
    for &(companion, missing_target) in &missing_pairs {
        let companion_path = artifacts_dir.join(missing_target).join(companion);
        fs::remove_file(&companion_path).expect("remove stub companion");
        let no_companion = node_cmd()
            .current_dir(work_tmp.path())
            .arg(&stage_script)
            .args(["--version", &version])
            .arg("--artifacts-dir")
            .arg(&artifacts_dir)
            .arg("--out-dir")
            .arg(work_tmp.path().join(format!("strict-no-{companion}")))
            .output()
            .expect("strict mode missing companion");
        assert!(
            !no_companion.status.success(),
            "strict mode must fail when {companion} is missing for {missing_target}"
        );
        let stderr = String::from_utf8_lossy(&no_companion.stderr);
        assert!(
            stderr.contains(companion) && stderr.contains(missing_target),
            "strict mode must name the target missing its companion; stderr: {stderr}"
        );
        assert!(
            stderr.contains(&format!("{companion} ({missing_target})")),
            "strict mode must name the missing ({companion}, {missing_target}) pair; stderr: {stderr}"
        );
        write_stub_companion(&companion_path, companion);
    }

    // Every companion missing (each for its own target): strict mode names every pair.
    for &(companion, missing_target) in &missing_pairs {
        fs::remove_file(artifacts_dir.join(missing_target).join(companion))
            .expect("remove stub companion");
    }
    let no_companions = node_cmd()
        .current_dir(work_tmp.path())
        .arg(&stage_script)
        .args(["--version", &version])
        .arg("--artifacts-dir")
        .arg(&artifacts_dir)
        .arg("--out-dir")
        .arg(work_tmp.path().join("strict-no-companion"))
        .output()
        .expect("strict mode missing companions");
    assert!(!no_companions.status.success());
    let stderr = String::from_utf8_lossy(&no_companions.stderr);
    for &(companion, missing_target) in &missing_pairs {
        assert!(
            stderr.contains(&format!("{companion} ({missing_target})")),
            "strict mode must name the missing ({companion}, {missing_target}) pair; stderr: {stderr}"
        );
    }
    assert!(
        stderr.contains(
            "Place ab-tickets-github, ab-tickets-linear, ab-forge-github in the same directory as each ab binary"
        ),
        "strict mode must list every companion to place; stderr: {stderr}"
    );

    // Dry-run stages placeholder companions (and marks those packages private)
    let dry_no_companion = work_tmp.path().join("dry-no-companion");
    let dry = node_cmd()
        .current_dir(work_tmp.path())
        .arg(&stage_script)
        .args(["--version", &version, "--dry-run"])
        .arg("--artifacts-dir")
        .arg(&artifacts_dir)
        .arg("--out-dir")
        .arg(&dry_no_companion)
        .output()
        .expect("dry-run missing companion");
    assert_ok(&dry, "dry-run missing companion");
    for (target, _, subdir, _, _) in PLATFORM_TARGETS {
        let pkg_dir = dry_no_companion.join(subdir);
        for companion in COMPANIONS {
            let companion_path = pkg_dir.join("bin").join(companion);
            assert_executable(&companion_path);
            let placeholder = fs::read_to_string(&companion_path)
                .map(|c| c.contains("placeholder"))
                .unwrap_or(false);
            assert_eq!(
                placeholder,
                missing_pairs.contains(&(companion, target)),
                "{companion} for {target}"
            );
        }
        let pkg: JsonValue =
            serde_json::from_str(&fs::read_to_string(pkg_dir.join("package.json")).unwrap())
                .unwrap();
        assert_eq!(
            pkg.get("private").is_some(),
            missing_pairs.iter().any(|&(_, t)| t == target),
            "{target}"
        );
    }

    // Strict CI mode: succeeds when all 4 targets (with companions) are provided
    for &(companion, missing_target) in &missing_pairs {
        write_stub_companion(
            &artifacts_dir.join(missing_target).join(companion),
            companion,
        );
    }
    let strict_ok_dir = work_tmp.path().join("strict-ok");
    let strict_ok = node_cmd()
        .current_dir(work_tmp.path())
        .arg(&stage_script)
        .args(["--version", &version])
        .arg("--artifacts-dir")
        .arg(&artifacts_dir)
        .arg("--out-dir")
        .arg(&strict_ok_dir)
        .output()
        .expect("strict mode all 4 targets");
    assert_ok(&strict_ok, "strict mode all 4 targets");
    assert!(
        !strict_ok_dir.join("node_modules").exists(),
        "strict mode must NOT create <out-dir>/node_modules"
    );
    for (_, _, subdir, _, _) in PLATFORM_TARGETS {
        let pkg: JsonValue = serde_json::from_str(
            &fs::read_to_string(strict_ok_dir.join(subdir).join("package.json"))
                .expect("read strict platform pkg"),
        )
        .expect("parse strict platform pkg");
        assert!(
            pkg.get("private").is_none(),
            "strict mode must NOT set private: true on {subdir}"
        );
        for companion in COMPANIONS {
            assert_mode_0755(&strict_ok_dir.join(subdir).join("bin").join(companion));
        }
        assert_mode_0755(&strict_ok_dir.join(subdir).join("bin/ab"));
    }

    // Invalid semver rejection
    for bad_ver in [
        "v2.0.0-alpha.1",
        "2.0",
        "2.0.0-",
        "2.0.0+build.1",
        "invalid",
    ] {
        let bad = node_cmd()
            .arg(&stage_script)
            .args(["--version", bad_ver, "--dry-run", "--out-dir"])
            .arg(work_tmp.path().join("bad-ver"))
            .output()
            .expect("run stage with invalid semver");
        assert!(
            !bad.status.success(),
            "stage-npm-packages.mjs should reject invalid semver '{bad_ver}'"
        );
    }

    // npm pack --dry-run checks (only skipped if npm is absent from PATH)
    if has_npm() {
        let npm_cache = work_tmp.path().join("npm-cache");
        for (pkg_path, expected_files) in [
            (
                strict_ok_dir.join("autobuild"),
                vec!["bin/ab.js", "LICENSE", "README.md", "package.json"],
            ),
            (
                strict_ok_dir.join(host_subdir),
                vec![
                    "bin/ab",
                    "bin/ab-tickets-github",
                    "bin/ab-tickets-linear",
                    "bin/ab-forge-github",
                    "LICENSE",
                    "README.md",
                    "package.json",
                ],
            ),
            (
                staged_dir.join("autobuild"),
                vec!["bin/ab.js", "LICENSE", "README.md", "package.json"],
            ),
        ] {
            let pack = Command::new("npm")
                .args(["pack", "--dry-run", "--cache"])
                .arg(&npm_cache)
                .arg(&pkg_path)
                .env("npm_config_update_notifier", "false")
                .env("npm_config_fund", "false")
                .output()
                .expect("npm pack --dry-run");
            assert_ok(&pack, &format!("npm pack --dry-run {}", pkg_path.display()));
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&pack.stdout),
                String::from_utf8_lossy(&pack.stderr)
            );
            for expected in expected_files {
                assert!(
                    combined.contains(expected),
                    "npm pack output for {} missing {expected}:\n{combined}",
                    pkg_path.display()
                );
            }
            assert!(
                !combined.contains("node_modules"),
                "npm pack output for {} must never include node_modules:\n{combined}",
                pkg_path.display()
            );
        }
    }

    // Confirm host package name was exercised
    let _ = host_pkg;
}

#[test]
fn wrapper_forwards_sigterm_deterministically() {
    let root = repo_root();
    let (_, _, host_subdir) = host_platform_entry();

    let tmp = TempDir::new().expect("signal test tempdir");
    let scope_dir = tmp.path().join("node_modules/@defrex");
    let wrapper_bin_dir = scope_dir.join("autobuild/bin");
    let host_bin_dir = scope_dir.join(host_subdir).join("bin");
    fs::create_dir_all(&wrapper_bin_dir).expect("create wrapper bin dir");
    fs::create_dir_all(&host_bin_dir).expect("create host bin dir");

    fs::copy(
        root.join("npm/autobuild/bin/ab.js"),
        wrapper_bin_dir.join("ab.js"),
    )
    .expect("copy ab.js");
    fs::set_permissions(
        wrapper_bin_dir.join("ab.js"),
        fs::Permissions::from_mode(0o755),
    )
    .expect("chmod ab.js");

    let stub_path = host_bin_dir.join("ab");
    support::write_exec(
        &stub_path,
        "#!/bin/sh\ntrap 'echo forwarded; exit 42' TERM\necho ready\nwhile :; do sleep 0.1; done\n",
    );

    let mut child = node_cmd()
        .current_dir(tmp.path())
        .arg(wrapper_bin_dir.join("ab.js"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn wrapper");

    let child_pid = child.id();
    let stdout = child.stdout.take().expect("take stdout");
    let (ready_tx, ready_rx) = mpsc::channel();
    let (rest_tx, rest_rx) = mpsc::channel();

    let reader_handle = thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut first_line = String::new();
        let _ = reader.read_line(&mut first_line);
        let _ = ready_tx.send(first_line);
        let mut rest = String::new();
        let _ = reader.read_to_string(&mut rest);
        let _ = rest_tx.send(rest);
    });

    let first_line = match ready_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(line) => line,
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            panic!("timed out waiting for signal stub to print 'ready'");
        }
    };
    assert_eq!(first_line.trim(), "ready");

    // Send SIGTERM to the Node wrapper process
    let kill_status = Command::new("kill")
        .args(["-TERM", &child_pid.to_string()])
        .status()
        .expect("invoke kill -TERM");
    assert!(kill_status.success(), "kill -TERM failed");

    // Hard timeout waiting for wrapper to forward SIGTERM and exit with 42
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("timed out waiting for wrapper to exit after SIGTERM");
        }
        thread::sleep(Duration::from_millis(25));
    };

    let rest_stdout = rest_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("receive remaining stdout");
    let _ = reader_handle.join();

    assert!(
        rest_stdout.contains("forwarded"),
        "expected stub to receive forwarded SIGTERM; got stdout: {rest_stdout:?}"
    );
    assert_eq!(
        status.code(),
        Some(42),
        "expected wrapper to exit with child trap exit code 42"
    );
}

#[test]
fn wrapper_reports_missing_package_and_unsupported_platform() {
    let root = repo_root();
    let (_, host_pkg, _) = host_platform_entry();

    // Missing platform package in completely isolated tempdir with no node_modules
    let missing_tmp = TempDir::new().expect("missing pkg tempdir");
    let isolated_ab = missing_tmp.path().join("ab.js");
    fs::copy(root.join("npm/autobuild/bin/ab.js"), &isolated_ab).expect("copy ab.js");

    let missing_out = node_cmd()
        .current_dir(missing_tmp.path())
        .arg(&isolated_ab)
        .arg("--version")
        .output()
        .expect("run ab.js without platform package");
    assert!(!missing_out.status.success());
    let missing_stderr = String::from_utf8_lossy(&missing_out.stderr);
    assert!(
        missing_stderr.contains(host_pkg),
        "stderr should name missing package {host_pkg}: {missing_stderr}"
    );
    assert!(
        missing_stderr.contains("--no-optional"),
        "stderr should explain --no-optional cause: {missing_stderr}"
    );

    // Unsupported platform via require() override in fresh tempdir
    let unsup_tmp = TempDir::new().expect("unsupported platform tempdir");
    let unsup_ab = unsup_tmp.path().join("ab.js");
    fs::copy(root.join("npm/autobuild/bin/ab.js"), &unsup_ab).expect("copy ab.js");

    let unsup_out = node_cmd()
        .current_dir(unsup_tmp.path())
        .args([
            "-e",
            "Object.defineProperty(process,'platform',{value:'win32'}); \
             Object.defineProperty(process,'arch',{value:'x64'}); \
             require(process.argv[1]);",
        ])
        .arg(&unsup_ab)
        .output()
        .expect("run ab.js on simulated win32/x64");
    assert!(!unsup_out.status.success());
    let unsup_stderr = String::from_utf8_lossy(&unsup_out.stderr);
    for supported in ["darwin-arm64", "darwin-x64", "linux-x64", "linux-arm64"] {
        assert!(
            unsup_stderr.contains(supported),
            "unsupported platform stderr should list {supported}: {unsup_stderr}"
        );
    }
    assert!(
        unsup_stderr.contains("https://github.com/defrex/autobuild/releases"),
        "unsupported platform stderr should include GitHub Releases URL: {unsup_stderr}"
    );
}

#[test]
fn release_script_verify_tag_and_print_version() {
    let root = repo_root();
    let release_script = root.join("scripts/release.mjs");
    let version = cargo_package_version();
    let tag = format!("v{version}");

    // --print-version matches Cargo.toml
    let print_out = node_cmd()
        .arg(&release_script)
        .arg("--print-version")
        .arg("--repo-dir")
        .arg(&root)
        .output()
        .expect("release.mjs --print-version");
    assert_ok(&print_out, "release.mjs --print-version");
    assert_eq!(String::from_utf8_lossy(&print_out.stdout).trim(), version);

    // --verify-tag passes on real repo for dynamic Cargo.toml version
    let ok_out = node_cmd()
        .arg(&release_script)
        .args(["--verify-tag", &tag, "--repo-dir"])
        .arg(&root)
        .output()
        .expect("release.mjs --verify-tag valid");
    assert_ok(&ok_out, "release.mjs --verify-tag valid");

    // Fails on mismatched tag
    let mismatch_out = node_cmd()
        .arg(&release_script)
        .args(["--verify-tag", "v9.9.9", "--repo-dir"])
        .arg(&root)
        .output()
        .expect("release.mjs --verify-tag mismatch");
    assert!(!mismatch_out.status.success());

    // Fails on missing leading 'v'
    let no_v_out = node_cmd()
        .arg(&release_script)
        .args(["--verify-tag", &version, "--repo-dir"])
        .arg(&root)
        .output()
        .expect("release.mjs --verify-tag missing v");
    assert!(!no_v_out.status.success());

    // Fails when npm/autobuild/package.json drifts from Cargo.toml
    let drift_repo = create_isolated_release_repo("2.0.0-alpha.1");
    let pkg_path = drift_repo.path().join("npm/autobuild/package.json");
    let mut pkg: JsonValue =
        serde_json::from_str(&fs::read_to_string(&pkg_path).expect("read pkg")).expect("parse pkg");
    pkg["optionalDependencies"]["@defrex/autobuild-linux-x64"] = JsonValue::from("2.0.0-alpha.99");
    fs::write(
        &pkg_path,
        format!("{}\n", serde_json::to_string_pretty(&pkg).unwrap()),
    )
    .expect("write drifted pkg");

    let drift_out = node_cmd()
        .arg(&release_script)
        .args(["--verify-tag", "v2.0.0-alpha.1", "--repo-dir"])
        .arg(drift_repo.path())
        .output()
        .expect("release.mjs --verify-tag drift");
    assert!(!drift_out.status.success());
    let drift_stderr = String::from_utf8_lossy(&drift_out.stderr);
    assert!(
        drift_stderr.contains("@defrex/autobuild-linux-x64"),
        "drift error should name drifted dependency: {drift_stderr}"
    );
}

#[test]
fn release_script_dry_run_guards_and_full_cut() {
    let release_script = repo_root().join("scripts/release.mjs");
    let tmp = create_isolated_release_repo("2.0.0-alpha.1");
    let repo = tmp.path();

    let head_before = String::from_utf8_lossy(
        &isolated_git(repo)
            .args(["rev-parse", "HEAD"])
            .output()
            .expect("rev-parse HEAD")
            .stdout,
    )
    .trim()
    .to_string();

    // 1. --dry-run succeeds without mutating repo
    let dry_out = isolated_node_for_git(repo)
        .arg(&release_script)
        .args(["2.0.0-alpha.2", "--dry-run", "--repo-dir"])
        .arg(repo)
        .output()
        .expect("release.mjs --dry-run");
    assert_ok(&dry_out, "release.mjs --dry-run");
    let dry_stdout = String::from_utf8_lossy(&dry_out.stdout);
    assert!(
        dry_stdout.contains("git push --atomic origin main v2.0.0-alpha.2"),
        "dry-run output should show exact atomic push command: {dry_stdout}"
    );
    let head_after_dry = String::from_utf8_lossy(
        &isolated_git(repo)
            .args(["rev-parse", "HEAD"])
            .output()
            .expect("rev-parse HEAD")
            .stdout,
    )
    .trim()
    .to_string();
    assert_eq!(head_before, head_after_dry);
    let tags_after_dry = String::from_utf8_lossy(
        &isolated_git(repo)
            .args(["tag", "--list"])
            .output()
            .expect("git tag --list")
            .stdout,
    )
    .trim()
    .to_string();
    assert!(tags_after_dry.is_empty());

    // 2. Rejects invalid semver
    for bad in ["v2.0.0-alpha.2", "2.0", "2.0.0-", "2.0.0+build.1", "abc"] {
        let out = isolated_node_for_git(repo)
            .arg(&release_script)
            .args([bad, "--dry-run", "--repo-dir"])
            .arg(repo)
            .output()
            .expect("release.mjs invalid semver");
        assert!(
            !out.status.success(),
            "release.mjs must reject invalid semver '{bad}'"
        );
    }

    // 3. Rejects dirty working tree
    fs::write(repo.join("untracked.txt"), "dirty\n").expect("write dirty file");
    let dirty_out = isolated_node_for_git(repo)
        .arg(&release_script)
        .args(["2.0.0-alpha.2", "--dry-run", "--repo-dir"])
        .arg(repo)
        .output()
        .expect("release.mjs dirty tree");
    assert!(!dirty_out.status.success());
    fs::remove_file(repo.join("untracked.txt")).expect("remove dirty file");

    // 4. Rejects wrong branch
    assert_ok(
        &isolated_git(repo)
            .args(["checkout", "-b", "ab/other"])
            .output()
            .expect("checkout ab/other"),
        "checkout ab/other",
    );
    let branch_out = isolated_node_for_git(repo)
        .arg(&release_script)
        .args(["2.0.0-alpha.2", "--dry-run", "--repo-dir"])
        .arg(repo)
        .output()
        .expect("release.mjs wrong branch");
    assert!(!branch_out.status.success());
    assert_ok(
        &isolated_git(repo)
            .args(["checkout", "main"])
            .output()
            .expect("checkout main"),
        "checkout main",
    );

    // 5. Full non-dry-run cut (no --push)
    let cut_out = isolated_node_for_git(repo)
        .arg(&release_script)
        .args(["2.0.0-alpha.2", "--repo-dir"])
        .arg(repo)
        .output()
        .expect("release.mjs cut 2.0.0-alpha.2");
    assert_ok(&cut_out, "release.mjs cut 2.0.0-alpha.2");
    let cut_stdout = String::from_utf8_lossy(&cut_out.stdout);
    assert!(
        cut_stdout.contains("git push --atomic origin main v2.0.0-alpha.2"),
        "cut output should show atomic push command: {cut_stdout}"
    );

    // Verify Cargo.toml [package].version updated while non-[package] sentinel stayed untouched
    let cargo: toml::Value =
        toml::from_str(&fs::read_to_string(repo.join("Cargo.toml")).expect("read Cargo.toml"))
            .expect("parse Cargo.toml");
    assert_eq!(cargo["package"]["version"].as_str(), Some("2.0.0-alpha.2"));
    assert_eq!(
        cargo["package"]["metadata"]["sentinel"]["version"].as_str(),
        Some("9.9.9"),
        "section-aware Cargo.toml edit must not modify non-[package] version fields"
    );

    // Verify Cargo.lock updated
    let lock_raw = fs::read_to_string(repo.join("Cargo.lock")).expect("read Cargo.lock");
    assert!(
        lock_raw.contains("version = \"2.0.0-alpha.2\""),
        "Cargo.lock should be updated to 2.0.0-alpha.2"
    );

    // Verify npm/autobuild/package.json synced
    let pkg: JsonValue = serde_json::from_str(
        &fs::read_to_string(repo.join("npm/autobuild/package.json")).expect("read pkg"),
    )
    .expect("parse pkg");
    assert_eq!(pkg["version"].as_str(), Some("2.0.0-alpha.2"));
    for (_, npm_pkg, _, _, _) in PLATFORM_TARGETS {
        assert_eq!(
            pkg["optionalDependencies"][npm_pkg].as_str(),
            Some("2.0.0-alpha.2")
        );
    }

    // Verify commit message, annotated tag, clean tree, and --verify-tag
    let commit_msg = String::from_utf8_lossy(
        &isolated_git(repo)
            .args(["log", "-1", "--pretty=%s"])
            .output()
            .expect("git log")
            .stdout,
    )
    .trim()
    .to_string();
    assert_eq!(commit_msg, "release: v2.0.0-alpha.2");

    let tag_type = String::from_utf8_lossy(
        &isolated_git(repo)
            .args(["cat-file", "-t", "v2.0.0-alpha.2"])
            .output()
            .expect("git cat-file -t")
            .stdout,
    )
    .trim()
    .to_string();
    assert_eq!(tag_type, "tag", "expected annotated git tag");

    let status_clean = String::from_utf8_lossy(
        &isolated_git(repo)
            .args(["status", "--porcelain"])
            .output()
            .expect("git status")
            .stdout,
    )
    .to_string();
    assert!(
        status_clean.trim().is_empty(),
        "repo should be clean after cut: {status_clean}"
    );

    let verify_after = isolated_node_for_git(repo)
        .arg(&release_script)
        .args(["--verify-tag", "v2.0.0-alpha.2", "--repo-dir"])
        .arg(repo)
        .output()
        .expect("verify-tag after cut");
    assert_ok(&verify_after, "verify-tag after cut");

    // 6. Rejects existing tag collision
    let dup_tag = isolated_node_for_git(repo)
        .arg(&release_script)
        .args(["2.0.0-alpha.2", "--dry-run", "--repo-dir"])
        .arg(repo)
        .output()
        .expect("release.mjs duplicate tag");
    assert!(!dup_tag.status.success());

    // 7. No-diff initial cut skips empty commit and still creates annotated tag
    let nodiff_tmp = create_isolated_release_repo("2.0.0-alpha.1");
    let nodiff_repo = nodiff_tmp.path();
    let nodiff_head_before = String::from_utf8_lossy(
        &isolated_git(nodiff_repo)
            .args(["rev-parse", "HEAD"])
            .output()
            .expect("rev-parse HEAD")
            .stdout,
    )
    .trim()
    .to_string();
    let nodiff_out = isolated_node_for_git(nodiff_repo)
        .arg(&release_script)
        .args(["2.0.0-alpha.1", "--repo-dir"])
        .arg(nodiff_repo)
        .output()
        .expect("no-diff cut");
    assert_ok(&nodiff_out, "no-diff cut");
    let nodiff_head_after = String::from_utf8_lossy(
        &isolated_git(nodiff_repo)
            .args(["rev-parse", "HEAD"])
            .output()
            .expect("rev-parse HEAD")
            .stdout,
    )
    .trim()
    .to_string();
    assert_eq!(
        nodiff_head_before, nodiff_head_after,
        "no-diff cut should skip empty commit"
    );
    let nodiff_tag_type = String::from_utf8_lossy(
        &isolated_git(nodiff_repo)
            .args(["cat-file", "-t", "v2.0.0-alpha.1"])
            .output()
            .expect("cat-file -t")
            .stdout,
    )
    .trim()
    .to_string();
    assert_eq!(nodiff_tag_type, "tag");
}

#[test]
fn release_script_notes_file_previous_tag_and_render_notes() {
    let release_script = repo_root().join("scripts/release.mjs");
    let tmp = create_isolated_release_repo("2.0.0-beta.1");
    let repo = tmp.path();

    // Seed an earlier major tag (v1.24.0) and a beta.1 tag on the initial commit.
    assert_ok(
        &isolated_git(repo)
            .args(["tag", "-a", "v1.24.0", "-m", "Release v1.24.0"])
            .output()
            .expect("tag v1.24.0"),
        "tag v1.24.0",
    );
    assert_ok(
        &isolated_git(repo)
            .args(["tag", "-a", "v2.0.0-beta.1", "-m", "Release v2.0.0-beta.1"])
            .output()
            .expect("tag v2.0.0-beta.1"),
        "tag v2.0.0-beta.1",
    );

    // Add an alpha commit + lightweight alpha tag (mimics GitHub Releases alpha tags),
    // plus repo/docs commits and multiple product commits.
    let commit_file = |name: &str, content: &str, msg: &str| {
        fs::write(repo.join(name), content).expect("write commit file");
        assert_ok(
            &isolated_git(repo)
                .args(["add", name])
                .output()
                .expect("git add"),
            "git add",
        );
        assert_ok(
            &isolated_git(repo)
                .args(["commit", "-m", msg])
                .output()
                .expect("git commit"),
            "git commit",
        );
    };

    commit_file(
        "a.txt",
        "1\n",
        "Product: live agent stream summaries (#101)",
    );
    assert_ok(
        &isolated_git(repo)
            .args(["tag", "v2.0.0-alpha.1"])
            .output()
            .expect("lightweight tag v2.0.0-alpha.1"),
        "tag v2.0.0-alpha.1",
    );
    commit_file("b.txt", "2\n", "Repo: tweak internal runner config");
    commit_file("c.txt", "3\n", "docs: update design notes");
    commit_file("d.txt", "4\n", "Product: add ab doctor diagnostics (#102)");
    commit_file(
        "e.txt",
        "5\n",
        "Product: portable ab ticket export and import (#103)",
    );
    commit_file(
        "f.txt",
        "6\n",
        "Product: custom runner adapter contract (#104)",
    );

    // 1. --previous-tag is track-aware and major-scoped
    let prev_beta = isolated_node_for_git(repo)
        .arg(&release_script)
        .args(["--previous-tag", "2.0.0-beta.2", "--repo-dir"])
        .arg(repo)
        .output()
        .expect("--previous-tag beta.2");
    assert_ok(&prev_beta, "--previous-tag beta.2");
    assert_eq!(
        String::from_utf8_lossy(&prev_beta.stdout).trim(),
        "v2.0.0-beta.1",
        "beta track should compare against previous beta, skipping alpha tags"
    );

    let prev_alpha = isolated_node_for_git(repo)
        .arg(&release_script)
        .args(["--previous-tag", "2.0.0-alpha.2", "--repo-dir"])
        .arg(repo)
        .output()
        .expect("--previous-tag alpha.2");
    assert_ok(&prev_alpha, "--previous-tag alpha.2");
    assert_eq!(
        String::from_utf8_lossy(&prev_alpha.stdout).trim(),
        "v2.0.0-alpha.1"
    );

    let prev_stable = isolated_node_for_git(repo)
        .arg(&release_script)
        .args(["--previous-tag", "2.0.0", "--repo-dir"])
        .arg(repo)
        .output()
        .expect("--previous-tag 2.0.0");
    assert_ok(&prev_stable, "--previous-tag 2.0.0");
    assert_eq!(
        String::from_utf8_lossy(&prev_stable.stdout).trim(),
        "",
        "first 2.0 stable release should not compare against v1.24.0"
    );

    // 2. Empty and missing --notes-file are rejected
    let notes_dir = TempDir::new().expect("notes tempdir");
    let empty_notes = notes_dir.path().join("empty.md");
    fs::write(&empty_notes, "   \n\n").expect("write empty notes");
    let empty_out = isolated_node_for_git(repo)
        .arg(&release_script)
        .args(["2.0.0-beta.2", "--dry-run", "--notes-file"])
        .arg(&empty_notes)
        .arg("--repo-dir")
        .arg(repo)
        .output()
        .expect("empty --notes-file");
    assert!(!empty_out.status.success(), "empty --notes-file must fail");

    let missing_out = isolated_node_for_git(repo)
        .arg(&release_script)
        .args(["2.0.0-beta.2", "--dry-run", "--notes-file"])
        .arg(notes_dir.path().join("missing.md"))
        .arg("--repo-dir")
        .arg(repo)
        .output()
        .expect("missing --notes-file");
    assert!(
        !missing_out.status.success(),
        "missing --notes-file must fail"
    );

    // 3. Curated notes stored in annotated tag and rendered with compare footer
    let curated_path = notes_dir.path().join("beta2.md");
    let curated_text = "# Highlights\n\n## Mission Control\n\nMission Control now summarizes live agent tool calls as they happen.\n\n### Setup\n\nSetup is cleaner too: `ab doctor` diagnoses repo issues and tickets can move across repos with `ab ticket export` and `ab ticket import`.";
    fs::write(&curated_path, format!("{curated_text}\n")).expect("write curated notes");

    let dry_out = isolated_node_for_git(repo)
        .arg(&release_script)
        .args(["2.0.0-beta.2", "--dry-run", "--notes-file"])
        .arg(&curated_path)
        .arg("--repo-dir")
        .arg(repo)
        .output()
        .expect("dry-run with --notes-file");
    assert_ok(&dry_out, "dry-run with --notes-file");
    let dry_stdout = String::from_utf8_lossy(&dry_out.stdout);
    assert!(dry_stdout.contains("git tag -a v2.0.0-beta.2 --cleanup=verbatim -F "));
    assert!(dry_stdout.contains(curated_text));

    let cut_out = isolated_node_for_git(repo)
        .arg(&release_script)
        .args(["2.0.0-beta.2", "--notes-file"])
        .arg(&curated_path)
        .arg("--repo-dir")
        .arg(repo)
        .output()
        .expect("cut 2.0.0-beta.2 with --notes-file");
    assert_ok(&cut_out, "cut 2.0.0-beta.2 with --notes-file");

    let tag = isolated_git(repo)
        .args([
            "for-each-ref",
            "--format=%(contents)",
            "refs/tags/v2.0.0-beta.2",
        ])
        .output()
        .expect("read annotated tag contents");
    assert_ok(&tag, "read annotated tag contents");
    // for-each-ref adds a record newline after the notes file's final newline.
    assert_eq!(
        String::from_utf8_lossy(&tag.stdout),
        format!("{curated_text}\n\n")
    );

    let rendered = isolated_node_for_git(repo)
        .arg(&release_script)
        .args(["--render-notes", "v2.0.0-beta.2", "--repo-dir"])
        .arg(repo)
        .output()
        .expect("--render-notes v2.0.0-beta.2");
    assert_ok(&rendered, "--render-notes v2.0.0-beta.2");
    let rendered_str = String::from_utf8_lossy(&rendered.stdout);
    assert_eq!(
        rendered_str,
        format!(
            "{curated_text}\n\n[Full changelog](https://github.com/defrex/autobuild/compare/v2.0.0-beta.1...v2.0.0-beta.2)\n"
        )
    );

    // 4. Curated notes that already include a compare link are not duplicated
    let custom_link_path = notes_dir.path().join("beta3.md");
    let custom_link_text = "Faster startup and cleaner status output.\n\nSee [every change](https://github.com/defrex/autobuild/compare/v2.0.0-beta.2...v2.0.0-beta.3).";
    fs::write(&custom_link_path, format!("{custom_link_text}\n")).expect("write custom link notes");
    let cut_beta3 = isolated_node_for_git(repo)
        .arg(&release_script)
        .args(["2.0.0-beta.3", "--notes-file"])
        .arg(&custom_link_path)
        .arg("--repo-dir")
        .arg(repo)
        .output()
        .expect("cut 2.0.0-beta.3");
    assert_ok(&cut_beta3, "cut 2.0.0-beta.3");
    let rendered_beta3 = isolated_node_for_git(repo)
        .arg(&release_script)
        .args(["--render-notes", "v2.0.0-beta.3", "--repo-dir"])
        .arg(repo)
        .output()
        .expect("--render-notes v2.0.0-beta.3");
    assert_ok(&rendered_beta3, "--render-notes v2.0.0-beta.3");
    assert_eq!(
        String::from_utf8_lossy(&rendered_beta3.stdout),
        format!("{custom_link_text}\n")
    );

    // 5. Fallback for automated alpha releases (untagged --target + --prev-tag):
    // single product commit renders as clean prose without bullets or install commands,
    // and multi-commit fallback caps highlights and excludes Repo:/docs: commits.
    let single_alpha_commit = String::from_utf8_lossy(
        &isolated_git(repo)
            .args(["rev-parse", "v2.0.0-alpha.1"])
            .output()
            .expect("rev-parse alpha.1")
            .stdout,
    )
    .trim()
    .to_string();
    let rendered_single_alpha = isolated_node_for_git(repo)
        .arg(&release_script)
        .args([
            "--render-notes",
            "v2.0.0-alpha.1",
            "--prev-tag",
            "v2.0.0-beta.1",
            "--target",
            &single_alpha_commit,
            "--repo-dir",
        ])
        .arg(repo)
        .output()
        .expect("--render-notes single alpha");
    assert_ok(&rendered_single_alpha, "--render-notes single alpha");
    assert_eq!(
        String::from_utf8_lossy(&rendered_single_alpha.stdout),
        "Live agent stream summaries.\n\n[Full changelog](https://github.com/defrex/autobuild/compare/v2.0.0-beta.1...v2.0.0-alpha.1)\n"
    );

    // Multi-commit fallback: 4 product commits since beta.1 (plus Repo:/docs: filtered out)
    // should cap at 3 highlights + "plus 1 more change" and omit Repo:/docs: entries.
    let rendered_multi_alpha = isolated_node_for_git(repo)
        .arg(&release_script)
        .args([
            "--render-notes",
            "v2.0.0-alpha.2",
            "--prev-tag",
            "v2.0.0-beta.1",
            "--target",
            "HEAD",
            "--repo-dir",
        ])
        .arg(repo)
        .output()
        .expect("--render-notes multi alpha");
    assert_ok(&rendered_multi_alpha, "--render-notes multi alpha");
    let multi_str = String::from_utf8_lossy(&rendered_multi_alpha.stdout);
    assert!(
        multi_str.contains("plus 1 more change in the full changelog"),
        "expected capped highlights summary: {multi_str}"
    );
    assert!(
        !multi_str.contains("tweak internal runner config") && !multi_str.contains("design notes"),
        "Repo:/docs: commits must be excluded from user-facing fallback notes: {multi_str}"
    );
    assert!(
        multi_str.contains(
            "[Full changelog](https://github.com/defrex/autobuild/compare/v2.0.0-beta.1...v2.0.0-alpha.2)"
        ),
        "missing compare link: {multi_str}"
    );
    assert!(
        !multi_str.contains("Install via") && !multi_str.contains("SHA256SUMS"),
        "fallback notes must not include install boilerplate: {multi_str}"
    );
}

#[test]
fn release_tarball_round_trip_includes_companion() {
    // Run the workflow's own "Package release tarball" block against a fake
    // `target/<triple>/release` holding `ab` and a stub companion.
    let wf = fs::read_to_string(repo_root().join(".github/workflows/release.yml"))
        .expect("read release.yml");
    let script = workflow_run_block(&wf, "Package release tarball");
    assert!(
        script.contains("ab ab-tickets-github ab-tickets-linear ab-forge-github"),
        "{script}"
    );

    let work = TempDir::new().expect("work tempdir");
    let target = "x86_64-unknown-linux-musl";
    let version = "9.9.9-test.1";
    let release_dir = work.path().join("target").join(target).join("release");
    bin_dir_with_companion(&release_dir);
    // Builds leave group/other-writable or restrictive modes; packaging normalizes them.
    fs::set_permissions(release_dir.join("ab"), fs::Permissions::from_mode(0o775)).unwrap();
    for companion in COMPANIONS {
        fs::set_permissions(
            release_dir.join(companion),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
    }

    let out = Command::new("bash")
        .arg("-c")
        .arg(&script)
        .current_dir(work.path())
        .env("VERSION", version)
        .env("TARGET", target)
        .output()
        .expect("run packaging block");
    assert_ok(&out, "release.yml Package release tarball");

    let tarball = work
        .path()
        .join("dist")
        .join(format!("autobuild-v{version}-{target}.tar.gz"));
    assert!(tarball.is_file());

    let listing = Command::new("tar")
        .arg("-tzf")
        .arg(&tarball)
        .output()
        .expect("list tarball");
    assert_ok(&listing, "tar -tzf");
    let mut names: Vec<String> = String::from_utf8_lossy(&listing.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            "ab",
            "ab-forge-github",
            "ab-tickets-github",
            "ab-tickets-linear"
        ]
    );

    // Extract the way the npm job does, into a fresh directory.
    let extract = work.path().join("extracted");
    fs::create_dir_all(&extract).unwrap();
    let out = Command::new("tar")
        .arg("-xzf")
        .arg(&tarball)
        .arg("-C")
        .arg(&extract)
        .arg("ab")
        .args(COMPANIONS)
        .output()
        .expect("extract tarball");
    assert_ok(&out, "tar -xzf");
    assert_mode_0755(&extract.join("ab"));
    for name in COMPANIONS {
        assert_mode_0755(&extract.join(name));
    }
    let ab_out = support::sanitized_command(extract.join("ab"))
        .arg("--version")
        .output()
        .expect("run extracted ab");
    assert_ok(&ab_out, "extracted ab --version");
    assert!(String::from_utf8_lossy(&ab_out.stdout).starts_with("ab "));
    for companion in COMPANIONS {
        let companion_out = Command::new(extract.join(companion))
            .arg("--version")
            .output()
            .expect("run extracted companion");
        assert_ok(&companion_out, &format!("extracted {companion} --version"));
        assert_eq!(
            String::from_utf8_lossy(&companion_out.stdout).trim(),
            format!("{companion} 0.0.0-stub")
        );
    }
}

/// A pnpm-shaped install (#1608): two content-addressed wrapper versions, each depending on its
/// own platform package version, with the public `node_modules/@defrex/autobuild` link and the
/// `.bin/ab` shim pointing at version 1.
struct PnpmFixture {
    _tmp: TempDir,
    root: PathBuf,
    log: PathBuf,
}

impl PnpmFixture {
    fn new(v1_body: &str, v2_body: &str) -> Self {
        let (_, host_pkg, host_subdir) = host_platform_entry();
        let tmp = TempDir::new().expect("pnpm fixture tempdir");
        let root = fs::canonicalize(tmp.path()).unwrap();
        let nm = root.join("node_modules");
        let log = root.join("log");
        fs::create_dir_all(&log).unwrap();
        let src_wrapper = repo_root().join("npm/autobuild/bin/ab.js");
        for (v, body) in [(1, v1_body), (2, v2_body)] {
            let store = nm.join(format!(".pnpm/@defrex+autobuild@{v}/node_modules/@defrex"));
            fs::create_dir_all(store.join("autobuild/bin")).unwrap();
            fs::copy(&src_wrapper, store.join("autobuild/bin/ab.js")).unwrap();
            fs::set_permissions(
                store.join("autobuild/bin/ab.js"),
                fs::Permissions::from_mode(0o755),
            )
            .unwrap();
            let plat = nm.join(format!(
                ".pnpm/@defrex+{host_subdir}@{v}/node_modules/@defrex/{host_subdir}/bin"
            ));
            fs::create_dir_all(&plat).unwrap();
            let body = body
                .replace("@ROOT@", &root.display().to_string())
                .replace("@LOG@", &log.display().to_string())
                .replace("@PKG@", host_pkg);
            support::write_exec(&plat.join("ab"), format!("#!/bin/sh\n{body}\n"));
            std::os::unix::fs::symlink(
                format!("../../../@defrex+{host_subdir}@{v}/node_modules/@defrex/{host_subdir}"),
                store.join(host_subdir),
            )
            .unwrap();
        }
        fs::create_dir_all(nm.join("@defrex")).unwrap();
        std::os::unix::fs::symlink(
            "../.pnpm/@defrex+autobuild@1/node_modules/@defrex/autobuild",
            nm.join("@defrex/autobuild"),
        )
        .unwrap();
        fs::create_dir_all(nm.join(".bin")).unwrap();
        std::os::unix::fs::symlink("../@defrex/autobuild/bin/ab.js", nm.join(".bin/ab")).unwrap();
        Self {
            _tmp: tmp,
            root,
            log,
        }
    }

    fn bin_shim(&self) -> PathBuf {
        self.root.join("node_modules/.bin/ab")
    }

    fn versioned_entry(&self) -> PathBuf {
        self.root
            .join("node_modules/.pnpm/@defrex+autobuild@1/node_modules/@defrex/autobuild/bin/ab.js")
    }

    fn run(&self, entry: &Path) -> Output {
        let mut child = node_cmd()
            .current_dir(&self.root)
            .arg(entry)
            .args(["up", "--no-ui", "two words"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn wrapper");
        let deadline = Instant::now() + Duration::from_secs(30);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                let _ = child.kill();
                panic!("wrapper did not exit");
            }
            thread::sleep(Duration::from_millis(25));
        }
        child.wait_with_output().unwrap()
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.log.join(name)).unwrap_or_default()
    }
}

/// v1: counts its runs, repoints the public wrapper link to version 2 and asks for a restart.
const V1_UPGRADE: &str = "echo run >> @LOG@/v1.runs\n\
    ln -sfn ../.pnpm/@defrex+autobuild@2/node_modules/@defrex/autobuild @ROOT@/node_modules/@defrex/autobuild\n\
    exit 75";
/// v2: records its argv and `AB_*` environment.
const V2_RECORD: &str = "for a in \"$@\"; do echo \"$a\"; done > @LOG@/v2.args\n\
    env | grep '^AB_' | sort > @LOG@/v2.env\n\
    exit 0";

#[test]
fn wrapper_restart_respawns_the_freshly_installed_version() {
    let (_, host_pkg, _) = host_platform_entry();
    // Launched through `.bin/ab` and through the versioned pnpm path (pnpm shim style). Resolving
    // relative to the running ab.js would pick v1 again in the second case.
    for entry in ["bin", "versioned"] {
        let f = PnpmFixture::new(V1_UPGRADE, V2_RECORD);
        let path = if entry == "bin" {
            f.bin_shim()
        } else {
            f.versioned_entry()
        };
        let out = f.run(&path);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{entry}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(f.read("v1.runs").lines().count(), 1, "{entry}");
        assert_eq!(f.read("v2.args"), "up\n--no-ui\ntwo words\n", "{entry}");
        let env = f.read("v2.env");
        let root = f.root.display().to_string();
        for want in [
            "AB_NPM_WRAPPER=1".to_string(),
            "AB_RESTART_COUNT=1".to_string(),
            format!("AB_NPM_WRAPPER_ANCHOR={root}"),
            format!("AB_NPM_WRAPPER_PKG={host_pkg}"),
        ] {
            assert!(
                env.lines().any(|l| l == want),
                "{entry}: missing {want} in {env}"
            );
        }
        assert!(
            env.lines().any(|l| l.starts_with("AB_NPM_WRAPPER_NODE=/")),
            "{entry}: {env}"
        );
    }
}

#[test]
fn wrapper_restart_fails_clearly_when_resolution_fails() {
    let (_, host_pkg, _) = host_platform_entry();
    let f = PnpmFixture::new(
        "echo run >> @LOG@/v1.runs\nrm @ROOT@/node_modules/@defrex/autobuild\nexit 75",
        V2_RECORD,
    );
    let out = f.run(&f.bin_shim());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "ab: restart failed: could not re-resolve {host_pkg} from {}",
            f.root.display()
        )),
        "{stderr}"
    );
    assert!(stderr.contains("Run \"ab up\" again."), "{stderr}");
    assert_eq!(f.read("v1.runs").lines().count(), 1, "no stale respawn");
    assert_eq!(f.read("v2.args"), "");
}

#[test]
fn wrapper_restart_loop_guard_stops_rapid_restarts() {
    let f = PnpmFixture::new(
        "echo \"${AB_RESTART_COUNT:-0}\" >> @LOG@/v1.runs\nexit 75",
        V2_RECORD,
    );
    let out = f.run(&f.bin_shim());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("ab: restart loop detected: 3 restarts in a row"),
        "{stderr}"
    );
    assert_eq!(
        f.read("v1.runs"),
        "0\n1\n2\n3\n",
        "three respawns, then stop"
    );
}

#[test]
fn wrapper_forwards_signals_after_a_restart() {
    let f = PnpmFixture::new(
        V1_UPGRADE,
        "trap 'echo forwarded; exit 42' TERM\necho ready\nwhile :; do sleep 0.1; done",
    );
    let mut child = node_cmd()
        .current_dir(&f.root)
        .arg(f.bin_shim())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn wrapper");
    let pid = child.id();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut first = String::new();
        let _ = reader.read_line(&mut first);
        let _ = tx.send(first);
        let mut rest = String::new();
        let _ = reader.read_to_string(&mut rest);
        rest
    });
    let first = match rx.recv_timeout(Duration::from_secs(15)) {
        Ok(line) => line,
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            panic!("respawned v2 never printed ready");
        }
    };
    assert_eq!(first.trim(), "ready");
    assert!(
        Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status()
            .unwrap()
            .success()
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("wrapper did not exit after SIGTERM");
        }
        thread::sleep(Duration::from_millis(25));
    };
    let rest = reader.join().unwrap();
    assert!(rest.contains("forwarded"), "{rest:?}");
    assert_eq!(status.code(), Some(42));
    assert_eq!(f.read("v1.runs").lines().count(), 1);
}

#[test]
fn release_should_advance_tag() {
    let dir = TempDir::new().unwrap();
    for (args, expected) in [
        (vec!["2.1.0"], Some("true\n")),
        (vec!["2.1.0", ""], Some("true\n")),
        (vec!["2.1.0", "2.0.0-beta.5"], Some("true\n")),
        (vec!["2.1.0", "2.1.0"], Some("false\n")),
        (vec!["2.1.1", "2.2.0-beta.1"], Some("false\n")),
        (vec!["2.1.0", "2.1.0-beta.5"], Some("true\n")),
        (vec!["2.1.0-beta.10", "2.1.0-beta.2"], Some("true\n")),
        (vec!["invalid"], None),
        (vec!["2.1.0", "invalid"], None),
        (vec![], None),
        (vec!["2.1.0", "2.0.0", "extra"], None),
        (vec!["2.1.0", "--print-version"], None),
    ] {
        let out = node_cmd()
            .arg(repo_root().join("scripts/release.mjs"))
            .arg("--should-advance-tag")
            .args(&args)
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert_eq!(
            out.status.success(),
            expected.is_some(),
            "{args:?}: {out:?}"
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), expected.unwrap_or(""));
        if expected.is_none() {
            assert!(!out.stderr.is_empty());
        }
    }
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn release_workflow_beta_promotion() {
    require_node();
    let wf = fs::read_to_string(repo_root().join(".github/workflows/release.yml")).unwrap();
    let script = workflow_run_block(&wf, "Publish npm packages");
    for scenario in [
        "stale",
        "absent",
        "equal",
        "newer",
        "mixed",
        "published",
        "beta",
        "alpha",
        "next",
        "lookup-error",
        "bad-json",
        "array",
        "null",
        "number",
        "bad-version",
        "retry",
        "exhausted",
        "publish-error",
        "no-token",
    ] {
        let dir = TempDir::new().unwrap();
        fs::create_dir(dir.path().join("scripts")).unwrap();
        fs::copy(
            repo_root().join("scripts/release.mjs"),
            dir.path().join("scripts/release.mjs"),
        )
        .unwrap();
        support::write_exec(
            &dir.path().join("npm"),
            r#"#!/usr/bin/env node
const fs = require("fs");
const args = process.argv.slice(2);
fs.appendFileSync("events", JSON.stringify(args) + "\n");
const scenario = process.env.SCENARIO;
const registry = "--registry=https://registry.npmjs.org";
function check(ok) { if (!ok) process.exit(99); }
if (args[0] === "view" && args[2] === "version") {
  check(args.length === 4 && args[3] === registry && args[1].endsWith("@2.1.0"));
  process.exit(scenario === "published" ? 0 : 1);
}
if (args[0] === "publish") {
  check(args.length === 7 && args[2] === "--access" && args[3] === "public" &&
    args[4] === "--tag" && args[5] === process.env.NPM_TAG && args[6] === "--provenance");
  process.exit(scenario === "publish-error" ? 1 : 0);
}
if (args[0] === "view" && args[2] === "dist-tags") {
  check(args.length === 5 && args[3] === "--json" && args[4] === registry);
  if (scenario === "lookup-error") { console.error("registry auth/404 error"); process.exit(1); }
  const bad = {"bad-json":"{", array:"[]", null:"null", number:'{"beta":42}', "bad-version":'{"beta":"invalid"}'};
  if (bad[scenario]) { console.log(bad[scenario]); process.exit(0); }
  let beta = scenario === "equal" ? "2.1.0" : scenario === "newer" ? "2.2.0-beta.1" : "2.0.0-beta.5";
  if (scenario === "mixed" && args[1].endsWith("darwin-x64")) beta = "2.2.0-beta.1";
  console.log(JSON.stringify(scenario === "absent" ? {} : {beta}));
  process.exit(0);
}
if (args[0] === "dist-tag") {
  check(args.length === 5 && args[1] === "add" && args[2].endsWith("@2.1.0") && args[3] === "beta" && args[4] === registry);
  const n = fs.existsSync("attempts") ? Number(fs.readFileSync("attempts")) : 0;
  fs.writeFileSync("attempts", String(n+1));
  process.exit(scenario === "exhausted" || (scenario === "retry" && n < 2) ? 1 : 0);
}
process.exit(99);
"#,
        );
        support::write_exec(
            &dir.path().join("sleep"),
            "#!/bin/sh\necho \"sleep $*\" >> sleeps\n",
        );
        let tag = match scenario {
            "beta" | "alpha" | "next" => scenario,
            _ => "latest",
        };
        let out = Command::new("bash")
            .args(["-c", &script])
            .current_dir(dir.path())
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    dir.path().display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .env("SCENARIO", scenario)
            .env("VERSION", "2.1.0")
            .env("NPM_TAG", tag)
            .env(
                "NODE_AUTH_TOKEN",
                if scenario == "no-token" { "" } else { "dummy" },
            )
            .output()
            .unwrap();
        let fails = [
            "lookup-error",
            "bad-json",
            "array",
            "null",
            "number",
            "bad-version",
            "exhausted",
            "publish-error",
            "no-token",
        ]
        .contains(&scenario);
        assert_eq!(out.status.success(), !fails, "{scenario}: {out:?}");
        let events: Vec<Vec<String>> = fs::read_to_string(dir.path().join("events"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let adds: Vec<_> = events.iter().filter(|args| args[0] == "dist-tag").collect();
        let reads = events
            .iter()
            .filter(|args| args[0] == "view" && args[2] == "dist-tags")
            .count();
        let sleeps = fs::read_to_string(dir.path().join("sleeps")).unwrap_or_default();
        if fails {
            assert!(
                !events
                    .iter()
                    .any(|args| args[1].contains("darwin-x64") || args[1] == "dist/npm/autobuild")
            );
            assert_eq!(adds.len(), if scenario == "exhausted" { 5 } else { 0 });
            assert_eq!(
                sleeps.lines().count(),
                if scenario == "exhausted" { 4 } else { 0 }
            );
        } else {
            assert_eq!(reads, if tag == "latest" { 5 } else { 0 });
            assert_eq!(
                adds.len(),
                match scenario {
                    "equal" | "newer" | "beta" | "alpha" | "next" => 0,
                    "mixed" => 4,
                    "retry" => 7,
                    _ => 5,
                }
            );
            assert_eq!(
                sleeps.lines().count(),
                if scenario == "retry" { 2 } else { 0 }
            );
            let packages: Vec<_> = PLATFORM_TARGETS
                .iter()
                .map(|p| p.1)
                .chain(std::iter::once("@defrex/autobuild"))
                .collect();
            let mut previous_end = 0;
            for (i, pkg) in packages.iter().enumerate() {
                let positions: Vec<_> = events
                    .iter()
                    .enumerate()
                    .filter(|(_, args)| {
                        args.iter().any(|arg| {
                            arg == pkg
                                || arg == &format!("{pkg}@2.1.0")
                                || arg
                                    == &format!("dist/npm/{}", pkg.trim_start_matches("@defrex/"))
                        })
                    })
                    .map(|(index, _)| index)
                    .collect();
                assert!(!positions.is_empty(), "{scenario}: {pkg}");
                if i > 0 {
                    assert!(positions[0] > previous_end, "{scenario}: {events:?}");
                }
                previous_end = *positions.last().unwrap();
            }
        }
    }
}
