# Design: Workflow, Skills & Merge Coordination

Product: [ADR 031](../decisions/031-multiple-directories.md) defines the coordination model. Each Build coordinates one ticket. Its assigned Project Lead owns delivery decisions for that attempt.

See the tested [single checkout](../../skills/guide/references/cookbook.md#one-checkout), [shared Shop](../../skills/guide/references/cookbook.md#shared-shop), [private multi-team](../../skills/guide/references/cookbook.md#private-multi-team-board), [singleton](../../skills/guide/references/cookbook.md#singleton-sysadmin) and [plain folder](../../skills/guide/references/cookbook.md#delegate-work-in-plain-folders) recipes. Before requesting ordered approvals the Lead records each repository, target, reviewed HEAD, current clean passing receipt and joint results against the exact peer revisions. After partial landing, retain settled changes, repair outstanding work and repeat affected verification, review and joint checks. Report landed SHAs and remaining work before the single terminal decision.

## Intake and delivery across directories

### Build completion and abort

After joint acceptance, the Build Lead reports each landing, verification evidence and any remaining work. The user or assigned Project Lead with current and pinned `builds` authority runs `ab build complete SLUG --summary TEXT` for planned Builds, including zero or one change, and for automatic Builds extended to multiple changes. A nonblank summary records the outcome. Successful closure sets status and stage to `merged`. A retry keeps the original summary. Generic updates cannot close or reopen a Build.

The same authority can run `ab build abort SLUG [--reason TEXT]` in either layout. Review already-landed changes and outstanding PRs. No rollback occurs. A pending abort can resume, a settled abort rejects repetition, and neither outcome can replace the other.

### Landing a named change

The assigned Project Lead or user approves each change independently. Apply the selected repository’s policy and hand human-policy PRs to the user. Use neutral ticket references on intermediate PRs. Check all live consumers of the selected source in its repository, including unrelated tickets. A node needs no branch. A sibling targeting base does not block a separate integration branch. A change targeting an active sibling branch binds to that sibling and uses the same writer locks, verification invalidation and Lead notification as a cross-Build landing. Refuse a landing if an active destination lacks its recorded binding. Only automatic completion with exactly one change finishes a Build on landing.

### Parallel assignments

Assign independent specialists to named changes in the same ticket channel. Use `--change` again for retries and reviews. While the job runs, its own Build-channel updates including `@lead` stay quiet. Other authors and escalations retain normal routing. Each terminal job wakes the Lead independently, so check peer status before proceeding.

### Extend a live Build

The user, assigned Project Lead with builds authority or active Build Lead can add a named change. Keep the original ticket claim, channel, Lead home, completion mode and existing evidence. Select a local target distinct from the change branch. Creation defaults the base to the target. Registration accepts an attached linked worktree even when dirty or diverged. An explicit base records a resolved commit without an ancestry requirement. An omitted registration base stays unknown. Registration runs no setup. Only initial `--take-ownership` opts into later Git cleanup.

Pending creation blocks landing and writer launch. Inspect with `ab worktree list`. Retry the same safe request or ask the user or assigned Project Lead to dismiss an abandoned attempt. Dismissal and abort leave pending Git resources for manual inspection.

### Choosing the intake recipe

A checkout starts with one owned change and automatic completion. The Lead launches in the prepared worktree after setup succeeds. Use `ab build start <id> --plan-first` for coordination without Git provisioning. Profile starts always use this recipe, even with one repository. Planning records explicit completion and uses the assigned Project Lead’s home. Either recipe accepts `--lead-dir PATH` to choose another existing directory relative to the caller. This leaves ownership and Git selection unchanged. Only a provisioning start accepts `--target`.

Start a coordination-only node first. Start each child independently, using its ticket target unless explicitly overridden. Only select a parent branch for children delivering into an actual integration change. After an interruption retry the same request. Resolve any reported uncertainty before proceeding.

### Assigned Project Leads in a checkout

A root Build takes an explicit Project Lead, the calling Project Lead, or the sole candidate for a human. An independent intake agent must name the owner. Subtickets inherit the same-source parent’s active owner or unambiguous historical owner across branches. Explicit selection overrides inheritance. A disabled or ambiguous parent requires selection. Only the human or the assigned Project Lead with the relevant grant may approve or complete merges and increase budgets.

### Recover a checkout start

Inspect the slug in the error with `ab build pending-start SLUG`. Retry resumable phases with the identical request. For `setup_running`, `rolling_back` or `cleanup_failed`, confirm the creator has stopped, inspect any preserved branch and files including ignored and untracked files, and reconcile uncertain tracker writes. The user or assigned Project Lead with `builds` authority can then run `ab build dismiss-start SLUG --attempt UUID`. Dismissal releases the pending reservation without replaying setup, removing Git resources or changing the ticket. Fix setup and retry the same ticket with `--slug FRESH`. Reuse the old slug only after securing work and clearing any conflicting resources.

### Ticket ownership

A tracker’s `project_lead` receives its ready notices and supplies the default root owner. A child inherits the owner of its same-source parent. An explicit `--project-lead` at start overrides that choice. Retries keep the ticket conversation and pin, create a new attempt slug and Lead, and leave retired instances’ DMs and wakes with those instances. Check the channel returned by start.

The SOP below remains the one-repo recipe. Read Director as the assigned Project Lead, and Git operations as applying to the selected change. The channel is the collaboration space for the whole ticket.

1. Intake claims the ticket and records its Project Lead, provisions one channel and creates one Build Lead. Default the lead's home to the Project Lead's home unless intake selects another directory. An intake initiated by a top-level agent must identify the responsible Project Lead. Subtickets inherit that owner unless explicitly assigned elsewhere.
2. Default single-repo intake prepares one change before waking the lead. Preserve failure cleanup and retry. A planning-first skill can instead wake the lead with zero changes. The lead may investigate several repos, add changes as needed and assign independent specialists or helpers. A direct delegation to a plain directory needs no Build.
3. Provide list, create and register operations for named worktrees. Record intent before Git effects. Retry the same request after interruption by validating and adopting its matching result. Reject conflicting names, paths or branch bindings. Never discard unrelated data. Registered worktrees remain externally managed unless cleanup ownership is explicitly transferred.
4. Review, verify and request approval for each change. The skill selects dependencies, landing order and joint acceptance checks. Independent subtickets can have separate channels. A node may coordinate only, provide an integration branch in one repo or provide several in different repos. Apply §5 only to children actually targeting that integration branch.
5. Keep a multi-change Build open through partial success. Require explicit completion after all intended changes are settled and the lead reports the outcome. A coordination-only Build can finish without a synthetic merge. Preserve automatic finalization for the default one-change recipe. Never infer that recipe from a temporary count of one. On abort report already-landed changes and retain their evidence. Retire assignments, release the claim and update the ticket once per terminal attempt.

The canonical Project Lead, Build Lead and specialist skills must teach selection, routing and recovery. For example, a Shop lead can request API and web changes, defer mobile and call a singleton sysadmin from the ticket channel. The sysadmin replies from its own home and gains no merge rights.

---

In Autobuild 2.0, the software development lifecycle is expressed as **written skills (SOPs)** executed by distinct roles communicating over the Board — not a hardcoded state machine.

---

## 1. Reactive Director & Mission Control Workflow

In a new checkout the user interacts with **Project Lead** (`[roles.project-lead].mode = "reactive"`) inside **Mission Control** (`ab up`, which runs the local supervisor daemon alongside the foreground TUI):

1. Start the local supervisor and Mission Control TUI: `ab up`.
2. Converse with the intake responder in `#general` (a user post wakes `project-lead` in the starter) to discuss what to build next, settle architectural decisions in `docs/`, create tickets (`ab ticket create ...`), and launch Builds (`ab build start <ticket_id>`).
3. Each Build runs autonomously in the background via its reactive **Build Lead** and **Specialists**, posting updates to `#<slug>`, merge requests to `#merges`, and problems to `#escalations`.
4. The default **Project Lead** triages `#general`, `#intake`, `#merges`, `#escalations`, and cross-channel `@project-lead` mentions; coordinates merge order (`ab merge approve <slug>`); and maintains the concise **Briefing** (`#general`'s pinned summary) via `ab briefing show` / `ab briefing set` so Mission Control surfaces `NEEDS YOUR INPUT` decisions and strictly non-obvious, high-signal `FYI` items (omitting `FYI` by default and never repeating basic ongoing build status already shown in the Builds pane) without forcing the user to scan internal build logs. Each `FYI` carries a `time:` link `[<MM-DD HH:MMZ>](time:<RFC 3339 UTC>)`; the text stays UTC and Mission Control renders it in the display zone. `FYI`s expire actively: transient build/condition `FYI`s drop as soon as the condition clears or the build ends, resolved `FYI`s expire after 24 hours (pruned on `health_check` wakes and Briefing updates), and the section stays capped around 5 items (promoting longer-lived items to `triage` tickets). An optional `RECENTLY SHIPPED` section is a rolling 24-hour, newest-first changelog: one `time:`-prefixed bullet (with a ticket link when ticket-backed) per change landed on the base branch, omitting child merges into an integration branch until the parent ships, and pruned past 24 hours on `health_check` wakes and Briefing updates. The Director clears the Briefing (`ab briefing set --clear`) only when all three sections are empty.

If you prefer running **Director** manually inside a native interactive coding CLI (`claude`, `codex`, `agy`), set `mode = "interactive"` under the Project Lead role (legacy `[director]`) and launch `ab director --project-lead project-lead` for the generated address in a second terminal — it uses the exact same `director` skill, Briefing commands, and `ab` CLI contract (`ab status`, `ab inbox`, `ab wait --for project-lead`, `ab merge approve`).

---

## 2. Standard Build Lifecycle (SOP Default)

While a Build Lead can adapt to unusual situations, the default SOP for a standard feature or bugfix ticket follows a clear sequence with explicit quality gates:

```text
Ticket Ready / User + Director Decision
        │
        ▼
   [Director]  ── `ab build start` (worktree + #<slug> + Build) ──▶ wakes Build Lead
        │
        ▼
  [Build Lead] (reactive, owns #<slug>)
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
- **Evidence:** Posts a concise acceptance report to `#<slug>` stating what was exercised (CLI commands, integration paths, UI/screenshots, failure scenarios) and linking any captured artifacts.
- **Adaptability:** For trivial docs-only or refactor tickets, the Build Lead's SOP defines when lightweight acceptance verification suffices (and records that rationale explicitly in `#<slug>`).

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
3. **Parent Lead wakes & verify invalidation:** After a child lands, Autobuild updates the parent's `head_sha`, invalidates any stale `verify_status` (resetting to `none` and reverting `ready_to_merge` to `active`), and posts a landing notice mentioning `@lead:<parent>` in the parent's build channel with the child slug, merged SHA, and `(landed/total)` progress (counting non-aborted children consistently with the Mission Control TUI). Any in-flight verification, review, or acceptance in the parent worktree is now stale.
4. **Active-children merge guard:** `ab merge approve <parent>` refuses while any non-merged, non-aborted child Build still targets `ab/<parent>`, listing each active child. Aborting or merging all remaining children clears the guard (or Director/User can explicitly override with `--allow-active-children`).
5. **Final verification & landing:** Once all non-aborted children have settled, the parent Lead runs `ab verify` on the integrated `HEAD` plus integration code review and acceptance testing, then requests final merge from `@director` in `#merges`.

---

## 6. Handling Adaptations & Exceptions

When something unexpected happens (e.g., an unspecified detail in a ticket, an unstated architectural trade-off, a broken external dependency on `main`, or a flaky unrelated test):

- **Resolve locally from principles first.** `planner`, `coder`, and the **Build Lead** resolve reversible ticket gaps, architectural details, and trade-offs from repository docs, conventions, and established principles — documenting assumptions in the plan/PR rather than stalling to ask. `plan-reviewer` and `code-reviewer` treat reasonable, reversible assumptions aligned with repository precedent as non-blocking.
- **Structured escalations.** When a **Build Lead** cannot settle an issue locally (cross-build impact, broken target branch, deadlocks, budget limits, or a high-stakes/irreversible fork), it posts to `#escalations` mentioning `@director` with a recommended option, realistic alternatives, and a reversibility assessment.
- **Director's four-tier autonomy ladder.** The **Director** acts as the user's autonomous engineering proxy rather than a message relay, routing every decision into one of four tiers:
  1. **Decide silently:** Routine engineering, workflow, or internal architectural calls settled by repository principles — answer `@lead:<slug>` directly with no Briefing item.
  2. **Decide & log `FYI`:** Non-obvious but reversible judgment calls with a clear recommendation — decide immediately so the build keeps moving, and log a concise one-line Briefing `FYI` noting what was chosen and that it can be flipped.
  3. **Time-boxed check-in ("Proceed unless vetoed", default 10m):** Medium-stakes calls with a solid recommendation where user input is helpful if present, but not worth stalling an unattended run. The Director posts a `NEEDS YOUR INPUT` Briefing item with the recommendation and deadline, and arms a self-wake timer on `#escalations` (`ab timer set --in 10m --channel escalations --note "..."`). If the user replies in time, their answer wins; if the timer fires with no reply (verified via the newer-messages check), the Director proceeds with the recommendation, clears `NEEDS YOUR INPUT`, and logs a brief `FYI`.
  4. **Hard block (`NEEDS YOUR INPUT`, wait indefinitely):** Last resort for irreversible or high-blast-radius changes (data loss risk, breaking public API/schema contracts, novel security/auth boundary changes not covered by existing policy), explicit safety/policy gates (`--waive-verify`, `--allow-active-children`, `merge_policy = "human"`, protected paths), true 50/50 product forks, or unrecoverable external blockers.
- **Tuning via skills.** Repositories dial autonomy down (longer or disabled time-box windows, additional hard-block domains) or up in `## Repository Customizations` of `ab-director` / `ab-lead` (see `cookbook.md`), with no core config flags.
- Any temporary policy waiver is recorded explicitly as a message/record on the Board so the audit trail shows *who* waived *what* and *why*.

---

## 7. Skills & Packaging

[Personal setup](setup.md) installs editable skills in `.autobuild/skills/` and supplies them directly to runners. Personal upgrades stay local. The discovery links, commit requirements and upgrade builds below apply only to shared setups.

- Product default skills ship with Autobuild (`director`, `lead`, `planner`, `plan-reviewer`, `coder`, `code-reviewer`, `tester`, `reconciler`, plus the non-role skills `ab-guide` — covering the 2.0 reference, a cookbook of idiomatic replacements for 1.x features, and the 1.x migration guide — and `ab-tickets` — universal ticket-authoring guidance; [ADR 026](../decisions/026-ticket-authoring-and-external-skill-discovery.md)) and are installed/vendored into `.agents/skills/ab-*` via `ab init` (shared) or `.autobuild/skills/ab-*` (personal) so teams and individuals can inspect and customize them for their own codebase. Non-role skills (`ab-guide`, `ab-tickets`) are never actors (see [`runtime.md`](runtime.md) §4 "Distributed skills"), and users may additionally expose them to external coding agents via `ab skills install --user` (recommended) or `ab skills install --local` ([`setup.md`](setup.md) §5). `ab init` also records the installed bytes as a pristine baseline under `.ab-pristine/ab-*`, and `ab skills upgrade` later three-way merges new defaults into customized skills (ADR 017; [`runtime.md`](runtime.md) §4 "Skill Upgrades"). Skills are never written through symlinks: a symlinked `.agents`, `.agents/skills` or role skill is skipped with a warning.
- Whenever `.claude` already exists in the repository OR (when the config loads) any configured canonical role (including `director`) resolves to `runner = "claude"`, `ab init` also syncs relative symlinks at `.claude/skills/ab-<name> -> ../../.agents/skills/ab-<name>` for every distributed skill (the 8 roles, `ab-guide`, and `ab-tickets`). Because the starter `autobuild.toml` sets `[director].runner = "claude"`, fresh `ab init --shared` creates `.claude/skills/ab-*` symlinks by default. Committing `.agents/skills` and `.claude/skills` is recommended so the team shares the same skills, but it is not required: pristine, uncommitted copies (byte-exact vendored skill files, `references/` included, byte-exact baseline files and exact-target symlinks) never block `ab merge approve` (ADR 014). A customized vendored skill is a user change and must be committed before merging into that checkout. `autobuild.toml` is repository policy and must be committed for builds to be merge-ready. `ab init` also appends `/.autobuild/` to the repository's local Git exclude file (`info/exclude`), so Board state stays out of `git status` and `git add -A`. It skips this when Git already ignores `.autobuild/` (`git check-ignore`, e.g. via a committed `.gitignore`).
- Symlink syncing is safety-bounded: whole-directory aliases (such as `.claude/skills -> ../.agents/skills`, `.claude -> .agents`, or the reverse `.agents/skills -> ../.claude/skills`) are treated as already satisfied with zero mutations, other symlinked `.claude`/`.claude/skills` directories (external or dangling) are warned on and skipped without writing through them, and existing non-symlink files/directories at `.claude/skills/ab-*` (as well as per-entry reverse symlinks aliasing `.agents/skills/ab-*`) are preserved with a warning (regular non-symlink entries can be replaced by saving any Claude-only content, deleting them, and re-running `ab init`, or via `ab init --overwrite-skills`, which also resets every vendored skill; `ab skills upgrade` has no such flag).
- `ab init` also checks for leftover Autobuild 1.x skill artifacts (entries under `.agents/skills/.ab-pristine/` that are not distributed 2.0 skills, or the whole path if it is not a directory, and the 12 legacy 1.x-only `ab-*` skill names in `.agents/skills/` and `.claude/skills/`; `ab-guide` and `ab-tickets` exist in both versions and are checked by content in `ab doctor` rather than flagged by name) and emits a clear non-fatal warning listing them without ever auto-deleting user files.
- **Skill upgrade builds ([ADR 017](../decisions/017-skill-upgrades.md) §4).** When `ab up` starts with defaults that differ from the baseline, it posts an `Autobuild skill upgrade available` notice to `#intake` ([`runtime.md`](runtime.md) §4 "Detection in `ab up`"). The upgrade then runs as an ordinary build:
  1. The Director files `Upgrade Autobuild skills to <version>` with `--body "$(ab skills upgrade --ticket-body)"` (or refreshes the open one) and starts it under normal queue judgment, without asking the user.
  2. The Lead runs `ab skills upgrade` itself and commits the deterministic outcomes, an explicit exception to delegating implementation. There is no `planner` or `coder`.
  3. `reconciler` resolves any `conflicted` files with the ticket's handoff; `blocked` files go to `#escalations`.
  4. `ab skills upgrade --check` and `ab verify` must pass, then `code-reviewer` reviews the meaning of the merge. Acceptance testing is skipped unless the Lead judges a change risky.
  5. The Director lands it as usual and adds a Briefing `FYI` only when `reconciler` resolved conflicts.

  **Bootstrapping:** the procedure comes from the binary (the notice and `--ticket-body`), not from the live skills, which are pre-upgrade by definition. The canonical Director, Lead, `reconciler` and `code-reviewer` skills summarize it once they are upgraded.
- **Autobuild upgrade builds ([ADR 021](../decisions/021-update-alerts-and-restart.md) §3).** Mission Control's **Upgrade** button files a bare `ready` `Upgrade Autobuild to <version>` ticket; the canonical Lead skill's `## Autobuild Upgrade Builds` carries the procedure, so the ticket body names no package manager or install path:
  1. The build is fast-tracked: no `planner`, `plan-reviewer` or `tester` unless the upgrade breaks repository tests or needs changes outside Autobuild's own files.
  2. Unlike the skills-only build, the Lead takes no workflow exception: `coder` detects the install method, upgrades `ab` with it, version-checks the new binary by explicit path (`<new-ab>`; a turn's `PATH` prefers the running supervisor's directory), runs `<new-ab> skills upgrade --json`, and commits the manifest, lockfile and skill changes.
  3. `reconciler` resolves `conflicted` files with `<new-ab> skills upgrade --ticket-body`'s handoff, and the receipt must come from `<new-ab> verify`, since the skills auto-check runs against the verifying binary's embedded defaults.
  4. A global install with every skill `current` and nothing to commit opens no PR: the Director closes the ticket, then aborts the build. Otherwise `code-reviewer` also checks the dependency diff and the Director lands it as usual.
  5. After landing a repo-pinned upgrade, the Director syncs the main checkout's install (`./node_modules/.bin/ab --version`, then the package-manager install if stale) and restarts `ab up` with `ab restart` in a quiet window ([`runtime.md`](runtime.md) §1 item 7). An open `Upgrade Autobuild skills to …` ticket the upgrade supersedes is closed, after telling its Lead if it has an active build.
- Canonical skills are merge-friendly so skill upgrades can three-way merge them ([ADR 017](../decisions/017-skill-upgrades.md) §3): one sentence per line, a one-line merge note right after the frontmatter, and a final `## Repository Customizations` section where a repository puts its own policy for the role, which takes precedence over the defaults above it. The authoring rules are in [`skills/README.md`](../../skills/README.md).
- Repository-specific instructions (how to run the app for acceptance testing, local coding conventions, domain rules) stay in the consuming repository's own docs/skills — never hardcoded in Autobuild's product skills.

---

## 8. `[OPEN]` Post-Bootstrap Questions

- **External ticket adapters & `#intake` wakes (decided):** Settled in [`design/tickets.md`](tickets.md) and [`decisions/008-ticket-adapters.md`](../decisions/008-ticket-adapters.md): external adapters attach over stdio NDJSON and push ticket events to `ab up`; newly eligible `ready` tickets post to `#intake` and wake reactive `director` by default (`[tickets].intake_wake = true`), while `triage` and `icebox` tickets sync silently into the local mirror.
- **Dedicated ticket-authoring / spec-grooming skill (decided):** Settled in [ADR 026](../decisions/026-ticket-authoring-and-external-skill-discovery.md): universal ticket-authoring guidance ships as the distributed non-role skill `ab-tickets` (alongside `ab-guide`), with repository-specific standards placed in its `## Repository Customizations` section and cross-referenced by `ab-director`, `ab-planner`, and `## Autobuild Setup`.
