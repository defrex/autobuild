# Design: Out-of-Process Forge Adapters & GitHub Forge (`ab-forge-github`)

Product: [ADR 031](../decisions/031-multiple-directories.md) defines the coordination model. Each change has its own target, approval and landing journal. A Build can have several such journals.

## Change-scoped landing

### Build completion and abort

A retry of `merge approve`, `merge complete` or a duplicate merge observation checks the selected change’s signed journal and referenced receipt before considering a new submission. Return recorded evidence and skip completed parent effects, including after explicit Build closure. The automatic single-change executor continues to own its original unfinished steps. All other successful landings leave Build cleanup and ticket effects to `build complete`. Use neutral ticket references on intermediate PRs. Aborting leaves remote PRs for manual review.

### Landing a named change

Run one watch per enabled checkout. Use opaque change IDs for multi-change watches. Check supplied PR identity, source and destination together. `pr.merge` carries optional `expected_head_branch` and `expected_base_branch` alongside the approved SHA. `event.pr_merged.head_sha` identifies the source. A URL-only queued approval can transfer when completion supplies the PR number before observation, provided the PR identity and approved source SHA still match. A stored number requires the same number at completion. For queued events missing the source head, or missing the URL when only a URL is stored, confirm the merge with `pr.get`. Check the returned PR against the stored link, both branches and any event number, URL and head before finalizing. Closing a queued PR retires its approval. Completion defers cleanup for held turns and retains the target lease through the journal commit. Record mechanical upgrade PRs observed merged at an unexpected revision or destination as external landings that require manual inspection. Skip automatic package sync and restart. A merge commit or cached Build head cannot authorize a revision. Release the submission lease before remote refresh. For intermediate remote landings invalidate the parent evidence without claiming a local HEAD and instruct its Lead to fast-forward.

### Approval evidence

Before approval, check the registered worktree, attached branch, clean status, commit and tree. Accept a signed clean pass for this change and repository at that exact revision, or a nonblank explicit waiver by the approver. Bind the source revision, branches, actor, overrides, receipt or waiver and queued PR identity to the approval. A queued response confirms the requested source head unless a conflicting observation arrived during the RPC. Clear approval on replacement, unlink or changed head. Transfer verified matching evidence to the signed journal independently of the merge commit. A merged PR can establish an external landing at a newer source revision than the last poll. External completion without matching approval records an empty approval context. A concurrent observation may complete the same PR’s URL or number during submission. Recheck the binding at commit and reject a cleared or replaced link. Local Git commits are independent of the PR cache. A forced completion cannot borrow a queued waiver.

The storage upgrade keys `verify_receipts` by receipt ID with a foreign key to the change, Build and repository. The change owns its current receipt pointer. `forge_events_seen` deduplicates by change ID and event key. A queued PR marker sets the change’s landing state to `queued`. Clearing or replacing that identity restores `active`. Terminal states are `merged` and `aborted`.

Each `build_finalizations` row records its change ID and any parent change ID at commit. Retries reuse that binding, including an absent parent, and skip finished effects. External worktrees and their branches are retained. Build-only execution still requires a single change. Individual landing is independent of overall completion.

Apply the pipeline below separately to each change. Resolve a unique change from assignment context or explicit selection. Allow legacy Build-only commands for an unambiguous single change. Fail before side effects on ambiguity.

- Bind verify receipts and approvals to the change and repository as well as exact revision and existing policy checks. A matching SHA in another change confers no approval. Use the target repository's verify, forge and merge settings. Route PR events by repository and PR identity.
- Fence writers by physical worktree, including linked checkouts and path aliases. Serialize target updates by repository and target ref across Builds. For local landing and parent synchronization resolve the bound parent change, pin its physical directory and recheck under the Board-state writer lock. Take the additional checkout slug lock only for standalone single-change parents. On contention retry against the same binding. Never create checkout lock files in profile-managed repositories. Invalidate only the affected parent change's evidence and wake its lead. Guard active dependencies on that destination independently of ticket ancestry.
- The recorded Project Lead sequences and authorizes each landing across repos, subject to target policy and existing user overrides. A name, role suffix or top-level delegation cannot authorize another lead's merge.
- Persist PR observations, finalization journals and cleanup ownership per change. Replay only unfinished effects. A landed API change survives a failed web check and a restart. Never re-merge API, delete an external worktree or close the ticket on an intermediate landing. Separate change cleanup from the [Build completion rule](workflow.md). Preserve existing one-change behavior and ticketless maintenance flows.

---

Autobuild 2.0 keeps Pull Request authoring, CI log investigation, review collaboration, and outage workarounds in agent skills + native CLI tools (`git`, `gh`), while providing a thin deterministic layer for PR linkage on Build records, a consistent `ab merge approve` landing surface, deterministic post-merge cleanup, and an out-of-process stdio NDJSON forge event bridge (see [ADR 015](../decisions/015-forge-adapters.md) and [ADR 004](../decisions/004-implementation-stack.md)).

---

## 1. Division of Labor

| Responsibility | Owner | Rationale |
|---|---|---|
| Opening/updating PRs (draft vs. ready, PR body/templates, `Closes #N`, pushing & rebasing) | Agents (`lead` / `coder` / `reconciler` via `git` + `gh`) | Richer context, zero template/flag rigidity, adapts to repo quirks |
| Triaging failing CI logs, rerunning flaky checks, fixing failures | Agents (`lead` / `coder` via `gh run view --log-failed`, `gh run rerun`) | Judgment-heavy; avoids encoding CI provider specifics in core |
| Reading & replying to human PR reviews, deciding scope vs. escalation | Agents (`lead` / `director` via `gh`) | Conversational judgment |
| Choosing local vs. stacked PRs on Integration Branches, GitHub outage workarounds | Agents (`director` / `lead` per skills & SOP) | Keeps workflows adaptable without harness exceptions |
| Recording PR linkage on Build records (`pr_url`, `pr_number`, `pr_state`, `pr_head_sha`) | Core `ab` (`ab build update --pr` + auto-attach from forge events) | Fast offline TUI display and active-build tracking |
| Inbound PR event waking (CI pass/fail, human reviews/comments, external merges, conflicts, outages) | Out-of-process Forge Adapter (`ab-forge-github` or custom webhook bridge) → Supervisor → Board messages | Zero idle LLM burn today; drop-in webhook support tomorrow |
| Gated landing (`ab merge approve`) & deterministic post-merge cleanup | Core `ab` (with `pr.merge` RPC + `--local` fallback) | Uniform Director coordination API, atomic verified-SHA guard, guaranteed cleanup regardless of who merged |
| Best-effort remote target ref sync (`ab build start`, post-merge) | Core `ab` (with graceful offline fallback) | Avoids starting new builds behind `origin/<target_branch>` |

---

## 2. Configuration (`[forge]` in `autobuild.toml`)

`[forge]` is completely independent of `[tickets]`. Teams can combine any ticket source with any forge provider (e.g., `tickets.source = "local"` + `forge.provider = "github"`, or `tickets.source = "github"` + `forge.provider = "local"`).

```toml
[forge]
provider = "local"                 # "local" (default) | "github" | "command"
# command = ["my-webhook-forge"]   # required when provider = "command"; optional override for "github"
merge_policy = "director"          # "director" (default) | "human" — advisory SOP hint
poll_interval_seconds = 30         # hint passed to polling adapters (e.g. github)

[forge.github]
# repo = "owner/name"              # optional; defaults to parsing git remote `origin`
# merge_method = "auto"            # "auto" (default) | "merge" | "squash" | "rebase"
# auto_merge = false               # when true, enable GitHub auto-merge / merge queue if direct merge is gated
# delete_branch_on_merge = true    # best-effort remote head branch deletion after merge
# ignore_bot_comments = true       # suppress waking leads on bot PR comments/reviews (default true)
```

### Configuration Rules & Validation
- Omitting `[forge]` defaults to `provider = "local"`, zero subprocesses, and exact backward compatibility with existing 2.0 repos.
- `provider = "command"` requires a non-empty `command` array (`command[0]` executable + args).
- `provider = "github"` resolves the companion `ab-forge-github` binary next to the running `ab` executable first, then on `PATH` (unless `command` overrides it).
- `merge_policy` must be `"director"` or `"human"` (default `"director"`). It is an **advisory SOP hint** surfaced in Director and Lead prompt context — never a hard lock preventing a human or Director from adapting.
- `poll_interval_seconds` must be `>= 5` (validated in `Config::validate`). It is the only `[forge]` key that may be overridden per checkout in `.autobuild/local.toml`; `provider`, `command`, `merge_policy` and `[forge.github]` are restricted to the [selected primary configuration](setup.md) ([`runtime.md`](runtime.md) §6 "Local Overrides").
- `[forge.github].merge_method` must be one of `"auto"`, `"merge"`, `"squash"`, `"rebase"`.
- `[forge.github].repo` must match `owner/name` (owner `[A-Za-z0-9-]+`, name `[A-Za-z0-9._-]+`, not `.`/`..`, optional `.git`). It is checked in `Config::validate` (so `ab up`, hot reload, `ab doctor` and short-lived clients refuse it before any adapter is spawned). Errors name the key and the problem (e.g. `forge.github.repo is not a valid `owner/name` (more than one `/`)`) but never echo the value.
- `provider = "github"` and `[tickets] source = "github"` share one companion-binary lookup (`AdapterCommand::companion`) and one argv-override check (`AdapterCommand::from_argv`).
- Unknown-key warnings (`config_warnings_from_bytes`) recognize `[forge]` and `[forge.github]` and emit clear hints for unrecognized keys.

---

## 3. Build Record PR Linkage & Deduplication Schema (`.autobuild/board.db`)

### 3.1 Additive `builds` Columns
Migrated online in a `BEGIN IMMEDIATE` transaction with backward-compatible `NULL` defaults:

- `pr_url TEXT` — Canonical pull request URL (e.g., `https://github.com/owner/repo/pull/42`).
- `pr_number INTEGER` — Optional forge-native PR number (e.g., `42`), parsed automatically from standard URLs when `--pr <url>` is given or populated by forge events.
- `pr_state TEXT CHECK (pr_state IS NULL OR pr_state IN ('draft', 'open', 'merged', 'closed'))` — Cached last-observed PR state.
- `pr_head_sha TEXT` — Cached last-observed PR head commit SHA from the forge.
- `merge_approval_json TEXT` — JSON approval context (receipt, verify waiver, `--allow-active-children` override) recorded when `pr.merge` returns `queued`; transferred into the finalization journal by the landing commit (§5.1). The row may also carry a `queued_pr: { url, number }` key: the identity of the PR the queued notice was posted for. Only the queued-notice dedupe (§5.2) reads it; relinking or clearing the PR drops it, and the journal transfer drops it (the journal's `approval_context_json` is the plain approval).

`ab build update` adds (the human-readable output echoes the result as `pr: PR #n [state]` or `pr: cleared`):
- `--pr <url>` (parses `pr_number` when recognizable; sets `pr_state = 'open'` if previously `NULL`)
- `--pr-number <n>` (optional explicit number). Given alone, it keeps the existing `pr_url` when the URL still names this PR: the existing `pr_number` equals `n`, or there is no existing number and the URL names no number (or names `n`). A URL naming a different number, or an existing different `pr_number`, is dropped as stale.
- `--clear-pr` (clears `pr_url`, `pr_number`, `pr_state`, `pr_head_sha`)

### 3.2 Inbound Event Deduplication Table (`forge_events_seen`)
To guarantee Supervisor restarts and repeated polling snapshots never re-post historical PR comments, reviews, or CI transitions:

```sql
CREATE TABLE IF NOT EXISTS forge_events_seen (
    dedupe_key TEXT PRIMARY KEY,
    build_id TEXT NOT NULL REFERENCES builds(id) ON DELETE CASCADE,
    seen_at TEXT NOT NULL
);
```

- Review/comment events key on `review:<pr_number>:<event_id>`.
- CI status transitions key on `ci:<pr_number>:<head_sha>:<state>:<sorted_failed_check_names>`.
- Actionable PR updates (e.g., merge conflict detected, base branch changed) key on `pr:<pr_number>:<change>:<head_sha_or_base>`.

---

## 4. Out-of-Process Stdio NDJSON Forge Adapter Protocol (`crates/ab-forge-protocol`)

External forge adapters use the exact same stdio NDJSON JSON-RPC 2.0 transport and process-hygiene contract as ticket adapters ([`design/tickets.md`](tickets.md) §3):
- Single UTF-8 JSON line per message terminated by `\n` on `stdin`/`stdout`; `stderr` reserved for diagnostics.
- `MAX_NDJSON_LINE_BYTES` (**64 MiB**) cap with oversized-line drain/recovery in watch mode.
- Lenient additive decoding (never `deny_unknown_fields`; omitted optional fields default cleanly).
- Dedicated Unix process group (`process_group(0)`), clean exit on `stdin` EOF, bounded teardown (`watch.stop` + `shutdown` + process-group kill), and full `AB_*` environment stripping.

### 4.1 Handshake (`initialize`)

Core → Adapter:

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "initialize",
  "params": {
    "protocol_version": 1,
    "repo_root": "/path/to/repo",
    "base_branch": "main-v2",
    "config": {
      "merge_policy": "director",
      "poll_interval_seconds": 30,
      "adapter": {
        "repo": "owner/name",
        "merge_method": "auto",
        "auto_merge": false,
        "delete_branch_on_merge": true,
        "ignore_bot_comments": true
      }
    }
  }
}
```

Adapter → Core:

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "result": {
    "protocol_version": 1,
    "name": "github",
    "version": "0.1.0",
    "capabilities": {
      "watch": true,
      "merge": true,
      "validate": true,
      "create_pr": true
    },
    "warnings": []
  }
}
```

Every capability flag decodes as `false` when absent. `create_pr` is **optional** and newer than the others: an adapter that predates it (or omits it) does not support `pr.create`, so hosts must gate `pr.create` on `capabilities.create_pr` and refuse with `-32003` before sending anything (`ForgeAdapterClient::pr_create`). A host that knows nothing of `create_pr` ignores the extra key.

### 4.2 Request / Response RPC Methods (Core → Adapter)

| Method | Params | Result |
|---|---|---|
| `initialize` | `{ protocol_version, repo_root, base_branch, config }` | `{ protocol_version, name, version, capabilities, warnings }` |
| `watch.start` | `{ tracked: TrackedBuild[] }` | `{ watching: true }` |
| `watch.set_tracked` | `{ tracked: TrackedBuild[] }` | `{ tracked_count: u64 }` |
| `watch.stop` | `{}` | `{ watching: false }` |
| `pr.get` | `{ pr_number?, pr_url?, branch?, include_merge_status? }` | `{ pr: WirePullRequest \| null, merge_status?, diagnostics: string[] }` |
| `pr.create` (optional, `capabilities.create_pr`) | `{ head, base, title, body, draft? }` | `{ number, url, head_sha, state, existing }` |
| `pr.merge` | `{ pr_number?, pr_url?, head_sha, method?, auto_merge?, delete_branch? }` | `{ status: "merged" \| "queued" \| "already_merged", head_sha?, merge_commit_sha?, message?, diagnostics: string[] }` |
| `forge.validate` | `{}` | `{ ok: bool, errors: string[], warnings: string[] }` |
| `shutdown` | `{}` | `{ ok: true }` |

**`TrackedBuild` shape:**
```json
{
  "build_id": "bld_...",
  "slug": "add-forge",
  "branch": "ab/add-forge",
  "target_branch": "main-v2",
  "pr_number": 42,
  "pr_url": "https://github.com/owner/repo/pull/42"
}
```

**`WirePullRequest` shape:**
```json
{
  "number": 42,
  "url": "https://github.com/owner/repo/pull/42",
  "title": "Add forge adapter",
  "state": "open",
  "head_branch": "ab/add-forge",
  "base_branch": "main-v2",
  "head_sha": "abc123...",
  "mergeable": true,
  "merged": false,
  "merge_commit_sha": null,
  "updated_at": "2026-12-05T15:00:00Z"
}
```
(`state` is one of `"draft"`, `"open"`, `"merged"`, `"closed"`; `mergeable` is `Option<bool>` since GitHub computes mergeability asynchronously.)

**`pr.create`** opens a pull request for `head -> base`, or reports the one already open:
- `head` is a branch in the configured repository (no `owner:branch` fork heads); `base` is the target branch and is required. `draft` defaults to `false`.
- **Idempotent.** When an open (or draft) PR for the same `head -> base` exists, the result is that PR, unchanged, with `existing: true`. Its title, body and draft state are not updated. Otherwise the result describes the new PR with `existing: false`.
- `state` uses the `WirePullRequest` values (`"open"` or `"draft"` for a fresh PR).

**Standard Error Codes:**
- `-32001`: `not_found` (unknown PR or branch)
- `-32002`: `invalid_input` (malformed PR ref, invalid merge method, or a `pr.create` the forge refused, e.g. an empty field, a fork head, or no commits between `base` and `head`)
- `-32003`: `unsupported_capability` (adapter does not implement requested capability)
- `-32004`: `auth_or_permission` (missing credential, insufficient repo/merge permission)
- `-32005`: `rate_limited` (`data.retry_after_seconds` when known)
- `-32006`: `upstream_error` (transient network / 5xx error)
- `-32007`: `sha_mismatch` (remote PR head SHA does not match the verified `head_sha`; `data.remote_head_sha` carries the remote head when known)
- `-32008`: `not_mergeable` (merge conflict, failing required checks, or missing required reviews)

**Watch session contract.** These guarantees apply to every adapter that implements `watch`:
- `watch.start` replaces any active session. After its response, the previous session emits no further events.
- After the `watch.stop` response, the stopped session emits no further events.
- After a `watch.set_tracked` response, the adapter emits no events for a build that was removed, or whose binding was superseded: a branch change, a different PR, or a PR unlinked. This includes ABA re-additions, such as remove → re-add or PR 1 → PR 2 → PR 1. Edits that only touch `target_branch`, `pr_url` or `slug`, and linking a PR to a build that had none, keep the binding.
- The guarantee covers **events**, not requests. One request per poller that was already admitted before the change may still complete on the wire. Its result is never published.
- **Backpressure limitation:** control requests (`watch.set_tracked`, `watch.stop`, `shutdown`) never wait on HTTP. They can wait on stdout IO, because an event batch is written while the session state is locked. The host must therefore drain the adapter's stdout continuously (the Supervisor does).

### 4.3 Streaming Push Notifications (Adapter → Core)

While watching (`watch.start` active), the adapter pushes factual JSON-RPC notifications (no `id` field) on `stdout`. The Supervisor updates cached Build metadata and routes concise, deduplicated Board messages — **never executing a hardcoded PR workflow state machine**:

- **`event.pr_updated`**: `{ build_id?, branch, pr: WirePullRequest, changes: string[] }`
  - Matches an active Build by `build_id`, `pr.number`, or `branch == build.branch`.
  - Updates `builds.pr_url`, `builds.pr_number`, `builds.pr_state`, and `builds.pr_head_sha` (auto-attaching PRs opened via `gh pr create` even if the agent did not run `ab build update --pr`).
  - Posts a concise notice to `#<slug>` mentioning `@lead:<slug>` only for actionable changes (`merge_conflict_detected`, `base_changed`).
- **`event.ci_status`**: `{ build_id?, branch, pr_number, pr_url, head_sha, state: "pending" | "passed" | "failed", summary, failed_checks: [{ name, url?, conclusion? }] }`
  - Deduplicated via `forge_events_seen`.
  - On `failed`: posts to `#<slug>` mentioning `@lead:<slug>` with the failing check names and URLs so the Lead can spawn `coder` to inspect logs (`gh run view --log-failed`) and fix.
  - On `passed`: posts to `#<slug>` mentioning `@lead:<slug>`; if the build is already `ready_to_merge`, also posts an update to `#merges` (mentioning `@director` so Director can merge under `merge_policy = "director"` or update the Briefing under `merge_policy = "human"`).
  - `pending` updates are not spam-posted on every check start.
- **`event.pr_review`**: `{ build_id?, branch, pr_number, pr_url, event_id, kind: "review" | "comment", state?: "approved" | "changes_requested" | "commented", author, author_is_bot: bool, agent_authored: bool, body_excerpt, url }`
  - Deduplicated by `event_id` via `forge_events_seen`.
  - When `[forge.github].ignore_bot_comments = true` (default) and `author_is_bot == true`, suppressed before waking.
  - `agent_authored: bool` (additive, defaults to `false`) is `true` when the body carries an Autobuild attribution (§7.1). Agent-authored items are always suppressed before waking, regardless of `ignore_bot_comments`, and are still recorded in `forge_events_seen`.
  - Otherwise posts a concise summary (author, review state, excerpt, and URL) to `#<slug>` mentioning `@lead:<slug>`.
