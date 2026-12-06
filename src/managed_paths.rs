//! Classification of untracked paths that Autobuild itself creates in a repository checkout.
//!
//! The merge guard (`git::merge_blocking_changes`) uses this to let `ab merge approve` land into
//! a target checkout whose only untracked content is Autobuild's own install output, while every
//! other change — and any modification of those artifacts — still blocks. See ADR 014.
//!
//! Two different kinds of exception exist:
//!
//! - **Reserved local state (`.autobuild/`)**: Autobuild's board, artifacts, and build worktrees.
//!   Its contents are deliberately *not* inspected; the directory is reserved for Autobuild.
//! - **Pristine installed skill artifacts**: matched exactly against what `ab init` writes, so a
//!   customized, retargeted, or replaced artifact counts as a user change. This includes the
//!   pristine skill baseline under `.agents/skills/.ab-pristine/` (ADR 017 §5, amending ADR 014):
//!   a baseline byte-equal to the embedded default is exempt; one that differs is a pending
//!   upgrade and blocks like a customized skill.

use std::fs;
use std::path::Path;

use crate::skill_fs::{self, Node};
use crate::skills::{
    ALL_ROLES, SkillDistribution, claude_skill_link_target, default_skill_content,
};

/// Reserved local-state directory prefix (as reported by `git status`, relative to the root).
pub const RESERVED_STATE_PREFIX: &str = ".autobuild/";

/// Returns `true` if the untracked path `rel_path` (relative to `worktree_root`, `/`-separated as
/// reported by `git status --porcelain`) is an Autobuild-managed artifact that must not block a
/// merge into this checkout:
///
/// 1. anything under `.autobuild/` (reserved local state; contents not inspected);
/// 2. `.claude/skills/ab-<role>` for a canonical role, when it is a symlink whose target is
///    byte-for-byte exactly `../../.agents/skills/ab-<role>`;
/// 3. `.agents/skills/ab-<role>/SKILL.md` for a canonical role, when it is a regular file whose
///    bytes equal the embedded default skill;
/// 4. `.agents/skills/.ab-pristine/ab-<role>/<file>` for a canonical role and a distributed file
///    of that role, when every ancestor is a real directory and the leaf is a regular file whose
///    bytes equal the embedded file. Anything else under `.ab-pristine/` blocks.
///
/// Callers must only pass **untracked** paths; tracked, staged, or deleted entries are always user
/// changes regardless of path. Paths that are not valid UTF-8, unknown roles, extra files, symlinked
/// parent directories, and any I/O error all return `false` (fail closed).
pub fn is_pristine_managed_artifact(worktree_root: &Path, rel_path: &Path) -> bool {
    let Some(rel) = rel_path.to_str() else {
        return false;
    };
    if rel.starts_with(RESERVED_STATE_PREFIX) {
        return true;
    }
    if let Some(skill_name) = rel.strip_prefix(".claude/skills/") {
        return canonical_skill_role(skill_name).is_some()
            && real_dirs(worktree_root, &[".claude", ".claude/skills"])
            && is_pristine_claude_link(worktree_root, skill_name);
    }
    if let Some(rest) = rel.strip_prefix(".agents/skills/.ab-pristine/") {
        return is_pristine_baseline(worktree_root, rel, rest);
    }
    if let Some(skill_name) = rel
        .strip_prefix(".agents/skills/")
        .and_then(|rest| rest.strip_suffix("/SKILL.md"))
    {
        let Some(role) = canonical_skill_role(skill_name) else {
            return false;
        };
        let skill_dir = format!(".agents/skills/{skill_name}");
        return real_dirs(worktree_root, &[".agents", ".agents/skills", &skill_dir])
            && is_pristine_vendored_skill(worktree_root, rel, role);
    }
    false
}

/// `ab-<role>` → `<role>` when `<role>` is one of the canonical roles.
fn canonical_skill_role(skill_name: &str) -> Option<&'static str> {
    let role = skill_name.strip_prefix("ab-")?;
    ALL_ROLES.iter().copied().find(|r| *r == role)
}

