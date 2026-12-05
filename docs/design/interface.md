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

## 2. Native TUI Layout & Interaction Model (Mission Control)

The default native TUI (`src/tui/`) treats the **Director** as the primary human interface and keeps internal agent channels out of the user's face unless explicitly inspected.

### Top Bar & Top-Level Tabs
- **Top bar:** `Autobuild 2.0` (plus `[FIXTURE: <scenario>]` in fixture mode and `[Web: <url>]` when `--web` is active) on the left; top-level navigation tabs (`Dashboard` | `Feeds`) on the right.
- **Top-level tab focus (`Esc`):** Pressing `Esc` from any screen or input pops focus up to the tab bar (idempotent) without layout shift: while unfocused, the active tab renders in bold underlined white and inactive tabs dim; while focused, all panes below dim and the active tab highlights as an inverted cyan pill. From tab focus, `←`/`→` (or `h`/`l`) switches tabs immediately, `1`/`2` jumps directly, `Tab`/`Enter` drops focus into the active tab's panels, and `i`/`/` jumps straight to the active channel's composer. Tabs are also clickable from any screen, including while typing.

### Dashboard Tab (Default)
- **Builds Gantt pane (top, full-width):**
  - Right-aligned in the `Builds` top border: ticket pipeline summary (`<N> active · <M> queued · <K> triage`, excluding `icebox` parked items from `triage` and `queued`; omitted cleanly if the frame is too narrow).
  - Displays active builds in a clean `BUILD | STATUS | <timeline>` layout without row background highlights; a cyan `▸` caret marks the selected row only while the Builds pane is focused. Each row's `BUILD` column shows `<ticket_id> <ticket_title>` (e.g., `T-31 Add dark mode`, `#42 Fix login redirect`, `ENG-123 Auth refactor`) rather than the raw build slug so builds are readable at a glance and humans can reference any tracker's canonical ticket ID directly when conversing in `#general` (falling back to `<ticket_id> <slug>` if the linked ticket row is unavailable, or `<slug>` when a build has no `ticket_id`). A selected build that finishes while the Builds pane is focused stays sticky until selection moves or focus leaves the Builds pane, at which point it disappears and selection falls back to the first active build.
  - **Integration branches (`◈`):** Child builds whose `target_branch` matches a parent build's `branch` group underneath the parent with `(landed/total)` counts, collapsible via `Space`, and green `◆` child-landing markers on the parent's timeline.
  - **Resume markers:** Agent and turn lists mark a turn that resumed an interrupted native session with `↻` (`↻ resumed from <turn_id>`) next to its outcome, and show held orphaned turns with their hold reason.
  - **Closed slot-ownership `STATUS` vocabulary:** Active running agents show green text (slot held) with a phase-colored `●` dot (`● planner`, `● review`, `● coder`, `● tester`, `● lead`, `● reconcile`); other states encode who owes the next move: cyan `QUEUED`, amber `COLLECTING` / `WAITING` / `PAUSED`, red `BLOCKED`, dim `MERGED` / `ABORTED`.
  - **Wall-clock Gantt timeline (`right = NOW`):** Self-labeling dark-tinted phase cards with bright `▎` start accents and left-aligned inline labels (`▎plan`, `▎review`/`▎rev`, `▎code`, `▎test`, omitting labels cleanly on narrow segments so no legend is needed), 1-dash left-aligned dashed rails for non-agent states (`╍ blocked ╍`, `╌ waiting ╌`, `╌ queued ╌`), thin `─` idle connectors, faint `┆` vertical time-axis guides, `[` / `]` timeline window zoom (`5m`..`4h` / `auto`), and `←` / `→` horizontal panning when builds exceed the visible window (anchored at `NOW` when the full timeline fits). The timeline maps time onto a whole-column grid anchored to the Unix epoch (`window / bar width` per column) with `NOW` snapped up to its column end, so completed segments shift left together one column at a time with stable widths, in-flight cards and live tails stay flush with `NOW`, and pan offsets round to whole columns. A build with no specialist turns yet, in a stage that maps to a phase card (planning, plan review, coding, review, testing), shows that stage's card across its whole lifetime; the idle or blocked rail starts only after the last card, so it never covers this fallback card, and the STATUS column still shows QUEUED/BLOCKED. Stages with no card (e.g. collecting, merging) keep their dashed rail.
  - **Linked PR badge (T-63):** a build with a linked forge PR shows a state-colored `PR #<n> <state>` badge in the build header (open = green, draft = dark gray, merged = magenta, closed = red). Under width pressure the badge is dropped first, before labels. The Gantt label gains a ` #<n>` suffix only when the full label still fits. A URL-only link (a custom forge without a recognizable PR number) renders `PR <state>` in the header and a ` PR` Gantt suffix. The TUI has no build inspector, so the PR URL is shown in the Web UI and `ab build show`.
