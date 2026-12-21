# ADR 026: Universal Ticket Authoring (`ab-tickets`) and External-Agent Skill Discovery

Product: Ship domain-agnostic ticket-authoring guidance as a distributed non-role skill (`ab-tickets`), generalize ticket terminology across built-in skills and docs, and let users choose how to expose non-role skills (`ab-guide`, `ab-tickets`) to outside coding agents.

- **Status:** Decided
- **Date:** 2026-12-21
- **Amends:** [ADR 023](023-personal-by-default.md) (external-agent discovery for non-role skills), [ADR 022](022-agent-driven-init-and-doctor.md) (setup choice and `ab doctor` external discovery + 1.x `ab-tickets` checks), and [ADR 014](014-merge-guard-managed-artifacts.md) / [ADR 017](017-skill-upgrades.md) (adds `ab-tickets` to `NON_ROLE_SKILLS`).

## Context

Autobuild 2.0's ticket subsystem (`ab ticket ...`, SQLite mirror, stdio adapter protocol, blockers, parent/child decomposition) already treats `ticket.body` as opaque Markdown. However, two gaps held back both software workflows and broader non-software uses built on custom channels, roles, and schedules ([ADR 024](024-custom-channels-roles-and-schedules.md)):

1. **No canonical ticket-authoring guidance.** Neither internal Autobuild agents nor external coding agents had a single discoverable place defining what makes a ticket actionable (goal and context, scope and explicit non-goals, concrete acceptance criteria / definition of done, metadata discipline for `--blocked-by`, `kind = "node"`, `--parent`, `[<id>](ticket:<id>)` links, and `triage` vs. `icebox` vs. `ready`). Meanwhile, built-in role skills, design docs, and core (`### Ticket Spec` in build start posts) mixed software-specific "spec" wording with general ticket concepts.
2. **External-agent skill discovery in personal setups and across repositories.** In a shared layout (`.agents/skills/`), outside coding harnesses auto-discover non-role skills directly. In a personal layout ([ADR 023](023-personal-by-default.md)), skills live in Git-ignored `.autobuild/skills/`, which outside harnesses do not scan. Because [ADR 007](007-distribution.md) prohibits npm `postinstall` scripts and users also install `ab` via GitHub Releases tarballs or `cargo binstall`, external-agent skill installation must be managed explicitly by `ab` rather than package-manager hooks — and users should be asked how they want to install rather than having `ab` silently write outside the checkout.

## Decision

### 1. `ab-tickets` as a Distributed Non-Role Skill and Generalized Ticket Terminology

- **Add `tickets` (`ab-tickets`) to `NON_ROLE_SKILLS`** alongside `guide` (`ab-guide`). It shares every distributed-skill mechanism from [ADR 017](017-skill-upgrades.md) and [ADR 014](014-merge-guard-managed-artifacts.md): vendoring on `ab init`, pristine baseline under `.ab-pristine/ab-tickets/`, three-way merge upgrades (`ab skills upgrade` / `--check`), conditional `.claude/skills/ab-tickets` symlinks in shared layouts, and pristine merge-guard exemptions. Like `ab-guide`, it is never an actor (`ab spawn`, `[roles.*]`, and `ab runner override` reject it).
- **1.x `ab-tickets` cleanup and content detection.** Remove `"ab-tickets"` from `LEGACY_1X_SKILL_NAMES` (now 12 legacy 1.x-only skill names) and add read-only 1.x `ab-tickets` content detection (`skills.ab_tickets_1x`, mirroring `skills.ab_guide_1x`) checking the selected tree, its pristine baseline, and (in shared layouts) non-managed `.claude/skills/ab-tickets` for unambiguous 1.x markers (such as the `# /tickets` heading or 1.x-only commands/paths like `.autobuild/tickets/`, `ab ticket move`, `ab ticket states`, `ab answer`). Update `skills/guide/references/migrate-1x.md` accordingly.
- **Universal authoring guidance (`skills/tickets/SKILL.md`).** Author `ab-tickets` as a merge-friendly canonical skill covering:
  - Goal and context (why the work matters, links to relevant docs or sources).
  - Scope and explicit non-goals.
  - Concrete, independently verifiable acceptance criteria / definition of done.
  - Metadata and linking discipline: `triage` vs. `icebox` vs. `ready`, prerequisite blockers recorded via `--blocked-by` / `ab ticket block` (never prose-only), `kind = "node"` + `--parent` decomposition, `[<id>](ticket:<id>)` internal links, duplicate checks via `ab ticket search`, `--body-file` / `--body -`, and respecting `scope_label` / `create_labels`.
  - Software specifications framed as a common specialization, with a `## Repository Customizations` slot at the end where any repository (software or otherwise) records its own ticket policy.
  - An opening lookup note for personal setups: when read from a user-level install (`~/.agents/skills/`), also check `.autobuild/skills/ab-tickets/SKILL.md` in the current repository if present so repo-local `## Repository Customizations` take precedence. Add the same personal-lookup note to `skills/guide/SKILL.md`.
