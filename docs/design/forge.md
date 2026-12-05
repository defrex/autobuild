# Design: Out-of-Process Forge Adapters & GitHub Forge (`ab-forge-github`)

Autobuild 2.0 keeps Pull Request authoring, CI log investigation, review collaboration, and outage workarounds in agent skills + native CLI tools (`git`, `gh`), while providing a thin deterministic layer for PR linkage on Build records, a consistent `ab merge approve` landing surface, deterministic post-merge cleanup, and an out-of-process stdio NDJSON forge event bridge (see [ADR 015](../decisions/015-forge-adapters.md) and [ADR 004](../decisions/004-implementation-stack.md)).

---

## 1. Division of Labor

| Responsibility | Owner | Rationale |
|---|---|---|
| Opening/updating PRs (draft vs. ready, PR body/templates, `Closes #N`, pushing & rebasing) | Agents (`lead` / `coder` / `reconciler` via `git` + `gh`) | Richer context, zero template/flag rigidity, adapts to repo quirks |
| Triaging failing CI logs, rerunning flaky checks, fixing failures | Agents (`lead` / `coder` via `gh run view --log-failed`, `gh run rerun`) | Judgment-heavy; avoids encoding CI provider specifics in core |
| Reading & replying to human PR reviews, deciding scope vs. escalation | Agents (`lead` / `director` via `gh`) | Conversational judgment |
| Choosing local vs. stacked PRs on Integration Branches, GitHub outage workarounds | Agents (`director` / `lead` per skills & SOP) | Keeps workflows adaptable without harness exceptions |
| Recording PR linkage on Build records (`pr_url`, `pr_number`, `pr_state`, `pr_head_sha`) | Core `ab` (`ab build update --pr` + auto-attach from forge events) | Fast offline TUI/Web UI display and active-build tracking |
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
- `poll_interval_seconds` must be `>= 5` (validated in `Config::validate`).
- `[forge.github].merge_method` must be one of `"auto"`, `"merge"`, `"squash"`, `"rebase"`.
- Unknown-key warnings (`config_warnings_from_bytes`) recognize `[forge]` and `[forge.github]` and emit clear hints for unrecognized keys.

---

## 3. Build Record PR Linkage & Deduplication Schema (`.autobuild/board.db`)

### 3.1 Additive `builds` Columns
Migrated online in a `BEGIN IMMEDIATE` transaction with backward-compatible `NULL` defaults:

- `pr_url TEXT` — Canonical pull request URL (e.g., `https://github.com/owner/repo/pull/42`).
- `pr_number INTEGER` — Optional forge-native PR number (e.g., `42`), parsed automatically from standard URLs when `--pr <url>` is given or populated by forge events.
- `pr_state TEXT CHECK (pr_state IS NULL OR pr_state IN ('draft', 'open', 'merged', 'closed'))` — Cached last-observed PR state.
- `pr_head_sha TEXT` — Cached last-observed PR head commit SHA from the forge.

