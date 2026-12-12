# ADR 023: Personal setup by default

Product: Let a developer use Autobuild before asking a team to adopt it.

- **Status:** Decided
- **Date:** 2026-12-12
- **Amends:** [ADR 022](022-agent-driven-init-and-doctor.md) (first run and setup destinations) and [ADR 017](017-skill-upgrades.md) (personal upgrades).

## Context

A developer can choose an IDE independently, then share useful project settings once teammates want them. Trying Autobuild should require the same level of coordination. Today the recommended setup creates files that need review and a commit before a build can land. Skipping setup works in some cases because the runner carries embedded skills, but leaves customization, diagnostics and upgrades awkward.

## Decision

On a fresh checkout, start with `ab up`. Keep the full project configuration and editable skills in the ignored `.autobuild/` directory. Offer `ab init --shared` to publish a reviewable setup into the working tree. Respect existing shared installations. Both arrangements use the same runners, Board, worktrees, verification, adapters and merge rules.

Select one primary configuration and its corresponding skills together. Keep the restricted local override layer in both arrangements. Relaxing that layer to permit verification or merge policy would also allow silent overrides of team policy. Hiding ordinary shared files with Git exclusions would risk losing work on checkout and leave agent discovery files in the project.

## Consequences

Personal skills can evolve independently of the team. Autobuild supplies them to its agents directly. Other tools may need an explicit path to the guide. Personal upgrades happen locally because a build cannot deliver ignored files through a merge. Treat the personal setup as durable user data, including when clearing runtime state.

The [setup contract](../design/setup.md) separates finding a project's files from running it. A future desktop client can reuse that boundary. External storage, desktop UI and coordinating several repositories are separate decisions.

## Implementation Notes

**2026-12-12 (local upgrades; ticket #1667).** Personal skill upgrades follow [ADR 017](017-skill-upgrades.md)'s merge and evidence rules against the main checkout's `.autobuild/skills/`, with evidence in `.autobuild/skills-upgrade/personal/` (separate from shared evidence). `ab up` posts a local `#general` notice (`Local skill upgrade available`, deduped as `personal:<fingerprint>`) that wakes no one. The Director and Lead skills never turn personal skills into a ticket, build, commit or PR, and in a personal layout the `Upgrade Autobuild to <version>` build upgrades only `ab`. The guide's "Personal setup: back up and recover" lists what Git cannot restore. See [runtime §4](../design/runtime.md) and [setup §3](../design/setup.md).
