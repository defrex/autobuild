//! Homebrew upgrade ([ADR 030] §1): stable releases only, and only when the formula already
//! offers the target; otherwise `manual_required` rather than switching install methods.
//!
//! [ADR 030]: ../../docs/decisions/030-tiered-deterministic-upgrades.md

use std::path::Path;
use std::time::Duration;

use anyhow::{Result, bail};
use semver::Version;

use super::exec::{CommandSpec, Exec, PM_TIMEOUT};
use crate::restart::ProbeCommand;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HomebrewOutcome {
    Upgraded { command: String },
    Manual { reason: String, command: String },
}

/// The formula's `versions.stable` from `brew info --json=v2 autobuild` output.
pub fn formula_stable_version(json: &[u8]) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(json).ok()?;
    v.get("formulae")?
        .get(0)?
        .get("versions")?
        .get("stable")?
        .as_str()
        .map(str::to_string)
}

/// Checks the target is a stable release the formula already offers (`Ok(None)` = go ahead).
pub fn precheck(exec: Option<&dyn Exec>, version: &Version) -> Result<Option<HomebrewOutcome>> {
    if !version.pre.is_empty() {
        return Ok(Some(HomebrewOutcome::Manual {
            reason: format!("Homebrew ships stable releases only; {version} is a prerelease"),
            command: format!(
                "install {version} another way (e.g. `npm install -g @defrex/autobuild@{version}`) after `brew uninstall autobuild`"
            ),
        }));
    }
    let Some(exec) = exec else {
        return Ok(None);
    };
    let (status, out) = exec.output(&CommandSpec::new(
        "brew",
        &["info", "--json=v2", "autobuild"],
    ))?;
    if !status.success() {
        bail!("`brew info --json=v2 autobuild` failed ({status})");
    }
    let stable = formula_stable_version(&out);
    if stable.as_deref() != Some(version.to_string().as_str()) {
        return Ok(Some(HomebrewOutcome::Manual {
            reason: format!(
                "the Homebrew formula offers {}, not {version}",
                stable.as_deref().unwrap_or("no stable version")
            ),
            command: "brew update && brew upgrade autobuild".to_string(),
        }));
    }
    Ok(None)
}

/// `brew upgrade autobuild`, then the probe of `exe` must report `version`.
pub fn upgrade_homebrew(
    exec: &dyn Exec,
    probe_version: &dyn Fn(&ProbeCommand, Duration) -> Option<Version>,
    exe: &Path,
    version: &Version,
) -> Result<HomebrewOutcome> {
    if let Some(manual) = precheck(Some(exec), version)? {
        return Ok(manual);
    }
    let command = "brew upgrade autobuild".to_string();
    let status =
        exec.run(&CommandSpec::new("brew", &["upgrade", "autobuild"]).timeout(PM_TIMEOUT))?;
    if !status.success() {
        bail!("`{command}` failed ({status})");
    }
    let got = probe_version(
        &ProbeCommand::Native {
            exe: exe.to_path_buf(),
        },
        Duration::from_secs(10),
    );
    if got.as_ref() != Some(version) {
        bail!(
            "`{command}` finished but {} reports {}, not {version}",
            exe.display(),
            got.map_or_else(|| "no version".to_string(), |v| v.to_string())
        );
    }
    Ok(HomebrewOutcome::Upgraded { command })
}
