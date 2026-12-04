# ADR 006: Terminal UI as Default Interface (Web UI Opt-In)

- **Status:** Decided
- **Date:** 2026-12-04
- **Supersedes:** Decision 1 of [`005-local-web-ui.md`](005-local-web-ui.md) (interface default; Decisions 2–4 on the Web SPA, file-backed live turn streaming, and message-first control remain in force).

## Context

ADR 005 shipped a local React + Vite Web UI served by `ab up` and `ab ui`. While the underlying Board queries, file-backed live turn transcript streaming (`src/stream.rs`), and HTTP + SSE API (`src/web.rs`) are solid, getting the Web UI to a genuinely great daily-driver experience requires significant frontend design and polish effort.

Meanwhile, Autobuild 2.0 is a local-first developer tool run from the terminal alongside native coding-agent CLIs. A native Rust Terminal UI (TUI) matches how developers actually operate `ab`, ships inside the single `ab` binary with zero Node/asset-build friction, and can query `.autobuild/board.db` and tail `.autobuild/artifacts/runs/` directly without an HTTP layer.

In addition, visual and interactive UI ergonomics are much faster to refine through tight interactive iteration against realistic fixture data than by filing tickets for every layout tweak.

## Decision

1. **Terminal UI (`ratatui` + `crossterm`) becomes the default UI:**
   - `ab up` runs the reactive supervisor in a background thread and launches the interactive TUI in the foreground by default (routing supervisor status/warning logs to an in-memory buffer + `.autobuild/supervisor.log` while the TUI owns the terminal, and falling back to headless `stderr` mode automatically when stdout/stdin is not a TTY).
   - `ab ui` launches the standalone TUI against `.autobuild/board.db` by default.
2. **Web UI remains supported as an opt-in:**
   - Both interfaces are explicitly flag-toggleable (`--tui` / `--no-tui`, `--web` / `--no-web`, and `--no-ui` on `ab up`; `--tui` / `--web` on `ab ui`) and configurable under `[ui]` in `autobuild.toml` (`tui = true`, `web = false`).
   - All existing HTTP + SSE endpoints and the embedded Vite SPA remain intact behind `--web` / `[ui].web = true`.
3. **Real-Board fixture harness & headless frame dumps for tight-loop UI iteration:**
   - `ab ui --fixture [<scenario>]` populates an ephemeral temporary workspace through the real `Board` and `Service` APIs (with multi-stage builds, channels, threads, Verify Receipts, and an optional live turn-stream simulator) so both TUI and Web UI can be iterated without touching real repo state or running LLMs.
   - `ab ui --dump-frame <WxH> [--keys <seq>]` renders the TUI via `ratatui::backend::TestBackend` to stdout so both humans and agents can inspect exact terminal output and verify layout changes quickly.

## Consequences

- **Zero-friction default workflow:** A single `ab up` command gives developers both the local supervisor and a live terminal dashboard without opening a browser tab or building frontend assets.
- **No wasted prior work:** File-backed live transcripts (`src/stream.rs`), Board telemetry queries, and the message-first control model serve both the TUI and the opt-in Web UI identically.
- **Fast subjective UI iteration:** Separating the foundational plumbing (flag flip, supervisor log redirection, fixture generator, bare TUI shell, and frame-dump helper) from visual/UX iteration lets the foundation land cleanly via a ticket while layout and interaction polish happen in tight interactive loops.

## Amendment: Reactive Director Default & Briefing Workflow

With Mission Control TUI (Builds Gantt, Director Briefing pane, and `#general` `@director` chat + inline composer) live as the default `ab up` interface, leaving `[director].mode` defaulted to `"interactive"` would leave `#general` messages unanswered unless a second `ab director` terminal were opened manually.

- **`[director].mode = "reactive"` becomes the default** in `DirectorConfig::default()` and `ab init` (`autobuild.toml`), while `mode = "interactive"` and `ab director` remain fully supported as opt-in for backward compatibility.
- **Briefing workflow (`ab briefing show` / `set`):** Reactive Director turns inject `#general`'s `pinned_summary` under `## Current Briefing` (bounded to `8 KiB`) and maintain the TUI-recognized `NEEDS YOUR INPUT` + `FYI` layout via `ab briefing set` (restricted to `director`/`user`, keeping `ab msg pin-summary general` compatible).

