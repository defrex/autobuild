//! Forge integration (T-63, `docs/design/forge.md`): PR linkage helpers, the out-of-process forge
//! adapter host (short-lived client + Supervisor watch), event routing and untrusted-text handling.

pub mod client;
pub mod router;
pub mod watch;

use std::fmt;
use std::path::Path;

use ab_forge_protocol::{ForgeAdapterConfig, ForgeInitConfig, JsonRpcError, error_code_name};
use anyhow::{Result, bail};

use crate::adapter_host::AdapterCommand;
use crate::config::{Config, ForgeConfig};

/// Resolves the forge adapter executable for `[forge]`; `Ok(None)` for `provider = "local"`.
pub fn resolve_forge_command(cfg: &ForgeConfig) -> Result<Option<AdapterCommand>> {
    let current_exe = std::env::current_exe().ok();
    resolve_forge_command_with_exe(cfg, current_exe.as_deref())
}

pub(crate) fn resolve_forge_command_with_exe(
    cfg: &ForgeConfig,
    current_exe: Option<&Path>,
) -> Result<Option<AdapterCommand>> {
    match cfg.provider.as_str() {
        "local" => Ok(None),
        "github" => match &cfg.command {
            Some(cmd) => AdapterCommand::from_argv(cmd, "forge.command").map(Some),
            None => Ok(Some(AdapterCommand::companion(
                "ab-forge-github",
                current_exe,
            ))),
        },
        "command" => {
            let Some(cmd) = &cfg.command else {
                bail!(
                    "autobuild.toml: forge.command is required when forge.provider = \"command\""
                );
            };
            AdapterCommand::from_argv(cmd, "forge.command").map(Some)
        }
        other => bail!(
            "autobuild.toml: forge.provider `{other}` is invalid (expected \"local\", \"github\", or \"command\")"
        ),
    }
}

/// Builds the `initialize.params.config` payload for the forge adapter.
pub fn build_forge_init_config(config: &Config) -> ForgeInitConfig {
    let gh = &config.forge.github;
    ForgeInitConfig {
        merge_policy: config.forge.merge_policy.clone(),
        poll_interval_seconds: config.forge.poll_interval_seconds,
        adapter: ForgeAdapterConfig {
            repo: gh.repo.clone(),
            merge_method: gh.merge_method.clone(),
            auto_merge: gh.auto_merge,
            delete_branch_on_merge: gh.delete_branch_on_merge,
            ignore_bot_comments: gh.ignore_bot_comments,
        },
    }
}

/// Extracts a PR number from common forge URLs: `/pull/<n>` (GitHub), `/-/merge_requests/<n>`
/// (GitLab) and `/pulls/<n>` (Gitea/Forgejo). A trailing path (e.g. `/files`), query or
/// fragment is ignored.
pub fn parse_pr_number(url: &str) -> Option<i64> {
    let without_fragment = url.split('#').next().unwrap_or(url);
    let path = without_fragment
        .split('?')
        .next()
        .unwrap_or(without_fragment);
    let segments: Vec<&str> = path.split('/').collect();
    for (i, seg) in segments.iter().enumerate() {
        let is_marker = match *seg {
            "pull" | "pulls" => true,
            "merge_requests" => i > 0 && segments[i - 1] == "-",
            _ => false,
        };
        if is_marker
            && let Some(next) = segments.get(i + 1)
            && !next.is_empty()
            && next.bytes().all(|b| b.is_ascii_digit())
            && let Ok(n) = next.parse::<i64>()
            && n > 0
        {
            return Some(n);
        }
    }
    None
}

/// Replaces every `@` with a full-width `＠` so forge-sourced text can never form a Board
/// `@mention` (and therefore never enqueue a wake), whatever surrounds it.
pub fn neutralize_mentions(text: &str) -> String {
    text.replace('@', "\u{FF20}")
}

/// Untrusted forge-sourced text. Its `Display` applies [`neutralize_mentions`]; router and CLI
/// format strings interpolate forge values only through this type (A8).
#[derive(Debug, Clone, Copy)]
pub struct ForgeText<'a>(pub &'a str);

impl fmt::Display for ForgeText<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&neutralize_mentions(self.0))
    }
}

/// Short SHA (first `n` chars) for notices. Char-boundary safe, so adapter-supplied text can
/// never panic the slice.
pub fn short_sha(sha: &str, n: usize) -> &str {
    match sha.char_indices().nth(n) {
        Some((cut, _)) => &sha[..cut],
        None => sha,
    }
}

