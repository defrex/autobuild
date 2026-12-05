//! Repository resolution: an `owner/name` override, or parsing the `origin`
//! remote URL.
//!
//! Errors classify rather than echo: no remote URL text, override text,
//! subprocess output or `io::Error` message is ever retained. The only
//! fragment of a remote that survives is a validated [`SafeHost`].

use std::fmt;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::str::FromStr;

use crate::sys::CommandRunner;

const CONFIG_HINT: &str = "set `[tickets.github].repo` / `[forge.github].repo` to `owner/name`";

/// A validated GitHub `owner/name` pair.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RepoSlug {
    owner: String,
    name: String,
}

impl RepoSlug {
    pub fn owner(&self) -> &str {
        &self.owner
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

impl fmt::Display for RepoSlug {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.owner, self.name)
    }
}

impl FromStr for RepoSlug {
    type Err = RepoError;

    /// Parses an override value. The rejected value is never echoed.
    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let invalid = |problem| RepoError::InvalidOverride { problem };
        let value = raw.trim();
        if value.is_empty() {
            return Err(invalid(OverrideProblem::Empty));
        }
        let (owner, name) = match value.matches('/').count() {
            0 => return Err(invalid(OverrideProblem::MissingSlash)),
            1 => value.split_once('/').expect("one slash"),
            _ => return Err(invalid(OverrideProblem::TooManySlashes)),
        };
        if !valid_owner(owner) {
            return Err(invalid(OverrideProblem::InvalidOwner));
        }
        let name = name.strip_suffix(".git").unwrap_or(name);
        if name == "." || name == ".." {
            return Err(invalid(OverrideProblem::DotName));
        }
        if !valid_name(name) {
            return Err(invalid(OverrideProblem::InvalidName));
        }
        Ok(Self {
            owner: owner.to_owned(),
            name: name.to_owned(),
        })
    }
}

fn valid_owner(owner: &str) -> bool {
    !owner.is_empty()
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// A validated remote host: a strict lowercase DNS name, a dotted IPv4
/// address, or a bracketed canonical IPv6 address. Userinfo and port are
/// always discarded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SafeHost(String);

impl SafeHost {
    /// Parses a URL authority (`[userinfo@]host[:port]`).
    pub fn parse(authority: &str) -> Option<Self> {
        let hostport = match authority.rfind('@') {
            Some(at) => &authority[at + 1..],
            None => authority,
        };
        if let Some(bracketed) = hostport.strip_prefix('[') {
            let close = bracketed.find(']')?;
            let addr: Ipv6Addr = bracketed[..close].parse().ok()?;
            let rest = &bracketed[close + 1..];
            if !rest.is_empty() && !rest.strip_prefix(':').is_some_and(valid_port) {
                return None;
            }
            return Some(Self(format!("[{addr}]")));
        }
        let host = match hostport.matches(':').count() {
            0 => hostport,
            1 => {
                let (host, port) = hostport.split_once(':').expect("one colon");
                if !valid_port(port) {
                    return None;
                }
                host
            }
            _ => return None,
        };
        let host = host.to_ascii_lowercase();
        if host.parse::<Ipv4Addr>().is_ok() || valid_dns_name(&host) {
            Some(Self(host))
        } else {
            None
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SafeHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn valid_port(port: &str) -> bool {
    (1..=5).contains(&port.len()) && port.bytes().all(|b| b.is_ascii_digit())
}

fn valid_dns_name(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// The kind of remote that was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteKind {
    Https,
    Http,
    Ssh,
    ScpLike,
    Git,
    File,
    LocalPath,
    Unrecognized,
}

impl fmt::Display for RemoteKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Https => "https",
            Self::Http => "http",
            Self::Ssh => "ssh",
            Self::ScpLike => "scp-like ssh",
            Self::Git => "git protocol",
            Self::File => "file",
            Self::LocalPath => "local path",
            Self::Unrecognized => "unrecognized",
        })
    }
}

