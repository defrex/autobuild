# ADR 006: Terminal UI as the 2.0 Interface

- **Status:** Decided; amended 2026-12-05 (T-68: TUI-only 2.0 — see [Amendment: TUI-only 2.0](#amendment-tui-only-20-t-68), which is authoritative over Decision 2 and any Web UI wording below)
- **Date:** 2026-12-04
- **Supersedes:** Decisions 1–2 of [`005-local-web-ui.md`](005-local-web-ui.md) (originally only Decision 1, the interface default; the T-68 amendment also removes the Web SPA of Decision 2). Decisions 3–4 of ADR 005 (file-backed live turn streaming and message-first control) remain in force.

## Context

ADR 005 shipped a local React + Vite Web UI served by `ab up` and `ab ui`. While the underlying Board queries, file-backed live turn transcript streaming (`src/stream.rs`), and HTTP + SSE API (`src/web.rs`) are solid, getting the Web UI to a genuinely great daily-driver experience requires significant frontend design and polish effort.

Meanwhile, Autobuild 2.0 is a local-first developer tool run from the terminal alongside native coding-agent CLIs. A native Rust Terminal UI (TUI) matches how developers actually operate `ab`, ships inside the single `ab` binary with zero Node/asset-build friction, and can query `.autobuild/board.db` and tail `.autobuild/artifacts/runs/` directly without an HTTP layer.

In addition, visual and interactive UI ergonomics are much faster to refine through tight interactive iteration against realistic fixture data than by filing tickets for every layout tweak.

## Decision

1. **Terminal UI (`ratatui` + `crossterm`) becomes the default UI:**
   - `ab up` runs the reactive supervisor in a background thread and launches the interactive TUI in the foreground by default (routing supervisor status/warning logs to an in-memory buffer + `.autobuild/supervisor.log` while the TUI owns the terminal, and falling back to headless `stderr` mode automatically when stdout/stdin is not a TTY).
   - `ab ui` launches the standalone TUI against `.autobuild/board.db` by default.
2. **Web UI remains supported as an opt-in** *(superseded by the T-68 amendment below: the Web UI was removed for 2.0)*:
   - Both interfaces are explicitly flag-toggleable (`--tui` / `--no-tui`, `--web` / `--no-web`, and `--no-ui` on `ab up`; `--tui` / `--web` on `ab ui`) and configurable under `[ui]` in `autobuild.toml` (`tui = true`, `web = false`).
   - All existing HTTP + SSE endpoints and the embedded Vite SPA remain intact behind `--web` / `[ui].web = true`.
3. **Real-Board fixture harness & headless frame dumps for tight-loop UI iteration:**
   - `ab ui --fixture [<scenario>]` populates an ephemeral temporary workspace through the real `Board` and `Service` APIs (with multi-stage builds, channels, threads, Verify Receipts, and an optional live turn-stream simulator) so the TUI can be iterated without touching real repo state or running LLMs.
   - `ab ui --dump-frame <WxH> [--keys <seq>]` renders the TUI via `ratatui::backend::TestBackend` to stdout so both humans and agents can inspect exact terminal output and verify layout changes quickly.

## Consequences

- **Zero-friction default workflow:** A single `ab up` command gives developers both the local supervisor and a live terminal dashboard without opening a browser tab or building frontend assets.
- **No wasted prior work:** File-backed live transcripts (`src/stream.rs`), Board telemetry queries, and the message-first control model serve the TUI today and remain the foundation for a future Web UI.
- **Fast subjective UI iteration:** Separating the foundational plumbing (flag flip, supervisor log redirection, fixture generator, bare TUI shell, and frame-dump helper) from visual/UX iteration lets the foundation land cleanly via a ticket while layout and interaction polish happen in tight interactive loops.

## Amendment: Reactive Director Default & Briefing Workflow

With Mission Control TUI (Builds Gantt, Director Briefing pane, and `#general` `@director` chat + inline composer) live as the default `ab up` interface, leaving `[director].mode` defaulted to `"interactive"` would leave `#general` messages unanswered unless a second `ab director` terminal were opened manually.

- **`[director].mode = "reactive"` becomes the default** in `DirectorConfig::default()` and `ab init` (`autobuild.toml`), while `mode = "interactive"` and `ab director` remain fully supported as opt-in for backward compatibility.
- **Briefing workflow (`ab briefing show` / `set`):** Reactive Director turns inject `#general`'s `pinned_summary` under `## Current Briefing` (bounded to `8 KiB`) and maintain the TUI-recognized `NEEDS YOUR INPUT` + `FYI` layout via `ab briefing set` (restricted to `director`/`user`, keeping `ab msg pin-summary general` compatible).

## Amendment: TUI-only 2.0 (T-68)

The Terminal UI is the **sole** interface for the initial Autobuild 2.0 release. Shipping a half-finished Web UI, plus the frontend, HTTP, and CI maintenance it carries, is not worth it for 2.0. This amendment is authoritative over Decision 2 above.

- **Removed:** the `web/` Vite + React SPA, compile-time asset embedding (`build.rs`, `build_ui_embed.rs`), the HTTP + SSE server (`src/web.rs`), the `axum` / `tokio` / `tokio-stream` runtime dependencies, the release workflow's `build-web` job, and the CLI flags `ab up --web / --no-web / --ui-host / --ui-port` and `ab ui --web / --host / --port / --ui-dir`.
- **CLI:** `ab up` keeps `--tui`, `--no-tui`, and `--no-ui` (an alias of `--no-tui`). `ab ui` keeps `--tui`, `--fixture`, `--no-sim`, `--dump-frame`, and `--keys`.
- **Config:** `[ui]` is just `tui = true`. Legacy `[ui].web`, `[ui].host`, `[ui].port`, and `[ui].enabled` keys are **accepted with any value and ignored**, each emitting a non-fatal warning that the Web UI is not included in Autobuild 2.0, so existing `autobuild.toml` files keep working.
- **Unchanged:** the real-Board fixture harness (`ab ui --fixture`) and headless frame dumps (`--dump-frame`), file-backed live turn transcripts, and the shared Board primitives (`change_snapshot`, `list_channel_unreads`, `list_build_telemetry`, read cursors, Verify Receipts) that a future Web UI will build on.
- **Future:** A Web UI with the same semantics (Ticket Overview, Slack-like Channels, live turn streaming, message-first control over a local API) is deferred to a later release; see [`../design/interface.md`](../design/interface.md) §5. ADR 005 and `src/web.rs` at `37816ae4` are the historical reference.

## Amendment 2026-12-15 — macOS launcher

Product: A locally built Autobuild.app embeds Ghostty and runs the bundled
`ab up --choose=<folder>` in a directory chosen through AppKit. The picker
belongs in the host because Dock launches have no project context. Each
window gets its own PTY and working directory. Repository resolution and
board access stay in the existing TUI. Pin the Ghostty embedding library
and header together because the API changes between releases.

## Amendment 2026-12-15 — Linux launcher

Product: Package Ghostty's GTK runtime with the Autobuild binaries and give
each launch its own process and desktop application ID. This reuses Ghostty's
Wayland and X11 support. The repository chooser runs in the same terminal as
the board and shares its rendering and mouse support. Only **Open New…**
invokes the system folder picker through Zenity. Folder history stays in
user state outside the board.

## Amendment 2026-12-15 — desktop supervisor ownership

Product: A project selected on the desktop should be ready to process work.
When a supervisor holds the repository lease, the window attaches to it.
Otherwise it starts a foreground supervisor and owns shutdown, preserving
the normal `ab up` lifecycle. Plain `ab ui` remains independent of supervisor
startup.

## Amendment 2026-12-17 — experimental desktop feature

Product: The standalone macOS/Linux desktop launchers, repository chooser and
`ab up --choose[=<folder>]` are experimental and require the opt-in Cargo feature
`desktop-launcher`. It is off by default, including ordinary stable and alpha
release builds. Default builds compile out the chooser and desktop entry path,
omit `--choose` from help and reject the argument. The launcher build/install
scripts explicitly enable the feature, including for their release-optimized
binaries. The desktop lifecycle described above applies when the feature is on;
ordinary `ab up` and `ab ui` behavior is unchanged.
