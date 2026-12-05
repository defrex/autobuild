# Design: Durable Local Board

The **Board** is the durable storage and coordination bus for a repository. Every message, build record, ticket, lock, verification receipt, reactive wake, timer, and transcript link flows through it.

---

## 1. Storage Layout & Transport

All local Autobuild state lives inside the gitignored `.autobuild/` directory at the repository root:

```text
.autobuild/
├── board.db            # SQLite database (WAL mode, busy_timeout = 5000ms, foreign_keys = ON)
├── artifacts/          # Saved verify logs, transcripts, plans, acceptance evidence
└── worktrees/          # Per-build isolated Git worktrees (<slug>/)
```

- **Direct SQLite access:** Every `ab` CLI command opens `.autobuild/board.db` directly in WAL mode with immediate write transactions (`BEGIN IMMEDIATE`). Agents and humans can read and write reliably even if the supervisor daemon restarts, with no IPC socket fragility.
- **Daemon polling / reactivity:** The local supervisor daemon (`ab up`) watches `.autobuild/board.db` on a short poll interval (e.g., 250–500ms, near-zero idle CPU on local SQLite) for due Wakes, due Timers, and queued Specialist spawns.
- **Bounded reads by design:** Because each Build carries its current structured state directly in `builds`, dashboard queries and `ab status` never replay message history. Channel reads occur only when rendering a conversation or assembling an agent turn's context.

---

## 2. Core Data Model (SQLite Schema)

### `channels`
Named append-only message streams. Repo-wide channels (`general`, `intake`, `merges`, `escalations`) are seeded on `ab init`; each build creates `build-<slug>`.
- `id TEXT PRIMARY KEY` (e.g., `general`, `merges`, `build-sqlite-board`)
- `kind TEXT NOT NULL` (`repo` | `build`)
- `build_id TEXT REFERENCES builds(id)`
- `pinned_summary TEXT` (rolling concise summary maintained by `lead` or `director` to bound fresh-turn context)
- `created_at TEXT NOT NULL`

