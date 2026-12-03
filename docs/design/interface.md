# Design: Interface & Telemetry

Autobuild 2.0 aims to combine two complementary views over the same underlying Board data:

1. **Ticket-centric view** — high-level operational clarity: what builds are running, what stage each is in, whether verification passed, what is waiting in `#merges`, and what needs human attention.
2. **Channel / Slack-like view** — live transparency into how agents are communicating and reasoning together, with the ability for the human to dip into any channel or thread and steer agents directly.

---

## 1. How Structured Telemetry Works Without Heavy Event Reducers

A core lesson from Autobuild 1.x is that reconstructing UI state by replaying raw logs is expensive and brittle, while relying solely on free-form LLM chat makes structured dashboards slow and lossy.

Autobuild 2.0 separates the two concerns cleanly inside the Board:

| Concern | Backing Data | Who Writes It |
|---|---|---|
| **Ticket / Build Status** | **Build records** (compact structured rows) | Build Lead (stage, summary, blocked) + Deterministic Runtime (`verify_sha`, `verify_status`, `turns_used`, `merged`) |
| **Conversations & Reasoning** | **Channels & Threads** (append-only markdown messages + attachments) | All roles (`user`, `director`, `lead`, specialists) |
| **Execution Telemetry** | **Turn Runs** table (`actor`, `runner`, `model`, `started_at`, `ended_at`, `tokens`, `exit_code`, `transcript_path`) | Deterministic Runtime on every CLI turn |
| **Verification Evidence** | **Verify Receipts** + captured logs/screenshots | `ab verify` and `tester` |

This gives instant, O(active builds) dashboard rendering alongside full conversational drill-down and cost/latency analytics.

---

## 2. Two Views, One Surface

### Ticket-Centric Overview
- Lists active, waiting, blocked, ready-to-merge, and recently completed builds from **Build records**.
- Surfaces key signals at a glance:
  - Build slug & ticket link
  - Current stage & one-line Lead summary
  - Active running agents (live presence indicator: e.g., `code-reviewer running · 1m 20s`)
  - Verify status badge (green only when `verify_sha == head_sha`)
  - Merge queue status & pending escalations
- Clicking any build opens its `#build-<slug>` channel right next to its Build state, Receipts, and Diff/PR link.

### Channel / Slack-Like View
- Left sidebar: repo-wide channels (`#general`, `#intake`, `#merges`, `#escalations`) and active `#build-<slug>` channels with unread/attention badges.
- Main pane: threaded conversation showing human and agent messages, inline structured blocks for Verify Receipts and specialist completions, and live indicators for currently executing turns.
- **Human intervention:** Typing in any channel (or `@mention`-ing `director` or `lead`) immediately writes to the Board and enqueues a Wake — letting the human step in, answer a question, redirect an approach, or pause a build without leaving the conversation.

---

## 3. Incremental Rollout (Avoid UI Distraction Early)

Building a full custom web UI before validating the agent-board workflow risks polishing the wrong interaction model. Suggested progression (`[OPEN]`):

1. **CLI + live tail / watch** (`ab status`, `ab chat`, `ab tail #build-42`): Zero UI overhead while proving the core Board + Runtime + Skills loop.
2. **Terminal UI (TUI) or lightweight local Web UI** backed by the Board's local HTTP + SSE/WebSocket API: Brings the split Ticket-Board + Channel view to life once real multi-build runs reveal what humans actually inspect and interrupt.
3. **Optional external chat bridge (e.g., Slack):** Deferred until local usage proves whether a dedicated local UI or an external Slack bridge is more ergonomic.

---

## 4. `[OPEN]` Design Questions

- **First rich UI target:** After the minimal CLI, should the first interactive interface be a local web app (e.g., served on `localhost` by the daemon) or a terminal TUI?
- **Live turn streaming:** Should the channel view stream live tool/thinking progress while a Specialist is mid-turn, or only show "working…" presence plus the finished message (with full transcript inspectable on click)?
- **Read/unread & notification ergonomics:** How should `#escalations` and direct `@user` mentions alert the human (terminal bell, desktop notification, unread badge)?
