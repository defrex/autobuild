# ADR 015: Out-of-Process Forge Adapters & Agent-Led Pull Request Workflow

- **Status:** Decided
- **Date:** 2026-12-05
- **Amended:** 2026-12-29 by [ADR 030](030-tiered-deterministic-upgrades.md) §3 (optional `pr.create` capability for ticketless mechanical PRs)

## Context

Autobuild 2.0 currently lands completed builds via local Git worktree merges (`ab merge approve`). Many teams instead land changes through GitHub Pull Requests — either with **Director-merged PRs** (gated on local verification, code review, acceptance testing, and remote CI) or **human-in-the-loop PR review and merge**.

Following [ADR 004](004-implementation-stack.md) and Autobuild 2.0's light-touch philosophy ("deterministic boundaries where they earn real utility; agent-led coordination everywhere else"), we need to decide:

1. **Where the harness stops and agent SOPs + `gh` begin:** Whether Autobuild core should encode a full PR lifecycle state machine (creating PRs, commenting, rerunning CI, choosing draft/ready timing) or leave outbound PR operations to agents while keeping the harness thin.
2. **How inbound PR events arrive without idle LLM burn:** How reactive Build Leads and Director learn about async GitHub Actions results, human review comments, and external merges without polling in a token-burning loop — and how this extends to server/webhook deployments (e.g., Tailscale Funnel or webhook relays).
3. **How `ab merge approve` and external merges behave:** How to keep a consistent landing API and Director anti-thrash coordination across local and GitHub repos without hard-locking agents out of adapting (e.g., during GitHub outages or integration-branch workflows).
4. **How forge adapters relate to ticket adapters:** Whether `[forge]` is coupled to `[tickets]` and how GitHub-specific transport/auth code is shared.

## Decision

### 1. Light-Touch Division of Labor: Agent + `gh` for Outbound PR Workflow, Thin Harness for Bookkeeping & Events

- **Agents own outbound PR workflow via `git` and `gh` CLI:** Pushing branches (`git push --force-with-lease`), opening draft or ready PRs (`gh pr create`), writing PR descriptions/templates and `Closes #N` links, inspecting failing CI logs (`gh run view --log-failed`), rerunning flaky jobs, replying to human PR review comments, deciding between local vs. stacked PRs on integration branches, and working around outages (e.g., continuing locally on an integration branch while GitHub is unreachable and pushing once it recovers).
- **Autobuild core owns only the narrow seams with clear deterministic utility:**
  1. **Structured PR linkage on Build records** (`pr_url`, `pr_number`, `pr_state`, `pr_head_sha`) — settable via `ab build update --pr <url>` and auto-populated by forge events; surfaced in `ab status`, `ab build show`, and the TUI.
  2. **Consistent `ab merge approve` landing surface + atomic `head_sha` guard + `--local` fallback** — keeping Director-owned merge coordination uniform across local and forge repos while preserving local merges for integration-branch children and outage fallbacks.
  3. **Deterministic auto-finalization on confirmed external merges** — cleaning up worktrees, closing out tickets, and updating parent integration branches regardless of whether Director, a human on GitHub, or a Merge Queue landed the PR.
  4. **Best-effort remote target ref sync** on `ab build start` (`git fetch origin <target>` with graceful offline fallback).
  5. **Supervising the out-of-process forge adapter** so inbound PR events wake Leads/Director at zero idle LLM cost.

**Coordination, not a sandbox:** Director merge authority ([ADR 003](003-director-merge-authority.md)) exists primarily to prevent parallel conflict and CI thrash across concurrent builds — not as a hard security boundary against agents that already hold `git` and `gh`. `ab merge approve` remains the Director/User-gated coordination path, while SOPs and optional repository branch protection establish normal team norms.

### 2. Decoupled `[forge]` Configuration & Out-of-Process Stdio NDJSON Protocol

- `[forge]` in `autobuild.toml` (`provider = "local" | "github" | "command"`, default `"local"`) is completely independent of `[tickets]`. Teams can mix and match freely (e.g., local tickets + GitHub Forge, Linear + GitHub Forge, or GitHub Issues + local merges).
- External forge adapters attach to `ab` as out-of-process child processes speaking **line-delimited JSON-RPC 2.0 (NDJSON)** over `stdin`/`stdout` (with `stderr` for logs), defined in `crates/ab-forge-protocol` and specified in [`docs/design/forge.md`](../design/forge.md).
- **Adapter-owned ingestion with push notifications:**
  - The first-party companion binary **`ab-forge-github`** runs conditional ETag (`If-None-Match` / `304 Not Modified`) polling for active builds' tracked PRs/branches and pushes factual notifications (`event.pr_updated`, `event.ci_status`, `event.pr_review`, `event.pr_merged`, `event.pr_closed`, `event.diagnostic`) over `stdout`.
  - A server-backed or webhook-driven bridge (e.g., GitHub webhooks over Tailscale Funnel) plugs in via `[forge] provider = "command"` speaking the exact same push protocol with zero changes to Autobuild core.
- **No harness PR state machine:** Forge events update cached `builds.pr_*` metadata and post concise, deduplicated factual notices to `#build-<slug>` or `#merges` — Leads and Director decide what action to take.
- **Flexible merge policy (`[forge].merge_policy = "director" | "human"`):** Advisory SOP hint surfaced to Director/Lead prompts (default `"director"`). Under `"director"`, Director coordinates and executes PR merges via `ab merge approve <slug>`; under `"human"`, Director surfaces verified, CI-green PRs in the `#general` Briefing for human review/merge.

### 3. Consistent `ab merge approve` & Deterministic Auto-Finalization on `event.pr_merged`

