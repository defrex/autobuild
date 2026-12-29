# ADR 017: Skill Upgrades with a Pristine Baseline and Three-Way Merge

- **Status:** Decided (amended by [ADR 023](023-personal-by-default.md), [ADR 026](026-ticket-authoring-and-external-skill-discovery.md), and [ADR 030](030-tiered-deterministic-upgrades.md))
- **Date:** 2026-12-06
- **Hat:** Product

## Context

2.0 vendors each role skill into `.agents/skills/ab-<role>/SKILL.md` so a repository can change how agents behave by editing it. The runtime loads the vendored copy, or the embedded default if it is missing (`skills::load_skill`). Users edit vendored skills directly. That is how anyone expects skills to work, and it is how we expect users to customize 2.0 (`AGENTS.md`, "Product versus this repository's configuration").

There is no upgrade path today. `ab init` writes a skill only when it is missing. `ab init --overwrite-skills` replaces it outright and drops local edits. A repository that customizes its skills therefore has to choose between keeping its edits and getting new defaults. The defaults change often, because new CLI surface and SOP fixes land in the skills (`docs/notes/upgrade-1x-to-2x.md` §3, "Repo-specific skill customization").

1.x solved this with a tracked pristine baseline and a three-way merge in `ab upgrade`. In practice it held up well: merges were rarely noisy and the mechanism needed little maintenance once in place.

We considered an overlay alternative: leave the defaults untouched and load repository policy from a separate file alongside each skill. We rejected it (see Alternatives). It changes what a skill *is*, which makes skills harder to reason about and adds runtime machinery, while the problem only exists at upgrade time.

## Decision

Port the 1.x model, with three changes for 2.0: skills are written to merge cleanly, merge-aware agents know the contract, and upgrades run through the Board where they are visible.

### 1. Pristine baseline

- `ab init` records the exact bytes it installs for every file of `ab-<role>` under **`.agents/skills/.ab-pristine/ab-<role>/`**. The baseline is repository content and is meant to be committed with the skills.
- The baseline is **never edited by hand** and never loaded as a skill.
- The harness discovers live skills only. `.claude/skills/` links point at the live tree, never the pristine one. Codex (0.174.0) and Antigravity both skip dot-directories under `.agents/skills/` (checked 2026-12-06 with a scratch repo: a skill under `.agents/skills/.ab-pristine/` was not discovered, its live sibling was). If a future harness does discover it, move the baseline outside the discovery root (e.g. `.agents/.ab-pristine/`).
- Today's `ab init` warns about a leftover 1.x `.ab-pristine/`. That check now flags only entries that are not 2.0 roles (the 1.x and 2.0 skill names do not overlap).

### 2. Three-way merge per file

`ab skills upgrade` merges every distributed file as **base = pristine, local = live, incoming = embedded default** using `git merge-file` (Git is already a hard dependency). It always biases toward the local customization: upstream is adopted only where it does not collide with what the repository deliberately changed.

| Outcome | Meaning |
|---|---|
| `current` | Incoming equals pristine. Nothing written. |
| `adopted` | Live equals pristine. Incoming written to live and pristine. Also covers restoring a missing live file. |
| `merged` | Clean three-way merge. Live gets the merged result; pristine advances to incoming. |
| `conflicted` | Overlapping edits. Live and pristine are left **byte-untouched**; conflict markers are never written into a live skill. Goes to agent resolution (§4). |
| `installed` | Role missing from both trees. Installed fresh, as `ab init` does. |

- **Pristine advances to incoming, never to the merged result**, so local edits stay visible as a diff against upstream at the next upgrade.
- **No baseline** (repositories initialized before this ADR, including this one): live identical to incoming → adopt and record the baseline. Live different → `conflicted`, resolved two-way (live vs. incoming) with the same local bias.
- New upstream files are added. An upstream-removed file is deleted if unedited; a customized one is kept as a repository-local file and released from the baseline.
- `ab-*` skills that are not in the distribution are left alone.
- `--overwrite-skills` stays as an explicit reset to defaults, and now resets the baseline too.

### 3. Skills authored to merge cleanly

