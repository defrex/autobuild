# Vision

## Why Autobuild 2.0

Autobuild 1.x proved that structured, multi-stage agent workflows (planning, adversarial review, implementation, code review, verification, and reconciliation) reliably ship real software. It also exposed the ceiling of encoding that entire lifecycle inside a deterministic state machine:

- **Operational brittleness.** Real repositories produce messy, non-routine failures — merge-queue thrash on slow builds, flaky checks, cross-PR semantic conflicts, shifting priorities, unusual environment hiccups. In 1.x, every new wrinkle required another config knob, event type, reducer revision, or janitor heuristic.
- **Infrastructure weight.** Maintaining custom cloud sandboxes, guest distribution packing, reducer version ledgers, and remote-store protocol coupling consumed disproportionate complexity relative to the core problem.

Meanwhile, unstructured multi-agent swarms sit at the opposite extreme: they are adaptable, but burn enormous time and tokens re-inventing roles, handoffs, quality gates, and authority on every task.

**Autobuild 2.0 takes the middle path:** keep the opinionated engineering structure (clear roles, separation of duties, written SOPs, and hard safety boundaries), but move **workflow coordination and exception handling from rigid code into agents communicating over a durable message board**.

## Core Principles

1. **Deterministic boundaries, agent-led coordination.**
   Tested code enforces non-negotiable invariants and provides shared infrastructure: the durable message board, leases/locks, hard turn/time/cost budgets, tamper-evident verification receipts, and merge permissions. Within those boundaries, agents own tactics, sequencing, retries, and adaptation.
2. **Structured roles over free-form swarms.**
   The standard software workflow gives each agent a narrow role and a written skill (SOP). Agents do not waste turns deciding who plans, who reviews, who tests, or who is allowed to merge.
3. **The board is the durable state.**
   Processes communicate through the durable message board, build records, and Git when applicable — never through hidden in-memory state. Any agent can crash, hit a context limit, or restart, and resume cleanly from the channel history, build state, and any worktrees.
4. **Reactive execution, zero idle burn.**
   Agents wake when addressed by a message, a completed task, a ticket event, or a self-scheduled timer — and exit when their turn finishes. No LLM session sits idle waiting for slow tests or sibling builds.
5. **Independent verification and acceptance.**
   Agents do not self-certify their own work. Deterministic checks produce tamper-evident receipts bound to a Git commit SHA; code review and acceptance testing are performed by independent roles.
6. **Subscription-native CLIs.**
   Autobuild sits on top of native coding-agent CLIs (`claude`, `codex`, `agy`, etc.) so users run on their existing subscriptions and local developer environments without custom model proxies.
7. **Humans stay at the steering wheel.**
   Humans set direction, groom work, answer escalations, and can step into any channel to inspect or redirect any agent directly.
8. **Individual adoption, optional sharing.**
   A developer can open a repository with `ab up` and use the full workflow without committing setup files or requiring team adoption. Teams can share configuration and skills through ordinary code review ([ADR 023](decisions/023-personal-by-default.md)).

## Initial Scope (2.0)

### In Scope
- **Local-first execution** across repositories and ordinary folders on one Board, using local CLI subprocesses and Git worktrees where appropriate.
- **Durable local message board** (channels, threads, build records, leases, reactive wakes, and timers) inspired by headless agent message boards like Vercel Board.
- **Opinionated role hierarchy and skills**, including promotion of **Acceptance Testing** to a first-class primary role and **merge authority for the responsible Project Lead** to eliminate merge thrash.
- **Tamper-evident local verification** (`ab verify`) producing commit-bound receipts.
- **Clean observability and telemetry** supporting both a ticket-centric status view and a Slack-like channel view of agent conversations.

### Explicitly Out of Scope (for Now)
- **Cloud-native agent runners & remote sandboxes.** Spawning vendor cloud agents (e.g., Claude Code Cloud, Codex Cloud, Antigravity Remote) introduces sandboxing, outbound network, and local-bridge friction that undermines the simplicity of the initial architecture. We will prove the agent-board model locally with worktrees first, while keeping the reactive wake design compatible with future networked/remote runners (see [`decisions/001-local-first.md`](decisions/001-local-first.md)).
- **Hosted multi-tenant store/dispatcher service.** Deferred until the local-first protocol and workflow stabilize.
- **Backwards compatibility with Autobuild 1.x stores, events, or `autobuild.toml` schemas.** `main-v2` is a clean slate.
