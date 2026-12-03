# ADR 004: Implementation Stack (Rust vs. TypeScript)

- **Status:** `[OPEN]`
- **Date:** 2026-12-03

## Context

Autobuild 1.x was written entirely in TypeScript on Bun. In 2.0, the deterministic core is dramatically smaller — primarily a local SQLite-backed Board, a reactive wake/timer supervisor, Git worktree and process management, a CLI, and a tamper-evident `ab verify` wrapper — while workflow intelligence lives in markdown skills and native agent CLIs.

This opens the option to implement the core in **Rust** rather than relying exclusively on TypeScript.

## Options Under Consideration

### Option A: Rust Core Binary + TypeScript Web UI (if/when built)
- **Rust owns:** `ab` CLI, local daemon, SQLite Board, HTTP/WebSocket API, process/worktree supervision, `ab verify`, and optionally a `ratatui` TUI.
- **TypeScript owns:** Any browser-based UI (served from static assets or a thin local frontend package).
- **Pros:** Single static binary with zero runtime dependencies; strong concurrency, process/signal handling, and SQLite performance; avoids JS/Bun runtime coupling and packaging issues.
- **Cons:** Slower initial prototyping if the Board schema and CLI surface churn heavily; external integrations must use out-of-process boundaries (CLI adapters, webhooks, or MCP) rather than in-process JS plugins *(arguably a feature, not a bug)*.

### Option B: TypeScript (Bun) Core + Optional Rust Hotspots Later
- **Pros:** Fastest early iteration while validating the Board protocol and agent workflow; single language across daemon, CLI, and any web UI.
- **Cons:** Carries Bun runtime dependency and distribution complexity; less ergonomic for single-binary distribution and native TUI work.

## Decision

`[OPEN]` — To be settled during initial planning before scaffolding the first implementation tickets.
