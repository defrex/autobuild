//! The GitHub `owner/name` grammar shared by the host's config validation and `ab-github`'s
//! repository resolution (ADR 015: core never links `ab-github`, so the pure grammar lives here).
//!
//! Errors classify, never echo input: a [`RepoSlugProblem`] carries no fragment of the value, so
//! a secret pasted into `repo = "…"` can never reach an error, log or Board post.

use std::fmt;

/// What was wrong with an `owner/name` value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepoSlugProblem {
    Empty,
    MissingSlash,
    TooManySlashes,
    InvalidOwner,
    InvalidName,
    DotName,
}

impl fmt::Display for RepoSlugProblem {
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

/// A GitHub owner: `[A-Za-z0-9-]+`.
pub fn valid_owner(owner: &str) -> bool {
    !owner.is_empty()
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// A GitHub repository name: `[A-Za-z0-9._-]+`, not `.` or `..`.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Splits a (trimmed) `owner/name[.git]` value into `(owner, name)` with any `.git` suffix
/// stripped. The error carries only the classification.
pub fn split_repo_slug(raw: &str) -> Result<(&str, &str), RepoSlugProblem> {
    let value = raw.trim();
    if value.is_empty() {
        return Err(RepoSlugProblem::Empty);
    }
    let (owner, name) = match value.matches('/').count() {
        0 => return Err(RepoSlugProblem::MissingSlash),
        1 => value.split_once('/').expect("one slash"),
        _ => return Err(RepoSlugProblem::TooManySlashes),
    };
    if !valid_owner(owner) {
        return Err(RepoSlugProblem::InvalidOwner);
    }
    let name = name.strip_suffix(".git").unwrap_or(name);
    if name == "." || name == ".." {
        return Err(RepoSlugProblem::DotName);
    }
    if !valid_name(name) {
        return Err(RepoSlugProblem::InvalidName);
    }
    Ok((owner, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_repo_slug_table() {
        assert_eq!(split_repo_slug("o/n"), Ok(("o", "n")));
        assert_eq!(split_repo_slug(" o/n.git "), Ok(("o", "n")));
        assert_eq!(split_repo_slug("my-org/re.po_x"), Ok(("my-org", "re.po_x")));
        let cases: &[(&str, RepoSlugProblem)] = &[
            ("", RepoSlugProblem::Empty),
            ("  ", RepoSlugProblem::Empty),
            ("on", RepoSlugProblem::MissingSlash),
            ("a/b/c", RepoSlugProblem::TooManySlashes),
            ("/n", RepoSlugProblem::InvalidOwner),
            ("o_x/n", RepoSlugProblem::InvalidOwner),
            ("o/", RepoSlugProblem::InvalidName),
            ("o/.git", RepoSlugProblem::InvalidName),
            ("o/n!", RepoSlugProblem::InvalidName),
            ("o/.", RepoSlugProblem::DotName),
            ("o/..", RepoSlugProblem::DotName),
        ];
        for (raw, want) in cases {
            assert_eq!(split_repo_slug(raw), Err(*want), "{raw:?}");
        }
    }

    #[test]
    fn problems_never_echo_input() {
        for raw in ["Zq9SECRETzq9", "o/Zq9SECRETzq9!", "a/b/Zq9SECRETzq9"] {
            let problem = split_repo_slug(raw).unwrap_err();
            assert!(!format!("{problem} {problem:?}").contains("Zq9SECRETzq9"));
        }
    }
}