/// Definitive JSON-RPC error returned by a forge adapter.
#[derive(Debug, Clone)]
pub struct ForgeRpcError {
    pub adapter: String,
    pub code: i64,
    pub message: String,
    pub data: Option<serde_json::Value>,
}

impl ForgeRpcError {
    pub fn from_rpc(adapter: impl Into<String>, err: JsonRpcError) -> Self {
        Self {
            adapter: adapter.into(),
            code: err.code,
            message: err.message,
            data: err.data,
        }
    }

    pub fn is_sha_mismatch(&self) -> bool {
        self.code == ab_forge_protocol::ERR_SHA_MISMATCH
    }

    pub fn is_not_mergeable(&self) -> bool {
        self.code == ab_forge_protocol::ERR_NOT_MERGEABLE
    }

    /// The adapter lacks the capability the call needs (e.g. `create_pr`), whether the host
    /// refused before sending or the adapter answered `-32003`.
    pub fn is_unsupported_capability(&self) -> bool {
        self.code == ab_forge_protocol::ERR_UNSUPPORTED_CAPABILITY
    }

    pub fn retry_after_seconds(&self) -> Option<u64> {
        self.data
            .as_ref()
            .and_then(|d| d.get("retry_after_seconds"))
            .and_then(|v| v.as_u64())
    }

    /// Remote PR head reported with a `sha_mismatch` error (`data.remote_head_sha`), if any.
    pub fn remote_head_sha(&self) -> Option<&str> {
        self.data
            .as_ref()
            .and_then(|d| d.get("remote_head_sha"))
            .and_then(|v| v.as_str())
    }
}

impl fmt::Display for ForgeRpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "forge adapter `{}` returned error {} ({}): {}",
            ForgeText(&self.adapter),
            self.code,
            error_code_name(self.code),
            ForgeText(&self.message)
        )?;
        if let Some(retry) = self.retry_after_seconds() {
            write!(f, " (retry after {retry}s)")?;
        }
        Ok(())
    }
}

impl std::error::Error for ForgeRpcError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::queries::parse_mentions;
    use std::path::PathBuf;

    #[test]
    fn parse_pr_number_matrix() {
        let cases: &[(&str, Option<i64>)] = &[
            ("https://github.com/o/r/pull/42", Some(42)),
            ("https://github.com/o/r/pull/42/files", Some(42)),
            ("https://github.com/o/r/pull/42?w=1#diff", Some(42)),
            ("https://github.com/o/r/pull/42#issuecomment-1", Some(42)),
            ("https://gitlab.com/g/p/-/merge_requests/7", Some(7)),
            ("https://gitlab.com/g/p/-/merge_requests/7/diffs", Some(7)),
            ("https://codeberg.org/o/r/pulls/9", Some(9)),
            ("https://github.com/o/r/issues/42", None),
            ("https://github.com/o/r/pull/", None),
            ("https://github.com/o/r/pull/abc", None),
            ("https://github.com/o/r/pull/0", None),
            ("https://gitlab.com/g/p/merge_requests/7", None),
            ("not a url", None),
        ];
        for (url, want) in cases {
            assert_eq!(parse_pr_number(url), *want, "{url}");
        }
    }

    #[test]
    fn short_sha_is_char_boundary_safe() {
        assert_eq!(short_sha("0123456789abcdef", 7), "0123456");
        assert_eq!(short_sha("abc", 7), "abc");
        assert_eq!(short_sha("", 7), "");
        assert_eq!(short_sha("éééééééééé", 7), "ééééééé");
        assert_eq!(short_sha("ab😀cdefgh", 3), "ab😀");
    }

    #[test]
    fn neutralized_text_never_parses_as_a_mention() {
        let hostile = [
            "@director",
            "@lead:other please",
            "x@director",
            "(@director)",
            "https://evil.example/@director/x",
            "line\n@lead:other",
            "`@director`",
            "[@director](https://x)",
        ];
        for h in hostile {
            let body = format!("@lead:mine review by {}", ForgeText(h));
            assert_eq!(parse_mentions(&body), vec!["lead:mine".to_string()], "{h}");
        }
    }

    #[test]
    fn resolve_forge_command_matrix() {
        let local = ForgeConfig::default();
        assert_eq!(resolve_forge_command_with_exe(&local, None).unwrap(), None);
        let missing = ForgeConfig {
            provider: "command".into(),
            ..ForgeConfig::default()
        };
        assert!(resolve_forge_command_with_exe(&missing, None).is_err());
        let cmd = ForgeConfig {
            provider: "command".into(),
            command: Some(vec!["python3".into(), "a.py".into()]),
            ..ForgeConfig::default()
        };
        assert_eq!(
            resolve_forge_command_with_exe(&cmd, None).unwrap(),
            Some(AdapterCommand {
                program: PathBuf::from("python3"),
                args: vec!["a.py".into()],
            })
        );
        let tmp = tempfile::TempDir::new().unwrap();
        let fake_ab = tmp.path().join("ab");
        let sibling = tmp
            .path()
            .join(format!("ab-forge-github{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&fake_ab, "").unwrap();
        std::fs::write(&sibling, "").unwrap();
        let gh = ForgeConfig {
            provider: "github".into(),
            ..ForgeConfig::default()
        };
        assert_eq!(
            resolve_forge_command_with_exe(&gh, Some(&fake_ab))
                .unwrap()
                .unwrap()
                .program,
            sibling
        );
        std::fs::remove_file(&sibling).unwrap();
        assert_eq!(
            resolve_forge_command_with_exe(&gh, Some(&fake_ab))
                .unwrap()
                .unwrap()
                .program,
            PathBuf::from(format!("ab-forge-github{}", std::env::consts::EXE_SUFFIX))
        );
    }

    #[test]
    fn init_config_mirrors_forge_section() {
        let mut cfg = Config::default();
        cfg.forge.merge_policy = "human".into();
        cfg.forge.poll_interval_seconds = 12;
        cfg.forge.github.repo = Some("o/r".into());
        cfg.forge.github.merge_method = "squash".into();
        let init = build_forge_init_config(&cfg);
        assert_eq!(init.merge_policy, "human");
        assert_eq!(init.poll_interval_seconds, 12);
        assert_eq!(init.adapter.repo.as_deref(), Some("o/r"));
        assert_eq!(init.adapter.merge_method, "squash");
        assert!(init.adapter.delete_branch_on_merge);
        assert!(init.adapter.ignore_bot_comments);
    }
}

/// Forge facts rendered into Lead and Director prompts (A11, forge.md §2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptForgeContext {
    pub provider: String,
    pub merge_policy: String,
    pub repo: Option<String>,
}