- **Consistent access for internal agents.** Add `- Tickets: <skills-dir>/ab-tickets/SKILL.md` (alongside `Guide:`) to `## Autobuild Setup` across Director, Lead, specialist, custom-role, and setup-agent prompts, plus `tickets` in `ab doctor` / `ab init` layout output. Cross-reference `ab-tickets` from `ab-director` and `ab-planner` rather than duplicating authoring checklists.
- **Generalize ticket wording.** Replace unnecessary software-only "ticket spec" / "buildable spec" phrasing with domain-neutral ticket wording across `docs/ONTOLOGY.md`, `docs/design/tickets.md`, `docs/design/workflow.md`, built-in skills (`director`, `lead`, `planner`, `guide`), and the build-start post heading in `src/service.rs` (`### Ticket Spec` → `### Ticket`). This resolves the `[OPEN]` dedicated grooming/spec skill question in [`design/workflow.md`](../design/workflow.md) §8.

### 2. User-Chosen External-Agent Discovery for Non-Role Skills

Only **non-role** distributed skills (`NON_ROLE_SKILLS`: `ab-guide`, `ab-tickets`) are eligible for external-agent discovery outside a shared repository setup. The eight internal workflow role skills (`ALL_ROLES`) are never installed at user scope or linked into `.agents/skills/` in personal mode: Autobuild supplies them directly to its own agents, and exposing them globally would clutter unrelated repositories.

Users choose among three discovery options (or skip):

1. **User-level install (`ab skills install --user`, recommended):**
   - Installs `NON_ROLE_SKILLS` into `$HOME/.agents/skills/ab-<name>/` with pristine baselines in `$HOME/.agents/skills/.ab-pristine/ab-<name>/`, and syncs relative symlinks at `$HOME/.claude/skills/ab-<name> -> ../../.agents/skills/ab-<name>` whenever `$HOME/.claude` exists or (when inside a configured repo) a role resolves to `claude`.
   - Applies the same `skill_fs` path-safety rules (no writes through symlinks, whole-directory `.claude/skills` alias awareness) as repository installs. Unmodified Autobuild-installed files (matching `.ab-pristine/`) refresh cleanly on rerun; locally edited files are never silently overwritten unless `--force` is passed.
   - Works anywhere, including outside a Git repository. In shared repositories, project-level `.agents/skills/` takes precedence over `$HOME/.agents/skills/` in agent harnesses automatically. In personal repositories, the canonical `ab-guide` and `ab-tickets` skills direct agents to read `.autobuild/skills/ab-<name>/SKILL.md` if present for repo-local `## Repository Customizations`.
   - `ab skills uninstall --user` removes unmodified managed files, baselines, and exact-target `$HOME/.claude/skills/ab-<name>` symlinks (refusing customized files unless `--force` is passed).
2. **Per-repo committed / shared setup (`ab init --shared`):**
   - The existing shared layout ([ADR 023](023-personal-by-default.md), [`design/setup.md`](../design/setup.md) §4): vendors all distributed skills (8 roles + `ab-guide` + `ab-tickets`) into `.agents/skills/ab-*` and syncs `.claude/skills/ab-*` links for the whole team.
3. **Per-repo non-committed / ignored links (`ab skills install --local`):**
   - Available in a **personal** layout inside a Git work tree when the user wants outside agents in this specific repository to discover `ab-guide` and `ab-tickets` without installing at user scope and without committing anything.
   - Creates relative symlinks `.agents/skills/ab-<name> -> ../../.autobuild/skills/ab-<name>` (and `.claude/skills/ab-<name> -> ../../.autobuild/skills/ab-<name>` when `.claude` exists or a configured role uses `claude`) for `NON_ROLE_SKILLS` only, and appends exact entries (`/.agents/skills/ab-<name>`, and `/.claude/skills/ab-<name>` when linked) to `.git/info/exclude`.
   - Preflight refuses if any target path is tracked by Git, exists as a non-matching file/directory/symlink, cannot be written safely (`skill_fs` parent rules), or remains unignored after updating `info/exclude`.
   - Because only symlinks are ignored and real editable files remain inside `.autobuild/skills/`, personal edits cannot be lost if Git ever overwrites an ignored link on checkout or merge — preserving the data-safety invariant of [ADR 014](014-merge-guard-managed-artifacts.md) and [ADR 023](023-personal-by-default.md).
   - Exact symlinks targeting `.autobuild/skills/` never count as shared-repair indicators ([`design/setup.md`](../design/setup.md) §1), and `ab init --shared` promotion ([`design/setup.md`](../design/setup.md) §4) recognizes and cleanly retires them (along with their `info/exclude` lines) before exporting the shared skill tree.
   - `ab skills uninstall --local` removes only exact-target symlinks pointing into `.autobuild/skills/` and their managed `info/exclude` lines.
