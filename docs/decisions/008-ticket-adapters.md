# ADR 008: Out-of-Process Ticket Adapters & Storage-Agnostic Ticket Primitives

- **Status:** Decided
- **Date:** 2026-12-04

## Context

Autobuild 2.0 bootstrapped with a minimal SQLite `tickets` table in `.autobuild/board.db` (`triage`, `ready`, `in_progress`, `done`, `closed`). To support teams that groom and track work in external issue trackers — starting with **GitHub Issues** — while honoring [ADR 004](004-implementation-stack.md) ("language-independent extensions over out-of-process boundaries"), we need to settle three architectural questions before implementation:

1. **Where the extension boundary lives:** Built-in in-process Rust modules vs. an out-of-process stdio protocol.
2. **Where ingestion/polling lives:** Inside Autobuild's supervisor daemon vs. inside each adapter process pushing events over the bridge.
3. **How rich ticket metadata is modeled:** Whether Autobuild core hardcodes tracker-specific storage conventions (e.g., GitHub labels) or defines canonical, storage-agnostic ticket primitives and delegates storage to adapters.

## Decision

### 1. Canonical, Storage-Agnostic Ticket Primitives in Autobuild Core

Autobuild core defines a rich, tracker-neutral domain model for tickets (`docs/design/tickets.md` §1):

- **Lifecycle statuses:** `triage`, `icebox`, `ready`, `in_progress`, `done`, `closed`.
  - `icebox` is a first-class parked/deferred state alongside `triage` and `ready`, keeping parked work visible on demand without cluttering active `triage` or `ready` queues.
- **Labels & creation labels:** Arbitrary ticket labels, plus `[tickets].create_labels` (labels automatically unioned onto every ticket created by Autobuild) and `[tickets].ready_labels` (optional readiness gate).
- **Priority:** `urgent | high | normal | low` (default `normal`).
- **Assignees:** User handle list (`assignees`) plus optional `create_assignee` and `ready_assignee` configuration.
- **Blockers / Dependencies:** `blocked_by` canonical ticket IDs with adapter-reported resolution status (`blockers_resolved`, `unresolved_blockers`).
- **Integration Tree:** `kind` (`work` | `node`) and optional `parent_id` targeting a `node` ticket for integration-branch grouping.

**Core never dictates how an adapter stores these primitives.** Each adapter maps them to its backing tracker using native fields, labels, relations, or explicit capability refusal (declared during handshake). For example:
- The built-in `local` SQLite source stores all primitives natively in `.autobuild/board.db`.
- The `github` adapter stores states as `autobuild:<state>` labels + close reasons, priority as `priority:<level>` labels, assignees as native GitHub issue assignees, blockers as native GitHub issue dependencies, and integration tree metadata as the `node` label + native GitHub sub-issues.
- The `linear` adapter stores states as native Linear workflow states (mapped by state type, overridable per status), priority and the single assignee as native fields, blockers as native `blocks` relations, and integration tree metadata as the exact `node` label + native parent/sub-issues.
- Future adapters (Jira, custom scripts) choose their own native or label-based mappings behind the exact same contract.

### 2. Out-of-Process Stdio NDJSON Adapter Protocol

External ticket sources attach to `ab` as **out-of-process child processes** speaking **line-delimited JSON-RPC 2.0 (NDJSON)** over `stdin`/`stdout` (with `stderr` reserved for diagnostics/logs), specified in [`docs/design/tickets.md`](../design/tickets.md) §3:

- **Handshake & capability negotiation (`initialize`):** Core passes repo root, protocol version, and `[tickets]` configuration; the adapter declares its supported capabilities (`watch`, `priority`, `assignees`, `blockers`, `integration_tree`). Core enforces declared capabilities before issuing writes or surfaces clear adapter-named errors when a feature is unsupported.
- **Request/response RPCs:** `ticket.list`, `ticket.get`, `ticket.create`, `ticket.update`, `ticket.add_blocker`, `ticket.remove_blocker`, `ticket.validate`, `ticket.search` (optional; gated on `capabilities.search`), `watch.start`, `watch.stop`, `shutdown`.
- **Adapter-owned ingestion with push notifications:** The adapter process owns how it learns about upstream changes and pushes `event.snapshot`, `event.ticket_upserted`, `event.ticket_removed`, and `event.diagnostic` notifications over `stdout`.
  - The initial GitHub Issues adapter runs its own conditional ETag polling loop inside the adapter process and pushes deltas over stdio.
  - A future server-backed or webhook-driven adapter speaks the exact same push protocol with zero changes to Autobuild core.

### 3. Local Board Mirror & `#intake` Routing

- `.autobuild/board.db`'s `tickets` table remains the primary store when `[tickets].source = "local"` (the zero-config default) and acts as a **local mirror** when an external adapter is configured.
- `ab up` supervises the long-lived adapter process (`watch.start`), upserts pushed events into the local `tickets` mirror, and posts newly `ready` (ready-gate-passing, unblocked) tickets to `#intake` — waking a reactive `director` when `[tickets].intake_wake = true` (default `true`). `triage` and `icebox` tickets sync silently into the mirror without waking `director`.
- CLI commands (`ab ticket ...`, `ab build start`, `ab merge approve`, `ab build abort`) execute RPCs through the adapter and write-through to the local mirror immediately.
- Interfaces (the `ab up` / `ab ui` TUI) continue reading exclusively from `.autobuild/board.db`, remaining instant and offline-safe with zero network calls on render.