`ab build update` adds:
- `--pr <url>` (parses `pr_number` when recognizable; sets `pr_state = 'open'` if previously `NULL`)
- `--pr-number <n>` (optional explicit number)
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
      "validate": true
    },
    "warnings": []
  }
}
```

### 4.2 Request / Response RPC Methods (Core → Adapter)

| Method | Params | Result |
|---|---|---|
| `initialize` | `{ protocol_version, repo_root, base_branch, config }` | `{ protocol_version, name, version, capabilities, warnings }` |
| `watch.start` | `{ tracked: TrackedBuild[] }` | `{ watching: true }` |
| `watch.set_tracked` | `{ tracked: TrackedBuild[] }` | `{ tracked_count: u64 }` |
| `watch.stop` | `{}` | `{ watching: false }` |
| `pr.get` | `{ pr_number?, pr_url?, branch? }` | `{ pr: WirePullRequest \| null, diagnostics: string[] }` |
| `pr.merge` | `{ pr_number?, pr_url?, head_sha, method?, auto_merge?, delete_branch? }` | `{ status: "merged" \| "queued" \| "already_merged", merge_commit_sha?, message?, diagnostics: string[] }` |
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

**Standard Error Codes:**
- `-32001`: `not_found` (unknown PR or branch)
- `-32002`: `invalid_input` (malformed PR ref or invalid merge method)
- `-32003`: `unsupported_capability` (adapter does not implement requested capability)
- `-32004`: `auth_or_permission` (missing credential, insufficient repo/merge permission)
- `-32005`: `rate_limited` (`data.retry_after_seconds` when known)
- `-32006`: `upstream_error` (transient network / 5xx error)
- `-32007`: `sha_mismatch` (remote PR head SHA does not match the verified `head_sha`)
- `-32008`: `not_mergeable` (merge conflict, failing required checks, or missing required reviews)

### 4.3 Streaming Push Notifications (Adapter → Core)

While watching (`watch.start` active), the adapter pushes factual JSON-RPC notifications (no `id` field) on `stdout`. The Supervisor updates cached Build metadata and routes concise, deduplicated Board messages — **never executing a hardcoded PR workflow state machine**:

- **`event.pr_updated`**: `{ build_id?, branch, pr: WirePullRequest, changes: string[] }`
  - Matches an active Build by `build_id`, `pr.number`, or `branch == build.branch`.
  - Updates `builds.pr_url`, `builds.pr_number`, `builds.pr_state`, and `builds.pr_head_sha` (auto-attaching PRs opened via `gh pr create` even if the agent did not run `ab build update --pr`).
  - Posts a concise notice to `#build-<slug>` mentioning `@lead:<slug>` only for actionable changes (`merge_conflict_detected`, `base_changed`).
- **`event.ci_status`**: `{ build_id?, branch, pr_number, pr_url, head_sha, state: "pending" | "passed" | "failed", summary, failed_checks: [{ name, url?, conclusion? }] }`
  - Deduplicated via `forge_events_seen`.
  - On `failed`: posts to `#build-<slug>` mentioning `@lead:<slug>` with the failing check names and URLs so the Lead can spawn `coder` to inspect logs (`gh run view --log-failed`) and fix.
  - On `passed`: posts to `#build-<slug>` mentioning `@lead:<slug>`; if the build is already `ready_to_merge`, also posts an update to `#merges` (mentioning `@director` so Director can merge under `merge_policy = "director"` or update the Briefing under `merge_policy = "human"`).
  - `pending` updates are not spam-posted on every check start.
- **`event.pr_review`**: `{ build_id?, branch, pr_number, pr_url, event_id, kind: "review" | "comment", state?: "approved" | "changes_requested" | "commented", author, author_is_bot: bool, body_excerpt, url }`
  - Deduplicated by `event_id` via `forge_events_seen`.
  - When `[forge.github].ignore_bot_comments = true` (default) and `author_is_bot == true`, suppressed before waking.
  - Otherwise posts a concise summary (author, review state, excerpt, and URL) to `#build-<slug>` mentioning `@lead:<slug>`.
- **`event.pr_merged`**: `{ build_id?, branch, target_branch, pr_number, pr_url, merge_commit_sha?, merged_by?, merged_at }`
  - **Deterministic auto-finalization:** Supervisor runs the idempotent `finalize_merged_build` routine (§5.1) so worktree cleanup, lease release, ticket `done` transition, and parent integration bookkeeping happen immediately regardless of who clicked Merge (human, Merge Queue, or CLI).
  - Posts an informational notice to `#merges` and `#build-<slug>` (e.g., `PR #42 for build <slug> merged on GitHub by @alice (SHA <sha>); worktree and ticket finalized.`) without requiring a mandatory Director cleanup turn. If `<target_branch>` belongs to an active parent Integration Branch, the parent Lead is woken as usual.
- **`event.pr_closed`**: `{ build_id?, branch, pr_number, pr_url, closed_by?, closed_at }`
  - Updates `builds.pr_state = 'closed'` and posts to `#build-<slug>` mentioning `@lead:<slug>` (and `#merges` if `ready_to_merge`) so agents decide whether to reopen, open a new PR, or abort the build.