/// A safe description of a rejected remote: its kind and (if valid) host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteSummary {
    pub kind: RemoteKind,
    pub host: Option<SafeHost>,
}

/// Why a remote was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteRejection {
    NonGitHubHost,
    UnsupportedScheme,
    ExtraPathSegments,
    MissingOwnerOrName,
    InvalidOwnerOrName,
    LocalPath,
    Unparseable,
}

impl fmt::Display for RemoteRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NonGitHubHost => "is not a github.com repository",
            Self::UnsupportedScheme => {
                "uses an unsupported scheme (only https and ssh are supported)"
            }
            Self::ExtraPathSegments => "has extra path segments after `owner/name`",
            Self::MissingOwnerOrName => "is missing the owner or repository name",
            Self::InvalidOwnerOrName => "has an invalid owner or repository name",
            Self::LocalPath => "is a local path, not a github.com repository",
            Self::Unparseable => "could not be parsed as a repository URL",
        })
    }
}

/// Why `git remote get-url origin` failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OriginFailure {
    GitNotInstalled,
    NoOriginRemote,
    NotARepository,
    GitFailed { code: Option<i32> },
    SpawnFailed { kind: io::ErrorKind },
}

impl fmt::Display for OriginFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GitNotInstalled => f.write_str("`git` is not installed or not on PATH"),
            Self::NoOriginRemote => f.write_str("the repository has no `origin` remote"),
            Self::NotARepository => f.write_str("the directory is not a git repository"),
            Self::GitFailed { code: Some(code) } => {
                write!(f, "`git remote get-url origin` failed (exit {code})")
            }
            Self::GitFailed { code: None } => {
                f.write_str("`git remote get-url origin` was terminated by a signal")
            }
            Self::SpawnFailed { kind } => write!(f, "could not run `git` ({kind})"),
        }
    }
}

/// What was wrong with an `owner/name` override.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverrideProblem {
    Empty,
    MissingSlash,
    TooManySlashes,
    InvalidOwner,
    InvalidName,
    DotName,
}

impl fmt::Display for OverrideProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "empty value",
            Self::MissingSlash => "missing `/`",
            Self::TooManySlashes => "more than one `/`",
            Self::InvalidOwner => "invalid owner",
            Self::InvalidName => "invalid name",
            Self::DotName => "name cannot be `.` or `..`",
        })
    }
}

/// Repository resolution failure. Every field is an enum or a [`SafeHost`],
/// so `Display` and `Debug` never contain remote or override text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RepoError {
    UnsupportedRemote {
        summary: RemoteSummary,
        reason: RemoteRejection,
    },
    MissingOrigin {
        reason: OriginFailure,
    },
    InvalidOverride {
        problem: OverrideProblem,
    },
}

impl fmt::Display for RepoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedRemote { summary, reason } => {
                write!(f, "origin remote ({}", summary.kind)?;
                if let Some(host) = &summary.host {
                    write!(f, ", host `{host}`")?;
                }
                write!(
                    f,
                    ") {reason}; run `git remote get-url origin` to inspect it, or {CONFIG_HINT}"
                )
            }
            Self::MissingOrigin { reason } => {
                write!(
                    f,
                    "could not determine the GitHub repository: {reason}; {CONFIG_HINT}"
                )
            }
            Self::InvalidOverride { problem } => write!(
                f,
                "invalid repo override: expected `owner/name` (owner: letters, digits, `-`; \
                 name: letters, digits, `.`, `_`, `-`): {problem}"
            ),
        }
    }
}

impl std::error::Error for RepoError {}

fn reject(kind: RemoteKind, host: Option<SafeHost>, reason: RemoteRejection) -> RepoError {
    RepoError::UnsupportedRemote {
        summary: RemoteSummary { kind, host },
        reason,
    }
}

fn is_github_host(host: &Option<SafeHost>, allowed: &[&str]) -> bool {
    host.as_ref().is_some_and(|h| allowed.contains(&h.as_str()))
}

