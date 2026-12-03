# Ontology

Autobuild 2.0 uses plain, software-engineering-native terms rather than corporate org-chart metaphors or internal state-machine jargon. Every name should make sense to a developer on first reading and clearly signal where responsibility and authority stop.

> **Status note:** Role handles and minor terminology are open to refinement as we exercise the workflow (`[OPEN]`), but the separation of concerns below is foundational.

---

## 1. Roles

### Human (`user`)
The repository owner or engineer driving Autobuild.
- **Owns:** Product direction, ticket grooming/prioritization, answering escalations, overriding policy when appropriate, and stepping into any channel to steer work directly.

### Operator (`operator`)
The single repository-wide coordinating agent and primary interface for the user.
- **Scope:** Across the whole repository and all active builds.
- **Owns:**
  - Conversing with the user to decide what to build next, groom work, and report progress.
  - Dispatching tickets to new builds (either on user instruction or in response to intake triggers).
  - Cross-build awareness: spotting contention, shared breakages, or priority shifts across parallel builds.
  - **Merge authority:** Coordinating landing order onto the target branch, holding fast builds so slow or conflict-prone builds can rebase, re-verify, and land without merge thrash.
  - Resolving build-level escalations it has authority to handle, and surfacing genuine ambiguity or policy decisions to the user.
- **Does not:** Directly plan, implement, review, or acceptance-test individual tickets.

### Build Lead (`lead`)
The per-build owner responsible for driving one ticket from claim to ready-to-merge.
- **Scope:** One build (one ticket, one worktree, one `#build-<slug>` channel).
- **Owns:**
  - Following the repository's build SOP skill to drive the ticket through planning, review, implementation, verification, code review, and acceptance testing.
  - Spawning specialist agents, routing feedback between them, refereeing disagreements, and unblocking stuck steps.
  - Keeping the build's **Card** accurate so dashboards reflect reality.
  - Scheduling self-wakes (timers) when waiting on long-running work or external conditions.
  - Requesting merge clearance from the `operator` once all quality gates pass, and coordinating rebases if the target branch moves.
  - Escalating to the `operator` when blocked on cross-build issues, spec ambiguity, or budget limits.
- **Does not:** Merge into the target branch unilaterally without `operator` authorization; self-certify code quality or verification.

### Specialists
Ephemeral, task-focused agents spawned by a Build Lead inside a build's worktree and channel. Each specialist has a narrow skill and exits when its assignment is complete.

| Role | Handle | Responsibility | Key Output |
|---|---|---|---|
| **Planner** | `planner` | Explores the codebase and ticket spec; writes a concrete implementation and test plan. | Plan posted to build thread/artifact |
| **Plan Reviewer** | `plan-reviewer` | Adversarially reviews the plan against the spec, architecture docs, and edge cases before code is written. | Approval or actionable findings |
| **Implementer** | `implementer` | Writes code and automated tests in the build worktree; runs `ab verify` to validate changes. | Commits on build branch + passing Verify Receipt |
| **Code Reviewer** | `reviewer` | Independently reviews the diff and Verify Receipt for correctness, scope discipline, and regressions. | Approval or actionable findings |
| **Acceptance Tester** | `tester` | **First-class primary role.** Exercises the built change end-to-end against the ticket's user-facing acceptance criteria and edge cases, independent of unit tests. | Acceptance report with concrete evidence (pass/fail) |
| **Reconciler** | `reconciler` | Optional specialist (or task assigned to `implementer`) for non-trivial rebases and merge-conflict resolution when the target branch advances. | Cleanly rebased branch + fresh Verify Receipt |

> **Separation of duties:** The Build Lead may choose different models/CLIs for producing roles (`planner`, `implementer`) versus judging roles (`plan-reviewer`, `reviewer`, `tester`) to reduce blind spots.

---

## 2. Core System Nouns

| Noun | Meaning |
|---|---|
| **Board** | The durable local-first messaging and coordination store for a repository. Holds channels, messages, cards, leases, receipts, wakes, and transcripts. |
| **Channel** | A named, append-only message stream. Standard repo-wide channels include `#general` (user ↔ operator), `#intake` (ticket events), `#merges` (merge queue coordination), and `#escalations`. Each build gets its own `#build-<slug>` channel. |
| **Thread** | A scoped sub-conversation under a message in a channel (e.g., a plan-review round, a code-review discussion, or an acceptance investigation). |
| **Ticket** | A unit of work tracked in the repository's ticket source (e.g., GitHub Issues, local files, Linear — adapter-defined). |
| **Build** | One active attempt to deliver a Ticket onto a target branch. Consists of a Git branch + worktree, a `#build-<slug>` channel, a Build Card, and a Build Lead. |
| **Card** | The compact, structured metadata record attached to a Build (`status`, `stage`, `ticket`, `target_branch`, `branch`, `pr`, `verify_sha`, `verify_status`, `blocked_reason`, `budget`). Updated explicitly by the Build Lead or automatically by deterministic tools (`ab verify`, merge tooling). Powers ticket-centric UIs without complex event-sourced reducers. |
| **Receipt** | A tamper-evident **Verify Receipt** emitted by the deterministic `ab verify` wrapper, recording the exact commands executed, exit codes, timestamps, log references, and the exact Git commit/tree SHA verified. |
| **Lease** | A deterministic, time-bounded lock enforced by the Board to prevent races — e.g., claiming a Ticket so two builds cannot start for it, or holding the merge lock on a target branch. |
| **Wake** | A durable trigger queued by the Board that starts or resumes an agent turn. Wakes come from `@mentions`/messages, specialist completions, ticket triggers, or **Timers**. |
| **Timer** | A self-scheduled future Wake set by an agent (e.g., "wake me in 10 minutes to check whether `#build-39` has landed"). |
| **Skill** | A markdown Standard Operating Procedure (SOP) loaded by a role to govern its judgment, workflow, and communication habits. |

---

## 3. Authority Matrix

| Action | Deterministic Code | Specialist | Build Lead | Operator | User |
|---|---|---|---|---|---|
| Enforce leases, budgets, verify receipts | **Enforces** | — | — | — | Configures |
| Dispatch / start a build for a ticket | Triggers on intake | — | — | **Decides** | **Decides** |
| Plan / implement / review / acceptance-test | — | **Executes** | Assigns & referees | — | Can intervene |
| Run `ab verify` | **Executes & signs Receipt** | Invokes | Invokes / inspects | Inspects | Invokes |
| Update Build Card | Auto-updates verify/merge fields | — | **Maintains** | Can override | Can override |
| Grant temporary policy / budget waiver | Enforces cap until waived | — | Requests | **Grants within policy** | **Grants any** |
| Merge build into target branch | **Executes once authorized & gated** | — | Requests | **Authorizes & sequences** | **Authorizes / overrides** |