- **`ab merge approve <slug>`** continues to enforce Director/User identity, a clean passing `VerifyReceipt` matching `HEAD` (unless `--waive-verify`), the active-children guard, and the `merge:<target_branch>` lease:
  - When `[forge].provider != "local"`, the build has a linked PR, and `--local` is not passed, `ab merge approve` invokes `pr.merge` on the forge adapter with the verified `head_sha` (using GitHub's atomic SHA check). Immediate merges run finalization right away; queued merges (`auto_merge` / GitHub Merge Queue) record approval and finalize automatically when `event.pr_merged` arrives.
  - When `[forge].provider == "local"`, the build has no linked PR (e.g., an integration-branch child merging locally into `ab/<parent>`), or `--local` is passed (e.g., GitHub outage fallback), `ab merge approve` executes the existing local Git worktree merge.
- **Deterministic auto-finalization on `event.pr_merged`:** Whenever a tracked PR is confirmed merged externally (human clicked Merge, Merge Queue landed it, or direct `gh pr merge`), the Supervisor runs the same idempotent finalization routine deterministically (cancel queued jobs/wakes/timers, mark build `merged`, safely remove worktree and local branch, release leases, transition linked ticket → `done`, best-effort refresh target ref, update parent integration branch if applicable) and posts an informational notice to `#merges` and `#build-<slug>` so Director stays informed without requiring a manual cleanup turn.
- **`ab merge complete <slug>`** provides a manual Director/User fallback to run the same finalization if a PR merged while `ab up` was offline.
- **Durable, resumable finalization (implementation decision, T-63):** "Idempotent" is realized as **commit + journal + executor** rather than as one best-effort routine.
  - One transaction marks the build `merged`, drains pending work, and inserts a `build_finalizations` journal row that holds the durable inputs.
  - Each post-commit effect (cleanup, ticket, refresh, parent, intake, notices) is an idempotent step. Its Board side is a compare-and-set in the same guarded transaction as its posts, so a crash leaves either nothing or a resumable row. The Supervisor resumes rows at startup and from a finalizer thread; CLI retries resume them too.
  - Cleanup fails closed: any open turn defers it, and the Supervisor cancels or tombstones only its own turns.
  - Why: a crash between "merged" and cleanup must never silently lose an effect or post twice. Kernel- and Board-level fencing is cheaper to reason about than best-effort retries.
- **Parent integration sync is fenced by a kernel lock (implementation decision, T-63):** fast-forwarding an active parent's worktree after a remote landing holds a per-run `worktree-write:<parent>` lease plus a worktree `flock` that the Git child inherits. So a Git child that outlives its executor (SIGKILL/SIGSTOP) still excludes every other parent writer: write-specialist launch and the local merge CLI. Exclusion never relies on pid liveness or TTLs. Any unsafe case (busy, held, dirty, diverged, offline) skips the sync and wakes the parent Lead with a `git pull --ff-only` instruction.
  - The local merge CLI into an active parent shares the same lock with every Git child of the merge (T-72): each child inherits the fd while the CLI keeps its own, so a CLI killed mid-merge still excludes parent writers until its Git child exits.
  - Documented limits: a descendant that closes inherited fds (the local merge keeps repository hooks, so a hook descendant is its residual), and diagnostics that cannot name a hook descendant that escaped its group.
  - Details: [`design/forge.md`](../design/forge.md) §5.1.

### 4. Shared Internal GitHub Crate (`crates/ab-github`) & Companion Packaging

- `ab-tickets-github` (ADR 008) and `ab-forge-github` remain **two separate companion binaries** so ticket and forge integrations stay independently configurable, while sharing a small internal workspace library crate **`crates/ab-github`** for repository detection, credential resolution (`GITHUB_TOKEN` → `GH_TOKEN` → `gh auth token`), REST/GraphQL HTTP transport, ETag caching, and rate-limit tracking. Core `ab` never depends on `crates/ab-github`.
- Both companion binaries are bundled alongside `ab` in GitHub Releases tarballs and `@defrex/autobuild-<platform>` npm packages ([ADR 007](007-distribution.md)).

## Consequences

- **Zero PR workflow bloat in core `ab`:** Core carries no PR templates, CI log parsers, review-thread APIs, or forge HTTP clients. Teams customize PR conventions (draft timing, stacked vs. local integration-branch PRs, human vs. Director merge) in skills and `autobuild.toml`.
- **Resilient to outages and quirks:** Because `ab merge approve --local` and direct `gh` usage remain available, agents can adapt to GitHub outages, custom branch protection rules, or unusual merge queues without waiting for harness patches.
- **Zero idle burn today, webhook-ready tomorrow:** Conditional ETag polling keeps idle API/LLM cost minimal out of the box, and the out-of-process NDJSON push boundary allows drop-in webhook adapters for server or Tailscale deployments.
- **Clean multi-style support:** Supports both autonomous Director-merged PRs and human-in-the-loop PR review workflows out of the box, with guaranteed deterministic cleanup whenever a PR lands.

## Deferred (`[OPEN]`)

- **Out-of-process `pr.open` RPC:** Agents use `gh pr create` directly for richer descriptions and template support. An optional `pr.open` capability can be added additively to `ab-forge-protocol` later if non-`gh` forges (GitLab, Gitea, Forgejo) need a uniform creation CLI. **Resolved** by [ADR 030](030-tiered-deterministic-upgrades.md) §3 as the optional `pr.create` capability (`capabilities.create_pr`), used for ticketless mechanical PRs; agent-led builds still use `gh pr create`.
- **Additional first-party forge adapters (GitLab, Gitea/Forgejo, Bitbucket):** Follow-up binaries speaking the same `ab-forge-protocol` NDJSON contract.
- **Built-in webhook ingress server:** Deferred; teams wanting webhook delivery today can attach a small webhook bridge via `[forge] provider = "command"`.