- **`event.diagnostic`**: `{ level: "info" | "warn" | "error", code: string, message: string }`
  - Logged to the supervisor log sink.
  - Operational outage/recovery codes (`upstream_unreachable`, `upstream_recovered`, `auth_error`, `rate_limited`) are deduplicated; persistent outages or auth failures post a concise alert to `#escalations` so Director is aware and can adapt (e.g., landing work locally via `ab merge approve --local` until GitHub recovers).

### 4.4 Process Lifecycle Modes
1. **Daemon watch mode (`ab up` Supervisor):**
   - When `[forge].provider != "local"`, `Supervisor` runs a dedicated background thread supervising the forge adapter: `initialize` → `watch.start` → continuously read notifications and send `watch.set_tracked` whenever the active build set or any active build's `pr_url`/`pr_number` changes.
   - Restarts with exponential backoff (`2s`, `4s`, `8s`, …, capped at `60s`) on unexpected exit; restarts cleanly on `[forge]` hot-reload in `autobuild.toml`; shuts down via bounded `watch.stop` + `shutdown` + process-group kill (never delaying `ab up` exit).
2. **Short-lived CLI mode (`ab merge approve`, `ab merge complete`, `ab init --validate`):**
   - Spawns `initialize` → single RPC (`pr.get`, `pr.merge`, or `forge.validate`) → `shutdown` with a bounded timeout.

---

## 5. Consistent Landing Surface, Auto-Finalization & Remote Ref Sync

### 5.1 Shared Idempotent Finalization (`finalize_merged_build`)
Both local merges, immediate `pr.merge` landings, `event.pr_merged` auto-finalizations, and `ab merge complete` share one idempotent finalization path:

1. **Idempotency:** If the Build is already `merged`, return cleanly without duplicate posts or errors.
2. **Drain pending work:** Cancel queued `specialist_jobs`, drain pending `lead:<slug>` wakes, and cancel pending build timers.
3. **Commit Board state:** Mark Build `merged` (recording `merge_approved_by` / `merge_approved_sha` / `merge_approved_at` if not already recorded, and `pr_state = 'merged'` if PR-backed), and release `ticket:<id>` (and `merge:<target_branch>` if held).
4. **Active-turn-safe worktree & branch cleanup:**
   - If a specialist or lead turn is actively running in `.autobuild/worktrees/<slug>` when an external `event.pr_merged` arrives, signal the active turn to terminate cleanly (bounded grace, same process-group teardown as abort/shutdown) before removing the worktree so an in-flight process is never left writing into a deleted directory.
   - Remove `.autobuild/worktrees/<slug>` and local branch `ab/<slug>` (recording any cleanup error as a non-fatal warning rather than rolling back `merged` status).
5. **Ticket transition:** Mark the linked ticket `done` (via local Board or external ticket adapter; adapter failure never rolls back a landed merge, per [`design/tickets.md`](tickets.md) §4.2).
6. **Best-effort local target ref refresh & parent bookkeeping:**
   - For remote PR merges targeting a remote-tracked branch (not a local-only parent branch), best-effort run `git fetch origin <target_branch>` and fast-forward local `<target_branch>` if it is clean and not checked out dirty (non-fatal warning if skipped or offline).
   - If `<target_branch>` belongs to an active parent Integration Branch build, run parent integration bookkeeping (updating parent `head_sha`, invalidating stale verification, waking `@lead:<parent>`).
7. **Post notices:** Post confirmation to `#merges` and `#build-<slug>`.

### 5.2 `ab merge approve <slug>`
```text
ab merge approve <slug> [--local] [--waive-verify <reason>] [--allow-active-children] [--method <merge|squash|rebase>] [--auto]
```
Always enforces Director/User identity, no held orphaned turns, active-children guard (unless `--allow-active-children`), clean worktree + passing `VerifyReceipt` matching `HEAD` (unless `--waive-verify`), and `merge:<target_branch>` lease:

