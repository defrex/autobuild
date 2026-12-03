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