impl PromptForgeContext {
    /// The `## Forge` section (ends with a blank line).
    pub fn render_section(&self) -> String {
        let repo = self
            .repo
            .as_deref()
            .map(|r| format!(" (repo `{r}`)"))
            .unwrap_or_default();
        format!(
            "## Forge\n- Provider: `{}`{repo} | merge_policy: `{}` (advisory SOP hint: under `director` the Director may land PRs via `ab merge approve`; under `human` a human merges on the forge and Autobuild auto-finalizes)\n\n",
            self.provider, self.merge_policy
        )
    }

    /// The Lead's `- Linked PR: …` line for `build` (no trailing newline). Unlinked builds get a
    /// short pointer to the agent-led PR workflow instead.
    pub fn render_build_pr_line(&self, build: &crate::board::Build) -> String {
        let has_link = build.pr_url.is_some() || build.pr_number.is_some();
        if !has_link {
            return format!(
                "- Linked PR: none yet — push `{}`, open one with `gh pr create`, record it with `ab build update --pr <url>` (Autobuild also auto-attaches PRs found by branch).",
                build.branch.as_deref().unwrap_or("—")
            );
        }
        let mut line = String::from("- Linked PR:");
        if let Some(n) = build.pr_number {
            line.push_str(&format!(" #{n}"));
        }
        if let Some(st) = build.pr_state.as_deref() {
            line.push_str(&format!(" [{st}]"));
        }
        if let Some(url) = build.pr_url.as_deref() {
            line.push_str(&format!(" `{url}`"));
        }
        if let Some(head) = build.pr_head_sha.as_deref().filter(|h| !h.is_empty()) {
            line.push_str(&format!(" (forge head `{}`)", short_sha(head, 7)));
        }
        line
    }

    /// [`Self::render_section`] plus the build's [`Self::render_build_pr_line`] (Lead prompts).
    pub fn render_build_section(&self, build: &crate::board::Build) -> String {
        let section = self.render_section();
        format!(
            "{}\n{}\n\n",
            section.trim_end(),
            self.render_build_pr_line(build)
        )
    }
}

/// `None` for `provider = "local"`.
pub fn prompt_context(config: &crate::config::Config) -> Option<PromptForgeContext> {
    if !config.forge.is_enabled() {
        return None;
    }
    Some(PromptForgeContext {
        provider: config.forge.provider.clone(),
        merge_policy: config.forge.merge_policy.clone(),
        repo: config.forge.github.repo.clone(),
    })
}