- **Local merge path** — selected when `[forge].provider == "local"`, OR `--local` is passed (e.g., GitHub outage fallback), OR the build has no linked PR (`pr_url` and `pr_number` are both `NULL`, e.g., an integration-branch child merging locally into `ab/<parent>`):
  - Executes the existing local Git worktree merge ([`design/runtime.md`](runtime.md) §3) and `finalize_merged_build`.
- **Forge PR merge path** — selected when `[forge].provider != "local"`, the build has a linked PR, and `--local` is not set:
  - Calls `pr.merge` on the forge adapter passing the verified local `HEAD` SHA as `head_sha`, plus resolved `method`, `auto_merge`, and `delete_branch`.
  - If the remote PR head does not match `head_sha` (`-32007` `sha_mismatch`), fails cleanly with an actionable error telling the caller to push the verified commit (or re-verify after pulling remote changes).
  - If `pr.merge` returns `merged` or `already_merged`: runs `finalize_merged_build` immediately.
  - If `pr.merge` returns `queued` (GitHub auto-merge / Merge Queue): records `merge_approved_by`, `merge_approved_sha`, `merge_approved_at`, sets stage `merging`, releases `merge:<target_branch>`, and posts to `#merges`; finalization runs automatically when `event.pr_merged` arrives.

### 5.3 `ab merge complete <slug> [--force]`
Manual Director/User fallback for a PR that merged externally while `ab up` was offline (or after a direct `gh pr merge`):
- Queries `pr.get` on the forge adapter to confirm the PR is `merged` (unless `--force` is passed for offline/manual reconciliation).
- Runs `finalize_merged_build` and posts confirmation to `#merges` and `#build-<slug>`.

### 5.4 Best-Effort Remote Target Sync on `ab build start`
When `[forge].provider != "local"` and `<target_branch>` is not an active local integration branch (`ab/<parent>`):
- `ab build start` performs a bounded, best-effort `git fetch origin <target_branch>`.
- If `origin/<target_branch>` is strictly ahead of local `<target_branch>` (fast-forwardable), the new worktree roots from `origin/<target_branch>` (and local `<target_branch>` is fast-forwarded if not checked out dirty).
- If `origin` is unreachable (offline / GitHub outage) or `<target_branch>` does not exist on `origin`, `ab build start` records a non-fatal warning and roots cleanly from local `<target_branch>`.

---

### 5.5 Finalization Test Hooks (debug builds only)
Release builds ignore these. They exist so subprocess tests can crash or pause the executor at a named `FinalizePoint` (`before_commit`, `after_commit`, `before_<step>`, `after_<step>`, `before_destructive_git_<step>`, `parent_after_git`, `before_parent_publish_<variant>`):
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
Inside `ab-forge-github`, `watch.start` runs a background polling loop at `poll_interval_seconds` scoped strictly to the `tracked` active builds list (consuming **zero** GitHub requests when no builds are active):

1. **PR discovery & metadata:** Polls tracked PRs (`GET /repos/{owner}/{repo}/pulls/{number}` with `If-None-Match`) and, for tracked builds without a `pr_number` yet, checks open PRs for `head={owner}:{branch}` (`GET /repos/{owner}/{repo}/pulls?state=open&head=...` with `If-None-Match`). `304 Not Modified` responses consume zero primary rate-limit points.
2. **CI status:** For open tracked PRs whose `head_sha` has pending or newly updated checks, fetches combined check runs (`GET /repos/{owner}/{repo}/commits/{sha}/check-runs`) and commit statuses (`GET /repos/{owner}/{repo}/commits/{sha}/status`) with ETags, synthesizing a single aggregate `event.ci_status` transition (`pending` / `passed` / `failed`) with failing check names & URLs.
3. **Reviews & comments:** Fetches PR reviews (`GET /repos/{owner}/{repo}/pulls/{number}/reviews`), review comments (`GET /repos/{owner}/{repo}/pulls/{number}/comments`), and issue comments (`GET /repos/{owner}/{repo}/issues/{number}/comments`) with ETags. Marks `author_is_bot` from `user.type == "Bot"` or `[bot]` login suffix.
   - **Startup baseline:** On the initial poll after `watch.start`, existing historical comments/reviews for already-tracked PRs are seeded into `forge_events_seen` (or only events after build creation / unseen IDs are emitted) so restarting `ab up` never replays old review noise.
