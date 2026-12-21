# Autobuild 2.0

`Autobuild` is an agent-driven software development system that takes groomed tickets from planning through implementation, review, verification, acceptance testing, and merge — with humans involved for direction, grooming, and escalations.

This branch (`main`) is Autobuild 2.0, a ground-up redesign of Autobuild built around an opinionated set of agent roles communicating over a durable local-first message board, replacing 1.x's rigid deterministic workflow engine with agent-led coordination bounded by narrow deterministic guardrails. Autobuild 1.x lives on `main-v1`.

## Start here

Read only what your task touches. Every doc uses `[OPEN]` to mark unresolved design questions; everything else is decided design.

- [`docs/README.md`](docs/README.md) — Documentation index and how docs drive implementation.
- [`docs/VISION.md`](docs/VISION.md) — Why 2.0 exists, core principles, and explicit scope boundaries.
- [`docs/ONTOLOGY.md`](docs/ONTOLOGY.md) — Roles, system nouns, and authority boundaries.
- [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) — High-level system decomposition and data flow.
- `docs/design/` — Subsystem specifications (`board.md`, `runtime.md`, `workflow.md`, `interface.md`).
- `docs/decisions/` — Architectural Decision Records (ADRs) capturing why key choices were made.

## How we build this repo

1. **Decide and document first.** Before filing implementation tickets, design changes are settled in `docs/` (resolving `[OPEN]` sections and adding or updating ADRs) and committed to `main`.
2. **Keep docs modular and current.** Each subsystem lives in its own focused file under `docs/design/` so agents do not have to load or merge-conflict on a monolithic spec. Implementation changes that alter documented behavior update the matching doc in the same change.
3. **Respect the product/repo boundary.** Every change wears one of two hats; see below.
4. **Name the product consistently.** Write `Autobuild` (one word) in prose and `autobuild` in code, paths, and config.

## Product versus this repository's configuration

Autobuild builds Autobuild, so every ticket, spec, plan and design conversation must say which hat the work wears:

- **The product**: what ships to every Autobuild user. `src/`, `crates/`, `tests/`, `npm/`, the canonical skills in `skills/`, and `docs/`. Nothing here may encode this repository's specifics: its tracker, labels, verify commands, branch habits, or merge policy.
- **This repository's configuration**: how we run Autobuild on Autobuild. `autobuild.toml`, this `AGENTS.md` / `CLAUDE.md`, the installed skills in `.agents/skills/` (linked from `.claude/skills/`), repo-only skills such as `release`, `scripts/`, `packages/website/`, and the setup of our GitHub repository (labels, issues, branch protection). `packages/website/` is the autobuild.run site, a standalone Bun package deployed by the Vercel project `autobuild-website` (Root Directory `packages/website`).

2.0 keeps the product's own opinions light and puts them in skills wherever it can, so users change behavior by editing an installed skill or asking an agent to work differently. That makes the line easy to blur:

- Editing `skills/<role>/` changes the default every user gets (product). Editing `.agents/skills/ab-<role>/` changes only how agents behave here (repo).
- A product feature that we also want to use here usually needs both: a generic, configurable product change, then a separate repo change that turns it on (an `autobuild.toml` setting, relabelled issues).
- Prefer a skill over core code for policy a user might reasonably want to change. Put it in core only when it needs a deterministic guarantee (state, gating, plumbing).

Name the hat in the ticket title or first line of the spec (`Product:` / `Repo:`). If it is unclear when work starts, ask (an escalation in a build, a question to the user in a session) rather than guessing.

## Tight loop / design sessions

When the user asks for a **tight loop session** or **design session** (e.g., for the TUI):

1. **Isolate when a dispatcher is active.** Create a sibling git worktree off `main` (outside `.autobuild/worktrees/`) so the running `ab up` dispatcher and `main` working tree stay clean.
2. **Stand up a fixtured live canvas.** Launch against fixtured/fake state (`ab ui --fixture`, optionally `--dump-frame <WxH>` for headless snapshots) that the user can view and interact with locally while giving real-time feedback. Do not open a terminal window for the canvas yourself: give the user one command that builds and runs the fixture UI from the worktree (e.g. `cd <worktree> && cargo build && ./target/debug/ab ui --fixture showcase`) so they can run it in their own terminal (Herdr). After each update, tell them to restart it.
3. **Optimize for iteration speed over full plumbing.** Implement visual and interaction changes directly in the live loop without blocking on missing backend, data, or protocol features—stub or fixture whatever is needed to evaluate look and feel. Make changes shippable as-is when that is easy, without letting shippability slow down live exploration.
4. **Wrap up cleanly.** When the look and feel are settled, land any changes that are ready to ship directly, update `docs/design/interface.md` as needed, and file tickets for follow-up features or clean re-implementation of quick-and-dirty stubs.