- **Unified `#general` channel frame (bottom):** One `#general` outer frame enclosing both the live `#general` conversation + inline composer and `#general`'s `Pinned` summary (the Director briefing). Renders side-by-side when terminal width `>= 96` (`54%` feed + composer on the left | `46%` `Pinned` on the right, separated by an internal vertical divider with joined box junctions) and stacks `Pinned` above the feed + composer on narrower terminals. Focusing `#general` (`Tab`, `i`, `/`, or clicking anywhere inside `#general`) immediately activates its inline composer — there is no separate focus stop for `Pinned` or the message list (`PageUp`/`PageDown` scrolls messages, `Shift+PageUp`/`PageDown` scrolls `Pinned`, and the mouse wheel scrolls whichever column the pointer is over).
  - **Runner overrides line:** When runner overrides (ADR 009) or a Director fallback hold are active, the top of `#general`'s `Pinned` column shows a compact line such as `overrides: coder→codex 42m · director→codex (system, pending)` and `Director fallback hold until <retry_at> (timer <id>), retry in 28m`; both are hidden when empty. A pending Director failover row renders as `(system, pending)` because its cooldown only starts at the first fallback launch. The `@agent` feed's turn detail line appends `· override: <scope>` for turns launched on an override.
  - **`Pinned` column:** Headed by `Pinned · HH:MM` (using `director_last_seen_at`) inside the `#general` frame, followed by any active runner-override notice and `#general`'s `pinned_summary`, highlighting `NEEDS YOUR INPUT` (numbered action items), optional `FYI` sections maintained by the Director via `ab briefing set` strictly for non-obvious, high-signal items not already shown in the Builds pane (omitting `FYI` by default during normal build progress), and CommonMark + GFM inline Markdown (`**bold**`, `*italic*`, `~~strikethrough~~`, `` `code` ``, `[links](url)`, and `@mentions`) via `pulldown-cmark` so the user sees what needs attention without scanning chat logs.
  - **`#general` feed & inline composer:** Shows live `#general` conversation as a clean flat chat stream (no thread reply indentation) with full CommonMark + GFM Markdown rendering via `pulldown-cmark` (headings, inline styles, links, lists & tasklists, blockquotes, fenced/indented code blocks, horizontal rules, GFM tables, and Board-routed `@mentions`) above a subtle horizontal divider (`├────┤`, showing `─ draft ─` when unfocused with unsent text) and an auto-expanding, word-wrapping multi-line composer (`> Type a message...`). Sending posts as `user` to `#general` and wakes `director`, keeping focus in the composer. Transcript headers label image attachments as `[image:<file name>]`.
    - **Newlines & keyboard protocol:** Enter sends. Shift+Enter inserts a newline on terminals that implement the Kitty keyboard protocol, which report it as `CSI 13;2u`. Manually verified in foot 1.28.0 on Linux (Wayland): Shift+Enter inserts a newline, Enter sends the multi-line message, and after quitting with `q` or Ctrl-C the shell receives foot's legacy encodings again (no `CSI 13;2u` leak). Without the pushed flag, foot reports Shift+Enter as `CSI 27;2;13~`, so the push is what enables it there. At startup the TUI pushes Kitty flag 1 (disambiguate escape codes, `CSI >1u`) on the alternate screen, unconditionally and without a capability query, so startup never waits on a reply. Terminals without the protocol ignore it. The flag is popped (`CSI <1u`) before leaving the alternate screen: on normal exit, on a startup failure after entering the alternate screen, and on a TUI-thread panic. xterm `modifyOtherKeys` is neither requested nor decoded: its Shift+Enter form (`CSI 27;2;13~`) is dropped without sending or changing the draft. On modifyOtherKeys-only terminals (e.g. xterm with the resource set) and inside tmux, use Alt+Enter or Ctrl+J unless the setup has been verified. Alt+Enter and Ctrl+J insert a newline on every terminal, in both their legacy and Kitty encodings. The byte-level behavior (both encodings and the push/pop lifecycle, including the panic path) is covered by the PTY suite in `tests/tui_color_probe_pty.rs`.
  - **Image attachments in the composer:** Pasted images are staged in memory as pending attachments (never written to disk before Send) and shown on a dedicated chip strip on the composer's bottom inner row as `[name ×]` chips (labels capped at 24 columns, first-fit with a `+N more` marker on narrow terminals). The composer grows by exactly one row while attachments are pending and collapses when the last one is removed; text, scrolling, and the native cursor stay strictly above the strip. Clicking `×` removes that attachment without losing text, cursor, or focus; `Backspace` on empty text removes the last attachment; `Ctrl+U` clears text only. If the composer is too short for the strip, the divider shows `(+N img)` (compact mode appends ` [+N img]`), and an image-only draft counts as a draft (`draft` divider tag).
    - **Sending:** Enter submits a snapshot of the draft; the composer is cleared only after the post succeeds. On failure, text, attachments, and cursor are kept with a warning notice (`Send failed: … — draft kept (Enter to retry)`), and Enter is ignored while a send is pending so a draft is never posted twice. Image-only sends are allowed; empty text with no images does not send. On send, each image is written to `.autobuild/artifacts/attachments/img_<id>.<ext>` and attached to the channel message as `{kind: "image", ref: "attachments/<file>"}` (see `board.md`).
    - **Caps:** 10 MiB per image (enforced on bytes actually read), 8 images and 32 MiB total per draft.
  - **Wake-backed `#general` reply indicator (inline beneath `#general` messages):** Detached from unrelated background Director turns (e.g. `#merges`, `#intake`, timers, health checks), which leave `#general` quiet. Driven by active `wakes` (`target = 'director'`, `channel_id = 'general'`, `message_id > latest_director_msg_id`):
    - **Idle:** no indicator shown.
    - **Queued (`pending` wake):** muted `○ waiting for director…`.
    - **Replying (`running` wake claimed by an active Director turn):** `● director is replying…` with a calm ~2.85s dot-only pulse (`director` steady in ANSI `Cyan`). Truecolor terminals (`COLORTERM` contains `truecolor` / `24bit`) get a smooth sine-wave muted-teal RGB brightness pulse on `●`; other terminals get a slow `●` ↔ `◉` glyph toggle (~1.4s per state) in `Cyan`. The live loop redraws every ~50ms only while actively replying and stays at its normal 100ms input poll otherwise. Clears as soon as a Director message with `id > wake.message_id` lands in `#general` or the wake completes.
    - **Theme-aware pulse color:** On unix truecolor terminals without `NO_COLOR` (set and non-empty) the live TUI writes one-shot OSC 11 (background) and OSC 4;6 (ANSI Cyan) queries at startup. They are an ordinary terminal write, and the TUI never waits for a reply: an input-layer filter consumes replies whenever they arrive. Once a reply's header is recognised, its remaining printable bytes and terminator are discarded however long they take to arrive and are never treated as keys; non-printable keys (Enter, arrows, Ctrl-C), mouse and paste input still pass through at once. A consequence: if a terminal sends a truncated reply, printable keys typed afterwards are swallowed until the reply ends, up to 48 characters (counting the truncated reply's own body), and an Esc arrives one keystroke late; a new reply introducer (`ESC ]`) ends the truncated reply and is recognised as a new one. The pulse peak becomes the terminal's ANSI Cyan, and the trough is a 50% blend toward the background (50% brightness if the background is unknown). No reply, or an unparseable one, keeps the muted-teal fallback. While a query is unanswered, Esc and Alt+] may be delayed by up to 50ms. Best-effort: replies split across >50ms gaps before the header is recognised may leak as keystrokes (e.g. a stray Esc, or `]` zooming the Gantt out). Headless renders never probe.
    - **Headless rendering** (`--dump-frame`, `TestBackend`) is deterministic: no truecolor and a fixed animation phase (static `●`). With `--fixture`, the fixture workspace and the renderer also share a fixed clock (`2026-01-15T12:00:30Z`), so the Gantt window, elapsed labels, and clock-sensitive key replay (`[`/`]` zoom, `←`/`→` pan) produce byte-identical dumps across processes. `HH:MM` labels still render in the local timezone, so compare dumps taken with the same `TZ`.

