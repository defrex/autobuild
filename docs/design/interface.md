# Design: Interface & Telemetry

Autobuild 2.0 combines two complementary views over the same underlying Board data, with a **native Terminal UI (TUI)** as the default interface and an opt-in **local Web UI** served by the `ab` binary (see [`decisions/006-tui-default.md`](../decisions/006-tui-default.md)):

1. **Ticket-centric view** — high-level operational clarity: what builds are running, what stage each is in, whether verification passed, what is waiting in `#merges`, and what needs human attention.
2. **Channel / Slack-like view** — live transparency into how agents are communicating and reasoning together, with the ability for the human to dip into any channel or thread and steer agents directly by posting messages.

---

## 1. How Structured Telemetry Works Without Heavy Event Reducers

A core lesson from Autobuild 1.x is that reconstructing UI state by replaying raw logs is expensive and brittle, while relying solely on free-form LLM chat makes structured dashboards slow and lossy.

Autobuild 2.0 separates the two concerns cleanly inside the Board:

| Concern | Backing Data | Who Writes It |
|---|---|---|
| **Ticket / Build Status** | **Build records** (compact structured rows) | Build Lead (stage, summary, blocked) + Deterministic Runtime (`verify_sha`, `verify_status`, `turns_used`, `merged`) |
| **Conversations & Reasoning** | **Channels & Threads** (append-only markdown messages + attachments) | All roles (`user`, `director`, `lead`, specialists) |
| **Execution Telemetry** | **Turn Runs** table (`actor`, `runner`, `model`, `started_at`, `ended_at`, `duration_ms`, `exit_code`, `transcript_path`, optional token usage) | Deterministic Runtime on every CLI turn |
| **Live Activity Streams** | Live-appended transcript files (`.autobuild/artifacts/runs/<turn_id>.log`) tailed directly by the TUI or over SSE by the Web UI | Deterministic Runtime (`run_headless_turn`) while subprocess is executing |
| **Verification Evidence** | **Verify Receipts** + captured logs/screenshots | `ab verify` and `tester` |

This gives instant, O(active builds) dashboard rendering alongside live turn streaming, full conversational drill-down, and token/latency visibility.

---

## 2. Two Views, One Surface (Message-First Control)

### Ticket-Centric Overview
- Lists active, waiting, blocked, ready-to-merge, and recently completed builds from **Build records**, plus open local tickets.
- Surfaces key signals at a glance:
  - Build slug & ticket link
  - Current stage & one-line Lead summary
  - Active running agents (live presence indicator: e.g., `code-reviewer running · 1m 20s`, clickable to open its live stream)
  - Verify status badge (green only when `verify_sha == head_sha`)
  - Turn budget progress (`turns_used / turns_budget`) and token/duration totals
  - Merge queue status & pending escalations
- Selecting any build opens its `#build-<slug>` channel alongside its Build metadata, Verify Receipts, Specialist jobs, and Turn Runs inspector.

### Channel / Slack-Like View
- Left sidebar: repo-wide channels (`#general`, `#intake`, `#merges`, `#escalations`) and active/recent `#build-<slug>` channels with unread and attention badges.
- Main pane: threaded conversation showing human and agent messages, markdown rendering, inline structured pills/cards for attachments (`receipt`, `artifact`, `commit`, `ticket`), and live activity cards for currently executing turns in that build.
- **Message-first control surface (v1):** Both the TUI and Web UI intentionally keep mutations minimal and agent-led. Posting a message or thread reply as `user` in any channel is the primary control surface — writing directly to the Board and enqueuing the appropriate Wake (`@director`, `@lead`, etc.). Operational actions (creating tickets, starting builds, approving merges, topping up budgets, aborting builds) remain delegated to the **Director** agent via conversation (or the `ab` CLI) rather than bespoke UI action buttons.

### Live Turn Stream & Artifact Inspector
- Selecting any active turn (or historical `turn_run`) opens the **Turn Inspector**:
  - Streams live output (direct file tailing in the TUI; SSE in the Web UI) while the turn is running, with automatic scroll-follow and elapsed timer.
  - Parses runner JSON streams (`agy` `stream-json`, `codex` `--json`, `claude` stream JSON) into readable activity entries (assistant text deltas, tool invocations/results, thinking/status updates, final token usage) with a **Raw Log** toggle showing exact stdout/stderr.
- Selecting any Verify Receipt badge opens the **Receipt Inspector** displaying commit/tree SHA, per-command exit codes/durations, and the full verification log.

### Unread & Notification Ergonomics
- Unread counts per channel are computed from `actor_cursors` for `user` and advanced when the user views/acknowledges a channel (`Service` / `Board` cursor update directly in the TUI; `POST /api/channels/:id/ack` in the Web UI).
- `#escalations`, `#merges`, and direct `@user` mentions receive high-priority attention badges in the sidebar.
- In the opt-in Web UI, browser `Notification` API alerts notify the user when the browser tab is unfocused and a new `#escalations` message or `@user` mention arrives.