/// Parses a git remote URL into an `owner/name` slug.
///
/// Accepted: `https://[userinfo@]github.com/o/n[.git][/]` (also
/// `www.github.com`), `git@github.com:o/n[.git]`,
/// `ssh://git@github.com[:22]/o/n[.git]`, `ssh://git@ssh.github.com:443/o/n`.
pub fn parse_remote_url(url: &str) -> Result<RepoSlug, RepoError> {
    let url = url.trim();
    if let Some(idx) = url.find("://") {
        let scheme = url[..idx].to_ascii_lowercase();
        let rest = &url[idx + 3..];
        let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..auth_end];
        let path = &rest[auth_end..];
        let path = &path[..path.find(['?', '#']).unwrap_or(path.len())];
        let host = SafeHost::parse(authority);
        let (kind, allowed): (RemoteKind, &[&str]) = match scheme.as_str() {
            "https" => (RemoteKind::Https, &["github.com", "www.github.com"]),
            "ssh" => (RemoteKind::Ssh, &["github.com", "ssh.github.com"]),
            "http" => {
                return Err(reject(
                    RemoteKind::Http,
                    host,
                    RemoteRejection::UnsupportedScheme,
                ));
            }
            "git" => {
                return Err(reject(
                    RemoteKind::Git,
                    host,
                    RemoteRejection::UnsupportedScheme,
                ));
            }
            "file" => {
                return Err(reject(
                    RemoteKind::File,
                    None,
                    RemoteRejection::UnsupportedScheme,
                ));
            }
            _ => {
                return Err(reject(
                    RemoteKind::Unrecognized,
                    None,
                    RemoteRejection::UnsupportedScheme,
                ));
            }
        };
        if !is_github_host(&host, allowed) {
            return Err(reject(kind, host, RemoteRejection::NonGitHubHost));
        }
        return parse_owner_name(path, kind, host);
    }

    if url.starts_with(['/', '.', '~']) {
        return Err(reject(
            RemoteKind::LocalPath,
            None,
            RemoteRejection::LocalPath,
        ));
    }

    // scp-like: [user@]host:path, with bracket-aware IPv6 hosts.
    let host_start = url.find('@').map(|i| i + 1).unwrap_or(0);
    let first_slash = url.find('/').unwrap_or(url.len());
    let separator = if url[host_start..].starts_with('[') {
        url[host_start..]
            .find(']')
            .map(|close| host_start + close + 1)
            .filter(|&after| url[after..].starts_with(':'))
    } else {
        url.find(':')
    };
    match separator {
        Some(colon) if colon < first_slash && host_start <= colon => {
            let host = SafeHost::parse(&url[..colon]);
            if !is_github_host(&host, &["github.com"]) {
                return Err(reject(
                    RemoteKind::ScpLike,
                    host,
                    RemoteRejection::NonGitHubHost,
                ));
            }
            parse_owner_name(&url[colon + 1..], RemoteKind::ScpLike, host)
        }
        _ if url.contains('/') || url.contains('\\') => Err(reject(
            RemoteKind::LocalPath,
            None,
            RemoteRejection::LocalPath,
        )),
        _ => Err(reject(
            RemoteKind::Unrecognized,
            None,
            RemoteRejection::Unparseable,
        )),
    }
}

fn parse_owner_name(
    path: &str,
    kind: RemoteKind,
    host: Option<SafeHost>,
) -> Result<RepoSlug, RepoError> {
    let path = path.trim_start_matches('/');
    let path = path.strip_suffix('/').unwrap_or(path);
    let path = path.strip_suffix(".git").unwrap_or(path);
    let segments: Vec<&str> = path.split('/').collect();
    if segments.len() > 2 {
        return Err(reject(kind, host, RemoteRejection::ExtraPathSegments));
    }
    if segments.len() < 2 || segments.iter().any(|s| s.is_empty()) {
        return Err(reject(kind, host, RemoteRejection::MissingOwnerOrName));
    }
    let (owner, name) = (segments[0], segments[1]);
    if !valid_owner(owner) || !valid_name(name) {
        return Err(reject(kind, host, RemoteRejection::InvalidOwnerOrName));
    }
    Ok(RepoSlug {
        owner: owner.to_owned(),
        name: name.to_owned(),
    })
}