4. **Skip:**
   - Leave external-agent discovery unconfigured. Autobuild's own agents still receive `Guide:` and `Tickets:` in `## Autobuild Setup`, and the user can run `ab skills install --user`, `ab skills install --local`, or `ab init --shared` later.

### 3. Setup Prompting and `ab doctor` Visibility

- **Ask, do not write silently.** Neither `ab init` nor `ab up` silently writes to `$HOME` or `.agents/skills/` in personal mode. During interactive setup (`ab init` / first-run `ab up` in a personal layout), when neither user-level nor repo-local non-role skills are installed yet, the setup prompt instructs the setup agent to ask the user which option they prefer (recommending `ab skills install --user`, alongside `ab init --shared`, `ab skills install --local`, or skipping).
- **`ab doctor` checks (read-only):**
  - `skills.ab_tickets_1x`: mirrors `skills.ab_guide_1x` (`error` + `legacy_1x` state when 1.x `ab-tickets` content is found in the selected tree, its baseline, or a non-managed shared `.claude/skills/ab-tickets`).
  - `skills.user_skills`: inspects `$HOME/.agents/skills/` for installed `NON_ROLE_SKILLS`. When installed: `ok` if current with the running `ab` binary (and `$HOME/.claude/skills/` links are healthy when `$HOME/.claude` exists), or `warn` when drifted or links are stale (with `$ ab skills install --user`). When not installed in a personal layout without `--local` links: `info` (never `warn` or `error`, so healthy personal setups stay `ok`) noting the three choices with `ab skills install --user` recommended. Silent (or `ok`) in a shared layout when not installed.
  - `skills.local_links`: artifact-only check in personal layouts when repo-local ignored symlinks targeting `.autobuild/skills/` exist — `ok` when targets and Git exclusion are intact, `warn` when broken, incomplete, or unignored.

## Alternatives Rejected

- **Silently installing to `$HOME/.agents/skills/` on `ab init` / `ab up`:** Violates least surprise by writing outside the repository without asking; users may prefer per-repo committed or per-repo ignored installs.
- **Installing all 10 skills (including the 8 roles) at user scope:** Exposes internal role SOPs (`ab-director`, `ab-coder`, etc.) to outside agents in unrelated repositories.
- **Copying editable skills into ignored `.agents/skills/`:** Reintroduces the [ADR 014](014-merge-guard-managed-artifacts.md) / [ADR 023](023-personal-by-default.md) hazard where Git silently overwrites ignored files on checkout or merge; symlinks into `.autobuild/skills/` keep edits safely in one place.
- **npm `postinstall` hook:** Rejected by [ADR 007](007-distribution.md) and misses Homebrew/tarball/`cargo binstall` installs.
- **Encoding ticket body sections in Rust core:** Keeps ticket bodies opaque Markdown so software specifications and non-software tickets share the same core substrate and evolve through skills.

## Consequences

- Every agent — internal Autobuild roles, custom roles, and external coding harnesses — gets a single, discoverable source of truth (`ab-tickets`) for writing well-structured tickets and reading repo-specific ticket rules from `## Repository Customizations`.
- Personal setups close [ADR 023](023-personal-by-default.md)'s external-agent discovery gap for both `ab-guide` and `ab-tickets` without forcing repository commits or silently writing to `$HOME`.
- Distributed skills increase from 9 to 10 (8 roles + `ab-guide`, `ab-tickets`), and `LEGACY_1X_SKILL_NAMES` drops from 13 to 12.
- Implementation splits cleanly into two sequential slices:
  1. `ab-tickets` in `NON_ROLE_SKILLS`, 1.x `ab-tickets` detection, `Tickets:` in `## Autobuild Setup`, and generalized ticket wording across skills/docs/`src/service.rs` (plus this repository's `## Repository Customizations` as a separate `Repo:` change).
  2. `ab skills install` / `ab skills uninstall` (`--user` and `--local`), setup-agent choice prompt, `ab doctor` checks (`skills.user_skills`, `skills.local_links`), and promotion cleanup of `--local` links.