### Feeds Tab
- Opened via the `Feeds` tab (`Esc` → `→`, `2`, `f`, clicking `Feeds`), or by pressing `Enter` / double-clicking a build row on the Dashboard.
- Plain `Feeds` sidebar listing `CHANNELS` (`#general`, `#intake`, `#merges`, `#escalations`, active `#build-<slug>`) followed by currently running `AGENTS` (`@role:slug` with elapsed timers). A finished build channel or finished `@agent` (shown as `○ … done`) stays pinned only while the Feeds tab is open and that feed remains selected; switching feeds or returning to Dashboard clears it.
- **Zero passive unread/attention badges:** Internal channels carry no unread numbers or `!` indicators in the TUI — the Director owns triaging channel activity and surfacing anything that genuinely needs human input in `#general`'s `Pinned` briefing.
- **Channel parity with Dashboard:** Every `#channel` view (including `#general`) uses the same unified channel frame and inline composer (`Messages + inline composer | Pinned` side-by-side when channel pane width `>= 72`, stacked when narrower, or full-width `Messages + inline composer` when the channel has no `pinned_summary`). Focusing the channel pane (`Tab`, `i`, `/`, `Enter`, or click) activates its inline composer directly (typing, bracketed paste, `Ctrl+V` / image paste, and `Enter` to post as `user` to that channel; `#general` shares its draft with Dashboard).
- **Build metadata header & Verify Receipt inspector (`#build-<slug>`):** Opening a build channel pins a compact read-only header strip above the channel split showing `<branch> → <target_branch>`, `stage` (plus non-active status badge), `turns_used/turns_budget`, `verify_status + short SHA` (with `(stale)` if `head_sha` moved past `verify_sha`), and latest Verify Receipt outcome/command count. When a Verify Receipt exists, pressing `v` from the Feeds sidebar (or receipt view) toggles between channel messages and the Verify Receipt inspector (showing receipt metadata, per-command exit codes & durations, and a bounded sanitized log excerpt).
- **Live `@agent` streams (read-only, no composer):** Selecting an `@agent` tails its live transcript file directly (parsed activity events with `r` toggling raw stdout/stderr).

