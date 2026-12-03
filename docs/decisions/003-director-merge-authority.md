# ADR 003: Director-Owned Merge Authority

- **Status:** Decided
- **Date:** 2026-12-03

## Context

When multiple builds run concurrently against the same target branch (`main` or `main-v2`), independent per-build auto-merging causes **merge thrash**: a large or slow-to-verify build finishes, discovers the target branch moved, rebases, re-verifies, and loses the race again while faster builds keep landing ahead of it. Encoding starvation-free scheduling rules inside a deterministic merge engine is complex and still misses semantic overlap between builds.

## Decision

**Merge authority belongs exclusively to the `director`** (subject to deterministic safety gates and optional human overrides):
- A Build Lead drives its build to ready-to-merge (passing Verify Receipt, Code Review approval, Acceptance Testing pass) and posts a merge request in `#merges`.
- The `director` sees the full portfolio of active and queued builds and authorizes merges in `#merges`.
- When contention or thrash appears, the `director` can hold fast builds temporarily, direct a fragile or slow build to rebase and re-verify against current target HEAD, and land it exclusively before resuming the queue.
- Deterministic runtime code enforces the target-branch merge lease and checks that both Director authorization and a matching passing Verify Receipt exist before executing the merge.

## Consequences

- **Eliminates blind merge races:** Fragile builds can be explicitly shepherded through landing without complex deterministic priority-queue machinery.
- **Clear separation of concerns:** Build Leads optimize for getting *their* ticket right; the Director optimizes for portfolio throughput and target-branch stability.
- **Single coordination point:** `#merges` becomes an auditable log of why builds landed in the order they did.