---

## 3. Architecture, Flags & Packaging (Decided)

See [`decisions/006-tui-default.md`](../decisions/006-tui-default.md) and [`decisions/005-local-web-ui.md`](../decisions/005-local-web-ui.md) for trade-offs.

### Serving & Launch Model
Both the default **TUI** and the opt-in **Web UI** are flag-toggleable and configurable under `[ui]` in `autobuild.toml`:

- **Configuration (`autobuild.toml`):**
  ```toml
  [ui]
  tui = true            # whether `ab up` launches the foreground TUI by default
  web = false           # opt-in: whether `ab up` also starts the local Web UI HTTP + SSE server
  host = "127.0.0.1"    # localhost-only by default (applies when Web UI is enabled)
  port = 4242
  ```
- **Integrated `ab up` (supervisor + UI):**
  - Default behavior: runs the reactive `Supervisor` in a background thread and launches the interactive **TUI** in the foreground.
  - Flags (all override `autobuild.toml`):
    - `--tui` / `--no-tui`: force-enable or disable the foreground TUI.
    - `--web` / `--no-web`: opt into or disable the local Web UI HTTP + SSE server (combinable with either TUI or `--no-tui`).
    - `--no-ui`: shorthand disabling both TUI and Web UI (equivalent to `--no-tui --no-web`; conflicts with `--tui` / `--web`).
    - `--ui-host <host>`, `--ui-port <port>`: bind overrides when Web UI is enabled.
  - **Non-TTY fallback:** When `tui` is enabled via default/config and stdin or stdout is not a TTY (e.g., scripts, pipes, daemon managers), `ab up` logs a one-line notice and falls back cleanly to headless `stderr` mode. Explicitly passing `--tui` on a non-TTY exits with a clear error.
  - **Supervisor log routing:** While the foreground TUI owns the terminal, `Supervisor` routes its status and warning log lines into an in-memory ring buffer (surfaced inside the TUI) and appends them to `.autobuild/supervisor.log` rather than writing raw `eprintln!` lines to `stderr`. When running headless, `Supervisor` writes to `stderr` as usual.
  - **Clean teardown:** Exiting the TUI (`q` or `Ctrl-C`) signals shutdown to both the `Supervisor` and any running Web UI server, joins worker threads, and restores terminal state (including on panic).
- **Standalone `ab ui` (no supervisor):**
  - Default: launches the interactive **TUI** directly against `.autobuild/board.db` (`ab ui` or `ab ui --tui`).
  - Opt-in Web UI: `ab ui --web [--host 127.0.0.1] [--port 4242] [--ui-dir <path>]` starts the standalone HTTP + SSE server and embedded SPA against `.autobuild/board.db`. (`--tui` and `--web` are mutually exclusive on `ab ui`.)
  - **Fixture mode:** `ab ui --fixture [<scenario>] [--no-sim]` launches the chosen UI (TUI or `--web`) against an ephemeral temporary workspace populated via real `Board` / `Service` APIs with realistic multi-stage builds, channels, Verify Receipts, and an optional live transcript simulator (default scenario: `showcase`; `--no-sim` disables live background simulation). Never mutates the repo's real `.autobuild/board.db`.
  - **Headless frame-dump mode (TUI iteration & testing):** `ab ui --dump-frame <WxH> [--keys <seq>]` (usable with `--fixture` or a real Board) renders the TUI into `ratatui::backend::TestBackend` at `<WxH>` (e.g., `120x40`), optionally feeds scripted key presses, prints the rendered plain-text frame to stdout, and exits without touching the real terminal.
- **Security boundary (Web UI):** Binds to `127.0.0.1` by default (local developer machine only, no auth needed on loopback).

### Native Terminal UI Stack (`src/tui/`)
- **Rust `ratatui` + `crossterm`** compiled directly into the single `ab` binary (zero external runtime or asset build step).
- **Direct Board & Artifact access:** Queries `.autobuild/board.db` via `Board` / `Service` (polling `BoardChangeSnapshot`) and tails `.autobuild/artifacts/runs/<turn_id>.log` via `crate::stream::read_transcript_events_from_offset` — no HTTP server required.
- **Clean state / render separation:** Pure `App` state + key handling and pure `render(frame, &app)` allow the exact same rendering code to drive both live interactive terminals (`CrosstermBackend`) and headless snapshot inspection (`TestBackend`).