### Controls, Mouse & Focus Ergonomics
- **Global vs. pane-specific controls:** The bottom footer shows keys for the current focus (`Tab: #general  Esc: tabs  [/]: window  q: quit` on Builds; `Enter: send  Shift+Enter: newline  Ctrl-V: paste image  Tab: builds  Esc: tabs  Ctrl-U: clear` in `#general`; `←/→: switch tab  Tab/Enter: focus pane  1-2: jump  q: quit` on the tab bar; `Tab: pane  Esc: tabs  q: quit` on the Feeds sidebar / `@agent` view; `Enter: send  Shift+Enter: newline  Tab: feeds list  Esc: tabs  Ctrl-U: clear` in a Feeds channel composer). Scroll/inspector hints (`PgUp/PgDn scroll`, `↑/↓ scroll`, `v receipt` / `v messages`, `r raw/parsed`) are rendered muted on each pane's own bottom border only where applicable. When a status does not fit beside the footer hints, warnings (supervisor stopped, load errors, warning notices) replace the hints and take the whole row; info statuses keep the hints. Either is ellipsized (`…`) to the row width. Message headers wrap attachment chips (`[image:…]`) onto lines indented with the message body rather than at column 0.
- **Mouse & paste:** Full mouse support (click-to-focus tabs or panes, click-to-place composer cursor, click `×` to remove a pending image, double-click build to open its feed, scroll wheel over any pane or `Pinned` column) plus bracketed paste in every channel composer (Dashboard `#general` and Feeds `#channels`).
  - **Image paste:** In any active channel composer, `Ctrl+V` (footer hint `Ctrl-V: paste image`) and an **exactly empty** bracketed paste (what terminals emit for `Ctrl+Shift+V` / `Cmd+V` with an image clipboard) read the OS clipboard: an image becomes a pending attachment (`image-N.<ext>`), text is inserted, and an empty or unavailable clipboard shows a concise warning notice. Whitespace-only pastes are inserted verbatim. A non-empty paste that lexically looks like one local image path (absolute, `~/`, quoted, backslash-escaped, or `file://` URI ending in `.png`/`.jpg`/`.jpeg`/`.webp`/`.gif`) is loaded as an attachment named after the source file; if it is not a readable image, the raw pasted text is inserted instead.
  - **Backends:** Wayland `wl-paste`, X11 `xclip` (or text-only `xsel`), macOS `pngpaste` / `osascript` / `pbpaste`. Tools are looked up lazily on the first clipboard request (never at startup). Unsupported platforms report that clipboard paste is unavailable.
  - **Never blocks the UI:** All clipboard and dropped-path I/O (including PATH lookups) runs on per-request worker threads with one absolute 3s request deadline shared across every backend and fallback. Each clipboard tool runs in its own process group with non-blocking pipes, a deadline-bounded drain loop, and capped stdout/stderr, and the whole group is killed on every return path. Dropped paths are opened non-blocking and must be regular files. A watchdog bounds how long the UI waits (deadline + 2s); it does not bound the lifetime of a worker thread blocked in a filesystem syscall on a stalled mount, so admission is capped (1 clipboard and 4 file reads in flight; new requests refused while 2 are abandoned; clipboard requests are additionally refused while 2 detached reapers for unkillable clipboard children are outstanding, while dropped-path reads remain admissible). A tool that calls `setsid` leaves the group and may outlive its request. On TUI exit (quit, error exit, or panic unwind), any in-flight clipboard tool groups are SIGKILLed before the TUI returns. Caveat: if exec of a clipboard tool binary itself stalls in the kernel (the binary lives on a stalled filesystem), quit waits for that exec to return and then kills the group. Per-step caps: a clipboard type listing is capped at 0.5s and an image read at 1.5s so one stalled step leaves budget for the next backend; a timed-out image read ends that backend (no text fallback from the same tool), while the final text read runs to the request deadline.
  - **Headless:** `--dump-frame` / `TestBackend` rendering never creates the clipboard worker and never probes the OS clipboard or reads dropped paths; a scripted send is simulated as successful without posting.

