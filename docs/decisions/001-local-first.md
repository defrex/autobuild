# ADR 001: Local-First Execution with Git Worktrees

- **Status:** Decided
- **Date:** 2026-12-03

## Context

Autobuild 1.x invested heavily in remote execution infrastructure (hosted store, hosted dispatcher, Vercel Sandbox bootstrapping, guest distribution packing, and shipping self-contained binaries). We considered replacing that infrastructure in 2.0 by directly orchestrating vendor-native cloud agents (`claude --cloud`, `codex cloud`, Antigravity Remote Agents).

However, inspecting how vendor-native cloud agents actually operate surfaced two dealbreakers for initial 2.0:
1. **Restricted sandbox networking:** Vendor cloud VMs often cannot reach back to a coordination bus mid-run, breaking live inter-agent messaging and forcing awkward proxy wrappers.
2. **Local bridge still required:** Because subscription-backed cloud CLIs rely on host user logins, spawning them still requires a local host process — undermining the goal of eliminating local infrastructure.

## Decision

Autobuild 2.0 is **local-first**:
- The Board lives locally (SQLite + local artifact store).
- Builds execute in local Git worktrees using locally installed, subscription-authenticated CLI agents (`claude`, `codex`, `agy`, etc.).
- Cloud-native runners and networked multi-host execution are explicitly out of scope until the local-first agent-board model proves itself.

## Consequences

- **Simpler core:** Zero sandbox provisioning, guest packaging, remote protocol version coupling, or credential smuggling.
- **Real local environments:** Acceptance testing and verification immediately have full access to local databases, browsers, toolchains, and services.
- **Future compatibility preserved:** Pairing this choice with reactive turns ([ADR 002](002-reactive-builds.md)) avoids hardcoding assumptions about long-lived local agent processes, leaving a clean path to networked execution later.
