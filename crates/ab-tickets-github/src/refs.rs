//! Repository-qualified issue references (tickets.md §5.4).
//!
//! One structured parser serves every input. Foreign (other-repository)
//! references are well-formed; only the operations that would *create* a
//! cross-repository relation refuse them ([`require_local`]).

use ab_github::RepoSlug;

use crate::error::AdapterError;
use crate::ids::{fmt_id, parse_id};
use crate::mapping::Issue;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssueRef {
    pub owner: String,
    pub repo: String,
    pub number: u64,
}

impl IssueRef {
    pub fn local(slug: &RepoSlug, number: u64) -> Self {
        Self {
            owner: slug.owner().to_string(),
            repo: slug.name().to_string(),
            number,
        }
    }

    /// Owner and repository equal `slug` (case-insensitive).
    pub fn is_local(&self, slug: &RepoSlug) -> bool {
        self.owner.eq_ignore_ascii_case(slug.owner()) && self.repo.eq_ignore_ascii_case(slug.name())
    }

    /// `#n` for a local reference, `owner/repo#n` otherwise.
    pub fn canonical(&self, slug: &RepoSlug) -> String {
        if self.is_local(slug) {
            fmt_id(self.number)
        } else {
            format!("{}/{}#{}", self.owner, self.repo, self.number)
        }
    }

    /// Same repository (case-insensitive) and number.
    pub fn same(&self, other: &IssueRef) -> bool {
        self.number == other.number
            && self.owner.eq_ignore_ascii_case(&other.owner)
            && self.repo.eq_ignore_ascii_case(&other.repo)
    }
}