### Opt-In Web UI (`--web`)
- Retains the dual Ticket Overview + Slack-like Channel view over `/api/*` + SSE, including per-channel `user` unread/attention badges (`POST /api/channels/:id/ack`), Verify Receipt inspector, and optional browser notifications.
- **Linked PR (T-63):** `/api/overview` and `/api/builds/:slug` build objects carry `pr_url`, `pr_number`, `pr_state` and `pr_head_sha`. Build cards show a state-colored `#<n> · <state>` pill (`PR · <state>` for a URL-only link without a PR number). The build detail panel shows a `PR` row linking to the PR in a new tab (`rel="noopener noreferrer"`); only `http(s)` URLs are rendered as links.
- **Message-first control surface:** Both TUI and Web UI keep operational mutations agent-led — the human steers work by messaging agents rather than clicking bespoke merge/abort buttons.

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
  - **Clean teardown:** Exiting the TUI (`q` or `Ctrl-C`), or SIGTERM/SIGHUP in any mode, signals shutdown to both the `Supervisor` and any running Web UI server and restores terminal state (including on panic). The supervisor stops dispatching and terminates every in-flight turn's process group (SIGTERM, then SIGKILL after a grace period). It records those turns as `interrupted` so they resume automatically on the next `ab up`, all within a fixed 15s drain deadline. Workers still running at the deadline are left to the next startup's reconciliation (see [`runtime.md`](runtime.md) §1).
