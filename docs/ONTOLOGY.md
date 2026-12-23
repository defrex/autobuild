# Ontology

Autobuild 2.0 uses plain, software-engineering-native terms rather than corporate org-chart metaphors or internal state-machine jargon. Every name should make sense to a developer on first reading and clearly signal where responsibility and authority stop.

---

## 1. Roles

### Human (`user`)
The repository owner or engineer driving Autobuild.
- **Owns:** Product direction, ticket grooming/prioritization, answering escalations, overriding policy when appropriate, and stepping into any channel to steer work directly.

### External Agent (`external:<name>` / `external`)
An AI coding agent running outside Autobuild's managed roles (such as Antigravity, Claude Code, Codex, OpenCode, Cursor, Pi, or a custom assistant) that posts messages to the Board to coordinate with Autobuild ([ADR 018](decisions/018-external-agent-identity.md)).
- **Scope:** Any channel it posts to (typically `#general` or `#<slug>`).
- **Distinction from `user`:** Treated as a collaborative AI peer rather than direct human authority — external agent messages wake the channel responder (`director` or `lead:<slug>`) but do not substitute for direct `user` consent on policy overrides, safety-gate waivers, or human-owed Briefing items.

### Director (`director`)
The single repository-wide coordinating agent and primary interface for the user.
- **Scope:** Across the whole repository and all active builds.
- **Owns:**
  - Conversing with the user in `#general` to decide what to build next, groom work, and report progress.
  - Maintaining the user-facing **Briefing** (`NEEDS YOUR INPUT` and `FYI` summary pinned on `#general`) so the human always has an up-to-date control summary without scanning internal build channels.
  - Dispatching tickets to new builds (either on user instruction or in response to intake triggers).
  - Cross-build awareness: spotting contention, shared breakages, or priority shifts across parallel builds.
  - **Merge authority:** Coordinating landing order onto the target branch, holding fast builds so slow or conflict-prone builds can rebase, re-verify, and land without merge thrash.
  - Resolving build-level escalations it has authority to handle, and surfacing genuine ambiguity or policy decisions to the user.
- **Does not:** Directly plan, code, review, or acceptance-test individual tickets.

### Build Lead (`lead`)
The per-build owner responsible for driving one ticket from claim to ready-to-merge.
- **Scope:** One build (one ticket, one worktree, one `#<slug>` channel).
- **Owns:**
  - Following the repository's build SOP skill to drive the ticket through planning, plan review, coding, verification, code review, and acceptance testing.
  - Spawning specialist agents, routing feedback between them, refereeing disagreements, and unblocking stuck steps.
  - Keeping the **Build** record's status, stage, and summary accurate so dashboards reflect reality.
  - Scheduling self-wakes (timers) when waiting on long-running work or external conditions.
  - Requesting merge clearance from the `director` once all quality gates pass, and coordinating rebases if the target branch moves.
  - Escalating to the `director` when blocked on cross-build issues, ticket ambiguity, or budget limits.
- **Does not:** Merge into the target branch unilaterally without `director` authorization; self-certify code quality or verification.

### Specialists
Ephemeral, task-focused agents spawned by a Build Lead inside a build's worktree and channel. Each specialist has a narrow skill and exits when its assignment is complete.

| Role | Handle | Responsibility | Key Output |
|---|---|---|---|
| **Planner** | `planner` | Explores the codebase and ticket; writes a concrete implementation and test plan. | Plan posted to build thread/artifact |
| **Plan Reviewer** | `plan-reviewer` | Adversarially reviews the plan against the ticket, architecture docs, and edge cases before code is written. | Approval or actionable findings |
| **Coder** | `coder` | Writes code and automated tests in the build worktree; runs `ab verify` to validate changes. | Commits on build branch + passing Verify Receipt |
| **Code Reviewer** | `code-reviewer` | Independently reviews the diff and Verify Receipt for correctness, scope discipline, and regressions. | Approval or actionable findings |
| **Acceptance Tester** | `tester` | **First-class primary role.** Exercises the built change end-to-end against the ticket's user-facing acceptance criteria and edge cases, independent of unit tests. | Acceptance report with concrete evidence (pass/fail) |
| **Reconciler** | `reconciler` | Optional specialist (or task assigned to `coder`) for non-trivial rebases and merge-conflict resolution when the target branch advances. | Cleanly rebased branch + fresh Verify Receipt |

> **Separation of duties:** The Build Lead may choose different models/CLIs for producing roles (`planner`, `coder`) versus judging roles (`plan-reviewer`, `code-reviewer`, `tester`) to reduce blind spots.