4. **External merge / close detection:** When a tracked PR transitions to `merged == true`, emits `event.pr_merged`; when closed unmerged, emits `event.pr_closed`.
5. **Outage & recovery diagnostics:** Consecutive network/5xx errors emit a deduplicated `event.diagnostic(error, "upstream_unreachable", ...)` and back off cleanly without crashing; the first successful poll after an outage emits `event.diagnostic(info, "upstream_recovered", ...)`.

### 6.3 `pr.merge` & `forge.validate` Behavior
- **`pr.merge`:**
  - Resolves `merge_method`: when `"auto"`, inspects the repository's allowed merge methods (`allow_squash_merge`, `allow_merge_commit`, `allow_rebase_merge`, preferring `squash` > `merge` > `rebase`).
  - Attempts `PUT /repos/{owner}/{repo}/pulls/{number}/merge` with `{ "sha": head_sha, "merge_method": ... }`:
    - `200 OK` → deletes remote branch if `delete_branch_on_merge = true` (best-effort, ignoring 404/422 if GitHub auto-deleted it) and returns `{ status: "merged", merge_commit_sha }`.
    - `409 Conflict` on SHA mismatch → returns `-32007` (`sha_mismatch`).
    - `405` / `409` on branch protection / merge queue when `auto_merge = true` → invokes GraphQL `enablePullRequestAutoMerge(expectedHeadOid: head_sha, mergeMethod: ...)` and returns `{ status: "queued" }`; otherwise returns `-32008` (`not_mergeable`).
    - If `pr.get` shows the PR is already merged → returns `{ status: "already_merged", merge_commit_sha }`.
- **`forge.validate`:** Verifies valid GitHub repository, working credentials, read access to pull requests/checks, write/push permission (for merging when `merge_policy = "director"`), and warns clearly if `gh` CLI is missing from `PATH` (since agents rely on `gh` for PR creation and CI log inspection).

### 6.4 Distribution
`ab-forge-github` is built as a companion binary in the Cargo workspace alongside `ab` and `ab-tickets-github`, and bundled into every GitHub Release tarball (`autobuild-v<version>-<target>.tar.gz`) and `@defrex/autobuild-<platform>` npm package ([ADR 007](../decisions/007-distribution.md)).

---

## 7. Skills, TUI & Web UI Surface

- **Skills (strictly repo-agnostic):**
  - `ab-lead` / `ab-coder` / `ab-reconciler`: When `[forge].provider != "local"`, push `ab/<slug>`, open a PR via `gh pr create` (with clear summary, verification evidence, and ticket reference), record it with `ab build update --pr <url>`, react to CI failure / human review events posted to `#build-<slug>` (using `gh run view --log-failed`, `gh pr view --comments`, etc.), and request merge in `#merges`.
  - `ab-director`: Coordinates PR landing order in `#merges` to prevent CI/conflict thrash. Respects `[forge].merge_policy`: under `"director"`, merges verified & CI-green PRs with `ab merge approve <slug>`; under `"human"`, surfaces ready PRs in the `#general` Briefing (`NEEDS YOUR INPUT`) for human review/merge (relying on automatic finalization when merged). Handles Integration Branches flexibly (defaulting to local child merges into `ab/<parent>` and a single PR for the parent, while supporting stacked PRs when a repo's SOP wants them). On `upstream_unreachable` outages, can keep work moving locally with `ab merge approve --local` and sync back to GitHub on recovery.
- **CLI / TUI / Web UI:**
  - `ab status` and `ab build show` display linked PR number/state/URL (`PR #42 [open]`) when present.
  - Native TUI (`src/tui/`) displays PR badge/number in the Builds/inspector panes; opt-in Web UI (`web/`) renders a clickable `pr_url` link and PR state badge.