- **`event.pr_merged`**: `{ build_id?, branch, target_branch, pr_number, pr_url, merge_commit_sha?, merged_by?, merged_at }`
  - **Deterministic auto-finalization:** Supervisor runs the idempotent `finalize_merged_build` routine (§5.1) so worktree cleanup, lease release, ticket `done` transition, and parent integration bookkeeping happen immediately regardless of who clicked Merge (human, Merge Queue, or CLI).
  - Posts an informational notice to `#merges` and `#<slug>` (e.g., `PR #42 for build <slug> merged on GitHub by @alice (SHA <sha>); worktree and ticket finalized.`) without requiring a mandatory Director cleanup turn. If `<target_branch>` belongs to an active parent Integration Branch, the parent Lead is woken as usual.
- **`event.pr_closed`**: `{ build_id?, branch, pr_number, pr_url, closed_by?, closed_at }`
  - Updates `builds.pr_state = 'closed'` and posts to `#<slug>` mentioning `@lead:<slug>` (and `#merges` if `ready_to_merge`) so agents decide whether to reopen, open a new PR, or abort the build.
  - Also emitted when the adapter's first observation of a tracked PR finds it already closed.
- **`event.diagnostic`**: `{ level: "info" | "warn" | "error", code: string, message: string }`
  - Logged to the supervisor log sink.
  - Operational outage/recovery codes (`upstream_unreachable`, `upstream_recovered`, `auth_error`, `rate_limited`) are deduplicated; persistent outages or auth failures post a concise alert to `#escalations` so Director is aware and can adapt (e.g., landing work locally via `ab merge approve --local` until GitHub recovers).

### 4.4 Process Lifecycle Modes
1. **Daemon watch mode (`ab up` Supervisor):**
   - When `[forge].provider != "local"`, `Supervisor` runs a dedicated background thread supervising the forge adapter: `initialize` → `watch.start` → continuously read notifications and send `watch.set_tracked` whenever the active build set or any active build's `pr_url`/`pr_number` changes.
   - Restarts with exponential backoff (`2s`, `4s`, `8s`, …, capped at `60s`) on unexpected exit; restarts cleanly on `[forge]` hot-reload in `autobuild.toml`; shuts down via bounded `watch.stop` + `shutdown` + process-group kill (never delaying `ab up` exit).
2. **Short-lived CLI mode (`ab merge approve`, `ab merge complete`, `ab doctor`):**
   - Spawns `initialize` → single RPC (`pr.get`, `pr.create`, `pr.merge`, or `forge.validate`) → `shutdown` with a bounded timeout (§4.5).
   - `ForgeAdapterClient::capabilities()` runs a handshake-only session, so a caller can check `create_pr` before doing work that needs `pr.create`.

### 4.5 Timeouts
- **Short-lived sessions** (`pr.get`, `pr.create`, `forge.validate`, and the `initialize` handshake of every session): one shared **30s** deadline (`DEFAULT_RPC_TIMEOUT`). It starts once the adapter is spawned and its session I/O is set up, and covers `initialize` **and** the operation. Each RPC does not get a fresh 30s.
- **`pr.create`** uses that shared 30s deadline. A timeout is safe to retry: the call is idempotent for an open `head -> base` PR, so a retry after a create that landed reports it with `existing: true`.
- **`pr.merge`** is the exception. `initialize` stays within the 30s session deadline. The `pr.merge` RPC then gets its own deadline, `PR_MERGE_TIMEOUT` = **420s** (`ab-forge-protocol`), taken when the merge call starts. That one deadline covers serializing and writing the request as well as waiting for the response.
  - **Contract:** an adapter must answer or fail `pr.merge` within 420s.
  - **Budget derivation (`ab-forge-github`):** the longest `pr.merge` path is 6 GitHub API calls (`MAX_PR_MERGE_API_CALLS`, §6.3). 6 × the 60s per-request timeout (§6.1) + 60s for spawn, auth and slack = 420s. This is a chosen budget, not a proven bound. It excludes the one 401 refresh-and-resend each call may make, and the `gh auth token` refresh subprocess, which has no timeout of its own. If the adapter answers late anyway, the host reports that the merge *may have landed* (§5.2).
- **`watch.set_tracked`** acknowledgement: 10s (§5.1.8).
- **Teardown:** a 2s `shutdown` grace after a successful session, 250ms after a failed one, then a process-group kill and bounded helper-thread joins. These are unchanged by the `pr.merge` bound.

---

## 5. Consistent Landing Surface, Auto-Finalization & Remote Ref Sync

### 5.1 Shared Durable Finalization (`finalize_merged_build`)
Local merges, immediate `pr.merge` landings, `event.pr_merged` auto-finalizations, and `ab merge complete` all share one durable, resumable finalization path (`src/finalize/`):

`finalize_merged_build` = **commit** (one atomic Board transaction) + **executor** (`run_finalization`) over a durable journal row.

#### 5.1.1 Commit and journal
One `BEGIN IMMEDIATE` transaction does all of the following:
- CAS-marks the Build `merged` (`status NOT IN ('merged','aborted')` picks exactly one committer when a CLI and an event race);
- records `merge_approved_by/sha/at` with `COALESCE`, so a queued approver and its verified SHA survive `event.pr_merged`. External merges record `forge:<merged_by|external>` only when no approver was recorded;
- sets `pr_state = 'merged'` only when the landing went through the forge (PR-backed: `forge_merge`, `forge_event`, or `merge_complete` with a PR or without `--force`). A `local_merge` leaves the cached PR state untouched, so a `--local` landing on a PR-linked build keeps e.g. `open`; the journal's `source = local_merge` is the authoritative record. `ab status` renders such a row as `PR #n open; landed locally`, and `ab build show` prints a journal-derived `landing:` line (`local merge (PR not merged on the forge)` or `forge (<source>)`). Limitations: builds landed locally before this rule keep `merged` (no backfill), and a relink or observation after finalization can mislead the `ab status` heuristic; the `landing:` line is authoritative;
- releases `ticket:<id>` and `merge:<target_branch>`;
- drains pending work: queued specialist jobs are cancelled, `lead:<slug>` wakes (including running-unstamped ones) are retired, and build timers are cancelled;
- inserts the `build_finalizations` journal row.

The journal row records the **durable inputs**, so a resumed executor never re-derives them from mutable state:
- `source` (`local_merge` | `forge_merge` | `forge_event` | `merge_complete`), `actor`, `target_branch`, `parent_build_id`, `pr_number`, `merged_by`;
- `merged_sha` + `sha_kind` (below);
- `approval_context_json` (the approval that authorized the landing);
- `owed_intake_json` (tickets whose `#intake` announcement this landing owes).

It also holds one `*_state` column per post-commit step (`pending` → `done` | `skipped` | `failed`), plus `cleanup_result`, `parent_result`, `ticket_attempts`, `next_attempt_at`, `last_error` and `completed_at`. Builds merged before the table existed have no row and count as completely finalized.

**`merged_sha` / `sha_kind` (A5):**

| `sha_kind` | When | `builds.head_sha` overwritten? |
| :--- | :--- | :--- |
| `local_merge_commit` | Local Git merge | Yes |
| `forge_merge_commit` | Forge reported `merge_commit_sha` | Yes |
| `pr_head_fallback` | No merge commit; `pr_head_sha` or verified HEAD used | No |
| `build_head_fallback` | Only the build's recorded `head_sha` is known | No |
| `forced` | `merge complete --force` with nothing known (`merged_sha = NULL`) | No |

Notices for the fallback kinds say "landed (head `<sha10>`; the forge did not report a merge commit, so a squash/rebase landing SHA may differ)". Certainty is never invented.

#### 5.1.2 Steps
After the commit, the executor runs each owed step **once**, in order. Each step is idempotent, and its Board side is a compare-and-set on its `*_state` column inside the same guarded, claim-checked transaction as any message it posts. So posts are exactly-once, and a crash leaves either nothing (rollback) or a resumable row.

1. **`cleanup`:** removes the build's recorded worktree (runtime.md §3) and local `ab/<slug>`, gated by the fail-closed cleanup gate (§5.1.4). Missing targets are tolerated. Git errors are recorded in `cleanup_result` as warnings; they never roll back `merged`.
2. **`ticket`:** marks the linked ticket `done`, via the local Board or the external ticket adapter ([`design/tickets.md`](tickets.md) §4.2).
   - Adapter failures retry up to 3 attempts with `30s·2^(n-1)` backoff (`next_attempt_at`), then mark the step `failed` with a notice. They never roll back the landing.
   - CLI runs exhaust the remaining attempts inline.
   - On adapter success, the response is converted to a mirrored ticket projection **before** publication, then the `ticket_state` CAS and the projection are written in the **same** guarded, claim-checked transaction. The projection is freshness-checked (`updated_at` not strictly older than the stored row), so a delayed response never overwrites a newer ticket-watch projection; a fenced or crashed executor publishes neither.
3. **`refresh`:** best-effort local target ref refresh (§5.4 machinery, `RefreshOnly`) for remote landings on a remote-tracked target. Any ref move happens only after a guarded authorization tx (§5.1.5).
4. **`parent`:** A6 parent integration sync (§5.1.6) when the target is an active parent Integration Branch.
5. **`intake`:** announces each owed ticket that is still eligible against the **current** row and config. Once-only comes from the CAS.
6. **`notices`:** posts confirmation to `#merges` and `#<slug>`, rendering the actual `cleanup_result` (removed, or finished with warnings). If cleanup was deferred, the notice says so and names the turns. A follow-up notice is posted when deferred cleanup completes.

When every step is settled, `completed_at` is set. A duplicate trigger on a **complete** (or absent) journal is a silent no-op (`already_finalized`). On an **incomplete** journal it resumes the executor, so a duplicate never suppresses pending effects (A4).

#### 5.1.3 Executors, claims, and recovery
- **Per-run claim:** an executor first takes the `finalize:<slug>` claim lease (TTL 120s, renewed by every step tx) under a per-run token:
  - `finalize|<supervisor-holder>|<nonce>` for the Supervisor finalizer;
  - `finalize-cli|<pid>|<nonce>` for CLI processes.

  A second executor finds the claim held and reports the finalization as in progress.
- **Event path and claim contention:** `event.pr_merged` does not execute inline. It commits the landing and nudges the Supervisor finalizer, which claims `finalize:<slug>` in a separate transaction. A concurrent `ab merge complete` therefore races the finalizer for the claim, and the first to claim runs every step:
  - a losing CLI fails with "finalization of `<slug>` is in progress" before running any post-merge steps, even when its own commit landed the build;
  - a losing finalizer stays silent and retries on its next pass.

  A successful `ab merge complete` may report `already_finalized` even though its own commit landed the build (another executor finished every step first). It may also report `resumed` and `already_finalized` together (the journal completed between its commit check and its executor read).