### `messages`
Append-only prose + structured attachments.
- `id INTEGER PRIMARY KEY AUTOINCREMENT`
- `channel_id TEXT NOT NULL REFERENCES channels(id)`
- `thread_id INTEGER REFERENCES messages(id)` (NULL for top-level messages)
- `author TEXT NOT NULL` (verified actor identity: `user`, `director`, `lead:<slug>`, `planner:<slug>`, `coder:<slug>`, `code-reviewer:<slug>`, `tester:<slug>`, `system`)
- `body TEXT NOT NULL` (markdown prose)
- `mentions_json TEXT NOT NULL DEFAULT '[]'` (markdown code-aware parsed `@handle` targets: ignores fenced code blocks ```` ``` ```` / `~~~` and inline code spans with CommonMark backslash-escape parity, deduplicates in order of appearance, and handles unclosed backticks/fences gracefully in linear time)
- `attachments_json TEXT NOT NULL DEFAULT '[]'` (typed links: `{kind: "receipt"|"artifact"|"commit"|"ticket"|"image", ref: "..."}`)
  - **`image` attachments** (posted by the TUI `@director` composer) reference files under `.autobuild/artifacts/` as `attachments/img_<id>.<ext>` (`<id>` is a random 16-hex token; the user's source file name never appears in the path). Containment is checked before writing: every level of `.autobuild/artifacts/attachments` is canonicalized and must stay inside the repository (and `attachments` inside `artifacts`) before anything is created in it, and files are created exclusively (`O_EXCL` + `O_NOFOLLOW`). This refuses ancestors that statically escape via symlinks and symlinks at the final name; a concurrent writer inside the repository that swaps an ancestor directory for a symlink after validation (directory-swap TOCTOU) is an accepted limitation and out of scope (no `openat`/dirfd traversal). If a write or the post fails, the files written for that send are removed.
  - **Resolution before advertising:** Director prompts (`format_bounded_channel_blocks`) and `ab inbox` / `ab wait` / `ab msg read` text output render attachments inline after the author (` [image: /abs/repo/.autobuild/artifacts/attachments/img_<id>.png]`, other kinds as `[<kind>:<ref>]`) so CLI agents can open the image directly. Image paths are resolved canonically and must exist inside canonical `.autobuild/artifacts`; an unresolvable or escaping reference is shown raw as `image:<ref> (unresolved)`. JSON output is unchanged.
- `created_at TEXT NOT NULL`

### `tickets`
Local ticket store (when `[tickets].source = "local"`) and local mirror (when backed by an external stdio adapter such as `ab-tickets-github`). See [`design/tickets.md`](tickets.md) for the full canonical ticket primitives, `[tickets]` config, and stdio NDJSON adapter protocol.
- `id TEXT PRIMARY KEY` (e.g., `T-1`, `T-2` for `local`, or `#42` for `github`)
- `title TEXT NOT NULL`
- `body TEXT NOT NULL` (spec, acceptance criteria, out-of-scope)
- `status TEXT NOT NULL` (`triage` | `icebox` | `ready` | `in_progress` | `done` | `closed`)
- `target_branch TEXT NOT NULL` (defaults to repo config `base_branch`, e.g., `main-v2`)
- Canonical metadata columns (migrated online with backward-compatible defaults): `labels_json`, `priority` (`urgent` | `high` | `normal` | `low`), `assignees_json`, `blocked_by_json`, `blockers_resolved`, `unresolved_blockers_json`, `kind` (`work` | `node`), `parent_id`, `external_url`, `source`
- `created_at TEXT NOT NULL`, `updated_at TEXT NOT NULL`

### `builds`
One compact, mutable structured record per active or historical Build.
- `id TEXT PRIMARY KEY` (UUID or slug-stamped ID)
- `slug TEXT NOT NULL UNIQUE` (branch/channel friendly name, e.g., `sqlite-board`)
- `ticket_id TEXT REFERENCES tickets(id)`
- `target_branch TEXT NOT NULL`
- `branch TEXT NOT NULL` (e.g., `ab/sqlite-board`)
- `worktree_path TEXT NOT NULL`
- `status TEXT NOT NULL` (`active` | `waiting` | `blocked` | `ready_to_merge` | `merged` | `aborted`)
- `stage TEXT NOT NULL` (`init` | `planning` | `plan_review` | `coding` | `code_review` | `acceptance` | `reconciling` | `merging`)
- `summary TEXT NOT NULL DEFAULT ''` (short one-line status maintained by `lead`)
- `head_sha TEXT`
- `verify_receipt_id TEXT REFERENCES verify_receipts(id)`
- `verify_sha TEXT`
- `verify_status TEXT` (`none` | `passed` | `failed` | `dirty`)
- `blocked_reason TEXT`
- `turns_used INTEGER NOT NULL DEFAULT 0`
- `turns_budget INTEGER NOT NULL`
- `merge_approved_by TEXT`, `merge_approved_sha TEXT`, `merge_approved_at TEXT`
- `created_at TEXT NOT NULL`, `updated_at TEXT NOT NULL`

### `verify_receipts`
Immutable, tamper-evident records written strictly by `ab verify`.
- `id TEXT PRIMARY KEY`
- `build_id TEXT NOT NULL REFERENCES builds(id)`
- `commit_sha TEXT NOT NULL`
- `tree_sha TEXT NOT NULL`
- `clean INTEGER NOT NULL` (`1` if working tree had no uncommitted changes before and after run, else `0`)
- `passed INTEGER NOT NULL` (`1` if all commands exited 0, else `0`)
- `commands_json TEXT NOT NULL` (`[{cmd, exit_code, duration_ms}]`)
- `log_path TEXT NOT NULL` (relative path under `.autobuild/artifacts/`)
- `created_at TEXT NOT NULL`

### `leases`
Atomic TTL-backed locks enforced in SQLite transactions.
- `resource TEXT PRIMARY KEY` (e.g., `ticket:T-1`, `merge:main-v2`, `turn:lead:sqlite-board`, `worktree-write:sqlite-board`, `director:interactive`, `director:fallback-hold`)
- `director:fallback-hold` gates reactive Director dispatch after a give-up (see [`runtime.md`](runtime.md) §2). Its `holder` is `timer:<id>` naming the cooldown timer, and its `expires_at` equals that timer's `fire_at` (`retry_at`). `ab runner override|clear director` and `ab runner clear --all` delete it, cancel the timer, and enqueue a `fallback_hold_lifted` Director wake.
- `holder TEXT NOT NULL`
- `expires_at TEXT NOT NULL`
- `acquired_at TEXT NOT NULL`

### `wakes` & `timers`
Reactive trigger queue and self-scheduled future wakes.
- `wakes`:
  - `id INTEGER PRIMARY KEY AUTOINCREMENT`
  - `target TEXT NOT NULL` (e.g., `lead:sqlite-board` or `director`)
  - `reason TEXT NOT NULL` (`mention` | `specialist_done` | `timer` | `budget_alert` | `user_message` | `build_created` | `lead_turn_failed` | `fallback_hold_lifted` | ...)
  - `channel_id TEXT REFERENCES channels(id)`
  - `message_id INTEGER REFERENCES messages(id)`
  - `status TEXT NOT NULL` (`pending` | `running` | `done`)
  - `created_at TEXT NOT NULL`, `processed_at TEXT`
- `timers`:
  - `id TEXT PRIMARY KEY`
  - `target TEXT NOT NULL`
  - `channel_id TEXT NOT NULL REFERENCES channels(id)`
  - `note TEXT NOT NULL`
  - `fire_at TEXT NOT NULL`
  - `status TEXT NOT NULL` (`pending` | `fired` | `cancelled`)
  - `created_at TEXT NOT NULL`

### `specialist_jobs` & `turn_runs`
Execution queue for Specialists spawned by a Build Lead, plus full telemetry for every CLI turn.
- `specialist_jobs`:
  - `id TEXT PRIMARY KEY`
  - `build_id TEXT NOT NULL REFERENCES builds(id)`
  - `role TEXT NOT NULL` (`planner` | `plan-reviewer` | `coder` | `code-reviewer` | `tester` | `reconciler`)
  - `thread_id INTEGER REFERENCES messages(id)`
  - `prompt TEXT NOT NULL`
  - `write_access INTEGER NOT NULL` (`1` for `coder`/`reconciler`, `0` for read-only roles)
  - `status TEXT NOT NULL` (`queued` | `running` | `completed` | `failed` | `interrupted` | `cancelled`)
  - `resume_of_job_id TEXT REFERENCES specialist_jobs(id)` (nullable; set when the job resumes an interrupted job's native session, see [`runtime.md`](runtime.md) §2)
  - `exit_code INTEGER`, `transcript_path TEXT`, `result_summary TEXT`
  - `created_at TEXT NOT NULL`, `started_at TEXT`, `ended_at TEXT`
- `turn_runs`:
  - `id TEXT PRIMARY KEY`
  - `actor TEXT NOT NULL`
  - `build_id TEXT REFERENCES builds(id)`
  - `runner TEXT NOT NULL`, `model TEXT`
  - `started_at TEXT NOT NULL`, `ended_at TEXT`
  - `exit_code INTEGER`, `duration_ms INTEGER`, `transcript_path TEXT` (populated immediately on turn start as `runs/<turn_id>.log` so live UI tailers can stream while `ended_at IS NULL`)
  - `input_tokens INTEGER`, `output_tokens INTEGER`, `cached_tokens INTEGER`, `total_tokens INTEGER` (nullable additive telemetry columns, migrated online via double-checked `PRAGMA table_info` + `BEGIN IMMEDIATE` `ALTER TABLE` for existing databases)
  - `outcome TEXT` (`succeeded` | `failed` | `timed_out` | `interrupted`; nullable while running), `runner_session_id TEXT` (native CLI session/thread ID, persisted mid-turn when first observed), `resumed_from_turn_id TEXT REFERENCES turn_runs(id)` (nullable additive columns, migrated online; see [`runtime.md`](runtime.md) §2 and [ADR 010](../decisions/010-interrupted-turn-resume.md))
  - `override_scope TEXT` (nullable, additive): the runner-override scope the turn launched with (`NULL` when it used `autobuild.toml`). Dispatch inserts the row inside the launch-capture transaction (`Board::begin_turn_launch`).
- `actor_cursors`:
  - `actor TEXT NOT NULL`, `channel_id TEXT NOT NULL`, `last_read_message_id INTEGER NOT NULL DEFAULT 0` (`PRIMARY KEY (actor, channel_id)`)

### `runner_overrides` (ADR 009)
Ephemeral Director-driven runner overrides; see [`runtime.md`](runtime.md) §2 for resolution and failover semantics.
- `scope TEXT PRIMARY KEY` (`director`, `default`, or a build-scoped role)
- `runner TEXT NOT NULL`, `model TEXT`, `args_json TEXT` (replace config wholesale)
- `expires_at TEXT` (`NULL` = no expiry for an activated row)
- `set_by TEXT NOT NULL` (`director` | `user` | `system`), `reason TEXT NOT NULL DEFAULT ''`, `created_at TEXT NOT NULL`
- `source_turn_id TEXT`: for a system Director failover row, the failed primary turn (its transcript supplies the primary snippet if the fallback also fails)
- `activated_at TEXT`: `NULL` **only** while a system failover row is pending its first fallback launch; human/Director rows are activated at creation
- `pending_ttl_seconds INTEGER`: the `fallback_cooldown_seconds` snapshot taken at failover; kept after activation for audit
- `CHECK (activated_at IS NOT NULL OR (set_by = 'system' AND pending_ttl_seconds IS NOT NULL AND expires_at IS NULL))`
- **Active** at `now`: `activated_at IS NULL OR expires_at IS NULL OR expires_at > now`. **Prunable**: `activated_at IS NOT NULL AND expires_at IS NOT NULL AND expires_at <= now`. Pending rows are therefore never pruned; activated rows follow ordinary expiry.
- **Activation** happens inside the first Director launch-capture transaction that selects the pending row: `activated_at = launch time`, `expires_at = activated_at + pending_ttl_seconds`, guarded by a compare-and-swap on the scope revision. Activation does **not** bump the revision.
- **Revisions:** `counters` row `runner_override_rev:<scope>` is bumped exactly once by every set/clear (human or system failover) of that scope, never by pruning, activation, or give-up expiry alignment. An explicit clear bumps each named scope even when it has no row; `clear --all` bumps every cleared row's scope plus `director`.
- **Migration:** fresh databases create the table with its `CHECK`. A table from an intermediate development build lacking `activated_at`/`pending_ttl_seconds` is rebuilt transactionally (legacy rows get `activated_at = created_at`) so the `CHECK` is installed; the backfill never runs on an already-current table.

---

## 3. Channel Context Compaction

To keep fresh reactive turns fast and bounded on long builds:
1. Each `lead` turn receives: its `lead` skill, the current `builds` row, `channels.pinned_summary` (if set), any active/recently-finished `specialist_jobs`, all unread messages in `#build-<slug>` since `actor_cursors.last_read_message_id` (capped with a tail window if huge), and — under `## Cross-Channel Mentions / Directives` — any deduplicated, non-self-authored messages outside `#build-<slug>` referenced by the turn's claimed wakes (e.g., `@lead:<slug>` directives in `#merges` or `#escalations`), without mutating `actor_cursors` on those external channels. Reactive `director` turns similarly receive active builds (each including its `ticket_id` alongside its `slug` so the Director can resolve user ticket-ID references like "ticket 31" or `#42` directly), `#general`'s `pinned_summary` under `## Current Briefing` (bounded to `8 KiB` with an empty placeholder when unset), bounded unread repo-channel messages, and non-repo wake-referenced messages (e.g., an explicit `@director` mention inside `#build-<slug>`) under `## Cross-Channel Mentions / Directives` without mutating non-repo `actor_cursors`.
2. The `lead` SOP instructs the Lead to update `channels.pinned_summary` (`ab msg pin-summary ...`) whenever a major phase settles (e.g., plan approved, code review round complete), while the `director` SOP instructs the Director to maintain `#general`'s Briefing via `ab briefing set` only when open `NEEDS YOUR INPUT` items or non-obvious, high-signal `FYI` items actually change (omitting `FYI` by default during normal progress rather than repeating routine build status, and clearing with `ab briefing set --clear` when neither is present). Agents can inspect older history on demand via `ab msg read` (or the full Briefing via `ab briefing show`).

---

## 4. Internal Service Layer & `ab` CLI Contract

Every command below is implemented over a clean internal Rust service layer (`autobuild_core::service`) taking typed request structs and returning typed `Serialize` responses. Every `ab` subcommand supports `--json` for machine-readable output. This makes exposing an **MCP server facade** over the exact same operations straightforward later without duplicating Board logic.

### Actor Identity & Scoping
- Spawned agents receive `AB_ACTOR` (e.g., `lead:sqlite-board`, `coder:sqlite-board`), `AB_ROLE`, `AB_REPO_ROOT`, `AB_TURN_ID`, and — for build-scoped turns (`lead` and specialists) — `AB_BUILD`, `AB_BUILD_BRANCH`, and `AB_TARGET_BRANCH` in their environment (see [`docs/design/runtime.md`](runtime.md) §2 for the full environment contract across headless turns, `ab director`, and `ab verify`).
- Human invocations default to `user`; an interactive Director session runs with `AB_ACTOR=director` (e.g., via `ab director` or shell env).
- An empty `AB_ACTOR` counts as unset. The actor `user` is never resolved while `AB_TURN_ID` or `AB_ROLE` is set, whether by default or via an explicit `AB_ACTOR=user`. The command refuses (``refusing to act as `user` ``), so an agent turn that loses or blanks `AB_ACTOR` cannot post as the human. Inherited identity applies on whichever Board `AB_REPO_ROOT` names, and that root must match the current directory's repository ([`runtime.md`](runtime.md) §2 "Repository Root Resolution & Inherited-Environment Guard").
- Scope: this guard covers identity resolved from the environment by `Service::from_env` (every CLI command, plus `ab up` / `ab ui` startup). The HTTP Web UI and the TUI's human actions construct an explicit `user` service on purpose and are outside it. It is not an unqualified guarantee that no turn can ever produce a `user` message.
- Commands enforce role authority deterministically (e.g., only `director` or `user` may call `ab merge approve`, `ab build budget`, `ab build abort`, or `ab briefing set`).

### CLI Surface (Bootstrap)

| Command | Who Calls It | Behavior |
|---|---|---|
| `ab init` | `user` | Initializes `.autobuild/board.db`, default channels, starter `autobuild.toml`, and vendored skills in `.agents/skills/ab-*`; syncs relative `.claude/skills/ab-*` symlinks when `.claude` exists or any role uses `runner = "claude"`; and emits non-fatal warnings if leftover 1.x skill artifacts are detected. Refuses (writing nothing) when an inherited `AB_REPO_ROOT` does not match the current directory's repository. |
| `ab up` | `user` | Starts the local supervisor daemon (runs reactive `lead` wakes, `specialist_jobs`, `timers`; respects `director` mode). |
| `ab director` | `user` | Launches the configured native interactive CLI (`claude`, `codex`, `agy`) with `AB_ACTOR=director` and the `director` skill loaded. |
| `ab status` | `user`, `director` | Renders concise overview of all active/recent Builds, running turns, pending merges, and escalations, plus active runner overrides (including a pending Director failover row) and any Director fallback hold. JSON adds `runner_overrides` and `director_fallback_hold` (`{ until, timer_id }`). |
| `ab runner override <scope> --runner <r> [--model <m>] [--arg <a>]... [--ttl <dur>] [--reason <text>]` / `ab runner clear <scope> \| --all` / `ab runner list` | `director`, `user` | Sets, clears, or lists ephemeral runner overrides (ADR 009) in one `IMMEDIATE` transaction with a wake-free `#general` notice. Touching `director` (or `--all`) lifts an active Director fallback hold and supersedes a pending failover row. JSON outputs include `hold_lifted` and `superseded_pending`. |
| `ab inbox` | `director`, `user` | Shows unread messages across `#merges`, `#escalations`, `#intake`, and `#general`, plus any non-repo messages referenced by pending wakes (e.g., `@director` mentions in `#build-<slug>`). With `--ack`, advances repo-channel read cursors and completes pending wakes without mutating non-repo cursors. |
| `ab wait --for <actor> [--timeout <s>]` | `director`, `user` | Blocks until a new Wake or unread message arrives for `<actor>` (or timeout expires), printing the trigger so an interactive Director can monitor live builds without polling loops. |
| `ab ticket create\|list\|show\|update\|block\|unblock\|validate` | `user`, `director` | Manages tickets via the configured source (`local` SQLite Board or out-of-process stdio adapter such as `ab-tickets-github`), supporting `icebox`, `create_labels`, priority, assignees, blockers, and integration trees (see [`design/tickets.md`](tickets.md)). |
| `ab build start <ticket_id> [--slug <slug>] [--target <branch>]` | `director`, `user` | Acquires ticket lease, creates Git worktree + `ab/<slug>` branch + `#build-<slug>` channel + `builds` row, and enqueues initial Wake for `lead:<slug>`. |
| `ab build list\|show [slug]` | Any | Inspects Build record(s), latest Verify Receipt, and active Specialists. |
| `ab build update --stage <s> --status <s> --summary <text> [--blocked <reason>]` | `lead`, `director` | Updates Build status/stage/summary. |
| `ab build budget <slug> --add <n>` | `director`, `user` | Grants additional turns to a paused/budget-capped Build and re-wakes its `lead`. |
| `ab build abort <slug> [--reason <text>]` | `director`, `user` | Marks an active or blocked Build `aborted`, cancels queued specialist jobs, drains pending `lead:<slug>` wakes, cancels pending build timers, releases its ticket lease, resets an `in_progress` ticket to `ready`, removes its worktree and `ab/<slug>` branch, and posts audit notices to `#build-<slug>` and `#general`. |
| `ab msg post <channel> <body...> [--thread <id>] [--attach <kind:ref>]` | Any | Appends a message to a channel/thread, parses `@mentions`, and enqueues appropriate Wakes. |
| `ab msg read <channel> [--thread <id>] [--since <id>] [--limit <n>]` | Any | Reads messages from a channel or thread. |
| `ab msg pin-summary <channel> <text>` | `lead`, `director`, `user` | Updates the channel's rolling summary used to seed fresh reactive turns. Remains backward-compatible for `general` (sharing `#general`'s `pinned_summary` column with `ab briefing`; note that `lead:*` retains legacy write access via `pin-summary`, whereas `ab briefing set` strictly enforces `director`/`user` authority). |
| `ab briefing show` | Any | Prints the current Director Briefing (`#general`'s `pinned_summary`, or `(no briefing set)` when unset/blank). |
| `ab briefing set [<text> \| --file <path> \| --stdin \| --clear]` | `director`, `user` | Replaces or clears the Director Briefing (`#general`'s `pinned_summary`), immediately refreshing TUI/Web SSE consumers. Inline `<text>` accepts leading `-` (e.g., FYI-only bullets); empty/whitespace input clears to `NULL`. |
| `ab spawn <role> --prompt <text> [--thread <id>] [--force]` | `lead` | Queues a Specialist job (`planner`, `plan-reviewer`, `coder`, `code-reviewer`, `tester`, `reconciler`) in the current Build's worktree. Rejects duplicates when an active (`queued`/`running`) job for the same `(build_id, role)` already exists unless `--force` is passed. |
| `ab timer set --in <duration> --note <text>` / `ab timer cancel <id>` | `lead`, `director` | Schedules or cancels a future self-Wake. |
| `ab verify` | `coder`, `lead`, `user` | Runs configured verification command(s) in the current Build worktree and writes an immutable `verify_receipts` row bound to `HEAD` SHA. |
| `ab merge approve <slug> [--waive-verify <reason>] [--allow-active-children]` | `director`, `user` | Enforces the active-children merge guard (refusing while non-merged, non-aborted children target `ab/<slug>` unless `--allow-active-children`), checks a clean passing Verify Receipt for `HEAD`, acquires `merge:<target_branch>` (and `worktree-write:<parent>` when targeting an active parent build), merges locally (including directly into a clean checked-out linked worktree), marks the Build `merged`, cleans up worktree/branch, posts confirmation, and best-effort updates/wakes any active parent Integration Branch build (invalidating stale verification). |
| `ab tail [channel]` | `user` | Streams new Board messages live in the terminal (simple polling tail for bootstrap observability). |
