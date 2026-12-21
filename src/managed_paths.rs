//! Classification of untracked paths that Autobuild itself creates in a repository checkout.
//!
//! The merge guard (`git::merge_blocking_changes`) uses this to let `ab merge approve` land into
//! a target checkout whose only untracked content is Autobuild's own install output, while every
//! other change — and any modification of those artifacts — still blocks. See ADR 014.
//!
//! Two different kinds of exception exist:
//!
//! - **Reserved local state (`.autobuild/`)**: Autobuild's board, artifacts, and legacy build
//!   worktrees (new ones live outside the checkout).
//!   Its contents are deliberately *not* inspected; the directory is reserved for Autobuild.
//! - **Pristine installed skill artifacts**: matched exactly against what `ab init` writes, so a
//!   customized, retargeted, or replaced artifact counts as a user change. This covers every
//!   distributed skill (the roles and the non-role skills such as `ab-guide`) and every file it
//!   distributes, including nested `references/` files, plus the pristine skill baseline under
//!   `.agents/skills/.ab-pristine/` (ADR 017 §5, amending ADR 014): a baseline byte-equal to the
//!   embedded default is exempt; one that differs is a pending upgrade and blocks like a
//!   customized skill.

use std::fs;
use std::path::Path;

use crate::skill_fs::{self, Node};
use crate::skills::{SkillDistribution, claude_skill_link_target, is_distributed_skill};

/// Reserved local-state directory prefix (as reported by `git status`, relative to the root).
pub const RESERVED_STATE_PREFIX: &str = ".autobuild/";