/// Every listed path exists and is a real directory (not a symlink to one).
fn real_dirs(root: &Path, rels: &[&str]) -> bool {
    rels.iter()
        .all(|rel| fs::symlink_metadata(root.join(rel)).is_ok_and(|m| m.file_type().is_dir()))
}

fn is_pristine_claude_link(root: &Path, skill_name: &str) -> bool {
    let link = root.join(".claude/skills").join(skill_name);
    let is_symlink = fs::symlink_metadata(&link).is_ok_and(|m| m.file_type().is_symlink());
    // Byte-exact on purpose (ADR 014): `Path ==` compares components, so it would accept
    // lexically equivalent spellings such as `skills/./ab-x`, `.agents//skills` or a trailing `/`.
    is_symlink
        && fs::read_link(&link).is_ok_and(|target| {
            target.as_os_str() == claude_skill_link_target(skill_name).as_os_str()
        })
}

/// Rule 4: `rest` is `ab-<role>/<file>` under `.agents/skills/.ab-pristine/`.
fn is_pristine_baseline(root: &Path, rel: &str, rest: &str) -> bool {
    let Some((skill_name, file)) = rest.split_once('/') else {
        return false;
    };
    if canonical_skill_role(skill_name).is_none() {
        return false;
    }
    let dist = SkillDistribution::embedded();
    let Some(expected) = dist.file(skill_name, file) else {
        return false;
    };
    matches!(skill_fs::probe(root, rel), Ok(Node::File(bytes)) if bytes == expected)
}

