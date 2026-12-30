# Ontology

Autobuild 2.0 uses plain, software-engineering-native terms rather than corporate org-chart metaphors or internal state-machine jargon. Every name should make sense to a developer on first reading and clearly signal where responsibility and authority stop.

---

## 1. Roles

A **role** declares defaults and capabilities. An **instance** is an addressable agent with a stable launch directory and independent inbox. The bare name addresses its default instance if configured. A qualified name identifies an existing assignment. Two instances can use the same role in different directories. Channels never choose their directory. See [ADR 031](decisions/031-multiple-directories.md).

### Human (`user`)
The repository owner or engineer driving Autobuild.
- **Owns:** Product direction, ticket grooming/prioritization, answering escalations, overriding policy when appropriate, and stepping into any channel to steer work directly.

### External Agent (`external:<name>` / `external`)
An AI coding agent running outside Autobuild's managed roles (such as Antigravity, Claude Code, Codex, OpenCode, Cursor, Pi, or a custom assistant) that posts messages to the Board to coordinate with Autobuild ([ADR 018](decisions/018-external-agent-identity.md)).
- **Scope:** Any channel it posts to (typically `#general` or `#<slug>`).
- **Distinction from `user`:** Treated as a collaborative AI peer rather than direct human authority — external agent messages wake the channel responder (`shop-lead` or `lead:<slug>`) but do not substitute for direct `user` consent on policy overrides, safety-gate waivers, or human-owed Briefing items.

