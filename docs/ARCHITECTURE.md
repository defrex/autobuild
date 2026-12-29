# Architecture

Autobuild 2.0 is organized into four thin, decoupled layers. Deterministic infrastructure stays small and boring at the bottom; adaptive coordination lives in agents and skills above it.

```text
┌──────────────────────────────────────────────────────────────────────┐
│  Layer 4: Interfaces (CLI / TUI)                                     │
│  Reads Builds, Channels, Receipts, and live streams; lets User chime │
│  in anywhere via messages.                                           │
├──────────────────────────────────────────────────────────────────────┤
│  Layer 3: Roles & Skills (Project Lead, Build Lead, Specialists)     │
│  Markdown SOPs defining engineering judgment, handoffs, and norms.   │
├──────────────────────────────────────────────────────────────────────┤
│  Layer 2: Local Runtime & Guardrails                                 │
│  CLI runner adapters (claude, codex, agy), Git worktrees, `ab verify`│
│  receipt signing, reactive wake dispatcher, budgets, merge execution.│
├──────────────────────────────────────────────────────────────────────┤
│  Layer 1: Durable Local Board (Storage & Coordination Bus)           │
│  Channels, threads, messages, Build records, Leases, Receipts, Wakes,│
│  Timers, and linked run transcripts/telemetry.                       │
└──────────────────────────────────────────────────────────────────────┘
```

---

## 1. Layer Breakdown

[ADR 031](decisions/031-multiple-directories.md) separates the Board, launch directory and Git target. A profile can bind many checkouts to one local supervisor. Each instance keeps its home across wakes. A ticket channel connects the Build Lead to a responsible Project Lead and any number of change-specific workers. Agents choose the grouping through skills. Core persists those bindings and validates each operation independently of cwd.

### Layer 1: The Board (`design/board.md`)
The single durable source of truth for a Board's active and historical work:
- **Append-only messaging:** Channels and threads where the User, Project Lead, Build Leads, and Specialists communicate in plain text with optional structured attachments.
- **Build records:** Small, queryable structured rows per build so ticket-centric views stay fast and cheap without replaying or reducing a large event log.
- **Leases & Locks:** Atomic claims on tickets, worktrees, and target-branch merges.
- **Wakes & Timers:** A durable queue of pending triggers that drive reactive agent turns.
- **Telemetry & Artifacts:** Links every agent turn to its raw transcript, token/duration metrics, and Verify Receipts.

### Layer 2: Local Runtime & Guardrails (`design/runtime.md`)
The deterministic local Rust binary (`ab`) that executes work on behalf of the Board:
- **Reactive Wake Loop:** Watches the Board's wake queue and runs the addressed agent for one turn, passing its role skill, relevant channel/thread context, and scoped identity token.
- **CLI Runner Adapters:** Thin wrappers over native local CLIs (`claude`, `codex`, `agy`, etc.) so agents run on the user's subscriptions with minimal vendor coupling.
- **Git Worktrees:** Isolated per-change working copies rooted off the configured target branch (e.g., `main` or `main-v2`).
- **Deterministic Verification (`ab verify`):** Runs the repository's verify script and writes a tamper-evident **Verify Receipt** bound to the exact Git commit/tree SHA.
- **Hard Guardrails:** Enforces concurrency limits, per-build and per-turn budgets, lease ownership, and merge prerequisites (e.g., matching passing receipt + Project Lead authorization) before executing irreversible Git/forge operations.
- **Language-Independent Extensions:** External integrations (ticket sources, custom runners, chat bridges) attach across out-of-process boundaries (stdio, HTTP, or MCP) rather than in-process plugins. See [`decisions/004-implementation-stack.md`](decisions/004-implementation-stack.md).

### Layer 3: Roles & Skills (`design/workflow.md`)
Markdown SOPs that define how the engineering team operates:
- **Project Lead** manages the portfolio, talks to the User, starts builds, arbitrates cross-build conflicts, and owns **merge authority**.
- **Build Lead** drives a single build reactively through planning, plan review, coding + verification, code review, and first-class acceptance testing.
- **Specialists** execute focused tasks (`planner`, `plan-reviewer`, `coder`, `code-reviewer`, `tester`, `reconciler`) and post results back to the build channel/thread.

Because workflow policy lives in skills rather than hardcoded state machines, teams can adapt conventions by editing prose — and agents can handle novel failure modes in real time by messaging each other rather than crashing against a rigid transition table.

### Layer 4: Interfaces (`design/interface.md`)
Two complementary views backed by the exact same Board data:
1. **Ticket-centric view** (rendered from Build records + Receipts): at-a-glance status of every active build, stage, verification state, blockers, and merge queue position.
2. **Channel / Slack-like view** (rendered from Channels + Threads): live visibility into how agents are coordinating, with the ability for the User to drop into any `#<slug>` or `#merges` channel and `@mention` any agent directly.

---

## 2. How Reactive Execution Works

Build Leads never stay running as permanent, idle LLM processes — they operate **reactively** via fresh CLI turns reconstructed from the Board (a turn that Autobuild itself interrupts — timeout, `ab up` shutdown, or a supervisor crash — instead resumes its native CLI session with a short continuation prompt; see [ADR 010](decisions/010-interrupted-turn-resume.md)). The **Project Lead** uses the exact same Board and CLI contract in **reactive mode** (the default alongside Mission Control TUI, maintaining the `#general` Briefing via `ab briefing set`) or **interactive mode** (opt-in per instance, historically via `ab director` for a live user session in a native CLI like `claude`, `codex`, or `agy`).