/// Resolves the repository: the override when given (no subprocess), else
/// `git -C <repo_root> remote get-url origin`.
pub fn resolve_repo(
    override_value: Option<&str>,
    repo_root: &Path,
    runner: &dyn CommandRunner,
) -> Result<RepoSlug, RepoError> {
    if let Some(value) = override_value {
        return value.parse();
    }
    let root = repo_root.to_string_lossy();
    let out = match runner.run("git", &["-C", &root, "remote", "get-url", "origin"], None) {
        Ok(out) => out,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(RepoError::MissingOrigin {
                reason: OriginFailure::GitNotInstalled,
            });
        }
        Err(err) => {
            return Err(RepoError::MissingOrigin {
                reason: OriginFailure::SpawnFailed { kind: err.kind() },
            });
        }
    };
    // stderr is deliberately never inspected or retained: git may echo an
    // authenticated URL there.
    let reason = match out.code {
        Some(0) => return parse_remote_url(&out.stdout),
        Some(2) => OriginFailure::NoOriginRemote,
        Some(128) => OriginFailure::NotARepository,
        code => OriginFailure::GitFailed { code },
    };
    Err(RepoError::MissingOrigin { reason })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::{CommandOutput, SystemCommandRunner};
    use crate::testing::{FakeCommandRunner, assert_no_secret};

    const SECRETS: &[&str] = &["ghp_SECRET123", "Zq9SECRETzq9", "x-access-token"];

    fn slug(o: &str, n: &str) -> RepoSlug {
        RepoSlug {
            owner: o.into(),
            name: n.into(),
        }
    }

    #[test]
    fn accepted_remotes() {
        for url in [
            "https://github.com/o/n",
            "https://github.com/o/n.git",
            "https://github.com/o/n/",
            "https://github.com/o/n.git/",
            "https://user@github.com/o/n.git",
            "https://user:pw@github.com/o/n.git",
            "https://www.github.com/o/n",
            "https://GitHub.COM/o/n",
            "git@github.com:o/n.git",
            "git@github.com:o/n",
            "ssh://git@github.com/o/n.git",
            "ssh://git@github.com:22/o/n.git",
            "ssh://git@ssh.github.com:443/o/n.git",
            "  https://github.com/o/n.git\n",
        ] {
            assert_eq!(parse_remote_url(url).unwrap(), slug("o", "n"), "{url}");
        }
        assert_eq!(
            parse_remote_url("https://github.com/my-org/my.repo_x-1").unwrap(),
            slug("my-org", "my.repo_x-1")
        );
    }

    #[test]
    fn rejected_remotes() {
        use RemoteKind as K;
        use RemoteRejection as R;
        let cases: &[(&str, K, R, Option<&str>)] = &[
            (
                "https://gitlab.com/o/n.git",
                K::Https,
                R::NonGitHubHost,
                Some("gitlab.com"),
            ),
            (
                "https://github.example.com/o/n",
                K::Https,
                R::NonGitHubHost,
                Some("github.example.com"),
            ),
            (
                "git://github.com/o/n",
                K::Git,
                R::UnsupportedScheme,
                Some("github.com"),
            ),
            (
                "http://github.com/o/n",
                K::Http,
                R::UnsupportedScheme,
                Some("github.com"),
            ),
            (
                "https://github.com/o/n/tree/main",
                K::Https,
                R::ExtraPathSegments,
                Some("github.com"),
            ),
            (
                "https://github.com/o",
                K::Https,
                R::MissingOwnerOrName,
                Some("github.com"),
            ),
            (
                "https://github.com//n",
                K::Https,
                R::MissingOwnerOrName,
                Some("github.com"),
            ),
            (
                "https://github.com/o/",
                K::Https,
                R::MissingOwnerOrName,
                Some("github.com"),
            ),
            (
                "https://github.com/o!/n",
                K::Https,
                R::InvalidOwnerOrName,
                Some("github.com"),
            ),
            (
                "git@gitlab.com:o/n.git",
                K::ScpLike,
                R::NonGitHubHost,
                Some("gitlab.com"),
            ),
            ("/home/u/repo", K::LocalPath, R::LocalPath, None),
            ("../repo", K::LocalPath, R::LocalPath, None),
            ("file:///tmp/repo", K::File, R::UnsupportedScheme, None),
            ("", K::Unrecognized, R::Unparseable, None),
        ];
        for (url, kind, reason, host) in cases {
            match parse_remote_url(url) {
                Err(RepoError::UnsupportedRemote { summary, reason: r }) => {
                    assert_eq!(summary.kind, *kind, "{url}");
                    assert_eq!(r, *reason, "{url}");
                    assert_eq!(summary.host.as_ref().map(SafeHost::as_str), *host, "{url}");
                }
                other => panic!("{url}: {other:?}"),
            }
        }
    }

    #[test]
    fn override_validation() {
        assert_eq!("o/n".parse::<RepoSlug>().unwrap(), slug("o", "n"));
        assert_eq!(" o/n.git ".parse::<RepoSlug>().unwrap(), slug("o", "n"));
        let problem = |v: &str| match v.parse::<RepoSlug>() {
            Err(RepoError::InvalidOverride { problem }) => problem,
            other => panic!("{v}: {other:?}"),
        };
        assert_eq!(problem(""), OverrideProblem::Empty);
        assert_eq!(problem("  "), OverrideProblem::Empty);
        assert_eq!(problem("on"), OverrideProblem::MissingSlash);
        assert_eq!(problem("a/b/c"), OverrideProblem::TooManySlashes);
        assert_eq!(problem("/n"), OverrideProblem::InvalidOwner);
        assert_eq!(problem("o_x/n"), OverrideProblem::InvalidOwner);
        assert_eq!(problem("o/"), OverrideProblem::InvalidName);
        assert_eq!(problem("o/.git"), OverrideProblem::InvalidName);
        assert_eq!(problem("o/n!"), OverrideProblem::InvalidName);
        assert_eq!(problem("o/."), OverrideProblem::DotName);
        assert_eq!(problem("o/.."), OverrideProblem::DotName);
        assert_eq!(slug("o", "n").to_string(), "o/n");
    }

    #[test]
    fn safe_host_parsing_table() {
        let cases: &[(&str, Option<&str>)] = &[
            ("[::1]:8080", Some("[::1]")),
            ("u:p@[2001:DB8::1]", Some("[2001:db8::1]")),
            ("[fe80::1%25eth0]", None),
            ("2001:db8::1", None),
            ("[::1]junk", None),
            ("[::1]:99999x", None),
            ("gitlab.com:abc", None),
            ("GitLab.com:443", Some("gitlab.com")),
            (
                "x-access-token:ghp_SECRET123@github.com",
                Some("github.com"),
            ),
            ("10.0.0.1:22", Some("10.0.0.1")),
            ("Zq9_SECRET!", None),
            ("", None),
            ("-bad.com", None),
        ];
        for (input, expected) in cases {
            assert_eq!(
                SafeHost::parse(input).as_ref().map(SafeHost::as_str),
                *expected,
                "{input}"
            );
        }
    }

    #[test]
    fn scp_like_ipv6_host() {
        match parse_remote_url("git@[::1]:o/n.git") {
            Err(RepoError::UnsupportedRemote { summary, reason }) => {
                assert_eq!(summary.kind, RemoteKind::ScpLike);
                assert_eq!(summary.host.unwrap().as_str(), "[::1]");
                assert_eq!(reason, RemoteRejection::NonGitHubHost);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn bare_secret_override_is_never_echoed() {
        let runner = FakeCommandRunner::new();
        for (value, expected) in [
            ("ghp_SECRET123", OverrideProblem::MissingSlash),
            ("Zq9SECRETzq9", OverrideProblem::MissingSlash),
            ("o/Zq9SECRETzq9!", OverrideProblem::InvalidName),
            ("a/b/Zq9SECRETzq9", OverrideProblem::TooManySlashes),
        ] {
            let err = resolve_repo(Some(value), Path::new("."), &runner).unwrap_err();
            assert_eq!(
                err,
                RepoError::InvalidOverride { problem: expected },
                "{value}"
            );
            assert_no_secret(&err, SECRETS);
        }
        assert_eq!(runner.calls(), 0);
    }

    #[test]
    fn secret_in_rejected_remote_is_never_echoed() {
        use RemoteKind as K;
        use RemoteRejection as R;
        let cases: &[(&str, K, R, Option<&str>)] = &[
            (
                "https://gitlab.com/Zq9SECRETzq9/n.git",
                K::Https,
                R::NonGitHubHost,
                Some("gitlab.com"),
            ),
            (
                "https://github.com/o/n/Zq9SECRETzq9",
                K::Https,
                R::ExtraPathSegments,
                Some("github.com"),
            ),
            (
                "git@gitlab.com:Zq9SECRETzq9/n.git",
                K::ScpLike,
                R::NonGitHubHost,
                Some("gitlab.com"),
            ),
            (
                "git://github.com/Zq9SECRETzq9/n",
                K::Git,
                R::UnsupportedScheme,
                Some("github.com"),
            ),
            (
                "file:///tmp/Zq9SECRETzq9",
                K::File,
                R::UnsupportedScheme,
                None,
            ),
            (
                "/home/u/Zq9SECRETzq9/repo",
                K::LocalPath,
                R::LocalPath,
                None,
            ),
            ("Zq9SECRETzq9", K::Unrecognized, R::Unparseable, None),
            (
                "https://x-access-token:Zq9SECRETzq9@gitlab.com/o/n?t=Zq9SECRETzq9#Zq9SECRETzq9",
                K::Https,
                R::NonGitHubHost,
                Some("gitlab.com"),
            ),
            ("https://Zq9_SECRET!/o/n", K::Https, R::NonGitHubHost, None),
            (
                "https://x-access-token:ghp_SECRET123@gitlab.com/o/n.git",
                K::Https,
                R::NonGitHubHost,
                Some("gitlab.com"),
            ),
            (
                "https://u:ghp_SECRET123@github.com/o/n/extra",
                K::Https,
                R::ExtraPathSegments,
                Some("github.com"),
            ),
            (
                "ssh://tok:ghp_SECRET123@host/o/n",
                K::Ssh,
                R::NonGitHubHost,
                Some("host"),
            ),
            (
                "https://gitlab.com/o/n?token=ghp_SECRET123#ghp_SECRET123",
                K::Https,
                R::NonGitHubHost,
                Some("gitlab.com"),
            ),
        ];
        for (url, kind, reason, host) in cases {
            let err = parse_remote_url(url).unwrap_err();
            match &err {
                RepoError::UnsupportedRemote { summary, reason: r } => {
                    assert_eq!(summary.kind, *kind, "{url}");
                    assert_eq!(r, reason, "{url}");
                    assert_eq!(summary.host.as_ref().map(SafeHost::as_str), *host, "{url}");
                }
                other => panic!("{url}: {other:?}"),
            }
            assert_no_secret(&err, SECRETS);
        }
    }

    #[test]
    fn resolve_repo_override_short_circuits_git() {
        let runner = FakeCommandRunner::new();
        assert_eq!(
            resolve_repo(Some("o/n"), Path::new("/nowhere"), &runner).unwrap(),
            slug("o", "n")
        );
        assert_eq!(runner.calls(), 0);
    }

    #[test]
    fn resolve_repo_classifies_git_failures_without_echoing_stderr() {
        let leaky = "fatal: https://x-access-token:ghp_SECRET123@github.com/Zq9SECRETzq9/n.git";
        for (code, expected) in [
            (Some(2), OriginFailure::NoOriginRemote),
            (Some(128), OriginFailure::NotARepository),
            (Some(1), OriginFailure::GitFailed { code: Some(1) }),
            (None, OriginFailure::GitFailed { code: None }),
        ] {
            let runner = FakeCommandRunner::new();
            runner.push_output(CommandOutput {
                code,
                stdout: leaky.into(),
                stderr: leaky.into(),
            });
            let err = resolve_repo(None, Path::new("/r"), &runner).unwrap_err();
            assert_eq!(err, RepoError::MissingOrigin { reason: expected });
            assert_no_secret(&err, SECRETS);
            assert!(err.to_string().contains("[tickets.github].repo"));
            let call = &runner.invocations()[0];
            assert_eq!(call.0, "git");
            assert_eq!(call.1, ["-C", "/r", "remote", "get-url", "origin"]);
        }

        let runner = FakeCommandRunner::new();
        runner.push_error(io::ErrorKind::NotFound, "ghp_SECRET123 not found");
        let err = resolve_repo(None, Path::new("/r"), &runner).unwrap_err();
        assert_eq!(
            err,
            RepoError::MissingOrigin {
                reason: OriginFailure::GitNotInstalled
            }
        );
        assert_no_secret(&err, SECRETS);

        let runner = FakeCommandRunner::new();
        runner.push_error(io::ErrorKind::PermissionDenied, "Zq9SECRETzq9 denied");
        let err = resolve_repo(None, Path::new("/r"), &runner).unwrap_err();
        assert_eq!(
            err,
            RepoError::MissingOrigin {
                reason: OriginFailure::SpawnFailed {
                    kind: io::ErrorKind::PermissionDenied
                }
            }
        );
        assert_no_secret(&err, SECRETS);
    }

    #[test]
    fn resolve_repo_parses_successful_git_output() {
        let runner = FakeCommandRunner::new();
        runner.push_stdout("git@github.com:o/n.git\n");
        assert_eq!(
            resolve_repo(None, Path::new("/r"), &runner).unwrap(),
            slug("o", "n")
        );
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("git is installed");
        assert!(status.success(), "git {args:?}");
    }

    #[test]
    fn real_git_resolution() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        let err = resolve_repo(None, dir.path(), &SystemCommandRunner).unwrap_err();
        assert_eq!(
            err,
            RepoError::MissingOrigin {
                reason: OriginFailure::NoOriginRemote
            }
        );

        git(
            dir.path(),
            &["remote", "add", "origin", "git@github.com:o/n.git"],
        );
        assert_eq!(
            resolve_repo(None, dir.path(), &SystemCommandRunner).unwrap(),
            slug("o", "n")
        );

        let leaky = tempfile::tempdir().unwrap();
        git(leaky.path(), &["init", "-q"]);
        git(
            leaky.path(),
            &[
                "remote",
                "add",
                "origin",
                "https://u:Zq9SECRETzq9@gitlab.com/Zq9SECRETzq9/n.git",
            ],
        );
        let err = resolve_repo(None, leaky.path(), &SystemCommandRunner).unwrap_err();
        assert!(
            matches!(err, RepoError::UnsupportedRemote { .. }),
            "{err:?}"
        );
        assert_no_secret(&err, SECRETS);

        let not_repo = tempfile::tempdir().unwrap();
        let err = resolve_repo(None, not_repo.path(), &SystemCommandRunner).unwrap_err();
        assert!(matches!(err, RepoError::MissingOrigin { .. }), "{err:?}");
    }
}