- **Standalone `ab ui` (no supervisor):**
  - Default: launches the interactive **TUI** directly against `.autobuild/board.db` (`ab ui` or `ab ui --tui`).
  - Opt-in Web UI: `ab ui --web [--host 127.0.0.1] [--port 4242] [--ui-dir <path>]` starts the standalone HTTP + SSE server and embedded SPA against `.autobuild/board.db`. (`--tui` and `--web` are mutually exclusive on `ab ui`.)
  - **Fixture mode:** `ab ui --fixture [<scenario>] [--no-sim]` launches the chosen UI (TUI or `--web`) against an ephemeral temporary workspace populated via real `Board` / `Service` APIs with realistic multi-stage builds, channels, Verify Receipts, and an optional live transcript simulator (default scenario: `showcase`; `--no-sim` disables live background simulation). Never mutates the repo's real `.autobuild/board.db`. Interactive and `--web` fixture sessions anchor all generated timestamps to the real time captured once at startup; Board-stamped rows written during generation are pinned at or just before that anchor (deadline columns such as `expires_at` / `fire_at` are left untouched), while the renderer and simulator keep using the real clock.
  - **Headless frame-dump mode (TUI iteration & testing):** `ab ui --dump-frame <WxH> [--keys <seq>]` (usable with `--fixture` or a real Board) renders the TUI into `ratatui::backend::TestBackend` at `<WxH>` (e.g., `120x40`), optionally feeds scripted key presses (comma-separated tokens such as `j`, `Enter`, `Tab`, `Shift+Tab`, `Esc`, `Ctrl+c`, `Alt+x`, `Shift+Enter`, `Alt+Enter`, arrows, `Home`/`End`, `PageUp`/`PageDown`), prints the rendered plain-text frame to stdout, and exits without touching the real terminal. With `--fixture`, the fixture is generated against, and rendered at, the fixed clock `2026-01-15T12:00:30Z` (no simulator runs), so two separate-process dumps at the same size, keys, and `TZ` are byte-identical; dumps of a real Board use the real clock.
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
| `/api/overview` | `GET` | Repo metadata, `director.mode`, all active + recent `builds`, per-build `build_telemetry` aggregates, `tickets`, `channels` (with `user` unread/attention counts), active `turn_runs` (each with `override_scope`), pending wake counts, active `runner_overrides`, and `director_fallback_hold`. |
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

### `/api/overview` Runner Override Fields

- `runner_overrides` (`RunnerOverride[]`): active overrides ordered by scope. Each row has `scope`, `runner`, `model`, `args`, `expires_at`, `set_by`, `reason`, `created_at`, `source_turn_id`, `activated_at`, and `pending_ttl_seconds`. A row with `activated_at: null` is a **pending** system Director failover override: it has no `expires_at` yet, and its `pending_ttl_seconds` cooldown starts when the first fallback turn launches.
- `director_fallback_hold` (`{ until, timer_id } | null`): the active Director give-up hold. Reactive Director dispatch is paused until `until` (`retry_at`), when the cooldown timer `timer_id` fires.
- `TurnRun.override_scope` (`string | null`): the override scope a turn launched with.
- The Web overview renders a "Runner overrides" strip (hidden when there are no overrides and no hold) and an `override: <scope>` badge on repo-level running agents. Build detail and the TurnInspector show the scope next to the runner. The overrides digest in the change snapshot covers every column plus the hold lease, so set/clear/activation/expiry refresh SSE consumers.
- CLI JSON: `ab runner override|clear` return `hold_lifted` and `superseded_pending` (true when the change replaced or cleared a pending failover row).

---

## 5. Deferred (`[OPEN]`)

- **External chat bridges (e.g., Slack):** Deferred until local TUI / Web UI usage proves whether an external bridge is still needed.
- **Interactive Director deprecation:** Reactive Director (`[director].mode = "reactive"`) is now the default alongside Mission Control TUI and the `ab briefing` workflow. External interactive Director mode (`mode = "interactive"` + `ab director`) remains retained for backward compatibility and opt-in use until field usage confirms it can be deprecated (while still allowing external agents to post messages to the Board to coordinate with the Director).
