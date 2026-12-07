# Design: Workflow, Skills & Merge Coordination

In Autobuild 2.0, the software development lifecycle is expressed as **written skills (SOPs)** executed by distinct roles communicating over the Board — not a hardcoded state machine.

---

## 1. Reactive Director & Mission Control Workflow

By default (`[director].mode = "reactive"`), the user interacts with **Director** directly inside **Mission Control** (`ab up`, which runs the local supervisor daemon alongside the foreground TUI):

1. Start the local supervisor and Mission Control TUI: `ab up`.
2. Converse with **Director** in the `#general` chat composer (posting as `user` wakes reactive `director` turns automatically) to discuss what to build next, settle architectural decisions in `docs/`, create tickets (`ab ticket create ...`), and launch Builds (`ab build start <ticket_id>`).
3. Each Build runs autonomously in the background via its reactive **Build Lead** and **Specialists**, posting updates to `#build-<slug>`, merge requests to `#merges`, and problems to `#escalations`.
4. Reactive **Director** triages `#general`, `#intake`, `#merges`, `#escalations`, and cross-channel `@director` mentions; coordinates merge order (`ab merge approve <slug>`); and maintains the concise **Briefing** (`#general`'s pinned summary) via `ab briefing show` / `ab briefing set` so Mission Control surfaces `NEEDS YOUR INPUT` decisions and strictly non-obvious, high-signal `FYI` items (omitting `FYI` by default and never repeating basic ongoing build status already shown in the Builds pane) without forcing the user to scan internal build logs.

If you prefer running **Director** manually inside a native interactive coding CLI (`claude`, `codex`, `agy`), set `[director].mode = "interactive"` in `autobuild.toml` and launch `ab director` in a second terminal — it uses the exact same `director` skill, Briefing commands, and `ab` CLI contract (`ab status`, `ab inbox`, `ab wait --for director`, `ab merge approve`).

---

## 2. Standard Build Lifecycle (SOP Default)

While a Build Lead can adapt to unusual situations, the default SOP for a standard feature or bugfix ticket follows a clear sequence with explicit quality gates:

```text
Ticket Ready / User + Director Decision
        │
        ▼
   [Director]  ── `ab build start` (worktree + #build-<slug> + Build) ──▶ wakes Build Lead
        │
        ▼
  [Build Lead] (reactive, owns #build-<slug>)
    1. Plan        ──▶ spawns `planner` ⇄ `plan-reviewer` until plan approved
    2. Code        ──▶ spawns `coder` (codes, tests, runs `ab verify` → Receipt)
    3. Code Review ──▶ spawns `code-reviewer` (reviews diff + Verify Receipt)
                       └─ if findings: routes back to `coder`
    4. Acceptance  ──▶ spawns `tester` (first-class end-to-end acceptance testing)
                       └─ if failures: routes back to `coder`
    5. Merge Req   ──▶ posts ready-to-merge in `#merges` (@director)
        │
        ▼
   [Director]  ── coordinates landing order in `#merges`
                  • approves immediately when clear (`ab merge approve`), OR
                  • holds sibling builds to prevent merge thrash,
                    asking a Build Lead to rebase + re-verify before landing
        │
        ▼
  [Deterministic Merge] ── verifies Receipt matches HEAD + Director approval → merges
```

---

## 3. Acceptance Testing as a First-Class Role

In Autobuild 1.x, acceptance/UI verification lived as optional `verify:*` hooks tacked onto the end of a build. In 2.0, **Acceptance Testing (`tester`)** is promoted to a primary role alongside planning, coding, and code review:

- **Goal:** Verify the change from a user's or caller's perspective against the ticket's acceptance criteria — not just confirm that unit tests pass.
- **Independence:** Run by a fresh specialist (`tester`) separate from `coder` and `code-reviewer`.
- **Evidence:** Posts a concise acceptance report to `#build-<slug>` stating what was exercised (CLI commands, integration paths, UI/screenshots, failure scenarios) and linking any captured artifacts.
- **Adaptability:** For trivial docs-only or refactor tickets, the Build Lead's SOP defines when lightweight acceptance verification suffices (and records that rationale explicitly in `#build-<slug>`).

---

## 4. Merge Queue Coordination (Anti-Thrash Protocol)

Merge authority lives exclusively with the `director` (see [`decisions/003-director-merge-authority.md`](../decisions/003-director-merge-authority.md)):

- **Normal path:** A Build Lead posts a merge request in `#merges` with its branch, `HEAD` SHA, Verify Receipt ID, code review approval, and acceptance report. If the target branch has not conflicted and no fragile build is in flight, `director` runs `ab merge approve <slug>` immediately.
- **Contention / thrash path:** Suppose Build A touches widely shared code and takes 15 minutes to verify, while Builds B, C, and D finish every 3 minutes.
  - The `director` observes Build A has already rebased once (or inspects its diff footprint / verify duration on its Build record).
  - The `director` posts in `#merges`: holding Builds B/C/D temporarily, instructing `lead:build-A` to rebase onto current target `HEAD` and run `ab verify`, and setting a safety Timer (e.g., 20 minutes) so the queue cannot stall indefinitely if Build A fails.
  - When Build A's fresh Verify Receipt arrives, `director` runs `ab merge approve build-A` first, lands it, and then releases B/C/D.
- **Reconciliation:** When a rebase is required, the Build Lead spawns `reconciler` (or `coder`) to rebase/resolve conflicts and produce a fresh Verify Receipt (and re-run `code-reviewer`/`tester` if conflict resolution was non-trivial).

---

## 5. Integration Branches

For multi-ticket initiatives that should integrate and verify together before touching the repository's base branch, Autobuild supports **Integration Branches** — ordinary parent Builds whose branch (`ab/<parent>`) is targeted by child Builds:

1. **Creation:** Director starts a parent Build targeting the base branch (`ab build start <parent-ticket> --slug <parent>`), then starts child Builds targeting the parent's branch (`ab build start <child-ticket> --target ab/<parent>`).
2. **Child landings into the parent worktree:** When a child Build finishes verification, review, and acceptance, Director runs `ab merge approve <child>`. Because `ab/<parent>` is checked out in the parent's linked worktree, Autobuild acquires both `merge:ab/<parent>` and `worktree-write:<parent>`, verifies the parent worktree is clean, merges the child directly inside the parent worktree (aborting cleanly on conflict), and cleans up the child worktree/branch.
3. **Parent Lead wakes & verify invalidation:** After a child lands, Autobuild updates the parent's `head_sha`, invalidates any stale `verify_status` (resetting to `none` and reverting `ready_to_merge` to `active`), and posts a landing notice mentioning `@lead:<parent>` in `#build-<parent>` with the child slug, merged SHA, and `(landed/total)` progress (counting non-aborted children consistently with the Mission Control TUI). Any in-flight verification, review, or acceptance in the parent worktree is now stale.
4. **Active-children merge guard:** `ab merge approve <parent>` refuses while any non-merged, non-aborted child Build still targets `ab/<parent>`, listing each active child. Aborting or merging all remaining children clears the guard (or Director/User can explicitly override with `--allow-active-children`).
5. **Final verification & landing:** Once all non-aborted children have settled, the parent Lead runs `ab verify` on the integrated `HEAD` plus integration code review and acceptance testing, then requests final merge from `@director` in `#merges`.

---

## 6. Handling Adaptations & Exceptions

When something unexpected happens (e.g., a broken external dependency on `main`, a flaky unrelated test blocking every build, or a ticket that turns out to be two tickets):
- Specialists escalate to their **Build Lead** in `#build-<slug>`.
- The **Build Lead** can adjust tactics locally (retry with different instructions, spawn a diagnostic helper, re-scope an implementation plan) or escalate to **`director`** in `#escalations`.
- The **Director** can coordinate across builds (e.g., pause new dispatches while a fix build lands for a broken target branch, or grant a temporary budget increase via `ab build budget`) and escalates to **`user`** whenever product intent, scope, or a safety-gate waiver is required.
- Any temporary policy waiver is recorded explicitly as a message/record on the Board so the audit trail shows *who* waived *what* and *why*.

---

## 7. Skills & Packaging

- Product default skills ship with Autobuild (`director`, `lead`, `planner`, `plan-reviewer`, `coder`, `code-reviewer`, `tester`, `reconciler`, plus the non-role reference skill `ab-guide`, which covers the 2.0 reference, a cookbook of idiomatic replacements for 1.x features, and the 1.x migration guide) and are installed/vendored into `.agents/skills/ab-*` via `ab init` so teams can inspect and customize them for their own codebase. `ab-guide` is never an actor (see [`runtime.md`](runtime.md) §4 "Distributed skills"). `ab init` also records the installed bytes as a pristine baseline under `.agents/skills/.ab-pristine/ab-*`, and `ab skills upgrade` later three-way merges new defaults into customized skills (ADR 017; [`runtime.md`](runtime.md) §4 "Skill Upgrades"). Skills are never written through symlinks: a symlinked `.agents`, `.agents/skills` or role skill is skipped with a warning.
- Whenever `.claude` already exists in the repository OR any configured canonical role (including `director`) resolves to `runner = "claude"`, `ab init` also syncs relative symlinks at `.claude/skills/ab-<name> -> ../../.agents/skills/ab-<name>` for every distributed skill (the 8 roles and `ab-guide`). Because the starter `autobuild.toml` sets `[director].runner = "claude"`, fresh `ab init` creates `.claude/skills/ab-*` symlinks by default. Committing `.agents/skills` and `.claude/skills` is recommended so the team shares the same skills, but it is not required: pristine, uncommitted copies (byte-exact vendored skill files, `references/` included, byte-exact baseline files and exact-target symlinks) never block `ab merge approve` (ADR 014). A customized vendored skill is a user change and must be committed before merging into that checkout. `autobuild.toml` is repository policy and must be committed for builds to be merge-ready. `ab init` also appends `/.autobuild/` to the repository's local Git exclude file (`info/exclude`), so Board state and build worktrees stay out of `git status` and `git add -A`. It skips this when Git already ignores `.autobuild/` (`git check-ignore`, e.g. via a committed `.gitignore`).
- Symlink syncing is safety-bounded: whole-directory aliases (such as `.claude/skills -> ../.agents/skills`, `.claude -> .agents`, or the reverse `.agents/skills -> ../.claude/skills`) are treated as already satisfied with zero mutations, other symlinked `.claude`/`.claude/skills` directories (external or dangling) are warned on and skipped without writing through them, and existing non-symlink files/directories at `.claude/skills/ab-*` (as well as per-entry reverse symlinks aliasing `.agents/skills/ab-*`) are preserved with a warning (regular non-symlink entries can be replaced by saving any Claude-only content, deleting them, and re-running `ab init`, or via `ab init --overwrite-skills`, which also resets every vendored skill; `ab skills upgrade` has no such flag).
- `ab init` also checks for leftover Autobuild 1.x skill artifacts (entries under `.agents/skills/.ab-pristine/` that are not distributed 2.0 skills, or the whole path if it is not a directory, and the 13 legacy 1.x-only `ab-*` skill names in `.agents/skills/` and `.claude/skills/`; `ab-guide` exists in both versions and is never flagged) and emits a clear non-fatal warning listing them without ever auto-deleting user files.
- **Skill upgrade builds ([ADR 017](../decisions/017-skill-upgrades.md) §4).** When `ab up` starts with defaults that differ from the baseline, it posts an `Autobuild skill upgrade available` notice to `#intake` ([`runtime.md`](runtime.md) §4 "Detection in `ab up`"). The upgrade then runs as an ordinary build:
  1. The Director files `Upgrade Autobuild skills to <version>` with `--body "$(ab skills upgrade --ticket-body)"` (or refreshes the open one) and starts it under normal queue judgment, without asking the user.
  2. The Lead runs `ab skills upgrade` itself and commits the deterministic outcomes, an explicit exception to delegating implementation. There is no `planner` or `coder`.
  3. `reconciler` resolves any `conflicted` files with the ticket's handoff; `blocked` files go to `#escalations`.
  4. `ab skills upgrade --check` and `ab verify` must pass, then `code-reviewer` reviews the meaning of the merge. Acceptance testing is skipped unless the Lead judges a change risky.
  5. The Director lands it as usual and adds a Briefing `FYI` only when `reconciler` resolved conflicts.

  **Bootstrapping:** the procedure comes from the binary (the notice and `--ticket-body`), not from the live skills, which are pre-upgrade by definition. The canonical Director, Lead, `reconciler` and `code-reviewer` skills summarize it once they are upgraded.
- Canonical skills are merge-friendly so skill upgrades can three-way merge them ([ADR 017](../decisions/017-skill-upgrades.md) §3): one sentence per line, a one-line merge note right after the frontmatter, and a final `## Repository Customizations` section where a repository puts its own policy for the role, which takes precedence over the defaults above it. The authoring rules are in [`skills/README.md`](../../skills/README.md).
- Repository-specific instructions (how to run the app for acceptance testing, local coding conventions, domain rules) stay in the consuming repository's own docs/skills — never hardcoded in Autobuild's product skills.

---

## 8. `[OPEN]` Post-Bootstrap Questions

- **External ticket adapters & `#intake` wakes (decided):** Settled in [`design/tickets.md`](tickets.md) and [`decisions/008-ticket-adapters.md`](../decisions/008-ticket-adapters.md): external adapters attach over stdio NDJSON and push ticket events to `ab up`; newly eligible `ready` tickets post to `#intake` and wake reactive `director` by default (`[tickets].intake_wake = true`), while `triage` and `icebox` tickets sync silently into the local mirror.
- **Dedicated spec-grooming skill (`[OPEN]`):** Whether `director` handles grooming directly or delegates to a reusable `spec` skill.