/// Returns `true` if the untracked path `rel_path` (relative to `worktree_root`, `/`-separated as
/// reported by `git status --porcelain`) is an Autobuild-managed artifact that must not block a
/// merge into this checkout:
///
/// 1. anything under `.autobuild/` (reserved local state; contents not inspected);
/// 2. `.claude/skills/<skill>` for a distributed skill, when it is a symlink whose target is
///    byte-for-byte exactly `../../.agents/skills/<skill>`;
/// 3. `.agents/skills/<skill>/<file>` for a distributed skill and a distributed file of that skill
///    (e.g. `SKILL.md` or `references/<f>.md`), when every ancestor is a real directory and the
///    leaf is a regular file whose bytes equal the embedded file;
/// 4. `.agents/skills/.ab-pristine/<skill>/<file>`, under the same conditions as rule 3. Anything
///    else under `.ab-pristine/` blocks.
///
/// Callers must only pass **untracked** paths; tracked, staged, or deleted entries are always user
/// changes regardless of path. Paths that are not valid UTF-8, unknown skills, extra files,
/// symlinked parent directories, and any I/O error all return `false` (fail closed).
pub fn is_pristine_managed_artifact(worktree_root: &Path, rel_path: &Path) -> bool {
    let Some(rel) = rel_path.to_str() else {
        return false;
    };
    if rel.starts_with(RESERVED_STATE_PREFIX) {
        return true;
    }
    if let Some(skill_name) = rel.strip_prefix(".claude/skills/") {
        return is_distributed_skill(skill_name)
            && real_dirs(worktree_root, &[".claude", ".claude/skills"])
            && is_pristine_claude_link(worktree_root, skill_name);
    }
    if let Some(rest) = rel.strip_prefix(".agents/skills/.ab-pristine/") {
        return is_pristine_distributed_file(worktree_root, rel, rest);
    }
    if let Some(rest) = rel.strip_prefix(".agents/skills/") {
        return is_pristine_distributed_file(worktree_root, rel, rest);
    }
    false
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

/// Rules 3 and 4: `rest` is `<skill>/<file>` under `.agents/skills/` (live) or
/// `.agents/skills/.ab-pristine/` (baseline), and `rel` is the full path. The leaf must be a
/// distributed file of a distributed skill; [`skill_fs::probe`] fails closed on any symlinked or
/// non-directory ancestor (`.agents`, `.agents/skills`, `.ab-pristine`, the skill dir, a nested
/// dir such as `references/`) and on a symlinked or non-regular leaf.
fn is_pristine_distributed_file(root: &Path, rel: &str, rest: &str) -> bool {
    let Some((skill_name, file)) = rest.split_once('/') else {
        return false;
    };
    if !is_distributed_skill(skill_name) {
        return false;
    }
    let dist = SkillDistribution::embedded();
    let Some(expected) = dist.file(skill_name, file) else {
        return false;
    };
    matches!(skill_fs::probe(root, rel), Ok(Node::File(bytes)) if bytes == expected)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tempfile::TempDir;

    use super::*;
    use crate::skills::{
        ALL_ROLES, distributed_skill_names, install_default_skills, sync_claude_skills,
    };

    /// Every distributed `(skill, file)` pair, e.g. `("ab-guide", "references/cli.md")`.
    fn distributed_files() -> Vec<(String, String)> {
        let dist = SkillDistribution::embedded();
        dist.skills()
            .flat_map(|skill| {
                dist.files(skill)
                    .unwrap()
                    .keys()
                    .map(move |rel| (skill.to_string(), rel.clone()))
            })
            .collect()
    }

    /// A distributed nested reference file of `ab-guide`.
    fn guide_reference() -> String {
        distributed_files()
            .into_iter()
            .find(|(skill, rel)| skill == "ab-guide" && rel.starts_with("references/"))
            .map(|(_, rel)| rel)
            .expect("ab-guide ships references")
    }

    fn installed() -> TempDir {
        let tmp = TempDir::new().unwrap();
        install_default_skills(&crate::skills::SkillTree::shared(tmp.path()), false).unwrap();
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
        let files = distributed_files();
        assert!(files.len() > ALL_ROLES.len(), "{files:?}");
        for (skill, rel) in &files {
            assert!(
                check(root, &format!(".agents/skills/{skill}/{rel}")),
                "{skill}/{rel}"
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
        for skill in distributed_skill_names() {
            assert!(check(root, &format!(".claude/skills/{skill}")), "{skill}");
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
        for (skill, rel) in distributed_files() {
            assert!(
                check(root, &format!(".agents/skills/.ab-pristine/{skill}/{rel}")),
                "{skill}/{rel}"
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

    /// `ab-guide` is a non-role distributed skill with nested `references/`: its pristine files
    /// are exempt in the live tree, the baseline and `.claude/skills`, and every change blocks.
    #[test]
    fn guide_references_are_exempt_only_when_pristine() {
        let reference = guide_reference();
        let live = format!(".agents/skills/ab-guide/{reference}");
        let base = format!(".agents/skills/.ab-pristine/ab-guide/{reference}");
        let tmp = installed();
        let root = tmp.path();
        for rel in [
            ".agents/skills/ab-guide/SKILL.md",
            live.as_str(),
            ".agents/skills/.ab-pristine/ab-guide/SKILL.md",
            base.as_str(),
            ".claude/skills/ab-guide",
        ] {
            assert!(check(root, rel), "{rel}");
        }

        // Modified reference (live and baseline).
        for rel in [&live, &base] {
            let path = root.join(rel);
            let pristine = fs::read(&path).unwrap();
            let mut bytes = pristine.clone();
            bytes.extend_from_slice(b"local edit\n");
            fs::write(&path, &bytes).unwrap();
            assert!(!check(root, rel), "{rel}");
            fs::write(&path, &pristine).unwrap();
            assert!(check(root, rel), "{rel}");
        }

        // Extra files, unknown skills and directory entries.
        fs::write(root.join(".agents/skills/ab-guide/references/x.md"), "x").unwrap();
        fs::write(
            root.join(".agents/skills/.ab-pristine/ab-guide/references/x.md"),
            "x",
        )
        .unwrap();
        fs::create_dir_all(root.join(".agents/skills/ab-guidex")).unwrap();
        fs::write(root.join(".agents/skills/ab-guidex/SKILL.md"), "x").unwrap();
        for rel in [
            ".agents/skills/ab-guide/references/x.md",
            ".agents/skills/.ab-pristine/ab-guide/references/x.md",
            ".agents/skills/ab-guidex/SKILL.md",
            ".claude/skills/ab-guidex",
            ".agents/skills/ab-guide/references/",
            ".agents/skills/ab-guide/references",
            ".agents/skills/guide/SKILL.md",
        ] {
            assert!(!check(root, rel), "{rel}");
        }
    }

    /// `ab-tickets` (ADR 026) is a non-role distributed skill too: its pristine `SKILL.md` is
    /// exempt live, in the baseline and through the `.claude/skills` link; an edit blocks.
    #[test]
    fn tickets_skill_is_exempt_only_when_pristine() {
        let tmp = installed();
        let root = tmp.path();
        let live = ".agents/skills/ab-tickets/SKILL.md";
        let base = ".agents/skills/.ab-pristine/ab-tickets/SKILL.md";
        for rel in [live, base, ".claude/skills/ab-tickets"] {
            assert!(check(root, rel), "{rel}");
        }
        for rel in [live, base] {
            let path = root.join(rel);
            let pristine = fs::read(&path).unwrap();
            let mut bytes = pristine.clone();
            bytes.extend_from_slice(b"local edit\n");
            fs::write(&path, &bytes).unwrap();
            assert!(!check(root, rel), "{rel}");
            fs::write(&path, &pristine).unwrap();
            assert!(check(root, rel), "{rel}");
        }
        for rel in [
            ".agents/skills/tickets/SKILL.md",
            ".agents/skills/ab-ticketsx/SKILL.md",
            ".agents/skills/ab-tickets/extra.md",
        ] {
            assert!(!check(root, rel), "{rel}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn guide_reference_symlinks_block_live_and_baseline() {
        use std::os::unix::fs::symlink;
        let reference = guide_reference();
        for prefix in [
            ".agents/skills/ab-guide",
            ".agents/skills/.ab-pristine/ab-guide",
        ] {
            let rel = format!("{prefix}/{reference}");

            // Nested leaf symlink to identical bytes elsewhere.
            let tmp = installed();
            let root = tmp.path();
            let elsewhere = TempDir::new().unwrap();
            let copy = elsewhere.path().join("copy.md");
            fs::copy(root.join(&rel), &copy).unwrap();
            fs::remove_file(root.join(&rel)).unwrap();
            symlink(&copy, root.join(&rel)).unwrap();
            assert_eq!(fs::read(root.join(&rel)).unwrap(), fs::read(&copy).unwrap());
            assert!(!check(root, &rel), "leaf symlink {rel}");

            // Symlinked `references/` directory holding identical files.
            let tmp = installed();
            let root = tmp.path();
            let elsewhere = TempDir::new().unwrap();
            let refs = root.join(prefix).join("references");
            fs::rename(&refs, elsewhere.path().join("references")).unwrap();
            symlink(elsewhere.path().join("references"), &refs).unwrap();
            assert!(root.join(&rel).is_file());
            assert!(!check(root, &rel), "symlinked references/ {rel}");
            // SKILL.md beside it is unaffected.
            assert!(check(root, &format!("{prefix}/SKILL.md")));

            // Symlinked skill directory.
            let tmp = installed();
            let root = tmp.path();
            let elsewhere = TempDir::new().unwrap();
            let skill_dir = root.join(prefix);
            fs::rename(&skill_dir, elsewhere.path().join("ab-guide")).unwrap();
            symlink(elsewhere.path().join("ab-guide"), &skill_dir).unwrap();
            assert!(!check(root, &rel), "symlinked skill dir {rel}");
            assert!(!check(root, &format!("{prefix}/SKILL.md")));
        }
    }

    #[cfg(unix)]
    #[test]
    fn guide_claude_link_matches_only_the_exact_target() {
        use std::os::unix::fs::symlink;
        let tmp = installed();
        let root = tmp.path();
        let link = root.join(".claude/skills/ab-guide");
        let exact = claude_skill_link_target("ab-guide");
        assert_eq!(fs::read_link(&link).unwrap(), exact);
        for spelling in [
            "../../.agents/skills/./ab-guide",
            "../../.agents/skills/ab-guide/",
            "../../.agents/skills/ab-coder",
        ] {
            fs::remove_file(&link).unwrap();
            symlink(spelling, &link).unwrap();
            assert!(!check(root, ".claude/skills/ab-guide"), "{spelling}");
        }
        fs::remove_file(&link).unwrap();
        symlink(&exact, &link).unwrap();
        assert!(check(root, ".claude/skills/ab-guide"));
    }
}