These are rules for the canonical skills in `skills/`, not for user repositories:

- **Customization slot.** Every canonical skill ends with a `## Repository Customizations` section containing only a short placeholder. Upstream never edits that section's body and keeps it last, so additions there never conflict. The section states that it takes precedence over the defaults above it. A repository can override a default without touching upstream text.
- **Merge note.** A one-line note right after the frontmatter says the file is vendored from Autobuild and three-way merged on upgrade, and asks editors to put repository policy in `## Repository Customizations` and to change upstream text only when they mean to change a default. Agents and humans editing the skill then know to separate the two.
- **Merge-friendly prose.** `git merge-file` is line-based, so a one-word upstream change in a long paragraph conflicts with any local edit to that paragraph. Canonical skills use semantic line breaks (one sentence per line). This is a one-time reflow of every skill, and it sharply cuts false conflicts.
- Upstream keeps headings stable and avoids wholesale rewrites of sections that users commonly customize.

### 4. Upgrades run as a build

Upgrades go through the normal build pipeline, so the agents doing them show up in the Builds pane and `#build-<slug>`, land under the Director's merge authority, and get a PR when a forge is configured.

1. **Detection.** On startup and on binary hot-reload, `ab up` compares the embedded defaults with the baseline. If they differ, it posts to `#intake` with the roles affected and wakes the Director. Until the upgrade lands, the runtime keeps loading the live skills as they are.
2. **Dispatch.** The Director files an upgrade ticket through the configured tracker (`Upgrade Autobuild skills to <version>`) and starts a build for it like any other ticket, applying normal queue judgment.
3. **Deterministic merge.** In the build worktree, `ab skills upgrade` applies every non-conflicting outcome and writes a report with the `conflicted` files and their three inputs.
4. **Agent resolution.** For conflicts, the Lead spawns the existing **`reconciler`** role (no new role). Its skill gains a section on skill-merge resolution. The resolution keeps the local intent, adopts upstream where it does not contradict it, and moves repository policy into `## Repository Customizations` where that makes the next merge cleaner.
5. **Deterministic validation.** `ab skills upgrade --check` must pass before merge. It requires no conflict markers, intact frontmatter `name`, baseline bytes equal to the embedded defaults, and unchanged clean regions. `ab verify` runs it automatically when the build touched `.agents/skills/`.
6. **Review and land.** `code-reviewer` reviews the skill diff for semantic conflicts that a clean textual merge can hide (for example, a customization that references a command upstream renamed). Acceptance testing is skipped unless the Lead judges otherwise. The Director lands it as usual.

`ab skills upgrade` also works on its own outside `ab up`, for scripts and for repositories not running the dispatcher. It applies the deterministic outcomes and reports conflicts; it never invokes an agent.

### 5. Merge guard (amends ADR 014)

The untracked-artifact exemption also covers `.agents/skills/.ab-pristine/ab-<role>/SKILL.md` when it is a regular file byte-equal to the embedded default. A baseline that differs from the embedded default is a pending upgrade and blocks, like a customized skill.

## Alternatives Rejected

- **Overlay files loaded alongside defaults.** This avoids merges, but changes the mental model of a skill from "the file the agent reads" to "a default plus a patch assembled at runtime". It adds load-time machinery and makes the effective instructions harder to see. It also only handles additions cleanly; changing a default still needs a merge or an override language. The customization slot (§3) gets most of the benefit without changing how skills load.
- **Overwrite on upgrade, policy only in `AGENTS.md`.** This loses role-specific policy, or pushes all of it into one repo-wide file that every role reads.
- **In-place `ab upgrade` with a hidden agent (1.x).** It works, but runs outside the Board: the user cannot watch it, it bypasses the Director's merge authority, and under a forge it commits straight to the base branch.

## Consequences

- Repositories can edit vendored skills freely and still take new defaults. Most upgrades are `adopted` or `merged` with no agent involved.
- Each upgrade costs one small build. That is the price of visibility and of going through the normal merge gates.
- The baseline doubles the skill files on disk and in the repository (the eight role skills plus the `ab-guide` files today).
- `ab skills upgrade` becomes a product command, documented in `docs/design/runtime.md`. The skill-customization item in `docs/notes/upgrade-1x-to-2x.md` §3 points here.
- The Director starts upgrade builds on its own, since the merge gates and review still apply. It adds a Briefing `FYI` when a conflict needed agent resolution.