- **Interruption:** on `stop` (shutdown, adapter reload) or loss of the claim or Supervisor ownership, a step returns `Interrupted`. It stays `pending` and is not counted as a failure.
- **Recovery:** every incomplete row is resumed by:
  - Supervisor startup reconciliation (after R1/R2, synchronously, and shutdown-aware);
  - the Supervisor **finalizer thread** (1s poll; honours `next_attempt_at` backoff);
  - any CLI retry (`ab merge complete`, `ab merge approve` on a merged build) or a duplicate `event.pr_merged`.
- **Ownership-guarded writes (B3):** every Supervisor-originated forge-routing or finalization write verifies the Supervisor holder **inside** its transaction (each fence tx stamps its time only after taking the SQLite write lock, so claim and lease expiry are judged at the moment the fence runs). A fenced Supervisor writes nothing. Destructive Git runs only after a guarded authorization tx that also renews the claim.
  - **Residual window:** between the authorization tx and the Git child for the merged build's own worktree and branch. It is harmless: the build is merged, launches are refused (`BuildFinished`), and the effects are idempotent.
  - Parent writes are fenced differently (§5.1.6).

#### 5.1.4 Fail-closed cleanup gate (A2, B2)
Cleanup never removes a worktree an open turn might still be writing into:

| Executor | Open turn rows for the build | Action |
| :--- | :--- | :--- |
| Any | None | Cleanup runs (after a guarded tx that sees zero open rows) |
| CLI (`CliGate`) | Any (active, held, or unowned) | Defer; the notice names the turns; the Supervisor finalizer resumes |
| Supervisor | Ours, registered worker | Cancel (`build-merged` cause, bounded TERM→KILL grace); defer this pass |
| Supervisor | Ours, launch committed but worker not registered | `WorkerRegistry::preempt` tombstone (bounded, never evicted); defer |
| Supervisor | Held for reconciliation, or another holder / unowned | Left to reconciliation; defer |

Termination is asynchronous: the tick, the forge loop and shutdown never wait on it. The launch tx refuses merged and aborted builds (`BuildFinished`), which closes the dispatch race. `merge complete` and `event.pr_merged` never refuse because of held turns; they defer cleanup instead (A12).

#### 5.1.5 Destructive Git authorization
Every ref- or worktree-moving Git operation in a step (`cleanup`, `refresh`, `parent`) first fires `BeforeDestructiveGit(<step>)` and commits a guarded authorization tx (Supervisor holder + claim). If authorization fails, the step is `Interrupted`; it never proceeds on stale ownership.

#### 5.1.6 Parent integration sync (A6, R3-3, R4-1, R4-2)
When a remote PR landing targets an active parent Integration Branch (`ab/<parent>`), the `parent` step fast-forwards the parent's local worktree to the landed remote branch, but only when that is provably safe:

1. **Fetch** `origin/<parent-branch>` (bounded Git, §5.1.7).
2. **Fence tx A:** checks the claim and that no held parent turn exists, then acquires `worktree-write:<parent>` under the per-run holder `finalize-parent|<token>` (TTL 120s).
3. **Worktree `flock`:** takes `.autobuild/locks/worktree-<parent>.lock` (`flock(LOCK_EX|LOCK_NB)`).
   - If it is held, the step releases the lease and retries in 5s.
   - A lock held for longer than 120s produces one deduplicated `@director` notice in `#escalations` naming the recorded holder. Autobuild never signals that pid itself.
4. **Checks:** the parent worktree must be clean (otherwise `dirty`) and fast-forwardable (otherwise `diverged`).
5. **Fence tx B:** renews the lease, then runs a bounded `git merge --ff-only` with hooks, auto-gc, maintenance and fsmonitor disabled. The `flock` fd is **inherited by the Git child**, and the executor closes its own copy after spawn (a hand-off). Then HEAD is read and verified. (The local merge into a parent instead *shares* the lock and keeps hooks enabled; see below.)
6. **Publish**, in one fence tx:
   - **P-held:** used for `synced`, and for `dirty`, `diverged` and `git_failed`, which are reached after the lease was acquired. It re-verifies the Supervisor holder, the claim and the parent lease, records the result, and deletes the lease (holder-checked) in the same tx.
   - **P-free:** used for `busy`, `held`, `fetch_failed`, `missing_remote` and `unsupported`, which are reached before acquisition. It verifies only the Supervisor holder and the claim, and never touches another holder's parent lease.
   - On ownership loss it publishes nothing and the step stays pending.

**Outcomes:**
- **`synced`:** the parent `head_sha` is set to the verified local HEAD, verification is invalidated, and `@lead:<parent>` is woken with "Child build … merged into `<branch>` at `<sha>` (parent worktree fast-forwarded)."
- **Any skip:** verification is still invalidated, and the parent Lead is woken with the skip reason plus "Run `git pull --ff-only origin <branch>` in the parent worktree, then re-run `ab verify`." The parent `head_sha` is **not** touched, and nothing claims that the remote SHA is the local HEAD.
- Non-Unix hosts take the P-free `unsupported` path.

**The worktree `flock` (R4-2)** is the kernel-level exclusion between the parent sync's Git child and every other parent-worktree writer:
- the Supervisor takes it at write-specialist launch ([runtime.md](runtime.md) §2), holding it only across the launch tx;
- the local merge CLI takes it while merging into a parent and **shares** it with every Git child of that merge (T-72): each child inherits the fd (in the child only, own process group, no parent-death signal, the lock's diagnostics name the child while it runs) while the CLI keeps its own fd between children.

Because the Git child inherits the lock, a Git child that outlives a SIGKILLed or SIGSTOPped executor (the finalizer, or the local merge CLI) still excludes writers until it exits. The lock never depends on executor liveness or a TTL. `WorktreeLock` drop closes the fd and never calls `LOCK_UN`, and the lock file is never unlinked. Pid, pgid and start time are written to the lock file only as diagnostics; contention is decided by `flock` alone.

**Fork-window grace (T-76).** Between a sibling thread's `fork` and its child's `exec`, the child briefly holds a copy of every fd of the process, including a `WorktreeLock` that process just dropped. Until the child execs, the old open file description keeps the `flock`, so the process can be refused by its own released lock:
- the finalizer (step 3) and the local merge retry `flock` on the **same** freshly opened descriptor for a ~100ms grace (`FORK_WINDOW_GRACE`) before treating it as contention;
- Supervisor admission is single-attempt (no grace, no sleep in the tick). A refused job stays queued for the next tick, and admission escalates only after refusals in two different ticks with no successful acquisition in between.

Contention is still decided by `flock` alone: there is no `LOCK_UN`, no unlink or reopen during the grace, and no diagnostic-based authorization.

**Documented limits:**
- The fork-window grace is a mitigation, not a guarantee. A child descheduled between `fork` and `exec` for longer than the grace still causes a spurious refusal:
  - the finalizer retries in 5s, and if the previous holder's diagnostic `started_at` is older than the threshold it can post a false (deduplicated) stale-lock notice;
  - the local merge fails that call with an error (it does not escalate);
  - Supervisor admission can still escalate falsely if such a child spans two ticks.
- A descendant of the Git child that closes its inherited fds and outlives Git is not excluded. For the parent ff, disabling hooks, auto-gc, maintenance and fsmonitor removes the known sources of such descendants. The local merge disables auto-gc, maintenance and fsmonitor but deliberately keeps the repository's hooks (it is the user's own landing merge), so a hook descendant that closes its fds or `setsid`s away is the documented residual there.
- **Local merge CLI killed mid-merge:** its in-flight Git child keeps the lock until it exits. The orphaned child's stdout/stderr pipes have lost their reader, so a later write can kill it with SIGPIPE; exclusion still lasts exactly until it exits, Git's own `index.lock` protects integrity, and a later `ab merge approve` either re-merges ("Already up to date") or refuses on the in-progress or dirty state it finds.
- **Local merge diagnostics after a descendant escapes:** a hook descendant that keeps the fd outlives the Git child that spawned it; when that child is reaped the diagnostics name the CLI again (`merge-local`, CLI pid), and after the CLI exits they name a dead pid while the lock stays held. Refusal messages cannot identify such a descendant, and stale-lock escalation only posts a notice naming the recorded holder; it never signals anything.
- The lock serializes Autobuild writers only; it does not stop a human editing the worktree. It makes no claim of process-tree-wide exclusion.

#### 5.1.7 Bounded Git
**Every** Git child the finalizer runs, including local probes, goes through `run_git_bounded` (or `run_bounded` for the lock-inheriting parent ff): cleanup's `worktree remove` / `worktree prune` / `show-ref` / `branch -D`, the refresh step's branch/worktree/cleanliness probes and ref update, the parent step's `rev-parse`, cleanliness probe, `merge-base`, ff and HEAD read, and the `core.sshCommand` probe that builds each command's environment:
- its own process group, with a non-interactive environment: `GIT_TERMINAL_PROMPT=0`, a `/bin/false` askpass, `credential.interactive=never`, and `ssh -o BatchMode=yes` unless the user configured an SSH command (that `git config` probe is itself bounded to 5s and stop-aware);
- a hard timeout (10s for local probes, 20s for fetch, 30s for the parent ff, 60s for each cleanup operation) and stop-awareness, with group TERM, then KILL after 1s, then reap, so hooks, filters and other descendants die with the Git child;
- capture of the head and tail of each stream, capped at 64 KiB (8 MiB for `worktree list`);
- drain joins bounded to 1s.

Hook and fsmonitor policy: the parent ff and the target refresh's worktree ff run with `QUIET_GIT_CONFIG` (hooks, auto-gc, maintenance and fsmonitor disabled). Read-only cleanliness probes and `worktree remove` disable fsmonitor. Cleanup's `branch -D` keeps the repository's `reference-transaction` hook (it observes a real ref deletion) but bounded: a hung hook is killed with its group. The local merge into a parent (below) deliberately keeps the repository's hooks and disables only auto-gc, maintenance and fsmonitor.

