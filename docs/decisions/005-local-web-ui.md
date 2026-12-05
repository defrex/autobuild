# ADR 005: Local Vite Web UI with Live Turn Streaming and Message-First Control

- **Status:** Superseded for 2.0 by [`006-tui-default.md`](006-tui-default.md) (T-68 amendment: the Web UI, HTTP + SSE server, and embedded SPA were removed; the TUI is the sole 2.0 interface). Decisions 3–4 (file-backed live turn transcripts and message-first control) remain in force. Retained as historical reference for a future Web UI iteration (prior implementation: `src/web.rs` + `web/` at `37816ae4`).
- **Date:** 2026-12-03

## Context

With Bootstrap Milestone 1 self-hosting reliably over the CLI (`ab up`, `ab status`, `ab tail`), the next highest-leverage gap is rich observability: seeing all parallel builds, conversations, Verify Receipts, and **live in-flight agent activity** at a glance so the user can build subjective intuition for how agents coordinate and step in when needed.

Two key choices had to be settled before building the interface layer:
1. **Terminal TUI vs. Local Web UI** (and vanilla embedded assets vs. a Vite/TypeScript SPA).
2. **Control surface:** bespoke operational buttons (merge, abort, ticket CRUD, budget) vs. message-first interaction through channels.

## Decision

1. **Local Web UI first (skip TUI for now):** Serve a local Web UI directly from `ab up` (default `127.0.0.1:4242`, opt-out `--no-ui`) and via standalone `ab ui`, backed by a Rust HTTP + SSE API over the existing `Service` / `Board` layer.
2. **TypeScript + React + Vite SPA (`web/`):** Use Vite + React + TypeScript so the interface can evolve rich dynamic views (live turn timelines, threaded channels, structured receipt/diff/telemetry panels) without hitting vanilla-DOM maintainability ceilings. Embed compiled `web/dist/` assets into the `ab` binary when present, with a graceful compile-time fallback so pure-Rust worktrees and `cargo test` require no Node build step.
3. **Live turn streaming from day one:** Stream headless CLI stdout/stderr incrementally to `.autobuild/artifacts/runs/<turn_id>.log` during execution (rather than writing on exit) and serve parsed runner JSON events (`agy`, `codex`, `claude`) + raw logs over SSE. File-backed live transcripts keep `ab up` and standalone `ab ui` completely decoupled.
4. **Message-first control surface:** In v1, the Web UI's only mutation control is **posting messages and thread replies** as `user` (plus read-cursor acknowledgements). Operational actions (ticket creation, starting builds, approving merges, topping up budgets, aborting builds) stay delegated to the **Director** agent via channel messages (or the `ab` CLI).

## Consequences

- **High subjective visibility immediately:** Users can watch parallel agents plan, review, code, verify, and test live in a browser alongside structured build status and Slack-style channels.
- **Thin, resilient UI:** Avoiding premature bespoke action forms keeps the UI aligned with Autobuild 2.0's core thesis — humans steer the Director and Leads via messages, while the Director executes deterministic `ab` commands.
- **Clean Rust/frontend boundary:** The HTTP + SSE API is small, read-heavy, and mirrors `src/service.rs`; Vite HMR works cleanly against `ab up` during UI development, while release builds remain a single self-contained `ab` binary.