### Project Lead (for example `shop-lead`)
The coordinating agent formerly called Director. The [checkout starter](design/setup.md#explicit-checkout-roles) names it `project-lead` and uses the `director` skill. Several can coexist on one Board. A top-level agent may delegate to them.
- **Scope:** Assigned tickets and Builds across one or more repositories. A project is an organizational convention expressed in skills.
- **Owns:**
  - Conversing with the user in the assigned channel (default `#general`) to decide what to build next, groom work, and report progress.
  - Maintaining the user-facing **Briefing** (`NEEDS YOUR INPUT` and `FYI` summary pinned on that channel) so the human always has an up-to-date control summary without scanning internal build channels.
  - Dispatching tickets to new builds (either on user instruction or in response to intake triggers).
  - Cross-build awareness: spotting contention, shared breakages, or priority shifts across parallel builds.
  - **Merge authority:** Coordinating landing order onto the target branch, holding fast builds so slow or conflict-prone builds can rebase, re-verify, and land without merge thrash.
  - Resolving build-level escalations it has authority to handle, and surfacing genuine ambiguity or policy decisions to the user.
- **Does not:** Directly plan, code, review, or acceptance-test individual tickets.

### Build Lead (`lead`)
The per-build owner responsible for driving one ticket from claim through delivery.
- **Scope:** One build (one ticket, zero or more changes, one `#<slug>` channel).
- **Owns:**
  - Following the repository's build SOP skill to drive the ticket through planning, plan review, coding, verification, code review, and acceptance testing.
  - Spawning specialist agents, routing feedback between them, refereeing disagreements, and unblocking stuck steps.
  - Keeping the **Build** record's status, stage, and summary accurate so dashboards reflect reality.
  - Scheduling self-wakes (timers) when waiting on long-running work or external conditions.
  - Requesting merge clearance from the assigned Project Lead once all quality gates pass, and coordinating rebases if the target branch moves.
  - Escalating to the assigned Project Lead when blocked on cross-build issues, ticket ambiguity, or budget limits.
- **Does not:** Merge into the target branch unilaterally without Project Lead authorization; self-certify code quality or verification.

### Specialists
Ephemeral, task-focused agents spawned by a Build Lead for a specific assignment in a selected directory. Each specialist has a narrow skill and exits when its assignment is complete.

| Role | Handle | Responsibility | Key Output |
|---|---|---|---|
| **Planner** | `planner` | Explores the codebase and ticket; writes a concrete implementation and test plan. | Plan posted to build thread/artifact |
| **Plan Reviewer** | `plan-reviewer` | Adversarially reviews the plan against the ticket, architecture docs, and edge cases before code is written. | Approval or actionable findings |
| **Coder** | `coder` | Writes code and automated tests in the selected worktree; runs `ab verify` to validate changes. | Commits on build branch + passing Verify Receipt |
| **Code Reviewer** | `code-reviewer` | Independently reviews the diff and Verify Receipt for correctness, scope discipline, and regressions. | Approval or actionable findings |
| **Acceptance Tester** | `tester` | **First-class primary role.** Exercises the built change end-to-end against the ticket's user-facing acceptance criteria and edge cases, independent of unit tests. | Acceptance report with concrete evidence (pass/fail) |
| **Reconciler** | `reconciler` | Optional specialist (or task assigned to `coder`) for non-trivial rebases and merge-conflict resolution when the target branch advances. | Cleanly rebased branch + fresh Verify Receipt |

> **Separation of duties:** The Build Lead may choose different models/CLIs for producing roles (`planner`, `coder`) versus judging roles (`plan-reviewer`, `code-reviewer`, `tester`) to reduce blind spots.

### Custom Roles (`[roles.<name>]`)
Custom roles can serve a whole Board, a subset of work or one assignment. A singleton such as `sysadmin` answers from its home. A custom specialist can be instanced into a worktree. Keep the permission and rate controls of [ADR 024](decisions/024-custom-channels-roles-and-schedules.md). Instantiation permission does not grant the caller additional operations. Build ownership does not confer machine administration.

---

## 2. Core System Nouns

| Noun | Meaning |
|---|---|
| **Board** | The durable local-first messaging and coordination store for a local installation across directories. Holds channels, messages, builds, leases, receipts, wakes, and transcripts. |
| **Channel** | A named, append-only message stream. Standard Board-wide channels include `#general` (user ↔ `shop-lead`), `#intake` (ticket events), `#merges` (merge queue coordination), and `#escalations`. Each ticket uses one channel named initially by its Build slug (`#<slug>`; older builds keep `#build-<slug>`), linked to the build by `build_id`. Repositories may also declare custom channels (`[channels.<name>]`) with at most one optional auto-`responder` role ([ADR 024](decisions/024-custom-channels-roles-and-schedules.md)). |
| **Thread** | A scoped sub-conversation under a message in a channel (e.g., a plan-review round, a code-review discussion, or an acceptance investigation). |
| **Ticket** | A domain-neutral unit of work tracked in a configured ticket source (e.g., GitHub Issues, local SQLite, Linear — adapter-defined) with a goal, context, scope, and concrete acceptance criteria. Software specifications are a common specialization; universal authoring guidance ships in the `ab-tickets` skill ([ADR 026](decisions/026-ticket-authoring-and-external-skill-discovery.md)). |
| **Build** | A coordinated delivery attempt with a Build Lead, responsible Project Lead, channel, budget, status and zero or more changes. |
| **Change** | A named Git delivery within a Build, with a repository, worktree, branch, target, verification and landing record. |
| **Integration Branch** | A change branch used as a target by other changes in the same repository. A parent ticket can have zero or more such branches. |
| **Optimization Branch** | *(Planned)* A specialized Build branch running iterative benchmark/metric-driven improvement loops against a target branch before landing. |
| **Briefing** | The structured, summary maintained by the assigned responder (default `#general`) (`NEEDS YOUR INPUT` and `FYI` sections) that serves as the human's primary at-a-glance status and decision surface. |
| **Receipt** | A tamper-evident **Verify Receipt** emitted by the deterministic `ab verify` wrapper, recording the exact commands executed, exit codes, timestamps, log references, and the exact Git commit/tree SHA verified. |
| **Lease** | A deterministic, time-bounded lock enforced by the Board to prevent races — e.g., claiming a Ticket so two builds cannot start for it, or holding the merge lock on a target branch. |
| **Wake** | A durable trigger queued by the Board that starts or resumes an agent turn. Wakes come from `@mentions`/messages, specialist completions, ticket triggers, or **Timers**. |
| **Timer** | A self-scheduled future Wake set by an agent (e.g., "wake me in 10 minutes to check whether `#39-fix-login` has landed"). |
| **Schedule** | A declarative cron rule (`[schedules.<name>]`) that posts a message as `schedule:<name>` to a configured channel on a recurring calendar cadence, waking that channel's responder or any `@mentioned` role ([ADR 024](decisions/024-custom-channels-roles-and-schedules.md)). |
| **Skill** | A markdown Standard Operating Procedure (SOP) loaded by a role to govern its judgment, workflow, and communication habits. |

---

## 3. Authority Matrix

Project Lead authority here is scoped to assigned work. Each Git action applies to one selected change.

| Action | Deterministic Code | Specialist | Build Lead | Project Lead | User |
|---|---|---|---|---|---|
| Enforce leases, budgets, verify receipts | **Enforces** | — | — | — | Configures |
| Dispatch / start a build for a ticket | Triggers on intake | — | — | **Decides** | **Decides** |
| Plan / code / review / acceptance-test | — | **Executes** | Assigns & referees | — | Can intervene |
| Run `ab verify` | **Executes & signs Receipt** | Invokes | Invokes / inspects | Inspects | Invokes |
| Update Build status / stage / summary | Auto-updates verify/merge fields | — | **Maintains** | Can override | Can override |
| Grant temporary policy / budget waiver | Enforces cap until waived | — | Requests | **Grants within policy** | **Grants any** |
| Merge change into target branch | **Executes once authorized & gated** | — | Requests | **Authorizes & sequences** | **Authorizes / overrides** |