## Implementation Notes

**2026-12-06 (§1, §2, §4.3, §4.5, §5; ticket #1553).** Full behavior is specified in [`design/runtime.md`](../design/runtime.md) §4 "Skill Upgrades".

- **Additive outcomes.** Beyond the §2 table, `ab skills upgrade` reports:
  - `removed`: an upstream-removed file whose live copy is unedited or already gone; live and pristine are deleted.
  - `released`: an upstream-removed file whose live copy is customized; only pristine is deleted.
  - `blocked`, with `kind` set to `unsafe_path`, `io_error`, `merge_failed`, `live_changed`, `unresolved_evidence` or `evidence_corrupt`.

  `adopted` also covers *resolution completion*. A rerun that finds a validated resolution whose pristine was not yet copied writes pristine ← incoming. Content conflicts (`conflicted`) stay separate from operator-fixable failures (`blocked`).
- **Path safety.** No skill tree is ever read or written through a symlink. A symlinked `.agents`, `.agents/skills`, role directory or leaf makes `ab init` (with or without `--overwrite-skills`) skip the affected roles with a warning (exit 0). A baseline-side fault only skips the baseline; the live install stands. Upgrade blocks the affected file, or refuses the run for shared parents.
- **"Unchanged clean regions" (§4.5).** Clean regions are defined by an anchor match against retained local evidence:
  - For each `conflicted` file, upgrade keeps the merge output (`.merged`) in a per-root record under `.autobuild/skills-upgrade/pending/`.
  - A resolution passes iff its lines are the merge's clean segments in order, with arbitrary content where the hunks were (exact prefix and suffix, greedy-leftmost middles, byte-exact whole lines).
  - Evidence is retired only by a later `ab skills upgrade` whose end-of-run re-probes show validated bytes (or, for removals, absence). Blocked outcomes, faults, crashes, recomputation and `--check` always carry it. A failing entry blocks recomputation of that file, so an out-of-hunk edit cannot be laundered into the next merge's "local".
  - Malformed or ambiguous records fail closed. Only an operator may delete them; agents escalate.
  - With no record (clean merges, other clones, CI), the rule passes vacuously.
- **R9: customization section (Lead ruling #2244).**
  - If a *clean* segment of the merge contains `## Repository Customizations`, everything after its first occurrence is exempt.
  - The heading must survive byte-unchanged, apart from trailing whitespace/CR, and text before it is still strictly checked.
  - A heading that appears only inside a conflict hunk gives no exemption.
  - Limitation: moving clean-merged text out of upstream sections into the customization section is a removal outside the hunks and fails `--check`. Make such moves in a follow-up change after the evidence retires.
- **Out of scope here:** `ab up` detection and the `#intake` notice (§4.1), Director/reconciler skill changes (§4.2, §4.4). Covered by #1554 below.

**2026-12-06 (§4.1, §4.2, §4.4, §4.6; ticket #1554).** Full behavior is in [`design/runtime.md`](../design/runtime.md) §4 "Detection in `ab up`".

- **Call site.** Detection runs once in `Supervisor::startup`, after the startup finalizer pass, so an upgrade build that lands in that pass is not reported as pending. There is no binary hot-reload path, so a replaced `ab` binary needs an `ab up` restart; a future reload path should call the same hook.
- **Dedupe key.** The notice is keyed by the embedded distribution fingerprint (FNV-1a-128 over every skill, path and byte) in a `skill_upgrade_notices` Board table, written in the same transaction as the post. The title uses the plain package version; the fingerprint is in the body. A new embedded set notifies again even while an older upgrade is pending. Rows are cleared only when detection positively finds every distributed skill current.
- **Fencing.** The post and the clear both check the supervisor holder inside `BEGIN IMMEDIATE`, so a supervisor that lost its lease cannot post or clear a successor's dedupe state. Detection faults (any path fault) leave the state untouched.
- **Abandoned upgrades.** A ticket the Director parks, closes or aborts is not re-notified for the same embedded defaults. This is a documented limitation: the next binary with different defaults notifies again.
- **Procedure in the binary.** The live skills are pre-upgrade by definition, so the first upgrade cannot rely on new skill sections. The notice carries the Director's whole procedure, and the read-only `ab skills upgrade --ticket-body` prints a version-matched ticket body (Lead procedure, verbatim `reconciler` handoff, code-review checks) from one embedded template. The canonical skills summarize it. Runtime skill loading is unchanged.
- **Lead exception.** The Lead runs `ab skills upgrade` and commits its deterministic outcomes itself before spawning any write-access specialist. This is a workflow exception to delegating implementation, not feature work.

**2026-12-07 (non-role distributed skills; ticket #1563).**

- **Distributed skills, not only roles.** The distribution is every role skill plus the non-role skills in `NON_ROLE_SKILLS`, starting with `ab-guide` (a `SKILL.md` and `references/*.md`). They share every mechanism in this ADR: the pristine baseline, `ab init` installation, `.claude/skills/` links, per-file three-way upgrades, `--check`, detection and the §5 merge-guard exemption (now covering every distributed file, live and baseline; see the ADR 014 amendment). They are never actors: `ab spawn`, `[roles.*]` and runner-override scopes keep rejecting them.
- **Reference files.** A non-role skill's `SKILL.md` keeps the §3 contract (merge note after the frontmatter, `## Repository Customizations` last, with "for this skill" in the placeholder). Each `references/*.md` opens with a merge note pointing at that `SKILL.md` slot and has no slot of its own.
- **Newly distributed skills.** §4.1 detection runs in two passes so it never depends on distribution order: it first probes every distributed skill's live and baseline directories (failing closed on any fault), then reports a skill absent from both trees as `no baseline` whenever another distributed skill is present. A repository that vendored only the roles is therefore notified once for the new distribution, and `ab skills upgrade` installs the new skill (`installed`). `--check` still skips a skill absent from both trees, so `ab verify` never fails a repository that has not upgraded yet.
- **1.x `ab-guide`.** 1.x also shipped an `ab-guide`, so it is no longer a leftover name and `.ab-pristine/ab-guide` is a 2.0 baseline. A 1.x guide surfaces through the existing signals (detection drift, a two-way `conflicted` `SKILL.md`, the preserved-non-symlink `.claude/skills/ab-guide` warning); there is no content heuristic. The guide's `references/migrate-1x.md` documents the replacement in both discovery roots.

**2026-12-12 (personal layout; ticket #1667, adapting this ADR per [ADR 023](023-personal-by-default.md)).** Full behavior is in [`design/runtime.md`](../design/runtime.md) §4 "Skill Upgrades" and [`design/setup.md`](../design/setup.md) §3.

- **Same mechanism, other tree.** Merge, evidence, gate and `--check` rules are unchanged. A personal upgrade targets the main checkout's `.autobuild/skills/` from any directory, build worktrees included, and never syncs `.claude/skills`.
- **Separate evidence stores.** Personal records and artifacts live under `.autobuild/skills-upgrade/personal/{pending,artifacts}/`. A `layout` field in the shared record was rejected: it would need `version: 2`, and older binaries (`deny_unknown_fields`, `version ≠ 1` is malformed) would then refuse every shared upgrade in the checkout. Personal records are never pruned for a vanished root.
- **Local notice, no build.** Ignored files cannot ship through a merge, so §4.1–§4.2 do not apply to personal skills. `ab up` posts `Local skill upgrade available` to `#general` with mentions and the Director wake suppressed; the headline deliberately avoids §4.1's prefix, which pre-upgrade Director skills map to "file the ticket". Dedupe rows are namespaced `personal:<fingerprint>` in the same table. `--ticket-body` fails with the embedded local procedure.
- **Agents.** The Director never files `Upgrade Autobuild skills to …` or starts a build for personal skills. The Lead's `Upgrade Autobuild to <version>` build upgrades only `ab` in a personal layout, and an `Upgrade Autobuild skills to …` build escalates before running anything.