**Local merge into an active parent (T-72).** Every Git child of `merge_branch_locally_with_lock` (`show-ref`, `rev-parse`, `status`, `worktree list`/`prune`/`add`/`remove`, `merge`, `merge --abort`) runs through `run_bounded_sharing_lock`, the share-mode sibling of the parent ff's hand-off:
- a probe-free command (`git -c gc.auto=0 -c maintenance.auto=false -c core.fsmonitor=false …`, the user's environment, no `core.sshCommand` probe: local operations need no SSH setup), so no hidden Git child runs outside the lock;
- the child inherits the lock fd in the child only, gets its own process group and no parent-death signal; the CLI keeps its fd, and after each reap the diagnostics name the CLI again;
- **locked-path limits:** 10s for probes and 10 minutes for `merge`, `merge --abort`, `worktree add` and `worktree remove` (room for the repository's hooks), with the usual group TERM→KILL on timeout; stdout is captured **completely** up to 64 MiB and parsed losslessly (`status -z` path bytes included). Output beyond the cap is an explicit "refusing to parse truncated output" error, never a parse of a prefix. Output counts as complete only when the stdout drain reached a clean EOF: a read error, or a pipe still held open (e.g. by a detached descendant that escaped the group kill) when the bounded 1s drain join after the reap expires, is an explicit "refusing to parse incomplete output" error, independent of the size cap;
- probe outcomes are decided in order: stopped, then timed out, then stdout overflow or incomplete capture, and only then the exit code. A killed probe is never read as "missing", "not checked out" or "clean". An undecidable in-progress-operation probe (`MERGE_HEAD`/`REBASE_HEAD`/… with an exit other than 0/1) refuses the merge on both the locked and lock-free paths, and the locked branch-routing probe refuses on any failure rather than misrouting.

An overflow, incomplete capture or timeout in a **preflight** probe (`show-ref`, `rev-parse`, `worktree list`, `status`, before `git merge` runs) refuses the merge and changes nothing. One detected after `git merge` has started (the merge itself, the post-merge HEAD read, or the abort path's checks) reports an error and does not promise rollback: the message states whether the worktree was verified clean at the pre-merge HEAD, and recovery is the existing in-progress/dirty-state refusal plus an `ab merge approve` retry. The lock-free local merge (a target that is not an active parent, or non-Unix) is unchanged: unbounded `git` children with no timeout or capture cap.

Cancellation is never folded into an outcome:
- A stop requested before a child is spawned spawns nothing and reports `stopped`. A stop observed while a child runs kills its group and reports `stopped`.
- Every probe surfaces `stopped` as the typed `GitStopped` (or a `Stopped` fetch outcome). The `core.sshCommand` probe is the one exception: a stopped probe reads as "not configured", which is harmless because the command it prepares is then never spawned. This covers `rev-parse`, `merge-base --is-ancestor`, `status`, `show-ref`, `worktree list`/`prune`, `update-ref` and the ff. A stopped probe is never read as "unresolvable", "not an ancestor" (→ diverged), "dirty" or "not checked out". `sync_target_from_origin` returns `GitStopped` for a stop seen by any of its children.
- On top of that, each Git-running step checks the stop flag again just before its terminal publish, so a stop that a fast child raced past still cannot settle the step:
  - cleanup after each operation;
  - refresh after the sync and once more before its CAS;
  - parent sync after its probes and ff, for every `Synced`/`Skipped` result.
- An interrupted step is `Interrupted` and stays `pending`. That counts as no failure and writes no `cleanup_result`, no `last_error`, no wake and no CAS. Parent sync releases only its own lease. The next executor re-runs the step: cleanup and refresh are idempotent, and parent sync re-fetches and re-reads HEAD, so a completed ff becomes a no-op.

A timeout or an undecidable probe (a timeout, or an exit code other than 0/1 from `merge-base --is-ancestor`) is an ordinary Git failure: a cleanup warning, a refresh "could not compare" warning, or a parent `git_failed` skip. It is never reported as `diverged`.

#### 5.1.8 Forge-sourced text, outage alerts, and the tracked set
- **`ForgeText` (A8):** every forge-sourced string interpolated into a Board post goes through the `ForgeText` newtype, which neutralizes `@` so it can never parse as a mention or enqueue a wake. This covers titles, logins, check names, URLs, excerpts, `changes`, diagnostic codes and messages, and adapter error text. Excerpts are capped at 500 chars and check lists at 10. Only core-literal mentions remain.
- **Outage alerts (A7):** there are three independent in-memory episodes: `unreachable`, `rate_limited` and `auth`. Each alerts `#escalations` once per episode, so an ongoing outage cannot mask a new auth failure. `upstream_recovered` closes all open episodes and posts one recovery note naming them. A restart may re-alert once per condition.
- **Tracked set (B4):** the tracked set is every build that is neither merged nor aborted. Builds without a linked PR are included so the adapter can discover their PR by branch. The Supervisor polls this set and sends `watch.set_tracked`. That request is id-correlated and must be acknowledged within 10s. On failure or timeout the watch is restarted with the full set, and the applied set changes only on an acknowledged call. Three consecutive failures produce one `#escalations` notice.
- **Event semantics:**
  - `event.pr_updated` with `state = merged` only caches state; only `event.pr_merged` finalizes (A3).
  - Unmatched events, and events for aborted builds, are logged (deduplicated) and dropped (A4).
  - Forge-event posts are authored by `system`. **Informational finalization notices** (the `#merges` / `#<slug>` landing confirmations and deferred-cleanup follow-ups) suppress Lead and Director wakes. **Actionable** forge posts (CI failures, review requests and comments, closed PRs, and diagnostics/outage alerts) are ordinary posts: their core-literal `@lead:<slug>` / `@director` mentions wake the addressed role as usual.

### 5.2 `ab merge approve <slug>`
```text
ab merge approve <slug> [--local] [--waive-verify <reason>] [--allow-active-children] [--method <merge|squash|rebase>] [--auto]
```
Always enforces Director/User identity, no held orphaned turns, active-children guard (unless `--allow-active-children`), clean worktree + passing `VerifyReceipt` matching `HEAD` (unless `--waive-verify`), and `merge:<target_branch>` lease:

- **Local merge path** — selected when `[forge].provider == "local"`, OR `--local` is passed (e.g., GitHub outage fallback), OR the build has no linked PR (`pr_url` and `pr_number` are both `NULL`, e.g., an integration-branch child merging locally into `ab/<parent>`):
  - Executes the existing local Git worktree merge ([`design/runtime.md`](runtime.md) §3) and `finalize_merged_build`.
- **Forge PR merge path** — selected when `[forge].provider != "local"`, the build has a linked PR, and `--local` is not set:
  - Calls `pr.merge` on the forge adapter passing the verified local `HEAD` SHA as `head_sha`, plus resolved `method`, `auto_merge`, and `delete_branch`.
  - If the remote PR head does not match `head_sha` (`-32007` `sha_mismatch`), fails cleanly with an actionable error telling the caller to push the verified commit (or re-verify after pulling remote changes). The error names the remote head from `data.remote_head_sha`, else the cached `pr_head_sha` (`head <sha7> (last observed)`), else `head unknown`; only ASCII-hex values of 7–64 characters are used. It ends with `Adapter: <message>`, the adapter's own message (mentions neutralized, bounded to 300 characters).
  - If `pr.merge` returns `merged` or `already_merged`: runs `finalize_merged_build` immediately. For `already_merged`, the reported head must match the approved revision. If omitted, the host confirms the merged PR, branches and revision through `pr.get`. Unknown or different heads refuse approval. Signed legacy queues may retain an explicit verification waiver without a receipt or recorded tree when the PR and approved head match.
  - If `pr.merge` returns `queued` (GitHub auto-merge / Merge Queue): records `merge_approved_by`, `merge_approved_sha`, `merge_approved_at` and the full approval context (`builds.merge_approval_json`: receipt id, verify waiver and waiver actor, `--allow-active-children` actor and remaining children), sets stage `merging`, releases `merge:<target_branch>`, and posts to `#merges`; finalization runs automatically when `event.pr_merged` arrives. The finalization commit that lands the build (event or `ab merge complete`) moves the queued approval context into the journal's `approval_context_json` in the same transaction, so the once-only `#merges`/build notices carry the waiver and active-children suffixes of the approval that actually authorized the auto-merge.
    - **Requested-PR identity.** The PR identity (`pr_url`, `pr_number`) is captured from the same snapshot that builds `PrMergeParams`. No Board transaction is held across the RPC. The queued result is recorded in one `BEGIN IMMEDIATE` transaction that first compares that identity with the current row: every field the request named must still be present and equal (the row may have *gained* a field, e.g. a number completing a URL-only link). If the build was relinked or cleared while `pr.merge` was in flight, nothing is written (no approval, stage, marker or notice) and `approve` fails with an error naming the requested PR and telling the operator to disable auto-merge on it if needed and re-approve the currently linked PR. A best-effort copy of that error is posted to `#merges` and `#<slug>` with the usual actor-based wake routing; the CLI error is authoritative.
    - **Dedupe.** A repeat approval of the same PR at the same verified SHA while still `merging` (and not `closed`) re-calls `pr.merge` and re-records the approval (latest wins) but posts no new notice; the response keeps `outcome = queued` with a warning. Relinking or clearing the PR, a new SHA, or a closed PR re-arms it. Legacy or unparsable approval JSON counts as not queued (the notice is posted).
    - **Delivery limits.** The queued marker and both notices commit in one Board transaction, so they land together or not at all; any notice insert error rolls the whole record back. This is not end-to-end exactly-once: a crash or error between the forge accepting `pr.merge` and that commit leaves the forge queued with nothing recorded on the Board. The next `approve` re-calls `pr.merge` (idempotent on the forge) and posts the notice only if it still returns `queued`; if the PR landed meanwhile it finalizes (`merged` / `already_merged`) instead. A notice whose channel does not exist is deliberately skipped.
  - **Timeout during `pr.merge`.** A write or response timeout of the `pr.merge` RPC itself (§4.5) is ambiguous: the adapter may have read the request and merged even if the host never saw an answer, including when the request write timed out (the host waits on its writer thread's acknowledgement, not on proof of delivery). `approve` therefore refuses with a "the merge may have landed on the forge" error, and does **not** suggest `--local`:
    - This attempt does not finalize the build or change its stage. A concurrent `event.pr_merged` may already have. `merge:<target_branch>` is released. There is no journal and no queued record, and the worktree, branch and ticket are intact.
    - **Recovery:** if the PR merged, `event.pr_merged` finalizes the build while `ab up` runs, or `ab merge complete <slug>` confirms through `pr.get` and finalizes it. Re-running `ab merge approve <slug>` is also safe, since the adapter reports `already_merged`. Do not land the build locally until the PR is confirmed unmerged on the forge.
    - An `initialize` timeout (where `pr.merge` was never sent) and other failures, including an adapter EOF or crash mid-`pr.merge`, keep the generic "use `--local` during a forge outage" message for now.
    - The forge path's `merge:<target_branch>` lease TTL is the `pr.merge` bound + 300s (720s), so another build does not treat a live merge's lease as expired mid-RPC. This is not strict fencing: the same holder renews it, and `event.pr_merged` finalization can release it while the RPC is still outstanding. The local merge path keeps its 300s TTL.
  - Any other status (an unrecognized value, or a response with `status` omitted) **fails closed**: nothing is finalized, the build stays active with its ticket, worktree and branch intact, `merge:<target_branch>` is released, and the CLI returns a protocol error telling the operator to check the PR and use `ab merge complete` once it has landed. Only an explicit `merged` / `already_merged` confirms a landing.

Additional rules:
- **Held-turn guard (A12):** `merge_preflight` refuses when a turn on the build is held for reconciliation. It also refuses when the target is an active parent's branch and that parent has a held turn, since the local merge or the A6 sync writes the parent.
- **`--method` / `--auto` on the local path (A10):** `--local` combined with either flag is a CLI conflict. When the local path is chosen implicitly (local provider, or no linked PR), the flags are ignored with a warning.
- **Already merged:** on a build that is already `merged`, `approve` resumes an incomplete journal (`outcome = already_merged`, `resumed = true`) or reports the completed one as a successful no-op (exit 0, `outcome = already_merged`, `resumed = false`, SHA, kind and path from the journal; a pre-journal row reports `merged_sha: null`). The no-op posts nothing, takes no lease and runs no finalization. The Director/User check still applies. It never merges twice.
- **JSON response (A9):** `merged_sha` is `null` for `queued` and for a forge landing with no known SHA. The response also carries `outcome` (`merged` | `queued` | `already_merged`), `path` (`local` | `forge`), `pr_number`, `merged_sha_kind`, `cleanup_deferred`, `resumed` and `warnings`.
- **Local merge into a parent:** the local merge path takes the parent's `worktree-write:<parent>` lease and then the parent worktree `flock` (Unix). If the lock is held, it releases both the `merge:` and the parent lease and fails with an error naming the lock holder. Every Git child of the merge shares the lock (§5.1.6, §5.1.7), so a CLI killed mid-merge keeps parent writers out until its Git child exits. The merge itself then delegates to `finalize_merged_build` ([runtime.md](runtime.md) §3).

### 5.3 `ab merge complete <slug> [--force]`
Manual Director/User fallback for a PR that merged externally while `ab up` was offline (or after a direct `gh pr merge`):
- Queries `pr.get` on the forge adapter to confirm the PR is `merged` (unless `--force` is passed for offline/manual reconciliation).
- Runs `finalize_merged_build` and posts confirmation to `#merges` and `#<slug>`.
- Never refuses because of held or active turns; it defers cleanup instead (§5.1.4).
- On an already-merged build with an incomplete journal, it **resumes** the executor (`resumed = true`). On a complete journal it is a no-op that reports `already_merged`. If another executor holds the `finalize:<slug>` claim, it fails with "finalization of `<slug>` is in progress".

### 5.4 Best-Effort Remote Target Sync on `ab build start`
When `[forge].provider != "local"` and `<target_branch>` is not an active local integration branch (`ab/<parent>`):
- `ab build start` performs a bounded, best-effort `git fetch origin <target_branch>`.
- If `origin/<target_branch>` is strictly ahead of local `<target_branch>` (fast-forwardable), the new worktree roots from `origin/<target_branch>` (and local `<target_branch>` is fast-forwarded if not checked out dirty).
- If `origin` is unreachable (offline / GitHub outage) or `<target_branch>` does not exist on `origin`, `ab build start` records a non-fatal warning and roots cleanly from local `<target_branch>`. The fetch failure cause is git's `fatal:`/`error:` lines (at most 3, falling back to the last stderr line), with URL credentials redacted, then bounded to 300 chars, and mentions neutralized.
- Implementation details:
  - The fetch is bounded (§5.1.7, 20s) and writes only `refs/remotes/origin/<target_branch>`.
  - When `origin` is strictly ahead, a target that is not checked out is fast-forwarded with a CAS `update-ref`, and a clean checked-out target uses `merge --ff-only`. A dirty checkout is left behind, with a warning, and the worktree still roots from `origin/<target_branch>`.
  - A locally-ahead target roots from local silently. A diverged target roots from local, with a warning.
- Warnings are printed to stderr by `ab build start` and quoted in the build kickoff as `> **Warning:**`.
- The finalizer `refresh` step (§5.1.2) reuses the same machinery in refresh-only mode, gated by destructive-Git authorization.

---

### 5.5 Finalization Test Hooks (debug builds only)
Release builds ignore these. They exist so subprocess tests can crash or pause the executor at a named `FinalizePoint` (`before_commit`, `after_commit`, `before_<step>`, `after_<step>`, `before_destructive_git_<step>`, `parent_after_git`, `before_parent_publish_<variant>`, `before_ticket_publish`):
- `AB_TEST_FINALIZE_ABORT_AT=<point>` kills the process with SIGKILL at `<point>` (no unwinding, destructors, atexit handlers or clean SQLite close).
- `AB_TEST_FINALIZE_PAUSE_AT=<point>:<dir>` writes `<dir>/<pid>.paused` and waits for `<dir>/release`.
- **Rule:** test-induced crashes must use SIGKILL, never abort/SIGABRT/SIGSEGV (those dump core and trigger desktop crash reporters).

## 6. First-Party GitHub Forge Adapter (`ab-forge-github`) & Shared `crates/ab-github`

### 6.1 Shared Internal Workspace Library (`crates/ab-github`)
`ab-tickets-github` ([`design/tickets.md`](tickets.md) §5) and `ab-forge-github` remain **two independent companion binaries** (so `[tickets]` and `[forge]` stay completely decoupled), while sharing one internal workspace library crate **`crates/ab-github`** (never linked into core `ab`):
- Repository resolution (`[...].repo` override or `git remote get-url origin` HTTPS/SSH parsing).
- Credential precedence: `GITHUB_TOKEN` → `GH_TOKEN` → lazy `gh auth token` (60s miss TTL, single refresh retry on `401 Unauthorized`).
- `GitHubTransport` trait (REST `2022-11-28` + GraphQL, `If-None-Match` / `304 Not Modified`, `Link` pagination, typed `GitHubApiError`) with production HTTP client and in-memory fake transport for fast offline tests.
- Primary (`X-RateLimit-Remaining`, `X-RateLimit-Reset`) and secondary (`Retry-After`, 403/429 secondary limit bodies) rate-limit cooldown tracking.

Implementation notes (`crates/ab-github`):
- **Workspace placement:** listed in the root `members` and `default-members` (so root `cargo fmt`/`clippy`/`test` cover it) but absent from every core `autobuild` dependency table; `tests/workspace_boundaries.rs` enforces this.
- **HTTP stack:** blocking, synchronous `ureq` 3 over rustls with the *ring* crypto provider and compiled-in webpki roots. There is no OpenSSL, `native-tls` or aws-lc, so static musl and macOS builds need no cmake. The transport honors `HTTPS_PROXY`/`NO_PROXY`, never follows redirects (so a token is never forwarded), and uses a 10s connect timeout, a 60s overall timeout and a 32 MiB body cap. The client API is `Send + Sync` with no async runtime.
- **API base override:** `AB_GITHUB_API_BASE` (tests and mock servers only) must be `https://host[:port]`, or `http://` to a loopback host (`127.0.0.1`, `localhost`, `[::1]`). It may not carry userinfo, a path, a query or a fragment. Absolute request and `Link` URLs must share its scheme, host and port, otherwise they are refused before sending. Only github.com is supported; GitHub Enterprise hosts and path-prefixed API bases are rejected (`[OPEN]` future work).
- **Credentials:** `GITHUB_TOKEN` and `GH_TOKEN` are re-read on every call, and empty values are ignored. `gh auth token` runs single-flight: concurrent callers share one exec, and a failed lookup is suppressed for 60s, measured from when it completed.
  - "Single refresh retry" means at most one forced `gh auth token` re-exec per stale credential generation and at most one resend per request.
  - A 401 for an older generation reuses the newer published credential instead of re-executing `gh`.
  - If the forced refresh returns the identical token, the resend is skipped, since it would certainly 401 again.
  - Env-sourced credentials are never refreshed.
- **Sanitization guarantee:** public `ab-github` errors and diagnostics never contain subprocess output, override or remote-URL text (only a validated host), `io::Error` messages, or any known credential.
  - The known credentials are the request's token(s), both env tokens, and the last four gh-issued tokens.
  - Upstream free text is scrubbed of known credentials (ASCII case-insensitive), GitHub token shapes and URL userinfo, and only then truncated.
  - Typed fields that pass an allowlist (request ID, rate-limit resource, GraphQL error type, documentation URL, numeric rate-limit headers) are additionally checked against every known credential (case-insensitive) and GitHub token shapes, and are dropped on a match.
  - GraphQL partial data is scrubbed recursively and elided from `Debug`.
  - Rate-limit cooldowns carry structured causes only.
- **Rate limits:** cooldown classification, applied in order:
  1. A 403/429 with `Retry-After` is a global secondary cooldown.
  2. A 403/429 with `X-RateLimit-Remaining: 0` and `X-RateLimit-Reset` is a per-scope primary cooldown until the reset.
  3. A 403/429 with a "secondary rate limit"/"abuse" body, or a bare 429, is a secondary cooldown with exponential backoff (60s doubling, capped at 15 min).
  4. A successful response with zero remaining quota stays successful but opens a pre-emptive primary cooldown.
  5. Any other 403 is a plain permission error.

  GraphQL `RATE_LIMITED` errors open a primary cooldown on the `graphql` scope. During a cooldown, requests are refused locally without touching the network. **The client never sleeps:** it queues `Entered`/`Extended`/`Cleared` transitions for adapters' `event.diagnostic`s, and adapters decide when to pause polling.
- **Path segments:** `encode_path_segment` (RFC 3986 percent-encoding of everything but unreserved characters) is public so adapters can address named resources safely; `ab-tickets-github` is its first consumer (`GET /repos/{owner}/{repo}/labels/{name}`).
- **Test support:** the `test-support` feature exposes `ab_github::testing` (`FakeGitHubTransport`, `ManualClock`, `FakeCommandRunner`, `GatedCommandRunner`, `Gate`, `assert_no_secret`) for adapters' dev-dependencies. It adds no dependencies.

### 6.2 Conditional ETag Polling & Event Synthesis (`ab-forge-github`)
Inside `ab-forge-github`, `watch.start` runs a background polling loop at `poll_interval_seconds`, scoped strictly to the `tracked` builds. When nothing is tracked, it makes **zero** GitHub requests. Every GET is conditional: it sends `If-None-Match` with the cached ETag, and a `304 Not Modified` costs no primary rate-limit points. Each cycle walks the tracked builds in order:

1. **PR discovery.** A build without a known PR is looked up by branch with `GET /repos/{owner}/{repo}/pulls?state=open&head={owner}:{branch}`. A branch with no open PR is retried every cycle. When the host later links a PR, the link wins over discovery.
2. **PR metadata.** `GET /repos/{owner}/{repo}/pulls/{number}`. The adapter emits `event.pr_updated` on the first observation and on every material change; a change to `updated_at` alone does not count. `changes` uses this stable vocabulary:
   - first observation: `discovered`, plus `base_changed` (base differs from the build's `target_branch`), `merge_conflict_detected`, `merged` or `closed` as they apply;
   - later observations: `head_changed`, `base_changed`, `title_changed`, `ready_for_review`, `converted_to_draft`, `merge_conflict_detected`, `merge_conflict_resolved`, `merged`, `closed` and `reopened`.

   A transition to merged also emits `event.pr_merged` in the same batch. A transition to closed, or a first observation that finds the PR closed, also emits `event.pr_closed`. A merged PR is never polled again. A closed PR keeps being polled, so a reopen is reported.
3. **CI status.** For a PR that is open or a draft, the adapter fetches the head commit's check runs (`GET .../commits/{sha}/check-runs`) and commit statuses (`GET .../commits/{sha}/status`). It aggregates them into one `event.ci_status`, emitted when `(head_sha, state, failed check names)` changes.
   - Check runs are deduplicated by `(app.id, name)`, keeping the highest id. Statuses are deduplicated by context, keeping the latest by `(updated_at, id)`.
   - An incomplete check run, or a `stale` or unknown conclusion, is pending. `success`, `neutral` and `skipped` pass. `failure`, `timed_out`, `cancelled`, `action_required` and `startup_failure` fail. Statuses map `success` to pass, `failure`/`error` to fail, and anything else to pending.
   - **Settle-first:** any pending check makes the aggregate `pending`, even when another check has already failed. So a failure is only reported once every check has settled, and a check that never settles keeps the build `pending` indefinitely. Otherwise any failure means `failed`, else `passed`.
   - A commit with no check runs and no statuses produces no event. The combined status `state` field is ignored.
   - Aggregation only runs on two **complete** chains. A page error yields a `ci_unavailable` diagnostic and no event.
   - `failed_checks` is sorted by name and capped at 50. `summary` reads `N checks: a passed[, b failed][, c pending]`: `passed` is always shown (even `0`); `failed`/`pending` only when non-zero; `check` is singular when `N = 1` (e.g. `4 checks: 4 passed`, `2 checks: 0 passed, 1 failed, 1 pending`).
4. **Reviews & comments.** The adapter fetches PR reviews (`GET .../pulls/{number}/reviews`), review comments (`GET .../pulls/{number}/comments`) and issue comments (`GET .../issues/{number}/comments`).
   - `event_id` is `review:<id>`, `review_comment:<id>` or `issue_comment:<id>`. Items are emitted in `(submitted_at | created_at, id)` order.
   - Review states map `APPROVED`, `CHANGES_REQUESTED` and `COMMENTED` to `approved`, `changes_requested` and `commented`.
   - A `PENDING` review is never emitted and never marked seen, so it is reported once submitted.
   - `DISMISSED` reviews, and `COMMENTED` reviews with an empty body (the wrapper around inline comments), are marked seen and skipped, in the baseline and in live mode alike. A wrapper that is later edited to gain text is therefore never surfaced as a new review.
   - `author_is_bot` is set from `user.type == "Bot"` or a `[bot]` login suffix. Bot items are still emitted; the host applies `ignore_bot_comments`.
   - `agent_authored` is set by matching the full body against the §7.1 attribution forms, before `body_excerpt` truncation: leading whitespace (blank lines included) is trimmed, then only the first line is checked, and both literals match exactly and case-sensitively. Agent-authored items are still emitted; the host suppresses them.
   - `body_excerpt` is capped at 1000 chars.
   - **Startup baseline (in memory only).** Reviews and comments that already exist when the session starts are not replayed. A PR is baselined when it was known at `watch.start`: it was linked in the start set, or the build's first successful discovery request (or a host link applied before any discovery succeeded) found it.
     - The baseline clears in the first cycle where all three lists succeed for that PR. Every existing id except `PENDING` ones is recorded as seen, and nothing is emitted. If any list fails, nothing is recorded and the next cycle retries.
     - A PR first known after that, any build added by `watch.set_tracked`, and any replacement or relink of a build's PR start **live**: every existing item is emitted, and the host dedupes by `event_id`.
     - The seen set lives only inside the adapter session. There are no Board writes and no durable replay. **Trade-off:** reviews posted while the adapter or `ab up` was down, or before a failed baseline attempt succeeds, are absorbed by the next session's baseline and never emitted.
5. **Publication & fencing.** Events are serialized before any lock is taken. Each build's events are published only if its binding is still current, checked again under the session lock (§4.2 watch contract).
   - For each build in a cycle, lifecycle events and `ci_status` go out as **one atomic batch** of at most 4 lines, so `pr_updated(merged)` and `pr_merged` are never split.
   - Reviews and comments follow in chunks of at most 50 lines. Each chunk is admitted and committed separately, so a fence can stop a build's remaining chunks mid-cycle. Only accepted chunks are marked seen.
   - In live mode, newly observed seen-only ids (dismissed reviews, empty wrappers) are committed first through an admitted publication with no lines. If that commit is fenced, nothing is recorded and the build's chunks for the cycle are skipped.
   - Engine state (last PR, seen ids, CI dedupe key) only commits after its publish is accepted. Work from a superseded binding can never seed state into its replacement.
   - Each binding carries an incarnation. A branch change, a different PR, an unlink or a remove and re-add mints a new incarnation. The new one starts fresh: live reviews, an empty seen set, and its cached pages pruned.
   - Every adapter-level request is admitted against the current binding first. Admission does not fence individual transport sends, so a request admitted just before a change may still complete on the wire. That includes the shared client's single credential-refresh resend. Once the poller observes cancellation or a non-matching binding, it starts no new request for that binding or session.
   - A `watch.set_tracked` change that adds or relinks a build wakes the poller. The next cycle starts within `max(1s, active cooldown)`.
   - The first write error on stdout is sticky and cancels the session; the poller stops without further requests. A broken pipe ends `run` cleanly.
6. **Pagination & caching.** Every list follows `Link: rel="next"` up to 100 pages. A longer chain fails with a per-build diagnostic, so no partial result is ever used.
   - Each page has its own ETag cache entry. A `304` with no cached body triggers one unconditional refetch.
   - Each resource tracks the URLs it owns. A successful fetch prunes the pages that dropped out of the chain.
   - A failed or fenced attempt keeps its touched URLs owned, so they can be pruned later. If one resource's retained URLs exceed 200, its cached pages are evicted.
   - A head change, a binding replacement, an untrack and the session end prune everything the resource owns.
7. **Errors, outages & diagnostics.**
   - Transport errors, 5xx and undecodable responses count as **unreachable**. After **2** consecutive failed cycles, the adapter emits `event.diagnostic(error, "upstream_unreachable")`.
   - Rate limits, including the shared client's local cooldown refusals and its pre-emptive zero-remaining cooldown, emit `rate_limited` (warn) with the retry seconds.
   - 401, non-rate-limit 403 and a 404 on repository-level discovery emit `auth_error` (error) immediately.
   - Each episode is emitted once while it stays open. Any of the three aborts the rest of the cycle.
   - The first later cycle with at least one success and no episode-class error emits a single `upstream_recovered` (info) naming the closed episodes.
   - Polling backs off on consecutive failed cycles by doubling the interval, capped at 300s. A rate-limit cooldown sets a floor on the delay (capped at 1h). Cycles are always spaced at least 1s apart.
   - If the repository or client cannot be resolved, a single `config_error` (error) is emitted while builds are tracked, and no requests are made.
   - Per-build problems are log-only `warn` diagnostics, deduplicated per build, and polling continues. They are `pr_not_found` (404/410 on the PR), `pr_unavailable` (a malformed or over-long PR response), `ci_unavailable`, and `list_unavailable` (discovery or the review/comment lists).

### 6.3 `pr.get`, `pr.create`, `pr.merge` & `forge.validate` Behavior
- `initialize` advertises `create_pr: true` along with `watch`, `merge` and `validate`.
- **`pr.get`:** resolves by `pr_number`, then `pr_url`, then `branch`. Branch lookup uses `GET .../pulls?state=all&head={owner}:{branch}` (most recently updated first), so `ab merge complete` finds PRs that have already merged. An unknown PR or branch returns `{ pr: null }` with a diagnostic.
- **`pr.create`:**
  - Refuses on configuration or credential errors like the other `pr.*` calls. Trims `head`, `base` and `title` (not `body`); an empty one, or a `head` containing `:` (fork heads are not supported), is `-32002` with no API call.
  - `POST /repos/{owner}/{repo}/pulls` with `{ title, head, base, body, draft }`. A `2xx` returns the new PR with `existing: false` (`state: "draft"` for a draft).
  - A `422` that is not a rate limit re-queries `GET .../pulls?state=open&head={owner}:{head}&base={base}`. A match (an existing PR, or one created concurrently) is returned unchanged with `existing: true`. No match is `-32002` with GitHub's message plus the `errors[]` reasons (`ab-github` keeps them sanitized as `HttpError::details`), since a `422`'s top-level message is only "Validation Failed".
  - A malformed `2xx` or re-query body is `-32006`. Any other failure uses the standard mapping: 401/403 → `-32004`, rate limit → `-32005` with `retry_after_seconds`, 404 → `-32001`, other → `-32006`. The credential refresh and rate-limit cooldown come from `ab-github`.
  - One API call on the fresh path, two on the existing path.
- **`pr.merge`:**
  - Resolves `merge_method`. When it is `"auto"`, the adapter reads the repository's allowed methods once per process and prefers `squash` > `merge` > `rebase`. If the token cannot see those settings, it uses `merge` and adds a diagnostic. If every method is disabled, the result is `-32008`.
  - **Reconciliation.** The adapter fetches the PR, then applies one fixed-order check: **merged** → `{ status: "already_merged", head_sha, merge_commit_sha }`, with a diagnostic and `message` when the PR landed at a head other than the verified `head_sha`. Then **closed** → `-32008`. Then **head mismatch** → `-32007` with `data.remote_head_sha`. The pre-check alone also refuses a **draft** or a known **merge conflict** (`-32008`).
  - The same merged-first reconciliation runs on **every** re-fetch after a refused PUT or a GraphQL error. So a PR that landed concurrently (for example through a merge queue) always reports `already_merged` and is never refused.
  - Then `PUT /repos/{owner}/{repo}/pulls/{number}/merge` with `{ "sha": head_sha, "merge_method": ... }`:

    | Response | Outcome |
    |---|---|
    | `200 OK` | `{ status: "merged", merge_commit_sha }`, then best-effort branch deletion (below) |
    | `409` | re-fetch and reconcile, otherwise `-32007` with the re-fetched head |
    | `422` | re-fetch and reconcile, otherwise `-32008` with GitHub's message |
    | `405` (branch protection / merge queue) | re-fetch and reconcile. Then, with `auto_merge` off, `-32008` telling the operator to enable it. With `auto_merge` on, GraphQL `enablePullRequestAutoMerge(expectedHeadOid: head_sha, mergeMethod)` → `{ status: "queued" }`. A GraphQL error re-fetches and reconciles, otherwise `-32008` |
    | rate limit / auth / 404 / other | the standard error mapping (`-32005`, `-32004`, `-32001`, `-32006`) |

  - **Call budget.** The longest path (pre-check `GET` → repository metadata `GET` for `auto` → `PUT` `405` → re-fetch → GraphQL error → re-fetch) is 6 API calls, `MAX_PR_MERGE_API_CALLS`. The host's 420s `pr.merge` bound is derived from it (§4.5). `tests/server.rs` counts the calls on that path, so adding a call fails a test.
  - **Branch deletion** (when `delete_branch` / `delete_branch_on_merge` is set) only follows a `200` merge by this call. It is never attempted for `queued` or `already_merged`.
    - A fork head, or a head whose repository is gone, is skipped with a diagnostic.
    - `404`/`422` are ignored, since GitHub may already have auto-deleted the branch. Any other failure becomes a diagnostic, and the merge still succeeds.
- **`forge.validate`:** reports `errors` and `warnings` without failing the RPC.
  - **Errors:** invalid configuration; an unresolvable repository; missing credentials; a repository that returns 401/404 or that the token cannot read; no `pull` permission; no `push` permission under `merge_policy = "director"`; pull requests not readable; and check runs or commit statuses refused with a 403, naming the missing fine-grained permission.
  - **Warnings:** no `push` under `"human"`; permissions not reported; checks/statuses returning 404/409/422 (for example on an empty repository); a `merge_method` the repository disallows; `auto_merge` enabled while the repository disallows auto-merge; and a missing `gh` CLI on `PATH`, since agents rely on `gh` for PR creation and CI log inspection.

### 6.4 Distribution
`ab-forge-github` is built as a companion binary in the Cargo workspace (`crates/ab-forge-github`, never linked into core `ab`). It is bundled with `ab` and `ab-tickets-github` into every GitHub Release tarball (`autobuild-v<version>-<target>.tar.gz`) and every `@defrex/autobuild-<platform>` npm package ([ADR 007](../decisions/007-distribution.md)). `cargo install --git` and `cargo binstall` deliver only `ab`; see ADR 007's known gap.

---

## 7. Skills & TUI Surface

- **Skills (strictly repo-agnostic):**
  - `ab-lead` / `ab-coder` / `ab-reconciler`: When `[forge].provider != "local"`, push `ab/<slug>`, open a PR via `gh pr create` (with clear summary, verification evidence, and ticket reference), record it with `ab build update --pr <url>`, react to CI failure / human review events posted to `#<slug>` (using `gh run view --log-failed`, `gh pr view --comments`, etc.), and request merge in `#merges`.
  - **Attribution (T-80):** every PR comment or review any agent posts carries the §7.1 attribution. The `ab-lead`, `ab-coder`, `ab-reconciler` and `ab-director` SOPs (the roles that post on PRs; the Director annotates PRs after an outage) each carry the rule with their own role in the tag, and forbid empty-body reviews, which could not carry it. PR descriptions (`gh pr create`) are not `event.pr_review` items and need no tag.
  - **Specialist forge context (T-65):** specialist prompts carry no `## Forge` section. The Lead puts a `Forge:` line (provider, linked PR or `none yet`, push/PR expectations) in every `coder` / `reconciler` assignment on forge repos. The coder and reconciler SOPs apply the PR workflow when that line (or other PR instructions) is present, when `ab build show <slug>` prints a `pr:` line, or when `[forge] provider` in the primary config named in `## Autobuild Setup` is not `local`. An explicit "keep this build local" instruction (e.g. an Integration Branch child) always wins. The reconciler force-with-lease pushes a rebased branch only when the assignment says so or a PR is linked.
  - `ab-director`: Coordinates PR landing order in `#merges` to prevent CI/conflict thrash. Respects `[forge].merge_policy`: under `"director"`, merges verified & CI-green PRs with `ab merge approve <slug>`; under `"human"`, surfaces ready PRs in the `#general` Briefing (`NEEDS YOUR INPUT`) for human review/merge (relying on automatic finalization when merged). Handles Integration Branches flexibly (defaulting to local child merges into `ab/<parent>` and a single PR for the parent, while supporting stacked PRs when a repo's SOP wants them). On `upstream_unreachable` outages, can keep work moving locally with `ab merge approve --local` and sync back to GitHub on recovery.
- **CLI / TUI:**
  - `ab status` and `ab build show` display linked PR number/state/URL (`PR #42 [open]`) when present.
  - Native TUI (`src/tui/`) displays PR badge/number in the Builds/inspector panes.
- **Prompt context (A11, T-65):** with a non-local provider, Lead and Director prompts include a `## Forge` section (provider, repo, `merge_policy`). The Lead's section adds the build's `- Linked PR:` line (`#<n> [<state>] \`<url>\` (forge head \`<sha7>\`)`, or `none yet` with a pointer to `gh pr create` and `ab build update --pr <url>`). Director active-build lines carry ` PR #<n> [<state>] \`<url>\``.

### 7.1 Agent Attribution on Forge Posts

Agents usually post on the forge with the same identity as the human (`gh` auth), so author filtering cannot tell them apart. Every PR comment and review an agent writes therefore carries an **Autobuild attribution**, which serves two purposes: humans can see which comments came from an agent, and Autobuild can recognize the agent's own posts so they never wake the Lead. The adapter still emits them as `event.pr_review`, flagged `agent_authored = true` (§6.2); the host records them in `forge_events_seen` and suppresses them before posting to the Board or waking anyone, regardless of `ignore_bot_comments` (§4.3).

- **Visible tag (default).** The body's first line starts with `🤖 Autobuild` and names the role and build, e.g. `🤖 Autobuild · lead · t-42-fix-login`.
- **Hidden marker (opt-out form).** `<!-- autobuild -->` on the body's first line. Agents use it instead of the visible tag only when repository instructions (e.g. `AGENTS.md` / `CLAUDE.md`) ask them to turn off visible agent identification.
- **Soft requirement.** The rule lives in the shipped skills, not in a core-enforced posting path. Repositories may opt out of the visible tag, but agents never post without one of the two forms, since that would reintroduce self-wakes.
- **Detection.** A body is agent-authored when its first line, after leading whitespace (blank lines included), starts with `🤖 Autobuild` or contains `<!-- autobuild -->`. Only the first line is checked, so a human quote-reply (`> 🤖 Autobuild …`) or a mention of the tag later in a comment still wakes the Lead. A human who deliberately starts a comment with the tag is treated as an agent; that is accepted.
- **Bot identities are optional.** A repository may give agents a separate bot account; `ignore_bot_comments` then also covers them. Autobuild never requires one.

### 7.2 Offline End-to-End Tests (`tests/forge_github_e2e/`)

The real `ab` (`Service`, `Supervisor` and the CLI) drives the real `ab-forge-github` binary against a loopback mock GitHub (`mock_github.rs`, axum). The suite covers PR discovery by branch, ETag `304` polling with no duplicate posts, CI failed/passed notices, human review versus suppressed bot comments and a same-login agent-tagged comment (recorded but not posted), `ab merge approve` (stale-head preflight, a head moved between pre-check and the atomic `PUT` sha guard, success with branch deletion), external-merge auto-finalization, `429` and `5xx` diagnostics with the `--local` fallback, and GraphQL auto-merge queuing.

- **Zero live calls:** `[forge] command = ["env", "-i", "AB_GITHUB_API_BASE=<mock>", "GITHUB_TOKEN=e2e-token", "<adapter>"]`, so no inherited token, proxy or API base reaches the child. Every test asserts that each request hit a known route with the test token.
- **Adapter binary:** core may not depend on `ab-forge-github` (`tests/workspace_boundaries.rs`), so the suite runs one `cargo build -p ab-forge-github` per test process into `$CARGO_TARGET_TMPDIR/forge-e2e`. It tries `--offline` first and never reuses a possibly stale sibling binary.
- **Test hook:** `Supervisor::set_forge_poll_interval_for_tests(secs)` (doc-hidden) lowers the poll interval below the validated 5s minimum. It applies only to the forge watch worker's cloned config, and leaves the in-memory config and watch restart key untouched.
- **Determinism:** no fixed sleeps. A second tracked `sentinel` build gives a routing barrier: after three new polls of its PR, a uniquely named failing check is flipped and its `CI failed` post awaited. Serial polling and FIFO routing then guarantee that every event from a cycle that began after the change has been routed.

### Mechanical upgrade PRs

The optional `pr.get` flag `include_merge_status` defaults to false and is omitted then. For live PRs GitHub returns `merge_status` with `head_sha`, `ci` (none, pending, passed, failed or unknown), `human_changes_requested` and `auto_merge_enabled`. Paginate checks and statuses at the exact SHA and reviews by reviewer. Comments and pending reviews preserve objections. A later approval from the same reviewer clears an objection. Dismissal affects only the dismissed review. An objection from a deleted account still blocks a merge. Ignore bots and agent attribution. Incomplete fetches fail the RPC. Terminal PRs need no extra requests.

Reserve the checked commit before a create-only push to origin. Recover by branch including terminal PRs, validate the binding and refs, skip an identical remote SHA and use idempotent `pr.create` only when no PR exists. Bind after confirming identity. Never overwrite a conflicting ref. Ambiguous publication failures remain recoverable.

The supervisor polls independently of builds at the forge interval. Merged wins over head drift. Closed unmerged, changed open refs, failed CI, human objections and conflicts escalate once to `#intake` with existing refs. Human policy announces the URL once in `#general` for NEEDS YOUR INPUT, combined with any customization FYI. This post is quiet. Escalations under either policy and Director-policy FYIs wake the [configured responder or fallback Project Lead](runtime.md#detection-in-ab-up-adr-017-41). A legacy adapter missing status also needs manual landing. Director policy requests GitHub auto-merge once with durable intent or merges directly at the recorded SHA after passing or empty CI and a final check for ready sibling builds. After a queued request, only an explicitly disabled auto-merge flag prompts manual intervention when status is available. Unknown evidence never authorizes a direct merge.

Completion posts quietly to `#general`. For merged pins, wait for a clean checkout with a matching exact, caret or tilde manifest. Never pull. Install with the recorded manager, verify the installed version and trigger the on-disk version probe. The worker never restarts the supervisor.