### 4. First-Party GitHub Issues Adapter Packaging (`ab-tickets-github`)

- The first-party GitHub Issues adapter ships as a standalone companion Rust binary **`ab-tickets-github`** built in the same Cargo workspace and bundled alongside `ab` in GitHub Releases tarballs and `@defrex/autobuild-<platform>` npm packages ([ADR 007](007-distribution.md)).
- `[tickets].source = "github"` resolves `ab-tickets-github` next to the running `ab` executable (or on `PATH`), while `[tickets].source = "command"` (or an explicit `[tickets].command = [...]`) lets any team plug in a third-party adapter written in any language.
- **Tracker scope (`scope_label`):** `[tickets].scope_label` restricts Autobuild to issues carrying that label, so one tracker can be shared with human-filed work or another Autobuild install (e.g. 1.x during the 2.0 cutover) without either one seeing the other's issues. On `source = "github"`, `scope_label` defaults to `"autobuild"` (matching 1.x's convention that Autobuild tickets carry the `autobuild` label; set `scope_label = ""` to opt out to whole-repository visibility). Autobuild applies it on create and never adopts issues on its own ([`tickets.md`](../design/tickets.md) §1, Tracker Scope).
- **Implementation note (T-27):** the watch runs on a worker thread inside the adapter. ETag validators and the reopen-check memo live in process memory per watch generation (nothing persisted; a restart or new `watch.start` costs one unconditional poll). Polls are transactional, rate-limit cooldowns pause polling with edge-triggered diagnostics, and an adapter that loses stdout exits with code `3` so core restarts it ([`tickets.md`](../design/tickets.md) §5.5). `ready_assignee = "me"` is resolved to the authenticated login via `InitializeResult.authenticated_user` (T-81; [`tickets.md`](../design/tickets.md) §3.1).

### 5. First-Party Linear Adapter Packaging (`ab-tickets-linear`)

- The first-party Linear adapter ships as a second companion Rust binary, **`ab-tickets-linear`** (`crates/ab-tickets-linear`), built and bundled exactly like `ab-tickets-github`: same Cargo workspace (`default-members`), same release tarballs and `@defrex/autobuild-<platform>` npm packages ([ADR 007](007-distribution.md)), never linked into core `ab`.
- `[tickets].source = "linear"` resolves `ab-tickets-linear` next to the running `ab` executable, then on `PATH` (an explicit `[tickets].command` overrides it). Settings live in `[tickets.linear]` (`team_key`, `state_map`); the credential is `LINEAR_API_KEY` from the environment, never config.
- **Independent of `ab-github`.** The crate depends only on `ab-ticket-protocol` and a small Linear GraphQL client of its own; `crates/ab-github` stays GitHub-specific ([ADR 015](015-forge-adapters.md)). Its stdio server is a port of `ab-tickets-github`'s (same generations, stop and lost-stdout semantics); extracting a shared adapter-server crate is a follow-up.
- **Tracker boundary is the team.** `team_key` already bounds what Autobuild manages, and 1.x's Linear source managed the whole team, so `scope_label` defaults to unset on `linear` (unlike `github`). An explicit `scope_label` is honoured fully.
- **Polling without conditional requests.** Linear has no ETags, so the watch alternates a full reconcile poll (first poll, then every 10th) with cheap `updatedAt` delta polls, and every query stays within a fixed complexity budget (≤ 8,000 of Linear's 10,000 points) ([`tickets.md`](../design/tickets.md) §6.6–§6.7). Webhooks are a follow-up; they would push over the same protocol.

## Consequences

- **True process & language isolation:** Core `ab` carries zero GitHub or Linear API/HTTP/GraphQL code, and third-party adapters (Jira, webhook bridges, internal trackers) can be written in Rust, TypeScript, Python, or Go against one documented NDJSON contract.
- **Polling today, webhooks tomorrow:** Keeping polling inside the adapter behind push notifications decouples `ab up` from any tracker's API quirks, pagination, ETag caching, or rate-limit backoff.
- **Unified UX across `local` and external trackers:** Adding `icebox`, `create_labels`, priority, assignees, blockers, and integration trees as first-class Board primitives means `ab ticket`, the Director skill, and the TUI behave identically regardless of backing source.
- **Minimal operational overhead:** Bundling `ab-tickets-github` and `ab-tickets-linear` next to `ab` preserves single-install distribution while strictly exercising the exact same stdio boundary third-party adapters use.

## Deferred (`[OPEN]`)

- **Out-of-process forge adapters (GitHub PR creation/merge):** Decided separately in [ADR 015](015-forge-adapters.md) and [`docs/design/forge.md`](../design/forge.md) (decoupled `[forge]` / `ab-forge-github` binary sharing an internal `crates/ab-github` library with `ab-tickets-github`).
- **Ticket search (`ticket.search` RPC / `ab ticket search`) *(shipped)*:** An optional negotiated `capabilities.search`. Core refuses actionably when it is unset. The local Board searches with SQLite `LIKE`, `ab-tickets-github` uses the Issue Search API and `ab-tickets-linear` uses Linear's `searchIssues`, each behind the same canonical projection as `ticket.list` ([`tickets.md`](../design/tickets.md) §3.2, §5.7, §6.9, §7).
- **Adapter daemon socket multiplexing:** Initially, CLI commands spawn a short-lived adapter invocation while `ab up` keeps a long-lived watching process; if startup latency becomes noticeable for high-frequency CLI use, `ab` can optionally route CLI RPCs through the supervisor's running adapter without changing the stdio protocol.
