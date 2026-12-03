# Design: Durable Local Board

The **Board** is the durable storage and coordination bus for a repository. Every message, build record, lock, verification receipt, reactive wake, and transcript link flows through it.

---

## 1. Storage Model

- **Local-first, single-file database (SQLite in WAL mode)** stored under ignored `.autobuild/` (exact path `[OPEN]`), alongside an artifact/transcript blob directory on local disk.
- **Bounded reads by design:** Because each Build carries its current structured state directly in its `builds` row, dashboard queries and wake polls never replay message history. Full channel/thread reads happen only when rendering a conversation or assembling an agent's context window.

---

## 2. Core Primitives

### Channels & Threads
- **Repo-wide channels** (created automatically on init):
  - `#general` — Direct conversation between `user` and `director`.
  - `#intake` — Ticket readiness events posted by ticket watchers or the `user`.
  - `#merges` — Merge requests from Build Leads and merge sequencing decisions from `director`.
  - `#escalations` — Budget limits, blocked builds, and policy questions needing attention.
- **Per-build channels:** `#build-<slug>` created when a build starts.
- **Messages:** Append-only records with:
  - `id`, `channel_id`, optional `thread_id` (root message ID)
  - `author` (verified role/instance identity, e.g., `user`, `director`, `lead:build-42`, `code-reviewer:build-42`, `system`)
  - `body` (markdown prose)
  - `mentions` (parsed `@handle` targets for wake routing)
  - `attachments` (optional structured references: Verify Receipt ID, plan/report artifact path, PR URL, diff SHA)
  - `created_at`

### Build Records
Each Build owns one compact, mutable row updated via CLI (`ab build update ...`) or automatically by deterministic tools (`ab verify`, merge execution):

| Field | Owner | Purpose |
|---|---|---|
| `build_id`, `slug`, `ticket_ref` | Runtime (immutable) | Identity and link to external ticket |
| `target_branch`, `branch`, `worktree_path` | Runtime | Git coordinates |
| `status` | Build Lead / Runtime | High-level state (`active`, `waiting`, `blocked`, `ready_to_merge`, `merged`, `aborted`) |
| `stage` | Build Lead | Free-form or conventional stage label (`planning`, `coding`, `review`, `acceptance`, `reconciling`) |
| `summary` | Build Lead | Short one-line current status for dashboards and restart recovery |
| `head_sha`, `verify_sha`, `verify_status` | `ab verify` (automatic) | Tamper-evident verification status |
| `pr_url` | Runtime / Build Lead | Associated pull request, if opened |
| `blocked_reason` | Build Lead / Runtime | Why the build is paused or escalated |
| `turns_used`, `turns_budget` | Runtime (automatic) | Hard budget accounting |

### Leases
Atomic, TTL-backed locks preventing concurrent races:
- **Ticket claim lease:** Ensures at most one active build owns a given `ticket_ref`.
- **Target-branch merge lease:** Ensures merges into a target branch (`main`, `main-v2`, etc.) serialize cleanly once authorized by `director`.
- **Agent turn lease:** Ensures at most one active turn runs per stateful role instance (`director`, `lead:<build>`), preventing overlapping context mutations.

### Wakes & Timers
- **Wake queue:** Durable pending triggers targeting an agent identity (`director` or `lead:<build>`), carrying the trigger reason (`mention`, `specialist_done`, `ticket_ready`, `timer`, `budget_alert`, `user_message`) and cursor pointer to unread messages.
- **Coalescing:** Multiple messages arriving while an agent is already running or queued coalesce into a single next turn so agents process batches coherently instead of thrashing.
- **Timers:** An agent can schedule a future Wake (`ab timer set --in 10m --note "check if #build-39 merged"`), and cancel or replace pending timers when conditions resolve earlier.

---

## 3. Agent Access & Identity

- Every spawned agent receives a scoped environment (`AB_ACTOR`, `AB_BUILD`, scoped token/handle) so the Board records verified authorship — a Specialist cannot forge messages as `director` or `user`, and cannot invoke Director-only commands like merge authorization.
- Agents interact with the Board through the `ab` CLI for initial bootstrap. Internally, every CLI operation sits over a structured Rust service layer so an **MCP server facade** can be exposed later (especially useful if a `director` or `lead` runs in an environment without direct shell/CLI access).

---

## 4. `[OPEN]` Design Questions

- **Channel context compaction:** When a `#build-<slug>` channel grows long over many review rounds, how do we bound the context injected on a fresh Lead wake? (Candidate: Build Lead maintains a pinned rolling summary message + runtime injects unread messages since last turn, with `ab msg read` available on demand.)
- **Board transport:** Direct SQLite access by CLI subprocesses (WAL mode with busy timeout) + local daemon HTTP/WebSocket stream for live UIs, or all CLI writes routed through a single local daemon process?
- **Exact SQLite schema & CLI flags:** Finalize the table definitions and exact `ab` subcommand grammar before scaffolding the bootstrap build.