fn valid_owner(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 39
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn valid_repo(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 100
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn parse_number(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u64>().ok().filter(|n| *n > 0)
}

/// `#n`, `n`, `gh#n` → local; `owner/repo#n` → as written (local when it
/// names our repository). Malformed input is `-32002`; a well-formed foreign
/// reference is never refused here.
pub fn parse_ref(raw: &str, slug: &RepoSlug) -> Result<IssueRef, AdapterError> {
    let t = raw.trim();
    if t.contains('/') {
        let invalid = || {
            AdapterError::invalid_input(format!(
                "invalid issue reference `{t}`: expected `#<number>` or `owner/repo#<number>`"
            ))
        };
        let (path, num) = t.split_once('#').ok_or_else(invalid)?;
        let (owner, repo) = path.split_once('/').ok_or_else(invalid)?;
        if !valid_owner(owner) || !valid_repo(repo) {
            return Err(invalid());
        }
        let number = parse_number(num).ok_or_else(invalid)?;
        return Ok(IssueRef {
            owner: owner.to_string(),
            repo: repo.to_string(),
            number,
        });
    }
    Ok(IssueRef::local(slug, parse_id(t)?))
}

/// Path segments of `url` (scheme, host, query and fragment dropped).
fn segments(url: &str) -> Vec<&str> {
    let no_frag = url.split(['?', '#']).next().unwrap_or("");
    let path = match no_frag.find("://") {
        Some(i) => {
            let rest = &no_frag[i + 3..];
            rest.find('/').map(|j| &rest[j..]).unwrap_or("")
        }
        None => no_frag,
    };
    path.split('/').filter(|s| !s.is_empty()).collect()
}

/// Host-agnostic suffix match on `…/repos/{o}/{r}/issues/{n}` (works for
/// `api.github.com` and GHES `…/api/v3/…` bases).
pub fn from_issue_api_url(url: &str) -> Option<IssueRef> {
    let segs = segments(url);
    let [.., repos, owner, repo, issues, n] = segs.as_slice() else {
        return None;
    };
    if *repos != "repos" || *issues != "issues" || !valid_owner(owner) || !valid_repo(repo) {
        return None;
    }
    Some(IssueRef {
        owner: owner.to_string(),
        repo: repo.to_string(),
        number: parse_number(n)?,
    })
}

/// `…/repos/{o}/{r}` → `(o, r)`.
pub(crate) fn from_repository_url(url: &str) -> Option<(String, String)> {
    let segs = segments(url);
    let [.., repos, owner, repo] = segs.as_slice() else {
        return None;
    };
    (*repos == "repos" && valid_owner(owner) && valid_repo(repo))
        .then(|| (owner.to_string(), repo.to_string()))
}

/// `…/{o}/{r}/issues/{n}` (an issue `html_url`).
fn from_html_url(url: &str) -> Option<IssueRef> {
    let segs = segments(url);
    let [.., owner, repo, issues, n] = segs.as_slice() else {
        return None;
    };
    if *issues != "issues" || !valid_owner(owner) || !valid_repo(repo) {
        return None;
    }
    Some(IssueRef {
        owner: owner.to_string(),
        repo: repo.to_string(),
        number: parse_number(n)?,
    })
}

/// The repository-qualified reference of an issue object returned by the
/// API: `repository_url` + `number`, else `url`, else `html_url`. `None` is
/// never assumed local; callers fail closed.
pub fn ref_of(issue: &Issue) -> Option<IssueRef> {
    if let Some((owner, repo)) = issue
        .repository_url
        .as_deref()
        .and_then(from_repository_url)
        && issue.number > 0
    {
        return Some(IssueRef {
            owner,
            repo,
            number: issue.number,
        });
    }
    if let Some(r) = issue.url.as_deref().and_then(from_issue_api_url) {
        return Some(r);
    }
    (!issue.html_url.is_empty())
        .then(|| from_html_url(&issue.html_url))
        .flatten()
}

/// The permission gate for operations that would create a relation
/// (`create.blocked_by`, `add_blocker`, `parent_id`): a foreign reference is
/// `-32002`.
pub fn require_local(r: &IssueRef, slug: &RepoSlug, what: &str) -> Result<u64, AdapterError> {
    if r.is_local(slug) {
        Ok(r.number)
    } else {
        Err(AdapterError::invalid_input(format!(
            "cross-repository {what} must be added on GitHub ({})",
            r.canonical(slug)
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slug() -> RepoSlug {
        "octo/widgets".parse().unwrap()
    }

    #[test]
    fn parses_local_and_foreign() {
        let sl = slug();
        for raw in [
            "#7",
            "7",
            "gh#7",
            " GH#7 ",
            "Octo/Widgets#7",
            "octo/widgets#7",
        ] {
            let r = parse_ref(raw, &sl).unwrap();
            assert!(r.is_local(&sl), "{raw}");
            assert_eq!(r.number, 7);
            assert_eq!(r.canonical(&sl), "#7");
        }
        let f = parse_ref("other/repo#7", &sl).unwrap();
        assert!(!f.is_local(&sl));
        assert_eq!(f.canonical(&sl), "other/repo#7");
        assert!(f.same(&parse_ref("Other/Repo#7", &sl).unwrap()));
        assert!(!f.same(&parse_ref("#7", &sl).unwrap()));
        assert!(parse_ref("my-org/re_po.js#12", &sl).is_ok());
    }

    #[test]
    fn rejects_malformed() {
        let sl = slug();
        for raw in [
            "o/#7", "#0", "x/y#", "/r#1", "o/r#0", "o/r#x", "o/r/s#1", "o r/x#1", "junk", "",
            "o/r", "-o/r#1", "o/..#1", "💥/r#1", "o/r#💥",
        ] {
            let e = parse_ref(raw, &sl).unwrap_err();
            assert_eq!(e.code, ab_ticket_protocol::ERR_INVALID_INPUT, "{raw}");
        }
    }

    #[test]
    fn api_urls() {
        let r = from_issue_api_url("https://api.github.com/repos/octo/widgets/issues/5").unwrap();
        assert_eq!(
            (r.owner.as_str(), r.repo.as_str(), r.number),
            ("octo", "widgets", 5)
        );
        let g = from_issue_api_url("https://ghe.example.com/api/v3/repos/Other/Repo/issues/9?x=1")
            .unwrap();
        assert_eq!(
            (g.owner.as_str(), g.repo.as_str(), g.number),
            ("Other", "Repo", 9)
        );
        for bad in [
            "",
            "https://api.github.com/repos/octo/widgets/pulls/5",
            "https://api.github.com/repos/octo/widgets/issues/0",
            "https://api.github.com/repos/octo/widgets/issues",
            "https://api.github.com/octo/widgets/issues/5",
        ] {
            assert!(from_issue_api_url(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn ref_of_fallback_chain() {
        let mut i = Issue {
            number: 7,
            repository_url: Some("https://api.github.com/repos/other/repo".into()),
            url: Some("https://api.github.com/repos/octo/widgets/issues/99".into()),
            html_url: "https://github.com/x/y/issues/1".into(),
            ..Issue::default()
        };
        let r = ref_of(&i).unwrap();
        assert_eq!((r.owner.as_str(), r.number), ("other", 7));
        i.repository_url = None;
        let r = ref_of(&i).unwrap();
        assert_eq!((r.owner.as_str(), r.number), ("octo", 99));
        i.url = None;
        let r = ref_of(&i).unwrap();
        assert_eq!((r.owner.as_str(), r.repo.as_str(), r.number), ("x", "y", 1));
        i.html_url = String::new();
        assert!(ref_of(&i).is_none());
        i.repository_url = Some("garbage".into());
        assert!(ref_of(&i).is_none());
    }

    #[test]
    fn require_local_gate() {
        let sl = slug();
        assert_eq!(
            require_local(&IssueRef::local(&sl, 3), &sl, "blockers").unwrap(),
            3
        );
        let e =
            require_local(&parse_ref("other/repo#7", &sl).unwrap(), &sl, "blockers").unwrap_err();
        assert_eq!(e.code, ab_ticket_protocol::ERR_INVALID_INPUT);
        assert_eq!(
            e.message,
            "cross-repository blockers must be added on GitHub (other/repo#7)"
        );
    }
}
