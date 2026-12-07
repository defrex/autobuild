# ADR 014: Merge Guard Ignores Autobuild-Managed Artifacts

- **Status:** Decided
- **Date:** 2026-12-05
- **Amended:** 2026-12-06 by [ADR 017](017-skill-upgrades.md) §5 (pristine skill baseline exemption)

## Context

`ab merge approve` refuses to merge into a checkout of the target branch that has uncommitted changes (`DirtyTargetWorktreeError`, [`design/runtime.md`](../design/runtime.md) §Local Merge Execution step 5). Until this change, "uncommitted changes" meant any line of `git status --porcelain`, untracked files included.

A fresh `ab init` leaves several untracked roots in the repository:

- `.autobuild/`: the Board, artifacts, and nested build worktrees. Nothing ignored it, even though [`design/board.md`](../design/board.md) called it "gitignored".
- `.agents/skills/ab-<role>/SKILL.md`: vendored default skills.
- `.claude/skills/ab-<role>`: relative symlinks to `../../.agents/skills/ab-<role>`.
- `autobuild.toml`: the starter configuration.

So in any repository that had not committed these, Autobuild's own install output blocked every merge into the main checkout (T-42; on `main-v2` it was worked around by committing the symlinks).

Two Git behaviours constrain the fix. If a merge would add a path that exists **untracked** in the target, Git refuses the merge ("untracked working tree files would be overwritten") and nothing is lost. If the path is **ignored**, Git silently overwrites it.

## Decision

1. **The guard ignores a narrow set of untracked managed artifacts.** The target is listed with `git status --porcelain=v1 -z --untracked-files=all`. Only entries with status `??` may be exempted. Any tracked, staged, deleted, renamed, or typechanged entry blocks, even on a managed path, so repositories that commit their skills keep full protection. The two exemptions differ in kind:
   - **Reserved local state: `.autobuild/`.** Any untracked path under `.autobuild/` is exempt. Its contents are deliberately *not* inspected. The directory is reserved for Autobuild's local state (Board, artifacts, build worktrees), and nothing in it is repository content.
   - **Pristine installed skill artifacts**, matched exactly against what `ab init` writes:
     - `.claude/skills/ab-<role>` for a canonical role: it must be a symlink whose target is exactly `../../.agents/skills/ab-<role>` (`skills::claude_skill_link_target`, shared with the installer).
     - `.agents/skills/ab-<role>/SKILL.md` for a canonical role: it must be a regular file whose bytes equal the embedded default skill.
     - `.agents/skills/.ab-pristine/ab-<role>/<file>` for a canonical role and a file Autobuild distributes for it (*amended by ADR 017 §5, 2026-12-06*): it must be a regular file whose bytes equal the embedded file. A baseline that differs is a pending upgrade and blocks like a customized skill. Anything else under `.ab-pristine/` (unknown or 1.x roles, extra files) blocks.
     - The parent directories must be real directories, not symlinks.

   Everything else is a user change and blocks. That includes customized skills, retargeted links, links replaced by directories, extra files, non-role `ab-*` names, untracked `autobuild.toml`, and paths that are not valid UTF-8. Malformed `git status` output and I/O errors also fail closed.
2. **The refusal names the offending entries.** For example: `has uncommitted changes (main checkout): ?? notes.txt, M README.md (+2 more)`, capped at five entries.
3. **`ab init` adds `/.autobuild/` to the repository's local exclude file** (`git rev-parse --git-path info/exclude`, which is shared across linked worktrees). It only appends, and only when that exact line is missing. Failure is a warning. This keeps Board state and nested worktrees out of `git add -A`, as `design/board.md` always intended. Repositories initialized earlier are covered by item 1 without re-running init.
4. **`autobuild.toml` stays dirty when untracked.** It is repository policy (for example `[verify].commands`) that build worktrees only see once it is committed. A repository is merge-ready after `ab init` once `autobuild.toml` is committed. Skills may stay uncommitted.
5. **Other cleanliness checks are unchanged.** The build-worktree check in `ab merge approve` and `ab verify`'s before/after check stay strict (`is_clean`), because receipts must describe the exact tree.

## Alternatives Rejected

- **Add the skill paths to `info/exclude` too.** Ignored files are silently overwritten by merges, and a pattern cannot tell an Autobuild symlink from a user-replaced directory. Teams would also need `git add -f` to commit skills, and already-initialized repositories would keep tripping the guard until init was re-run.
- **Have `ab init` tell users to commit the artifacts.** This still blocks merges for anyone who doesn't, which is the reported failure.
- **Exempt every `ab-*` path by prefix.** That would let customized or replaced skills, which are real user changes, through the guard.

## Consequences

- After a fresh `ab init` and a commit of `autobuild.toml`, `ab merge approve` lands without manual cleanup. Real dirt, including edits to vendored skills, still refuses, and the error says which paths.
- If a build branch commits a skill path that exists untracked in the target, Git refuses the merge without touching the untracked copy. The operator commits or removes the local copy and retries.
- Anything a user puts under `.autobuild/` is invisible to the guard by design. The directory is reserved for Autobuild.

## Amendments

- **2026-12-06, ADR 017 §5.** The pristine skill baseline that `ab init` and `ab skills upgrade` record under `.agents/skills/.ab-pristine/ab-<role>/` is a managed artifact too. An untracked baseline file byte-equal to the embedded default is exempt (`managed_paths` rule 4); a differing one blocks. See [`design/runtime.md`](../design/runtime.md) §3 and "Skill Upgrades".
- **2026-12-07, #1563 (non-role distributed skills).** The exemptions cover every distributed skill, not only the canonical roles: the eight role skills plus non-role skills such as `ab-guide`. For each, `.claude/skills/ab-<name>` is exempt under the same exact-target rule, and every file Autobuild distributes for it is exempt in both the live tree (`.agents/skills/ab-<name>/<file>`, including nested files such as `references/cli.md`) and the baseline (`.agents/skills/.ab-pristine/ab-<name>/<file>`) when it is a regular file byte-equal to the embedded file and every ancestor, nested directories included, is a real directory (`managed_paths` rules 3 and 4, both via `skill_fs::probe`). Extra files, edited files, symlinked leaves or directories, unknown `ab-*` names and tracked changes still block.
