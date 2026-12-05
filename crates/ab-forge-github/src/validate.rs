//! `forge.validate` (forge.md §6.3).

use std::path::{Path, PathBuf};

use ab_forge_protocol::ForgeValidateResult;
use ab_github::{EnvSource, GitHubApiError, RestRequest};
use serde_json::Value;

use crate::config::MergePolicy;
use crate::ctx::Ctx;

pub const GH_MISSING_WARNING: &str = "`gh` CLI not found on PATH; Autobuild agents use `gh` to open PRs and inspect CI logs — install https://cli.github.com/ and run `gh auth login`";

/// Runs every check; a fatal check stops the checks that depend on it.
pub fn validate(ctx: &Ctx) -> ForgeValidateResult {
    let mut errors = ctx.report.errors.clone();
    let mut warnings = ctx.report.warnings.clone();
    remote_checks(ctx, &mut errors, &mut warnings);
    if find_on_path(ctx.env.as_ref(), "gh").is_none() {
        warnings.push(GH_MISSING_WARNING.into());
    }
    ForgeValidateResult {
        ok: errors.is_empty(),
        errors,
        warnings,
    }
}

fn remote_checks(ctx: &Ctx, errors: &mut Vec<String>, warnings: &mut Vec<String>) {
    let slug = match &ctx.slug {
        Ok(s) => s,
        Err(e) => {
            errors.push(format!(
                "cannot resolve the GitHub repository ({e}); set `[forge.github].repo` or add a GitHub `origin` remote"
            ));
            return;
        }
    };
    let client = match &ctx.client {
        Ok(c) => c,
        Err(e) => {
            errors.push(format!("cannot build the GitHub client: {e}"));
            return;
        }
    };
    if let Err(e) = client.credentials().current() {
        errors.push(format!(
            "no GitHub credentials ({e}); set GITHUB_TOKEN / GH_TOKEN or run `gh auth login`"
        ));
        return;
    }
    let base = crate::ctx::repo_base(slug);
    let retry = |e: &GitHubApiError| {
        e.retry_after(ctx.clock.now())
            .map(|d| format!(" (retry in {}s)", crate::error::ceil_secs(d)))
            .unwrap_or_default()
    };
    let meta: Value = match client.get_json(&base) {
        Ok(v) => v,
        Err(e) => {
            errors.push(match e.status() {
                _ if e.is_rate_limited() => {
                    format!("GitHub rate limit while validating {slug}{}", retry(&e))
                }
                Some(401) => format!("GitHub token invalid or expired ({e})"),
                Some(404) => {
                    format!("repository {slug} not found or not accessible with this token")
                }
                _ => format!("cannot read repository {slug}: {e}"),
            });
            return;
        }
    };
    match meta.get("permissions") {
        Some(p) => {
            let has = |k: &str| p.get(k).and_then(Value::as_bool).unwrap_or(false);
            if !has("pull") {
                errors.push(format!("token lacks read access to {slug}"));
            }
            if !has("push") {
                let msg = format!("token lacks push/write permission needed to merge PRs in {slug}");
                match ctx.cfg.merge_policy {
                    MergePolicy::Director => errors.push(msg),
                    MergePolicy::Human => warnings.push(msg),
                }
            }
        }
        None => warnings.push(format!(
            "repository permissions for {slug} are not visible to this token; cannot confirm push access"
        )),
    }
    let get = |path: String| client.rest(RestRequest::get(path)).map(|_| ());
    if let Err(e) = get(format!("{base}/pulls?state=all&per_page=1")) {
        match e.status() {
            Some(403 | 404) if !e.is_rate_limited() => errors.push(format!(
                "token cannot read pull requests in {slug} (fine-grained: Pull requests: read): {e}"
            )),
            _ => errors.push(format!("cannot list pull requests in {slug}: {e}")),
        }
        return;
    }
    let default_branch = meta
        .get("default_branch")
        .and_then(Value::as_str)
        .unwrap_or("HEAD");
    let reference = ab_github::encode_path_segment(default_branch);
    for (suffix, permission) in [
        ("check-runs", "Checks: read"),
        ("status", "Commit statuses: read"),
    ] {
        if let Err(e) = get(format!("{base}/commits/{reference}/{suffix}?per_page=1")) {
            match e.status() {
                Some(403) if !e.is_rate_limited() => errors.push(format!(
                    "token cannot read {suffix} in {slug} (fine-grained: {permission}): {e}"
                )),
                Some(404 | 409 | 422) => warnings.push(format!(
                    "could not read {suffix} for `{default_branch}` (empty repository?): {e}"
                )),
                _ => errors.push(format!("cannot read {suffix} in {slug}: {e}")),
            }
        }
    }
    let method = ctx.cfg.merge_method.as_str();
    let flag = match method {
        "squash" => Some("allow_squash_merge"),
        "merge" => Some("allow_merge_commit"),
        "rebase" => Some("allow_rebase_merge"),
        _ => None,
    };
    if let Some(flag) = flag
        && meta.get(flag).and_then(Value::as_bool) == Some(false)
    {
        warnings.push(format!(
            "[forge.github].merge_method = \"{method}\" but {slug} disallows it ({flag} = false)"
        ));
    }
    if ctx.cfg.auto_merge && meta.get("allow_auto_merge").and_then(Value::as_bool) == Some(false) {
        warnings.push(format!(
            "[forge.github].auto_merge = true but auto-merge is disabled in {slug}'s settings"
        ));
    }
}

/// The first executable regular file named `name` on `PATH`.
pub fn find_on_path(env: &dyn EnvSource, name: &str) -> Option<PathBuf> {
    let path = env.var("PATH")?;
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    std::env::split_paths(&path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(&file))
        .find(|p| is_executable(p))
}

fn is_executable(p: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(p) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}
