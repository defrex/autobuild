# ADR 023: Personal setup by default

Product: Let a developer use Autobuild before asking a team to adopt it.

- **Status:** Decided
- **Date:** 2026-12-12
- **Amends:** [ADR 022](022-agent-driven-init-and-doctor.md) (first run and setup destinations) and [ADR 017](017-skill-upgrades.md) (personal upgrades).
- **Amended:** 2026-12-21 by [ADR 026](026-ticket-authoring-and-external-skill-discovery.md) (user-chosen external-agent discovery for non-role skills via `ab skills install --user` or `--local`).

## Context

A developer can choose an IDE independently, then share useful project settings once teammates want them. Trying Autobuild should require the same level of coordination. Today the recommended setup creates files that need review and a commit before a build can land. Skipping setup works in some cases because the runner carries embedded skills, but leaves customization, diagnostics and upgrades awkward.

## Decision

On a fresh checkout, start with `ab up`. Keep the full project configuration and editable skills in the ignored `.autobuild/` directory. Offer `ab init --shared` to publish a reviewable setup into the working tree. Respect existing shared installations. Both arrangements use the same runners, Board, worktrees, verification, adapters and merge rules.

Select one primary configuration and its corresponding skills together. Keep the restricted local override layer in both arrangements. Relaxing that layer to permit verification or merge policy would also allow silent overrides of team policy. Hiding ordinary shared files with Git exclusions would risk losing work on checkout and leave agent discovery files in the project.

## Consequences

Personal skills can evolve independently of the team. Autobuild supplies them to its agents directly. Other tools may need an explicit path to the guide. Personal upgrades happen locally because a build cannot deliver ignored files through a merge. Treat the personal setup as durable user data, including when clearing runtime state.

The [setup contract](../design/setup.md) separates finding a project's files from running it. A future desktop client can reuse that boundary. External storage, desktop UI and coordinating several repositories are separate decisions.

## Implementation Notes

**2026-12-12 (promotion; ticket #1670).** `ab init --shared` on a personal setup promotes it (setup §4): a read-only preview with personal-value hints, consent by `--yes` or a terminal prompt (agents get the preview and a refusal), then an export that holds the supervisor lease, never overwrites, and records a `promotion.json` journal next to the retired personal primary in `.autobuild/promoted/<UTC timestamp>/`. Writing the shared primary before retiring the personal one means an interruption shows up as a loud conflict, never a silent shared activation; later `ab init` runs refuse with exact cleanup commands until it is resolved. The library `Service::init_with` still refuses with `PromotionRequired`; `init::promote::{plan, execute}` is the library entry point. See [runtime §7](../design/runtime.md).

**2026-12-12 (local upgrades; ticket #1667).** Personal skill upgrades follow [ADR 017](017-skill-upgrades.md)'s merge and evidence rules against the main checkout's `.autobuild/skills/`, with evidence in `.autobuild/skills-upgrade/personal/` (separate from shared evidence). `ab up` posts a local `#general` notice (`Local skill upgrade available`, deduped as `personal:<fingerprint>`) that wakes no one. The Director and Lead skills never turn personal skills into a ticket, build, commit or PR, and in a personal layout the `Upgrade Autobuild to <version>` build upgrades only `ab`. The guide's "Personal setup: back up and recover" lists what Git cannot restore. See [runtime §4](../design/runtime.md) and [setup §3](../design/setup.md).

**2026-12-12 (personal-by-default init and doctor; ticket #1668).** Bare `ab init` on a fresh checkout now writes the personal setup; `ab init --shared` chooses shared, and repairs keep the selected layout. Before any personal write, a preflight requires a Git work tree, refuses symlinked or wrong-kind destinations and tracked destinations, adds `/.autobuild/` to `.git/info/exclude` when needed, and verifies the files are ignored; a refusal writes nothing else. `ab init --shared` on a personal setup refuses until promotion (setup §4). A non-Git `AB_REPO_ROOT` scratch board ([ADR 012](012-inherited-env-guard.md)) still works with `ab init --shared`; personal init there refuses with a `git init` remedy. `InitResponse` gains `layout` (the post-write resolution) and `repair`; refusals print `{error, remedy, layout}` under `--json`. Doctor's `skills.*` checks read only the selected tree (all `skipped` on a conflict), `skills.claude_links` is shared-only, and a personal `git.state_ignored` failure is an `error`. See [runtime §7](../design/runtime.md).

**2026-12-12 (first `ab up`; ticket #1669).** `ab up` now runs a first-run gate before the Board, the supervisor lease, dispatch and the TUI. A fresh checkout gets `ab init`'s personal mechanical phase and the doctor report, and an `ok` report starts normally. Otherwise a human terminal runs the `ab init` setup session, re-checks with doctor and continues when `ok`. Agent and non-TTY callers, cancellation (the session exits unsuccessfully), a missing CLI, a failed launch and remaining errors all exit `1` without dispatching. Unfinished setup is remembered in `.autobuild/first-run.json`, so the next `ab up` resumes as a repair that keeps edits. A shared setup without a primary is directed to `ab init`, and a dual-primary conflict prints the doctor report and refuses, both without writing. The guide's quick start now begins with `ab up`. See [runtime §7](../design/runtime.md) "`ab up` first run".
