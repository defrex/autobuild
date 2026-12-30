//! Stable tracker identity, independent of import names and checkout paths.
use crate::config::TicketsConfig;
use anyhow::{Context, Result, ensure};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct SourceId(pub String);
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketKey(pub SourceId, pub String);

/// Resolve the public GitHub origin locally. Only a validated owner/name can
/// leave this function. Remote URLs may contain credentials.
fn github_slug(remote: &str) -> Option<String> {
    let remote = remote.trim();
    let path = if let Some(rest) = remote.strip_prefix("git@github.com:") {
        rest
    } else {
        let (scheme, rest) = remote.split_once("://")?;
        let (authority, path) = rest.split_once('/')?;
        let host = authority.rsplit('@').next()?.to_ascii_lowercase();
        match (scheme, host.as_str()) {
            ("https", "github.com" | "www.github.com")
            | ("ssh", "github.com" | "github.com:22" | "ssh.github.com:443") => path,
            _ => return None,
        }
    };
    let path = path.split(['?', '#']).next()?.trim_end_matches('/');
    let slug = path.strip_suffix(".git").unwrap_or(path);
    ab_ticket_protocol::repo_slug::split_repo_slug(slug).ok()?;
    Some(slug.into())
}

pub(crate) fn normalized_repo(repo: &str) -> String {
    match ab_ticket_protocol::repo_slug::split_repo_slug(repo) {
        Ok((owner, name)) => format!("{owner}/{name}").to_ascii_lowercase(),
        Err(_) => repo.trim().to_ascii_lowercase(),
    }
}

impl TicketsConfig {
    /// Pin the adapter to the same repository used to derive its namespace.
    pub(crate) fn resolve_checkout(&mut self, root: &std::path::Path) {
        if self.source == "github"
            && self.github.repo.is_none()
            && self.command.is_none()
            && let Ok(output) = crate::git::run_git_bounded(
                root,
                &["remote", "get-url", "origin"],
                crate::git::BoundedGit::new(crate::git::LOCAL_GIT_TIMEOUT),
            )
            && output.success()
        {
            self.github.repo = github_slug(&output.stdout);
        }
    }

    pub fn source_id(&self) -> SourceId {
        let ns = self
            .namespace
            .clone()
            .or_else(|| match self.source.as_str() {
                "local" => Some("board".into()),
                "github" => self.github.repo.as_ref().map(|s| {
                    let repo = normalized_repo(s);
                    if repo.matches('/').count() == 1 {
                        format!("github.com/{repo}")
                    } else {
                        repo
                    }
                }),
                _ => None,
            })
            .unwrap_or_else(|| "legacy".into());
        let team = if self.source == "linear" {
            format!(
                "/{}",
                self.linear
                    .team_key
                    .as_deref()
                    .unwrap_or_default()
                    .to_ascii_uppercase()
            )
        } else {
            String::new()
        };
        SourceId(format!("{}:{ns}{team}", self.source))
    }
    pub fn validate_identity(&self, profile: bool) -> Result<()> {
        if let Some(n) = &self.namespace {
            ensure!(!n.is_empty() && n.trim() == n, "invalid tracker namespace")
        }
        if profile
            && self.source != "local"
            && !(self.source == "github" && self.github.repo.is_some())
        {
            ensure!(
                self.namespace.is_some(),
                "set tracker namespace for {}",
                self.source
            );
        }
        Ok(())
    }
}
fn hex(s: &str) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for b in s.bytes() {
        write!(out, "{b:02x}").unwrap()
    }
    out
}
fn unhex(s: &str) -> Result<String> {
    ensure!(
        s.is_ascii() && !s.is_empty() && s.len().is_multiple_of(2),
        "invalid ticket reference"
    );
    Ok(String::from_utf8(
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16))
            .collect::<Result<Vec<_>, _>>()?,
    )?)
}
impl TicketKey {
    pub fn link(&self) -> String {
        format!("ab1.{}.{}", hex(&self.0.0), hex(&self.1))
    }
    pub fn parse(s: &str) -> Result<Option<Self>> {
        let Some(rest) = s.strip_prefix("ab1.") else {
            return Ok(None);
        };
        let (source, id) = rest.split_once('.').context("invalid qualified ticket")?;
        Ok(Some(Self(SourceId(unhex(source)?), unhex(id)?)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn github_origin_drops_userinfo_and_normalizes_forms() {
        assert_eq!(
            github_slug("https://name:secret@github.com/shop/api.git").as_deref(),
            Some("shop/api")
        );
        assert_eq!(
            github_slug("git@github.com:shop/api.git").as_deref(),
            Some("shop/api")
        );
        assert!(github_slug("https://github.com@other.example/shop/api").is_none());
    }
    #[test]
    fn opaque_reference_round_trip() -> Result<()> {
        let key = TicketKey(SourceId("command:a/b:) 蟹".into()), "ab1.5.[25]?#".into());
        let link = key.link();
        assert!(link.chars().all(|c| c.is_ascii_alphanumeric() || c == '.'));
        assert_eq!(TicketKey::parse(&link)?, Some(key));
        assert!(TicketKey::parse("ab1.20.1").is_err());
        Ok(())
    }
}