fn is_pristine_vendored_skill(root: &Path, rel: &str, role: &str) -> bool {
    let Some(expected) = default_skill_content(role) else {
        return false;
    };
    let path = root.join(rel);
    let is_file = fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file());
    is_file && fs::read(&path).is_ok_and(|bytes| bytes == expected.as_bytes())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tempfile::TempDir;

    use super::*;
    use crate::skills::{install_default_skills, sync_claude_skills};

    fn installed() -> TempDir {
        let tmp = TempDir::new().unwrap();
        install_default_skills(tmp.path(), false).unwrap();
        sync_claude_skills(tmp.path(), false).unwrap();
        tmp
    }

    fn check(root: &Path, rel: &str) -> bool {
        is_pristine_managed_artifact(root, Path::new(rel))
    }

    #[test]
    fn reserved_state_prefix_matches_without_inspecting_contents() {
        let tmp = TempDir::new().unwrap();
        // Contents are not inspected: paths need not even exist.
        for rel in [
            ".autobuild/",
            ".autobuild/board.db",
            ".autobuild/worktrees/foo/",
            ".autobuild/artifacts/x/y.log",
        ] {
            assert!(check(tmp.path(), rel), "{rel}");
        }
        for rel in [
            ".autobuild",
            ".autobuildx/board.db",
            "sub/.autobuild/board.db",
        ] {
            assert!(!check(tmp.path(), rel), "{rel}");
        }
    }

    #[test]
    fn pristine_vendored_skills_match_and_modified_or_unknown_do_not() {
        let tmp = installed();
        let root = tmp.path();
        for role in ALL_ROLES {
            assert!(
                check(root, &format!(".agents/skills/ab-{role}/SKILL.md")),
                "{role}"
            );
        }
        // Unknown role, extra files, non-SKILL.md, directory entries.
        fs::create_dir_all(root.join(".agents/skills/ab-unknown")).unwrap();
        fs::write(root.join(".agents/skills/ab-unknown/SKILL.md"), "x").unwrap();
        fs::write(root.join(".agents/skills/ab-coder/extra.md"), "x").unwrap();
        for rel in [
            ".agents/skills/ab-unknown/SKILL.md",
            ".agents/skills/ab-coder/extra.md",
            ".agents/skills/ab-coder/",
            ".agents/skills/ab-coder/nested/SKILL.md",
            ".agents/skills/coder/SKILL.md",
            ".agents/skills/ab-/SKILL.md",
        ] {
            assert!(!check(root, rel), "{rel}");
        }
        // Modified bytes (even a trailing newline) count as a user change.
        let coder = root.join(".agents/skills/ab-coder/SKILL.md");
        let mut bytes = fs::read(&coder).unwrap();
        bytes.push(b'\n');
        fs::write(&coder, &bytes).unwrap();
        assert!(!check(root, ".agents/skills/ab-coder/SKILL.md"));
        // Missing file fails closed.
        fs::remove_file(&coder).unwrap();
        assert!(!check(root, ".agents/skills/ab-coder/SKILL.md"));
    }

    #[cfg(unix)]
    #[test]
    fn claude_skill_links_match_only_exact_symlink_targets() {
        use std::os::unix::fs::symlink;

        let tmp = installed();
        let root = tmp.path();
        for role in ALL_ROLES {
            assert!(check(root, &format!(".claude/skills/ab-{role}")), "{role}");
        }
        assert!(!check(root, ".claude/skills/ab-coder/"));
        assert!(!check(root, ".claude/skills/ab-coder/SKILL.md"));

        // Non-role names never match, even when correctly linked.
        symlink(
            "../../.agents/skills/ab-custom",
            root.join(".claude/skills/ab-custom"),
        )
        .unwrap();
        assert!(!check(root, ".claude/skills/ab-custom"));

        // Retargeted symlink (even to an equivalent absolute path).
        let link = root.join(".claude/skills/ab-coder");
        fs::remove_file(&link).unwrap();
        symlink(root.join(".agents/skills/ab-coder"), &link).unwrap();
        assert!(!check(root, ".claude/skills/ab-coder"));

        // Replaced by a real directory.
        fs::remove_file(&link).unwrap();
        fs::create_dir(&link).unwrap();
        assert!(!check(root, ".claude/skills/ab-coder"));

        // Symlinked SKILL.md is not a pristine vendored file.
        let skill = root.join(".agents/skills/ab-tester/SKILL.md");
        let real = root.join("elsewhere.md");
        fs::copy(&skill, &real).unwrap();
        fs::remove_file(&skill).unwrap();
        symlink(&real, &skill).unwrap();
        assert!(!check(root, ".agents/skills/ab-tester/SKILL.md"));
    }

    #[cfg(unix)]
    #[test]
    fn claude_skill_links_reject_lexically_equivalent_targets() {
        use std::os::unix::fs::symlink;

        let tmp = installed();
        let root = tmp.path();
        let link = root.join(".claude/skills/ab-coder");
        let exact = claude_skill_link_target("ab-coder");
        let relink = |target: &Path| {
            fs::remove_file(&link).unwrap();
            symlink(target, &link).unwrap();
        };

        for spelling in [
            "../../.agents/skills/./ab-coder",
            "../../.agents//skills/ab-coder",
            "../../.agents/skills/ab-coder/",
            ".././../.agents/skills/ab-coder",
        ] {
            // Guard against a vacuous pass: `Path ==` treats each spelling as the exact target.
            assert_eq!(Path::new(spelling), exact.as_path(), "{spelling}");
            relink(Path::new(spelling));
            assert!(!check(root, ".claude/skills/ab-coder"), "{spelling}");
        }

        // A leading `./` is a distinct component (not lexically equivalent); still refused.
        relink(Path::new("./../../.agents/skills/ab-coder"));
        assert!(!check(root, ".claude/skills/ab-coder"));

        relink(&exact);
        assert!(check(root, ".claude/skills/ab-coder"));
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_parent_directories_fail_closed() {
        use std::os::unix::fs::symlink;

        let tmp = installed();
        let root = tmp.path();
        let elsewhere = TempDir::new().unwrap();
        // Move `.claude` elsewhere and alias it: the links still resolve, but the parent is a
        // symlink, so the entry is not one Autobuild installed in-tree.
        fs::rename(root.join(".claude"), elsewhere.path().join("claude")).unwrap();
        symlink(elsewhere.path().join("claude"), root.join(".claude")).unwrap();
        assert!(!check(root, ".claude/skills/ab-coder"));
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_paths_fail_closed_even_under_reserved_state() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let tmp = TempDir::new().unwrap();
        let rel = PathBuf::from(OsStr::from_bytes(b".autobuild/\xff.db"));
        assert!(!is_pristine_managed_artifact(tmp.path(), &rel));
    }

    #[test]
    fn pristine_baseline_matches_only_embedded_bytes_for_distributed_files() {
        let tmp = installed();
        let root = tmp.path();
        for role in ALL_ROLES {
            assert!(
                check(
                    root,
                    &format!(".agents/skills/.ab-pristine/ab-{role}/SKILL.md")
                ),
                "{role}"
            );
        }
        // Unknown or 1.x role, extra files, non-distributed names, directories.
        fs::create_dir_all(root.join(".agents/skills/.ab-pristine/ab-plan")).unwrap();
        fs::write(
            root.join(".agents/skills/.ab-pristine/ab-plan/SKILL.md"),
            "x",
        )
        .unwrap();
        fs::write(
            root.join(".agents/skills/.ab-pristine/ab-coder/extra.md"),
            "x",
        )
        .unwrap();
        fs::write(root.join(".agents/skills/.ab-pristine/stray.md"), "x").unwrap();
        for rel in [
            ".agents/skills/.ab-pristine/ab-plan/SKILL.md",
            ".agents/skills/.ab-pristine/ab-coder/extra.md",
            ".agents/skills/.ab-pristine/stray.md",
            ".agents/skills/.ab-pristine/ab-coder/",
            ".agents/skills/.ab-pristine/ab-coder",
            ".agents/skills/.ab-pristine/ab-unknown/SKILL.md",
        ] {
            assert!(!check(root, rel), "{rel}");
        }
        // Modified bytes block (a pending upgrade).
        let base = root.join(".agents/skills/.ab-pristine/ab-coder/SKILL.md");
        let mut bytes = fs::read(&base).unwrap();
        bytes.extend_from_slice(b"\n");
        fs::write(&base, &bytes).unwrap();
        assert!(!check(
            root,
            ".agents/skills/.ab-pristine/ab-coder/SKILL.md"
        ));
        fs::remove_file(&base).unwrap();
        assert!(!check(
            root,
            ".agents/skills/.ab-pristine/ab-coder/SKILL.md"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn pristine_baseline_symlinks_at_every_level_block() {
        use std::os::unix::fs::symlink;
        let rel = ".agents/skills/.ab-pristine/ab-coder/SKILL.md";
        // Leaf symlink to an identical copy.
        let tmp = installed();
        let root = tmp.path();
        let elsewhere = TempDir::new().unwrap();
        let copy = elsewhere.path().join("SKILL.md");
        fs::copy(root.join(rel), &copy).unwrap();
        fs::remove_file(root.join(rel)).unwrap();
        symlink(&copy, root.join(rel)).unwrap();
        assert!(!check(root, rel));

        // Role dir symlink.
        let tmp = installed();
        let root = tmp.path();
        let elsewhere = TempDir::new().unwrap();
        let role_dir = root.join(".agents/skills/.ab-pristine/ab-coder");
        fs::rename(&role_dir, elsewhere.path().join("ab-coder")).unwrap();
        symlink(elsewhere.path().join("ab-coder"), &role_dir).unwrap();
        assert!(!check(root, rel));

        // `.ab-pristine` symlink.
        let tmp = installed();
        let root = tmp.path();
        let elsewhere = TempDir::new().unwrap();
        let pristine = root.join(".agents/skills/.ab-pristine");
        fs::rename(&pristine, elsewhere.path().join("p")).unwrap();
        symlink(elsewhere.path().join("p"), &pristine).unwrap();
        assert!(!check(root, rel));
    }
}
