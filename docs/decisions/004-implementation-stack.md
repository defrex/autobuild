# ADR 004: Rust Core with Language-Independent Extension Boundaries

- **Status:** Decided
- **Date:** 2026-12-03

## Context

Autobuild 1.x was written entirely in TypeScript on Bun, including an in-process Bun plugin SDK. In 2.0, the deterministic core is dramatically smaller — a local SQLite-backed Board, a reactive wake/timer supervisor, Git worktree and process management, a CLI, and a tamper-evident `ab verify` wrapper — while workflow intelligence lives in markdown skills and native agent CLIs.

## Decision

1. **Rust core (`ab`):** The CLI, local daemon, SQLite Board, wake/timer supervisor, Git worktree/merge manager, CLI runner adapters, `ab verify`, and any terminal UI are implemented in **Rust** as a single binary.
2. **Language-independent extensions:** Plugins and external integrations (ticket sources, custom runners, bridges, forges) must never be in-process language-coupled plugins. Instead, Autobuild defines simple out-of-process boundaries (stdio JSON, HTTP/webhooks, or MCP) so extensions can be written in any language.
3. **Browser UI (when built):** Any dedicated web frontend uses TypeScript, talking to the Rust daemon over local HTTP + SSE/WebSocket (optionally embedded as static assets).
4. **CLI-first, MCP-ready agent interface:** Initial bootstrap exposes Board operations through the `ab` CLI only (kept behind a clean internal command/service layer inside Rust). An MCP server facade over that same service layer is planned as a follow-up so non-shell environments (e.g., a hosted or IDE-embedded `director` or `lead`) can participate cleanly.

## Consequences

- **Zero runtime dependency for core:** Single compiled binary with no Bun/Node version skew, solid subprocess/signal handling, and low idle footprint.
- **Clean boundaries by construction:** Keeping the core small and all extensions out-of-process prevents the core from accumulating vendor SDKs and runtime loader complexity.
- **Future MCP compatibility stays cheap:** Designing every CLI subcommand over a structured internal request/response layer means adding an MCP facade later requires no rework of Board or Runtime logic.
