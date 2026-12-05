# Autobuild 2.0

`Autobuild` is an agent-driven software development system that takes groomed tickets from planning through implementation, review, verification, acceptance testing, and merge — with humans involved for direction, grooming, and escalations.

This branch (`main-v2`) is a ground-up redesign of Autobuild built around an opinionated set of agent roles communicating over a durable local-first message board, replacing 1.x's rigid deterministic workflow engine with agent-led coordination bounded by narrow deterministic guardrails.

## Start here

Read only what your task touches. Every doc uses `[OPEN]` to mark unresolved design questions; everything else is decided design.

- [`docs/README.md`](docs/README.md) — Documentation index and how docs drive implementation.
- [`docs/VISION.md`](docs/VISION.md) — Why 2.0 exists, core principles, and explicit scope boundaries.
- [`docs/ONTOLOGY.md`](docs/ONTOLOGY.md) — Roles, system nouns, and authority boundaries.
- [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) — High-level system decomposition and data flow.
- `docs/design/` — Subsystem specifications (`board.md`, `runtime.md`, `workflow.md`, `interface.md`).
- `docs/decisions/` — Architectural Decision Records (ADRs) capturing why key choices were made.

## How we build this repo

1. **Decide and document first.** Before filing implementation tickets, design changes are settled in `docs/` (resolving `[OPEN]` sections and adding or updating ADRs) and committed to `main-v2`.
2. **Keep docs modular and current.** Each subsystem lives in its own focused file under `docs/design/` so agents do not have to load or merge-conflict on a monolithic spec. Implementation changes that alter documented behavior update the matching doc in the same change.
3. **Respect the product/repo boundary.** Product code and shipped skills must never hardcode repository-specific policies, trackers, or verify scripts.
4. **Name the product consistently.** Write `Autobuild` (one word) in prose and `autobuild` in code, paths, and config.

## Tight loop / design sessions

When the user asks for a **tight loop session** or **design session** (e.g., for the TUI or Web UI):

1. **Isolate when a dispatcher is active.** Create a sibling git worktree off `main-v2` (outside `.autobuild/worktrees/`) so the running `ab up` dispatcher and `main-v2` working tree stay clean.
2. **Stand up a fixtured live canvas.** Launch against fixtured/fake state (`ab ui --fixture` for TUI, `ab ui --web --fixture` + Vite for Web UI) that the user can view and interact with locally while giving real-time feedback.
3. **Optimize for iteration speed over full plumbing.** Implement visual and interaction changes directly in the live loop without blocking on missing backend, data, or protocol features—stub or fixture whatever is needed to evaluate look and feel. Make changes shippable as-is when that is easy, without letting shippability slow down live exploration.
4. **Wrap up cleanly.** When the look and feel are settled, land any changes that are ready to ship directly, update `docs/design/interface.md` as needed, and file tickets for follow-up features or clean re-implementation of quick-and-dirty stubs.