### Opt-In Web Frontend Stack (`web/`)
- **TypeScript + React + Vite SPA** living under `web/` (`web/package.json`, `web/vite.config.ts`, `web/src/`).
- **Single-binary embedding with clean Rust-only fallback:**
  - When `web/dist/` is built (`cd web && npm run build`), the Rust binary embeds the compiled static assets so `ab` ships as a self-contained binary.
  - When `web/dist/` is absent (e.g., a fresh pure-Rust worktree running `cargo test`), `ab` still compiles cleanly and serves a clear setup hint page (and `--ui-dir <path>` / `AB_UI_DIR` can point at any external `dist/` directory without recompiling).
  - During frontend development, Vite's dev server proxies `/api` to `http://127.0.0.1:4242` for instant HMR (e.g. against `ab ui --web --fixture`).

### Live Transcript Persistence (`src/runner.rs`)
To support live streaming without coupling `ab up` and `ab ui` via in-memory channels:
1. `start_turn_run` records `transcript_path` (`runs/<turn_id>.log`) immediately when a turn begins.
2. `run_headless_turn` creates `.autobuild/artifacts/runs/<turn_id>.log` before spawning the runner and writes/flushes stdout and stderr chunks incrementally as they arrive (interleaved or clearly framed so live readers observe real-time progress), appending the final exit/duration footer on completion.
3. On completion, `run_headless_turn` extracts token usage (`input_tokens`, `output_tokens`, `cached_tokens`, `total_tokens`) when present in `agy`/`codex`/`claude` JSON output and persists them on `turn_runs`.
4. Because live transcripts live on disk under `.autobuild/artifacts/runs/`, `ab up`'s TUI, a standalone `ab ui` TUI, and the opt-in Web UI server can all stream any in-flight turn identically by tailing the file.

---

## 4. Local HTTP + SSE API Contract

All endpoints live under `/api/` and are backed by the internal Rust `Service` / `Board` layer:

| Endpoint | Method | Purpose |
|---|---|---|
| `/api/overview` | `GET` | Repo metadata, `director.mode`, all active + recent `builds`, per-build `build_telemetry` aggregates, `tickets`, `channels` (with `user` unread/attention counts), active `turn_runs`, and pending wake counts. |
| `/api/builds/:slug` | `GET` | Detailed `Build`, linked `Ticket`, recent `VerifyReceipt`s, `specialist_jobs`, and `turn_runs` for the build. |
| `/api/channels/:id/messages` | `GET` | Messages for a channel or thread (`?thread=&since=&limit=`) plus `pinned_summary`. |
| `/api/channels/:id/messages` | `POST` | Post a message or thread reply as `user` (`{ body, thread_id? }`), returning the persisted `Message` and triggering Board wakes. |
| `/api/channels/:id/ack` | `POST` | Advance `user`'s read cursor on `:id` (`{ last_message_id? }`). |
| `/api/runs/:turn_id` | `GET` | `TurnRun` metadata, parsed structured events, and optional raw log text. |
| `/api/runs/:turn_id/stream` | `GET` (SSE) | Real-time stream of parsed turn events (`event: turn_event`) + status completion (`event: turn_done`), replaying existing log lines from offset 0 then tailing live until `ended_at` is set. |
| `/api/receipts/:receipt_id` | `GET` | `VerifyReceipt` record plus full verification log content. |
| `/api/events` | `GET` (SSE) | Live Board change stream polling SQLite at low interval and emitting lightweight delta events (`board_update`, `message`, `turn_update`) so all UI panes stay synchronized in real time. |

### `/api/overview` `build_telemetry` Field

`GET /api/overview` includes an additive `build_telemetry` object keyed by `build.id`, computed in a single `GROUP BY build_id` SQL aggregation over `turn_runs` (`O(turn_runs)` scan in SQLite, avoiding per-build N+1 `/api/builds/:slug` requests):

- `turn_count` (`integer`): total number of `turn_runs` rows associated with the build (completed and in-flight).
- `total_duration_ms` (`integer`): sum of recorded `duration_ms` across the build's turns (`0` when no durations are recorded yet; in-flight turns with `NULL` `duration_ms` contribute `0` until completed).
- `input_tokens`, `output_tokens`, `cached_tokens`, `total_tokens` (`integer | null`): sum of non-null reported token counts for that metric across the build's turns, or `null` when no turn for that build reported that token metric.
- Builds with zero `turn_runs` rows are omitted from `build_telemetry` (consumers treat absent entries as `turn_count: 0`, `total_duration_ms: 0`, and unknown/`null` token totals).

---

## 5. Deferred (`[OPEN]`)

- **External chat bridges (e.g., Slack):** Deferred until local TUI / Web UI usage proves whether an external bridge is still needed.
- **Interactive Director bridge vs. Reactive Director:** With `#general` live in the TUI and Web UI, switching `[director].mode = "reactive"` lets users direct builds entirely through the UI; whether to also mirror an interactive CLI Director session into `#general` remains `[OPEN]`.