### Custom Roles (`[roles.<name>]`)
Declarative, repository-defined roles configured in `autobuild.toml` or `.autobuild/local.toml` and backed by user-authored skills outside the `ab-*` namespace ([ADR 024](decisions/024-custom-channels-roles-and-schedules.md)):
- **Reactive custom roles (`kind = "reactive"`):** Repository-wide agents (handle `<name>`, running in the main checkout) that wake on messages in channels where they are configured as `responder`, on `@<name>` mentions in any channel, or on self-scheduled timers. Bounded to one concurrent turn per role (uncapped by `max_concurrent_turns`) and protected by a per-role `max_turns_per_hour` loop backstop.
- **Custom build specialists (`kind = "specialist"`):** Domain-specific specialists (handle `<name>:<slug>`, running in a build's worktree) spawned by a Build Lead via `ab spawn <name>`, with configurable `write_access` (default `false`) and full parity with built-in specialists.
- **Permissions:** Open by default for reading, messaging, ticket management, timers, and pinning summaries on channels they respond to; Director/Lead-gated commands (`merge`, `builds`, `briefing`, `spawn`, `runners`, `restart`, `timezone`) are denied by default and granted explicitly per role via `allow`.

---

## 2. Core System Nouns

| Noun | Meaning |
|---|---|
| **Board** | The durable local-first messaging and coordination store for a repository. Holds channels, messages, builds, leases, receipts, wakes, and transcripts. |
| **Channel** | A named, append-only message stream. Standard repo-wide channels include `#general` (user ↔ `director`), `#intake` (ticket events), `#merges` (merge queue coordination), and `#escalations`. Each build gets its own channel named by its slug (`#<slug>`; older builds keep `#build-<slug>`), linked to the build by `build_id`. Repositories may also declare custom channels (`[channels.<name>]`) with at most one optional auto-`responder` role ([ADR 024](decisions/024-custom-channels-roles-and-schedules.md)). |
| **Thread** | A scoped sub-conversation under a message in a channel (e.g., a plan-review round, a code-review discussion, or an acceptance investigation). |
| **Ticket** | A domain-neutral unit of work tracked in the repository's ticket source (e.g., GitHub Issues, local SQLite, Linear — adapter-defined) with a goal, context, scope, and concrete acceptance criteria. Software specifications are a common specialization; universal authoring guidance ships in the `ab-tickets` skill ([ADR 026](decisions/026-ticket-authoring-and-external-skill-discovery.md)). |
| **Build** | One active attempt to deliver a Ticket onto a target branch. A Build combines a structured **Build record** (`status`, `stage`, `summary`, `ticket`, `target_branch`, `branch`, `pr`, `verify_sha`, `verify_status`, `blocked_reason`, `budget`), a Git branch + worktree, a `#<slug>` channel, and a Build Lead. Structured fields on the Build record power ticket-centric UIs directly without event-sourced reducers. |
| **Integration Branch** | A parent Build whose Git branch serves as the `target_branch` for one or more related child Builds, collecting their landed changes before verifying and merging the combined effort onto the repository's base branch. |
| **Optimization Branch** | *(Planned)* A specialized Build branch running iterative benchmark/metric-driven improvement loops against a target branch before landing. |
| **Briefing** | The structured, Director-maintained summary pinned to `#general` (`NEEDS YOUR INPUT` and `FYI` sections) that serves as the human's primary at-a-glance status and decision surface. |
| **Receipt** | A tamper-evident **Verify Receipt** emitted by the deterministic `ab verify` wrapper, recording the exact commands executed, exit codes, timestamps, log references, and the exact Git commit/tree SHA verified. |
| **Lease** | A deterministic, time-bounded lock enforced by the Board to prevent races — e.g., claiming a Ticket so two builds cannot start for it, or holding the merge lock on a target branch. |
| **Wake** | A durable trigger queued by the Board that starts or resumes an agent turn. Wakes come from `@mentions`/messages, specialist completions, ticket triggers, or **Timers**. |
| **Timer** | A self-scheduled future Wake set by an agent (e.g., "wake me in 10 minutes to check whether `#39-fix-login` has landed"). |
| **Schedule** | A declarative cron rule (`[schedules.<name>]`) that posts a message as `schedule:<name>` to a configured channel on a recurring calendar cadence, waking that channel's responder or any `@mentioned` role ([ADR 024](decisions/024-custom-channels-roles-and-schedules.md)). |
| **Skill** | A markdown Standard Operating Procedure (SOP) loaded by a role to govern its judgment, workflow, and communication habits. |

---

## 3. Authority Matrix

| Action | Deterministic Code | Specialist | Build Lead | Director | User |
|---|---|---|---|---|---|
| Enforce leases, budgets, verify receipts | **Enforces** | — | — | — | Configures |
| Dispatch / start a build for a ticket | Triggers on intake | — | — | **Decides** | **Decides** |
| Plan / code / review / acceptance-test | — | **Executes** | Assigns & referees | — | Can intervene |
| Run `ab verify` | **Executes & signs Receipt** | Invokes | Invokes / inspects | Inspects | Invokes |
| Update Build status / stage / summary | Auto-updates verify/merge fields | — | **Maintains** | Can override | Can override |
| Grant temporary policy / budget waiver | Enforces cap until waived | — | Requests | **Grants within policy** | **Grants any** |
| Merge build into target branch | **Executes once authorized & gated** | — | Requests | **Authorizes & sequences** | **Authorizes / overrides** |
