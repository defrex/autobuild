# Autobuild 2.0 Documentation

Product: [ADR 031](decisions/031-multiple-directories.md) defines the multi-directory target. The opening sections of the subsystem specs amend the single-checkout contracts below them. Use those contracts for unchanged mechanics and existing installations. Earlier ADRs retain their historical terminology.

This directory is the architectural source of truth for Autobuild 2.0, kept separate from implementation code so design decisions can be settled, reviewed, and committed before tickets are filed to build them.

## Layout

| Document | Purpose |
|---|---|
| [`VISION.md`](VISION.md) | Why 2.0 exists, core principles, and what is in vs. out of scope. |
| [`ONTOLOGY.md`](ONTOLOGY.md) | Canonical vocabulary for roles, system objects, and authority boundaries. |
| [`ARCHITECTURE.md`](ARCHITECTURE.md) | End-to-end system map, the four layers, reactive wakes, and guardrails. |
| [`design/board.md`](design/board.md) | Durable message board: channels, threads, build records, leases, wakes, and timers. |
| [`design/tickets.md`](design/tickets.md) | Canonical ticket primitives (`icebox`, `create_labels`, priority, assignees, blockers, integration tree), out-of-process stdio NDJSON adapter protocol, `ab-tickets-github` (GitHub Issues), and `ab-tickets-linear` (Linear). |
| [`design/forge.md`](design/forge.md) | Out-of-process stdio NDJSON forge adapter protocol, agent-led PR workflow, `ab merge approve` / auto-finalization, shared `crates/ab-github`, and `ab-forge-github`. |
| [`design/setup.md`](design/setup.md) | Personal first run, configuration and skill locations, local upgrades and promotion to shared setup. |
| [`design/runtime.md`](design/runtime.md) | Local CLI runner adapters, git worktrees, verification receipts, and budgets. |
| [`design/workflow.md`](design/workflow.md) | Build lifecycle, SOP skills, acceptance testing, and merge coordination. |
| [`design/interface.md`](design/interface.md) | Observability model: ticket-centric view, channel inspector, and telemetry. |
| [`decisions/`](decisions/README.md) | Numbered Architectural Decision Records (ADRs) for major choices and trade-offs. |
| [`notes/upgrade-1x-to-2x.md`](notes/upgrade-1x-to-2x.md) | Living field notes from real 1.x → 2.0 repo upgrades (input for future upgrade skill). |

## Conventions

- **Status markers:** Sections are decided design unless explicitly marked `[OPEN]`. Implementation tickets should not guess past an `[OPEN]` item — settle it in the docs first.
- **Docs-before-tickets workflow:**
  1. Work through the next milestone or subsystem design with the Project Lead.
  2. Resolve the relevant `[OPEN]` sections in `docs/design/` and record non-obvious trade-offs in `docs/decisions/`.
  3. Commit the updated docs to `main`.
  4. File implementation tickets referencing the settled sections.
- **Keep files focused:** Prefer small, subsystem-scoped files over a single monolithic spec so both humans and agents can read only what is relevant to their task.