For reactive agents (`lead`, and `shop-lead` in reactive mode):

1. An event occurs and writes to the Board:
   - A User posts in `#general` or `#42-fix-login`.
   - A ticket event arrives in `#intake`.
   - A Specialist finishes its turn and posts its output in `#42-fix-login`.
   - A self-scheduled **Timer** fires (e.g., "re-check merge queue in 5 minutes").
   - A budget threshold or verification failure posts an alert.
2. The Board enqueues a **Wake** targeting the responsible agent (`lead:build-42`, or `shop-lead` when in reactive mode), coalescing duplicate wakes if that agent already has a pending wake or active turn.
3. The Runtime launches a fresh CLI turn for that agent (or resumes the native session of its interrupted previous turn with only the unseen Board delta) with:
   - Its role skill
   - The current Build record (or portfolio summary for `shop-lead`)
   - Rolling summary + unread messages / relevant thread context
4. During its turn, the agent reads, reasons, updates Build state, spawns Specialists, sets Timers, or posts messages — then exits cleanly.

**Why this matters:**
- **Single-command Mission Control UX:** `ab up` brings up the supervisor, reactive Project Lead, and native TUI together out of the box, while opt-in interactive Project Lead (`ab director`) remains available for native CLI sessions.
- **Zero idle token/process cost** for active builds waiting on slow tests, reviews, or sibling builds.
- **Natural crash recovery:** A crashed or context-exhausted Build Lead loses nothing; the next Wake reconstructs context from the durable Board + Build record + any associated worktrees.
- **Future portability:** Reactive turns do not assume persistent in-process coordinators, keeping the door open for networked/remote runners later.

---

## 3. Solving Merge Thrash (Project Lead Merge Authority)

A primary motivation for 2.0 is parallel merge contention: a large or slow-to-verify build finishes, tries to land, discovers `main` moved, rebases, re-verifies, and loses the race again while faster builds keep landing ahead of it.

In Autobuild 2.0:
1. A Build Lead does **not** merge directly into the target branch. When verification, code review, and acceptance testing are green, the Lead posts a merge request in `#merges` addressed to the assigned Project Lead, citing its change, repository, branch, commit SHA, Verify Receipt, and acceptance evidence.
2. The **Project Lead** holds merge authority and views its ready and in-flight builds together.
3. Under normal conditions, the Project Lead authorizes clean fast merges immediately.
4. When the Project Lead detects repeated rebases, overlapping file hotspots, or a fragile/slow build trying to land, it can actively coordinate:
   - Hold newer ready builds in `#merges`.
   - Instruct the fragile build's Lead to rebase once against current target HEAD and re-verify.
   - Grant the merge lease exclusively to that build as soon as its fresh Verify Receipt lands, then release the queue.

This turns a notoriously hard distributed-scheduling problem into a small conversation between the Project Lead and Build Leads, backed by a deterministic lock per repository and target ref.

---

## 4. Guardrails Against Agent Failure Modes

Moving coordination into agents trades deterministic rigidity for adaptability. Four deterministic guardrails keep that trade safe:

1. **Budgets & circuit breakers:** Hard caps on turns, wall-clock duration, and active specialist concurrency per build. Hitting a cap pauses wakes for that build and notifies `#escalations` until the Project Lead or User explicitly grants more budget. The turn cap is a high runaway backstop; a lower soft review mark wakes the Project Lead without pausing (ADR 013).
2. **Tamper-evident Verify Receipts:** `ab verify` executes outside the agent's self-report and records the exact `HEAD` commit/tree SHA, commands, and exit codes. Code review and merge execution verify that a passing receipt exists for the exact SHA being merged.
3. **Separation of duties:** Coding, code reviewing, acceptance testing, and authorizing merge are distinct roles with distinct scoped identities.
4. **Scoped tool permissions:** Only the deterministic merge command (gated on a Project Lead authorization record + valid Verify Receipt) can push/merge to the target branch.

---

## 5. Post-Bootstrap Roadmap (`[OPEN]`)

The local-first core (SQLite Board, reactive Project Lead + Briefing workflow, opt-in interactive Project Lead, reactive Build Leads, local Git merges, and native TUI) is self-hosting. Both out-of-process stdio NDJSON adapter boundaries are now decided: ticket adapters + `ab-tickets-github` and `ab-tickets-linear` (first-party GitHub Issues and Linear) in [`design/tickets.md`](design/tickets.md) / [`decisions/008-ticket-adapters.md`](decisions/008-ticket-adapters.md), and forge adapters + `ab-forge-github` in [`design/forge.md`](design/forge.md) / [`decisions/015-forge-adapters.md`](decisions/015-forge-adapters.md). Remaining post-bootstrap extensions:
- **Additional ticket & forge adapters:** Jira, GitLab/Gitea/Forgejo, webhook-backed server adapters, and custom bridges over the same stdio NDJSON protocols.
- **MCP server facade:** Exposing the Board's internal Rust service layer over MCP for non-shell agent environments.
