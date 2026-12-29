//! Target version resolution for `ab upgrade` ([ADR 030] §1): `--version` or the track-aware
//! [`select_update`]. `ab upgrade` never writes the update cache.
//!
//! [ADR 030]: ../../docs/decisions/030-tiered-deterministic-upgrades.md

use std::cmp::Ordering;

use anyhow::{Result, bail};
use semver::Version;
use serde::Serialize;

use crate::updates::{CachedRelease, select_update};

/// `--version`: an optional leading `v`, then strict SemVer (clap `value_parser`).
pub fn parse_version_arg(s: &str) -> Result<Version, String> {
    let bare = s.strip_prefix('v').unwrap_or(s);
    Version::parse(bare).map_err(|e| format!("`{s}` is not a SemVer version ({e})"))
}

/// Where the target came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetSource {
    Flag,
    ReleaseCheck,
    ReleaseCache,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetChoice {
    /// The target (the current version when already current via the release check).
    pub target: Version,
    pub source: TargetSource,
    /// The target does not beat `current` (never a downgrade).
    pub already_current: bool,
}

/// Resolves the target. With `explicit`, `fetch` is never called (no network, no cache read).
pub fn resolve_target(
    current: &Version,
    explicit: Option<&Version>,
    fetch: impl FnOnce() -> Option<(Vec<CachedRelease>, TargetSource)>,
) -> Result<TargetChoice> {
    if let Some(v) = explicit {
        return Ok(TargetChoice {
            target: v.clone(),
            source: TargetSource::Flag,
            already_current: v.cmp_precedence(current) != Ordering::Greater,
        });
    }
    let Some((releases, source)) = fetch() else {
        bail!("could not determine the latest release; pass --version <ver>");
    };
    match select_update(&current.to_string(), &releases) {
        Some(update) => {
            let target = Version::parse(&update.version)?;
            Ok(TargetChoice {
                already_current: target.cmp_precedence(current) != Ordering::Greater,
                target,
                source,
            })
        }
        None => Ok(TargetChoice {
            target: current.clone(),
            source,
            already_current: true,
        }),
    }
}

/// The release list: one request to `url`, else the shared update cache (read only).
pub fn fetch_releases(url: &str) -> Option<(Vec<CachedRelease>, TargetSource)> {
    use crate::updates::{
        Fetched, Known, REQUEST_TIMEOUT, build_agent, default_cache_path, fetch, read_cache,
    };
    let agent = build_agent(REQUEST_TIMEOUT * 2, true);
    if let Ok(Fetched::Fresh { releases, .. }) = fetch(&agent, url, None) {
        return Some((releases, TargetSource::ReleaseCheck));
    }
    let cache = read_cache(&default_cache_path()?)?;
    Some((Known::from(cache).releases, TargetSource::ReleaseCache))
}
