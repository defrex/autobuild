# Design: Durable Local Board

Product: [ADR 031](../decisions/031-multiple-directories.md) defines the coordination model. The Board records stable identities independently of display names. Build-level Git fields describe the compatibility view of a sole change.

## Multi-directory record boundaries

### Build completion and abort

A Build closes in one immediate transaction. Only an automatic Build with exactly one change uses the landing journal for this. Explicit success and abort create one `build_terminals` row keyed by Build ID with outcome, actor, summary, cancellation counts, warnings, remote ticket action and retry state, owed intake IDs and notice progress. Each registered change has one `terminal_cleanup` row. Historical settled attempts need no backfill. Pending effects reserve the ticket channel, branch and worktree against reuse.

Check ownership and pending intents at commit. Success requires complete authenticated journals for every change and no unresolved integration consumers, targeting intents or pending child finalizations. Abort clears unlanded approvals and leaves landed changes and verification history intact. Drain queued jobs, timers and unclaimed wakes across all Build instances. Release only this attempt’s claim.

### Landing a named change

The landing commit selects a change by immutable ID, rechecks the PR binding and records a signed journal. For explicit completion or several changes, settle the row immediately with Build effects inapplicable. Keep ticket claims, jobs, dependents and worktrees intact. Serialize target writes by repository and branch, and fence registration against a source currently landing. Invalidate only the bound parent change and notify its Build Lead once.

### Specialist bindings

Store the root instance ID, Build ID and nullable change ID on every job. A successor must match all three, role and write access. Resolve duplicate and latest-attempt checks by Build, role and nullable change. Record the launch directory in `instance_home_pins` and the selected worktree pin and resource in `specialist_targets`. Upgrade with the supervisor stopped. Match historical homes to unambiguous changes, keep unbound readers and refuse unresolved live writers.

Credit reports by turn and instance in the Build channel. During terminal settlement insert a suppressed fallback when needed and one wake with unique `wakes.specialist_job_id` for the recorded Lead. Keep all job references when coalescing wakes. Automatic successors and finalization cancellations do not signal completion.

### Evidence integrity

Store the private 32-byte `evidence.key` beside `board.db`. Back up and restore them together. The `evidence` table holds versioned HMAC-SHA256 tags in separate domains for receipts, queued approvals and finalization journals. Sign receipt ownership, revision, outcomes, command records, relative log path and timestamp. Sign approval identity, source commit and tree, target, actor, overrides and context separately from the landing result. Logs are diagnostic. This detects record edits by someone without the key. It cannot detect a complete rollback or protect against control of the signing key.

On upgrade, validate associations and seal unsigned history once as version 0 in the migration transaction. This preserves facts as trusted at upgrade time. Incomplete legacy approvals confer no new authority. New evidence uses version 1. Fence older writers, retain the original receipt IDs and pointers, and never recreate missing keys or tags on reopen. Inspection isolates invalid evidence. Trust decisions require successful authentication.

### Named changes and recovery

`change_origins` stores each immutable physical destination and nullable base ref and SHA. Upgrade preserves deleted historical paths and leaves unknown bases null. A mutable head never supplies a historical base. `change_intents` journals the normalized request, setup digest, frozen starting SHA, phase, pin, stable attempt and rotating token. Reserve a name per Build, a branch per Git common directory and a physical path across the Board. Check start reservations, live changes and incomplete landing cleanup in the same immediate transaction. Settled historical changes release their resources.

A successful creation consumes its lease and intent with the change, origin, Build timestamp and audit entry. Registration commits directly after read-only Git checks. `change_history` records the actor and operation, including abandoned resources on dismissal. Abort rechecks the complete attempt and change sets under lock before releasing inactive reservations. Never delete a committed change through dismissal.

### Start intent and completion

Each Build stores immutable `completion_mode`. Upgrade assigns `automatic` to existing single-change attempts and `explicit` to other attempts. New generic starts record explicit completion even if they later have one change. Build event snapshots include mode and change count. The commit converts the ticket lease to Build ownership for at least a day, deletes the intent, binds the channel, pins the Lead and posts the ticket kickoff in one transaction.

`start_intents` reserves the internal ticket, slug, repository and branch pair, and physical worktree path. The request records ownership, inheritance, home selection, completion mode, target and setup fingerprint. The configured setup leases renew together. An identical retry can rotate the token after both leases lapse. The stable attempt ID identifies the provisioning lock and Git reflog entry.

Provisioning proceeds through `reserved`, `creating`, `created`, optional `setup_running`, and `setup_done`. Planning skips Git and setup. Recovery checks registration, directory identity, branch ownership and starting SHA. Before setup it requires a clean checkout. After setup it allows generated files. External updates use `tracker_writing` and `tracker_done`. Confirm interrupted writes upstream. A known failure records `rolling_back` before compensation and removes the intent only after complete cleanup. Interrupted setup or rollback, changed resources and `cleanup_failed` require manual reconciliation. A retained intent prevents a fresh attempt under another slug. Explicit checkout dismissal of `setup_running`, `rolling_back` or `cleanup_failed` takes the attempt lock and rechecks ownership, attempt, token and phase in an immediate transaction. Active claims, live ticket, reset or attempt leases and orphan holds block dismissal. Delete only that intent and its own expired setup leases.

### Ticket claims and attempts

The Board keeps `tickets.id` as the foreign key and enforces uniqueness of `(source_id, canonical_id)`. Reserve ticket and attempt slug together before setup. Recheck the token, blockers and inherited owner on commit. A unique index prevents simultaneous active attempts even after lease expiry. A pending terminal update prevents reclaiming the ticket.

`build_channels` records each attempt’s channel. `ticket_channels` selects the reusable channel, and `channels.build_id` routes new work to the current attempt. Upgrade preserves legacy channels and prefers the active attempt, otherwise the newest by creation time and ID. Conflicting active claims abort migration. Build events capture the ticket source and canonical ID at event time.

### Assigned Project Leads in a checkout

Each Build stores an immutable `project_lead_instance_id` in addition to its Build Lead. The upgrade binds existing attempts to the original singleton, including terminal attempts, and fences earlier writers. An explicit checkout starts without an implicit Director. Shared messages retain their destination on replies. On explicit Boards an agent reads its destinations and wake references, including processed mentions, before pagination. Human history remains complete.

### Migrated checkout Director

Initialize routing from the intended primary before first sync, including promotion without an existing Board. Fresh explicit checkouts have no implicit Director row, even among disabled agents. Store the intake instance separately from each Build’s assigned owner. A missing intake leaves its indicators idle.

The standalone `director_migration` singleton records version, original instance, preferred name, active flag, generation and private snapshot digest. The immutable default instance ID and role stay `director`. Reserve both spellings for that ID and update its display address, intake and explicit routing atomically. Reverse only a recorded migration on return to a legacy primary. Retain reservations for reapplication. Builds, sessions, overrides, timers, holds and message history stay keyed to the original instance. Profiles import settings without aliases.

### Standalone assignments

Reserve the permanent address, record the requester, permission ceiling, instruction, shared destination and optional thread, pin the home and enqueue the initial wake in one transaction. A profile needs no synthetic Director. Upgrade with the supervisor stopped, replacing earlier writer guards and provisioning chat instances before their DM channels. Preserve prior names, cursors and history. Verify an older canonical home digest before converting it to declaration-based identity.

`instance_home_pins` keeps the requested and physical paths, device and inode where supported, and a separate home hold. `turn_bindings` snapshots this identity and links attempts to initial work. During terminal settlement mark completion once. If no attributable reply in the requested thread exists, post a system notice there. Report failure even after progress. Enqueue one `assignment_done` wake to a still-active managed requester. Later turns and resumable interruptions cannot repeat completion.

`terminate` sets the assignment to `terminating`, closes delivery and cancels pending work. The supervisor cancels the process group and reconciles uncertain orphans. Termination wins over a later runner result or assume-dead resolution. Record the interrupted turn with cause `terminated` and complete its wakes even during crash recovery. Mark unfinished work cancelled and retire only after no open turn remains. Never reuse the address.

### Named changes on disk

The `builds` table anchors coordination. Each row in `changes` has a stable ID and a nonblank name unique within its Build. The canonical Git common directory identifies the local repository. Store the main checkout separately from the worktree. An integration destination references a change in the same repository whose branch equals the target.

The read-only `build_compat` view projects Git fields only when there is exactly one change. With zero or several changes, Build reads and event snapshots have null Git fields. The Lead launches in its recorded home. A new read-only specialist uses the sole worktree when available and otherwise uses the Lead home. Retries keep their instance home. Write access requires a selected worktree. Adding a change cannot cross a writer, hold or landing claim.

Stop the supervisor before upgrading. The transaction converts each attempt to one owned change named `default` with ID `legacy:<build-id>`. That name has no selection priority. Surviving worktrees must match their registered repository. Deleted worktrees need unambiguous checkout evidence. Conflicting or missing evidence rolls back the upgrade. Old writers lack the `ab_change_writer_v6()` function required by every table. The removed forge event Build index and column also cause old migration transactions to roll back.

### Instance storage in the single-checkout upgrade

The initial address doubles as an immutable Board-local ID. This preserves existing `turn:<id>` leases, including orphan holds. The name registry binds aliases to that ID and retains retired names. A Build records its lead. A specialist has a distinct `<role>:<root-job-id>` identity for each independent job, inherited by every retry. The familiar `<role>:<slug>` author label can describe multiple specialists. Only an attributable turn counts as a specialist report.

Upgrade under one immediate transaction with event recording suspended. Stop the old supervisor first. The migration refuses live ownership and inconsistent claims or lineage. On failure the original Board remains intact. Reopen with the new binary to retry. After conversion older SQLite clients can read history but cannot mutate Board tables. Existing channel IDs, DM history, session evidence and cursor progress stay in place. Configuration sync activates enabled defaults and retains disabled actors’ pending work.

These are logical invariants. The SQL and actor examples below describe the original layout. Replace singleton keys and required Git columns as follows.

| Record | Durable identity and state |
|---|---|
| Instance | Board-unique ID, role, unique address, launch home, lifecycle, optional Build and assignment. Bind aliases to the same ID. |
| Ticket coordination | Source plus canonical ticket ID, one channel and at most one active Build. Retain that channel across retries, linking attempts without discarding old messages. |
| Build | Independent ID and slug, ticket link when applicable, channel, Build Lead and responsible Project Lead IDs, status, stage, summary, budget and optional parent. No required branch. |
| Change | ID and unique name within a Build, repository identity, main checkout, worktree, cleanup ownership, branch, target, optional integration destination, head, verification evidence, PR and landing state. |
| Assignment | Instance, requesting actor, optional Build and change, job lineage, permissions and completion destination. Store the effective launch context on turns. |

Use instance IDs for wake coalescing, inbox cursors, DMs, timers, leases, holds and session lineage. Retain role-wide limits where configured. A role label, channel name or parsed suffix cannot establish authority. Resolve mentions before enqueue. Preserve the channel ID and old slug aliases on upgrade. A retried attempt gets a fresh lead identity. Never redirect messages for retired instances to a replacement.

Backfill each old Git Build with one change. Preserve receipt validity against original evidence, pending finalizations, held writer locks, child targets and session history. Keep historical channels readable if multiple old attempts exist. Select the active attempt's channel or the latest historical channel for future work. Stop on ambiguous active claims. Make migrations transactional or resumable and fence old writers before changing keys. Read single-change compatibility fields from the same source of truth.

---

The **Board** is the durable storage and coordination bus for a repository. Every message, build record, ticket, lock, verification receipt, reactive wake, timer, and transcript link flows through it.

---

## 1. Storage Layout & Transport

All local Autobuild state lives inside the `.autobuild/` directory at the repository root. `ab init` keeps it out of Git by appending `/.autobuild/` to the repository's local exclude file (`info/exclude`), unless Git already ignores `.autobuild/` (e.g. via `.gitignore`, so the line is not duplicated). Repositories may list it in `.gitignore` either way. Untracked content here never blocks `ab merge approve` (ADR 014):

```text
.autobuild/
├── autobuild.toml      # Personal primary, when selected (durable user data)
├── skills/             # Personal customizations and baselines (durable user data)
├── local.toml          # Optional overrides in either layout
├── board.db            # SQLite database (WAL mode, busy_timeout = 5000ms, foreign_keys = ON)
├── artifacts/          # Saved verify logs, transcripts, plans, acceptance evidence
└── hooks/              # Per-hook command output logs (<name>.log, truncated above 1 MiB; ADR 020)
```

Build worktrees live outside the checkout, under `<XDG_STATE_HOME or ~/.local/state>/autobuild/worktrees/<repo>-<hash12>/<slug>` ([`runtime.md`](runtime.md) §3). Builds started before that move keep their recorded `.autobuild/worktrees/<slug>` until they merge or abort.

- Offline identity probes refuse a persistent WAL without its shared memory index. On startup, `ab up` can recover that index through SQLite after taking exclusive Board supervisor and transfer locks and checking that the database and its sidecars are regular files. Normal identity and ownership checks still apply.
- **Direct SQLite access:** Every `ab` CLI command opens `.autobuild/board.db` directly in WAL mode with immediate write transactions (`BEGIN IMMEDIATE`). Agents and humans can read and write reliably even if the supervisor daemon restarts, with no IPC socket fragility.
- **Bounded connections (`Board::open_with`):** `Board::open` installs the 5 s busy timeout and retries `journal_mode = WAL` up to 40 × 25 ms. `Board::open_with(path, &OpenOptions)` lets a caller replace both: `BusyPolicy::Handler(fn)` is installed immediately after `Connection::open` and before the first PRAGMA, the WAL retry takes a `RetryBudget` (attempts, backoff, a cancel check and a stop-aware sleep), and `no_checkpoint_on_close` sets `SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE` first so even a connection dropped after a failed open never checkpoints. Hook threads use this with a stop-aware 250 ms slice ([ADR 020](../decisions/020-command-hooks.md)).
- **Daemon polling / reactivity:** The local supervisor daemon (`ab up`) watches `.autobuild/board.db` on a short poll interval (e.g., 250–500ms, near-zero idle CPU on local SQLite) for due Wakes, due Timers, and queued Specialist spawns.
- **Bounded reads by design:** Because each Build carries its current structured state directly in `builds`, dashboard queries and `ab status` never replay message history. Channel reads occur only when rendering a conversation or assembling an agent turn's context.

---

## 2. Core Data Model (SQLite Schema)

### `channels`
Named append-only message streams. Repo-wide channels (`general`, `intake`, `merges`, `escalations`) are seeded on `ab init`; each build creates a channel named by its slug (`<slug>`; builds before [ADR 028](../decisions/028-build-channels-named-by-slug.md) kept `build-<slug>`), linked by `build_id` rather than by name; declarative custom channels (`[channels.<name>]`, [ADR 024](../decisions/024-custom-channels-roles-and-schedules.md)) are synced as `kind = 'custom'` and preserved as read-only history if later removed or disabled in config. Direct messages (`dm-<peer>`, ADR 025) are created on demand by the user as `kind = 'dm'`.
- `id TEXT PRIMARY KEY` (e.g., `general`, `merges`, `user-feedback`, `1737-agent-chats`, legacy `build-sqlite-board`)
- `kind TEXT NOT NULL` (`repo` | `build` | `custom` | `dm`; migrated online in `migrate_inner` after dropping event triggers and before recreating them)
- `peer TEXT` (`kind = 'dm'` only: the stable ID of the Project Lead, reactive agent, `lead:<slug>` or a chat agent `<runner>-<n>`; [ADR 025](../decisions/025-direct-messages.md), [ADR 027](../decisions/027-agent-chats.md))
- `archived_at TEXT` (`kind = 'dm'` only: set by `ab dm archive`; an archived chat is read-only and hidden; reopening a Director/role/Lead chat clears it; ADR 027 §4)
- `build_id TEXT REFERENCES builds(id)` (`kind = 'build'` only; `idx_channels_build ON (build_id)`). The only build ↔ channel link: `Board::channel_for_build` / `build_for_channel` resolve it in both naming forms, and routing, prompts, the CLI, hooks, forge notices and the TUI never parse a channel name. A build's slug shares one namespace with channel ids (ADR 028 §3; see `ab build start`).
- `pinned_summary TEXT` (rolling concise summary maintained by `lead`, `director`, a custom channel's configured `responder`, or a DM's `user`/`peer` to bound fresh-turn context)
- `created_at TEXT NOT NULL`

### `chat_agents`
User-started raw harness sessions that are chat peers ([ADR 027](../decisions/027-agent-chats.md)).
- `peer TEXT PRIMARY KEY` (`<runner>-<n>`, e.g. `claude-1`; `n` per runner is never reused)
- `runner TEXT NOT NULL` (`claude` | `codex` | `agy`)
- `model TEXT` (NULL = the harness's own default)
- `created_at TEXT NOT NULL`
- No session column: the chat's one native session is derived from its own `turn_runs` (the latest resumable turn's native session id), like every other resumable actor ([`runtime.md`](runtime.md) §1 "Chat agents")

### `messages`
Append-only prose + structured attachments.
- `id INTEGER PRIMARY KEY AUTOINCREMENT`
- `channel_id TEXT NOT NULL REFERENCES channels(id)`
- `thread_id INTEGER REFERENCES messages(id)` (NULL for top-level messages)
- `author TEXT NOT NULL` (verified actor identity: `user`, `director`, `lead:<slug>`, `<specialist>:<slug>`, `<custom-reactive-role>`, `external:<name>` / `external`, `schedule:<name>`, `system`)
- `body TEXT NOT NULL` (markdown prose; internal ticket links use `[<label>](ticket:<id>)` — see [`interface.md`](interface.md) §2 "Internal Ticket Links")
- `mentions_json TEXT NOT NULL DEFAULT '[]'` (markdown code-aware parsed `@handle` targets: ignores fenced code blocks ```` ``` ```` / `~~~` and inline code spans with CommonMark backslash-escape parity, deduplicates in order of appearance, and handles unclosed backticks/fences gracefully in linear time). Handles are ASCII letters, digits, `-`, `_` and `:` after trimming surrounding `()[],.:;!?"'`; `external:<name>` handles additionally allow interior `.` and must carry a valid ADR 018 name ([ADR 019](../decisions/019-external-agent-mentions.md)), and `@external:` with no name is not a mention. Raw handles are stored; routing normalizes them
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
- `pr_url TEXT`, `pr_number INTEGER`, `pr_state TEXT` (`draft` | `open` | `merged` | `closed`), `pr_head_sha TEXT` (nullable PR linkage maintained via `ab build update --pr` and forge adapter events; see [`design/forge.md`](forge.md)). `pr_state` is set to `merged` by finalization only for a forge-backed landing; a `--local` landing keeps the cached forge state, and the journal's `source` records how the build landed. `merge_approval_json TEXT` (approval context of a queued forge merge, moved into `build_finalizations.approval_context_json` by the landing commit; may also hold a `queued_pr` dedupe marker that the transfer drops)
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
- `resource TEXT PRIMARY KEY` (e.g., `ticket:T-1`, `merge:main-v2`, `turn:lead:sqlite-board`, `worktree-write:sqlite-board`, `director:interactive`, `director:fallback-hold`, `supervisor`)
- `director:fallback-hold` gates reactive Director dispatch after a give-up (see [`runtime.md`](runtime.md) §2). Its `holder` is `timer:<id>` naming the cooldown timer, and its `expires_at` equals that timer's `fire_at` (`retry_at`). `ab runner override|clear director` and `ab runner clear --all` delete it, cancel the timer, and enqueue a `fallback_hold_lifted` Director wake. `ab timer list` shows that timer as `kind = fallback_hold`, and `ab timer cancel` refuses it while the hold is active.
- `holder TEXT NOT NULL`
- `expires_at TEXT NOT NULL`
- `acquired_at TEXT NOT NULL`
- **`supervisor`** is the fenced `ab up` ownership lease, holder `sup|<hostname>|<boot_id>|<pid>|<starttime>|<nonce>` (see [`runtime.md`](runtime.md) §1 "Supervisor lease"). It is acquired and taken over only by an exact-holder transaction. Generic `acquire_lease` and unconditional `release_lease(resource, None)` refuse it, and expiry never deletes it.
- **`orphan-hold:<turn_id>`** holders mark the `turn:*` / `worktree-write:*` leases of a held (unverifiable) orphaned turn. They **never expire**: `acquire_lease` never reaps them, `release_lease(resource, None)` never deletes them, and `get_active_lease` reports them as active regardless of `expires_at`, which is informational only. Only the holder-checked hold release (holder = `orphan-hold:<turn_id>` exactly) removes them.

### `wakes` & `timers`
Reactive trigger queue and self-scheduled future wakes.
- `wakes`:
  - `id INTEGER PRIMARY KEY AUTOINCREMENT`
  - `target TEXT NOT NULL` (e.g., `lead:sqlite-board`, `director`, or `<custom-reactive-role>`)
  - `reason TEXT NOT NULL` (`mention` | `specialist_done` | `timer` | `budget_alert` | `user_message` | `external_agent_message` | `schedule` | `channel_activity` | `build_created` | `lead_turn_failed` | `fallback_hold_lifted` | `skill_upgrade` | ...)
  - `channel_id TEXT REFERENCES channels(id)`
  - `message_id INTEGER REFERENCES messages(id)`
  - `status TEXT NOT NULL` (`pending` | `running` | `done`)
  - `created_at TEXT NOT NULL`, `processed_at TEXT`
  - `claimed_by_turn_id TEXT REFERENCES turn_runs(id) ON DELETE SET NULL` (nullable additive column, indexed). It is stamped in the turn's launch transaction for exactly the wakes the turn claimed, and the launch rolls back unless every claimed wake is stamped. Completion and crash recovery complete or requeue exactly the owned set (`WHERE claimed_by_turn_id = <turn> AND status = 'running'`). A requeue clears the owner, and a completion keeps it for audit.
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
  - `role TEXT NOT NULL` (`planner` | `plan-reviewer` | `coder` | `code-reviewer` | `tester` | `reconciler`, or any enabled custom `kind = "specialist"` role from `[roles.<name>]`; [ADR 024](../decisions/024-custom-channels-roles-and-schedules.md))
  - `thread_id INTEGER REFERENCES messages(id)`
  - `prompt TEXT NOT NULL`
  - `write_access INTEGER NOT NULL` (`1` for `coder`/`reconciler` and custom specialists with `write_access = true`, `0` for read-only roles)
  - `status TEXT NOT NULL` (`queued` | `running` | `completed` | `failed` | `interrupted` | `cancelled`)
  - `turn_id TEXT REFERENCES turn_runs(id) ON DELETE SET NULL` (the job's turn, set atomically in the launch transaction; `UNIQUE` where not NULL)
  - `retry_of_job_id TEXT REFERENCES specialist_jobs(id)` (the lineage link from a successor to its predecessor; `UNIQUE` where not NULL, so a job has at most one successor)
  - `retry_mode TEXT` (`resume` | `fresh_retry` | `fresh_continuation`; NULL for an original job)
  - `resume_of_job_id TEXT REFERENCES specialist_jobs(id)` (set exactly when `retry_mode = 'resume'`, equal to `retry_of_job_id`; see [`runtime.md`](runtime.md) §2)
  - `assignment_updated INTEGER NOT NULL DEFAULT 0` (`1` when `ab spawn --prompt` replaced the predecessor's assignment, rendered as `## Updated Assignment` and carried into successors)
  - `exit_code INTEGER`, `transcript_path TEXT`, `result_summary TEXT` (`interrupted: <cause>` for interrupted jobs)
  - `created_at TEXT NOT NULL`, `started_at TEXT`, `ended_at TEXT`
  - `spawn_override TEXT` (nullable, additive; ADR 009 amendment): JSON `{runner?, model?, args?}` requested by `ab spawn --runner/--model/--arg`. It is immutable once enqueued and copied to every successor. It is added with `ALTER TABLE` after the legacy rebuild step and never forces a rebuild.
  - **Lineage constraints.** These are NULL-safe, so every branch yields 0 or 1 and never NULL:
    ```sql
    CHECK ((retry_mode IS NULL) IS (retry_of_job_id IS NULL)),
    CHECK (CASE WHEN retry_mode IS 'resume'
                THEN retry_of_job_id IS NOT NULL
                 AND resume_of_job_id IS NOT NULL
                 AND resume_of_job_id IS retry_of_job_id
                ELSE resume_of_job_id IS NULL END)
    ```
  - **Migration.** Adding `interrupted` and the lineage columns rebuilds the table online:
    - `foreign_keys` is turned OFF outside the transaction and restored on every path;
    - rows are copied into a new table (`specialist_jobs_new`) whose self-references target `specialist_jobs`;
    - the old table is dropped and the new one renamed (it is never renamed away);
    - `foreign_key_check` runs before commit;
    - all four indexes are recreated: `status`, `build/role/status`, and the two unique lineage/turn indexes.
    
    Legacy rows get NULL lineage.
- `turn_runs`:
  - `id TEXT PRIMARY KEY`
  - `actor TEXT NOT NULL`
  - `build_id TEXT REFERENCES builds(id)`
  - `runner TEXT NOT NULL`, `model TEXT`
  - `started_at TEXT NOT NULL`, `ended_at TEXT`
  - `exit_code INTEGER`, `duration_ms INTEGER`, `transcript_path TEXT` (populated immediately on turn start as `runs/<turn_id>.log` so live UI tailers can stream while `ended_at IS NULL`)
  - `input_tokens INTEGER`, `output_tokens INTEGER`, `cached_tokens INTEGER`, `total_tokens INTEGER` (nullable additive telemetry columns, migrated online via double-checked `PRAGMA table_info` + `BEGIN IMMEDIATE` `ALTER TABLE` for existing databases)
  - Resume and reconciliation columns (nullable additive columns, migrated online; see [`runtime.md`](runtime.md) §1–§2 and [ADR 010](../decisions/010-interrupted-turn-resume.md)):
    - `outcome TEXT` (`succeeded` | `failed` | `timed_out` | `interrupted`; NULL while running). Legacy finished rows keep a NULL outcome and are never resume-eligible.
    - `outcome_cause TEXT` (`shutdown` | `lease-lost` | `orphaned` | `assumed-dead` | `timeout` | `liveness` | `build-merged` | `chat-archived` | `home-unavailable` | `terminated`, or NULL).
    - `runner_session_id TEXT` and `session_source TEXT` (`preassigned` | `observed` | `resumed`). This is the native CLI session or thread ID: preassigned at launch for fresh `claude` turns, persisted mid-turn when first observed for other runners, and the resumed ID for resumed turns.
    - `resumed_from_turn_id TEXT REFERENCES turn_runs(id)`.
    - `prompt_delivery TEXT`, a JSON delivery record of exactly what the turn was shown: per-channel `through` IDs and rendered cross-channel message IDs. It is cumulative across a resume chain.
    - `supervisor_holder TEXT` (the launching supervisor's lease holder, which includes its hostname) and `lease_holder TEXT` (the coordinator's `turn:` lease holder).
    - `proc_pgid INTEGER`, `proc_starttime INTEGER`, `proc_boot_id TEXT`: the process identity recorded right after spawn.
    - `reconcile_hold TEXT` (the reason a crashed turn could not be proven dead; non-NULL means **held**) and `reconcile_note TEXT` (a JSON audit of a manual `--assume-dead` resolution).
  - `override_scope TEXT` (nullable, additive): the runner-override scope the turn launched with (`NULL` when it used `autobuild.toml`). Dispatch writes it inside the atomic launch transaction, which also captures the effective runner.
  - `runner_args TEXT` (nullable, additive): JSON array of the effective args the turn launched with (NULL when none).
  - `override_layers TEXT` (nullable, additive): versioned JSON `{"v":1,"build":["default","coder"],"spawn":{…}}` naming the per-build scopes (lowest first) and the per-spawn request that contributed. It is NULL when neither did. Both columns come from the launch transaction's own capture.
  - `director_launch TEXT` (nullable, additive; T-58): versioned JSON `DirectorLaunchFacts` (`v`, `runner`, `model`, `args`, `selected_override`, `scope_rev`, `fallback`, `cooldown_seconds`) written in the launch transaction of reactive Director turns only. Recovery and `ab build reconcile` rebuild the ADR 009 failover inputs from it (`docs/design/runtime.md` §2). It is NULL on legacy rows and non-Director turns; malformed or unknown-version JSON is treated like NULL. It is not exposed in service/UI turn snapshots.
- `actor_cursors`:
  - `actor TEXT NOT NULL`, `channel_id TEXT NOT NULL`, `last_read_message_id INTEGER NOT NULL DEFAULT 0` (`PRIMARY KEY (actor, channel_id)`)

### `forge_events_seen` & `build_finalizations` (T-63)
- **`forge_events_seen`**: `dedupe_key TEXT PRIMARY KEY`, `build_id`, `seen_at`. Inbound forge-event deduplication, so restarts and repeated polling never re-post a historical review, comment or CI transition ([`design/forge.md`](forge.md) §3.2).
- **`build_finalizations`**: one row per merged build. It is inserted in the same transaction that commits `merged` and is the durable journal of the post-commit effects ([`design/forge.md`](forge.md) §5.1).
  - Durable inputs: `source`, `actor`, `merged_sha`, `sha_kind`, `pr_number`, `merged_by`, `target_branch`, `parent_build_id`, `approval_context_json` and `owed_intake_json`.
  - Per-step state: `cleanup_state` and `cleanup_result`, `ticket_state` and `ticket_attempts`, `refresh_state`, `parent_state` and `parent_result`, `intake_state`, and `notices_state`.
  - Bookkeeping: `next_attempt_at`, `last_error` and `completed_at`.
  - Builds merged before the table existed have no row and count as fully finalized.
- **`mechanical_upgrade_prs`** (ADR 030 §5) tracks ticketless upgrades independently of builds. A unique active branch reserves an `opening` row before push with the forge binding, target, base and head SHAs, kind, version, fingerprint, merged skill names and optional package manager and relative directory. Only `open` and `merged` require a PR number and URL. Retain terminal history including pre-publication escalations. The open list excludes reservations and pending install work. Each short immediate transaction guards the supervisor holder, compares the expected status, revision and immutable head, and commits notification timestamps, dedupe, message and wake together. Direct CLI calls pass no holder. External work runs outside transactions. A displaced supervisor stops before issuing another effect. The successor reconciles already-issued actions against the recorded commit.
- **`skill_upgrade_notices`** ([ADR 017](../decisions/017-skill-upgrades.md) §4.1): `fingerprint TEXT PRIMARY KEY` (embedded skill distribution), `version`, `message_id` (the `#intake` notice for shared, the `#general` notice for personal; `ON DELETE SET NULL`), `posted_at`. Deduplicates the `ab up` skill-upgrade notice across restarts. Silent landings allow a null message ID. Supervisor writes check ownership and direct CLI landings use the ordinary unguarded caller mode. The row and the notice commit in one transaction, and rows are deleted only when detection finds the baseline current ([`runtime.md`](runtime.md) §4 "Detection in `ab up`").
  - **Key namespace** ([ADR 023](../decisions/023-personal-by-default.md), #1667): shared rows keep the bare fingerprint; personal rows are `personal:<fingerprint>`. The scoped key is bound in both the insert and the `message_id` update. Clears and lists match their own namespace with a case-sensitive `GLOB` (`fingerprint GLOB 'personal:*'` personal, `NOT GLOB` shared), so neither layout's notice suppresses or clears the other's. No schema change.
  - **Limitation:** an older binary's unscoped clear also deletes personal rows, so after running one the personal notice can repeat once. Harmless.
- The finalizer serializes executors with the `finalize:<slug>` claim lease (per-run token, TTL 120s). The A6 parent sync holds `worktree-write:<parent>` under the per-run holder `finalize-parent|<token>`.

### `runner_overrides` (ADR 009)
Ephemeral Director-driven runner overrides; see [`runtime.md`](runtime.md) §2 for resolution and failover semantics.
- `scope TEXT PRIMARY KEY` (`director`, `default`, or a build-scoped role)
- `runner TEXT NOT NULL`, `model TEXT`, `args_json TEXT` (replace config wholesale)
- `expires_at TEXT` (always populated on new non-pending writes — `Board::set_runner_override` requires `ttl_seconds > 0` per [ADR 009 amendment (2026-12-21)](../decisions/009-director-runner-overrides.md#amendment-2026-12-21-required-expiry-for-repo-wide-overrides--director-prompt-visibility); nullable in SQLite for pending system failover rows and backward compatibility with legacy pre-enforcement rows)
- `set_by TEXT NOT NULL` (`director` | `user` | `system`), `reason TEXT NOT NULL DEFAULT ''`, `created_at TEXT NOT NULL`
- `source_turn_id TEXT`: for a system Director failover row, the failed primary turn (its transcript supplies the primary snippet if the fallback also fails)
- `activated_at TEXT`: `NULL` **only** while a system failover row is pending its first fallback launch; human/Director rows are activated at creation
- `pending_ttl_seconds INTEGER`: the `fallback_cooldown_seconds` snapshot taken at failover; kept after activation for audit
- `CHECK (activated_at IS NOT NULL OR (set_by = 'system' AND pending_ttl_seconds IS NOT NULL AND expires_at IS NULL))`
- **Active** at `now`: `activated_at IS NULL OR expires_at IS NULL OR expires_at > now`. **Prunable**: `activated_at IS NOT NULL AND expires_at IS NOT NULL AND expires_at <= now`. Pending rows are therefore never pruned; activated rows follow ordinary expiry.
- **Activation** happens inside the first Director launch-capture transaction that selects the pending row: `activated_at = launch time`, `expires_at = activated_at + pending_ttl_seconds`, guarded by a compare-and-swap on the scope revision. Activation does **not** bump the revision.
- **Revisions:** `counters` row `runner_override_rev:<scope>` is bumped exactly once by every set/clear (human or system failover) of that scope, never by pruning, activation, or give-up expiry alignment. An explicit clear bumps each named scope even when it has no row; `clear --all` bumps every cleared row's scope plus `director`.
- **Migration:** fresh databases create the table with its `CHECK`. A table from an intermediate development build lacking `activated_at`/`pending_ttl_seconds` is rebuilt transactionally (legacy rows get `activated_at = created_at`) so the `CHECK` is installed; the backfill never runs on an already-current table.

### `build_runner_overrides` (ADR 009 amendment)
Per-build **partial** runner overrides; see [`runtime.md`](runtime.md) §2 "Per-build and per-spawn overrides".
- `build_id TEXT NOT NULL REFERENCES builds(id) ON DELETE CASCADE`, `scope TEXT NOT NULL` (`default` or a non-Director role), `PRIMARY KEY (build_id, scope)`
- `runner TEXT`, `model TEXT`, `args_json TEXT`: each optional. `CHECK (runner IS NOT NULL OR model IS NOT NULL OR args_json IS NOT NULL)`
- `expires_at TEXT` (`NULL` = no expiry), `set_by TEXT NOT NULL`, `reason TEXT NOT NULL DEFAULT ''`, `created_at TEXT NOT NULL`
- No revision counter and no pending state. Set and clear are one `IMMEDIATE` transaction each, with a wake-free `#general` notice. Set re-reads the build in that transaction and refuses `merged`/`aborted`.
- **Clear scopes:** `ClearOverrides::BuildScopes` / `BuildAll` (`ab runner clear --build <slug> <scope>|--all`) delete only that build's rows. They never bump a revision, lift the Director hold or wake anyone. `ClearOverrides::All` (bare `--all`) also deletes every row of this table, in the same transaction as the repo-wide clear.
- **Pruning:** the supervisor tick deletes rows of finished builds silently, and expired rows with an expiry notice.
- Older binaries ignore this table, `specialist_jobs.spawn_override` and the new `turn_runs` columns: they launch without the per-build/per-spawn layers.

### `reconcile_requests`
Administrative `ab build reconcile … --assume-dead` requests. The CLI writes them, and only the supervisor applies them under its own lease (see [`runtime.md`](runtime.md) §1).
- `id TEXT PRIMARY KEY`
- `batch_id TEXT NOT NULL` (one per CLI invocation; a live member anywhere in the batch refuses the whole batch)
- `turn_id TEXT NOT NULL REFERENCES turn_runs(id) ON DELETE CASCADE`
- `actor TEXT NOT NULL`, `reason TEXT NOT NULL`
- `status TEXT NOT NULL` (`pending` | `applied` | `refused` | `superseded`)
- `result TEXT` (JSON: live PIDs, unknown reasons, or the resolving outcome), `created_at TEXT NOT NULL`, `processed_at TEXT`
- `UNIQUE (turn_id) WHERE status = 'pending'`; `idx_reconcile_requests_batch ON (batch_id) WHERE status = 'pending'`

### `board_events` & `hook_cursors` (ADR 020)
The command-hook event journal and per-hook delivery cursors ([`runtime.md`](runtime.md) §1 item 6, [ADR 020](../decisions/020-command-hooks.md)).
- **`board_events`:** `id INTEGER PRIMARY KEY AUTOINCREMENT` (the envelope `seq`; never reused), `source TEXT NOT NULL` (`message` | `build_insert` | `build_stage` | `build_status` | `briefing` | `build_orphaned` | `director_failover` | `director_gave_up`), `build_id TEXT` (no FK: rows survive build deletion), `payload_json TEXT NOT NULL` (complete event-time snapshot), `created_at TEXT NOT NULL`; `idx_board_events_created ON (created_at)`. No other constraints, so ordinary data cannot fail the insert.
- **Triggers** (`CREATE TRIGGER IF NOT EXISTS`, versioned `_v1`), each writing in the observed statement's transaction:
  - `trg_board_events_messages_v1` (AFTER INSERT ON `messages`): `message_id`, `channel`, `thread_id`, `author`, `mentions`, `created_at`, `body` (first 65 536 characters) and `body_truncated`; for build channels (any message whose channel links a build through `channels.build_id`, in either naming form) also the build and ticket snapshot.
  - `trg_board_events_builds_insert_v1` (AFTER INSERT ON `builds`): build/ticket snapshot plus `status`, `stage`, `summary`, `blocked_reason`.
  - `trg_board_events_builds_update_v1` (AFTER UPDATE OF `status`, `stage` ON `builds`): a `build_stage` row (`from`, `to`, `status`, `prev_status`, `summary`) when the stage changed, then a `build_status` row (`from`, `to`, `stage`, `prev_stage`, `summary`, `blocked_reason`) when the status changed. Same-value updates emit nothing.
  - `trg_board_events_briefing_v1` (AFTER UPDATE OF `pinned_summary` ON `channels`, `general` only, value changed): `text`, `had_text`.
  - The build snapshot is `{id, slug, ticket_id, branch, target_branch}`; the ticket snapshot is `{id, title}` with the title read at event time.
- **Explicit rows** (`Board::record_event_tx`, in the caller's transaction): `build_orphaned` from the health-check enqueue, one per orphaned non-terminal build (build snapshot, `status`, `stage`, `last_post_at`, `last_post_author`); `director_failover` and `director_gave_up` from `failover.rs` (`turn_id`, `status`, `runner` and `fallback` as `{runner, model, args}`, `fallback_attempt`, `cooldown_seconds`, `retry_at`).
- **`hook_cursors`:** `hook TEXT PRIMARY KEY`, `incarnation TEXT NOT NULL` (random token minted on insert; every write and retirement checks it), `last_event_id INTEGER NOT NULL`, `delivered INTEGER NOT NULL DEFAULT 0`, `last_success_at`, `last_attempt_at`, `next_attempt_at`, `failing_since` (UTC RFC3339), `attempts INTEGER NOT NULL DEFAULT 0`, `last_error`, `failure_reported INTEGER NOT NULL DEFAULT 0`, `created_at`, `updated_at`. A row is inserted at `MAX(board_events.id)` (start from now). All writes go through the supervisor guard; only the hooks housekeeper deletes rows (explicit `(hook, incarnation)` targets) or prunes `board_events`.
- **Migration guidance:** `migrate_inner` drops every name in `EVENT_TRIGGER_NAMES` as its **first** statement and recreates the journal tables, index and triggers as its **last**, inside one `BEGIN IMMEDIATE` transaction, so every table rebuild in between runs without a trigger referencing `tickets` or `builds` and no write is missed. Keep future table rebuilds inside `migrate_inner`; a rebuild done elsewhere, or a change to a column a trigger reads, must drop and recreate (or re-version) the triggers itself. `schema_is_current` also checks both tables, the `incarnation` column, the index and all four triggers.

### `board_settings` (#1599)
Install-level Board preferences that change at runtime. They live here, not in the checked-in `autobuild.toml`.
- `key TEXT PRIMARY KEY`, `value TEXT NOT NULL`, `source TEXT NOT NULL` (`detected` | `set`), `set_by TEXT` (the actor for `set`; `NULL` for `detected`), `updated_at TEXT NOT NULL`.
- **`display_timezone`**: the IANA zone (e.g. `America/Toronto`) Mission Control renders every human-facing time in ([`interface.md`](interface.md) §2 "Times & display timezone").
  - **Seed on boot:** `ab up` and `ab ui` (real Board, including `--dump-frame`) store the host zone as `detected` when the key is unset: `TZ` if it is a valid IANA name (a leading `:` is allowed), else the system zone, else `UTC`. `INSERT OR IGNORE`: a seed never overwrites, so later boots under another `TZ` change nothing.
  - **Set:** `ab timezone set <zone>` (`director` / `user`) validates with `chrono-tz` (case-insensitive, stored canonically) and upserts `source = 'set'`, `set_by = <actor>`. Unknown names are rejected before any write.
  - **Read:** a missing row (or table), or a stored name this build cannot parse, resolves to `UTC` with source `unset`, never the host zone.
- **`supervisor_runtime`** ([ADR 021](../decisions/021-update-alerts-and-restart.md)): JSON `{"v":1,"holder":<supervisor_holder>,"running_version":<semver>,"on_disk_version":<semver|null>,"checked_at":<RFC3339>}` written only by `ab up` under its supervisor ownership guard (initialized at startup with `on_disk_version = null`; the on-disk binary probe sets `on_disk_version` only to a strictly newer semver, and rewrites the row only when that value changes, so `checked_at` is when it last changed). Readers treat it as restart-ready only when `on_disk_version` parses and is newer than `running_version`; an unknown `v` or bad JSON reads as absent. A clean `ab up` exit deletes it in the same transaction that releases the `supervisor` lease, only while that lease is still ours and only when the row names our holder (or is unparseable); a kept or lost lease keeps it (#1613). Readers split by where they run:
  - **Out-of-process readers** (`ab status`, the `ab restart` JSON echo, Mission Control in `ab up` and standalone `ab ui`) use `Board::live_restart_rows`: a row shows only while the `supervisor` lease names its holder **and** a fresh `ab up` would not take that lease over (runtime.md §1 precedence: a dead or reused same-host PID, or another `boot_id`, is stale; a cross-host or unrecognised holder stays live until the lease expires; an unverifiable probe stays live). Otherwise it reads as absent, so a `SIGKILL` or power loss never leaves a ghost supervisor. A supervisor dying changes no Board row, so the TUI also re-checks liveness on every poll and reloads when the result flips.
  - **In-supervisor readers** (the restart step, reactive Director prompts and health checks) run only inside the live `ab up` that owns the lease and read `board_settings` directly.
  - Changes invalidate TUI snapshots via `settings_digest`.
- **`restart_request`** ([ADR 021](../decisions/021-update-alerts-and-restart.md)): JSON `{"v":1,"incarnation":<supervisor_holder>,"mode":"when_idle"|"now","requested_by":<actor>,"reason":<text>,"requested_at":<RFC3339>}` written by `ab restart` (`director`/`user` only) and cleared by `ab restart --cancel`, by the supervisor before re-exec, on fresh startup when `incarnation` does not match the new holder, and with the lease on a clean `ab up` exit (as for `supervisor_runtime`). The write transaction requires an unexpired supervisor lease whose holder passes the startup liveness check. Refusal leaves any existing request untouched. Cancellation requires no live supervisor. Out-of-process readers show it only under the same live-lease rule as `supervisor_runtime`, matching `incarnation` against the lease holder.
- **Change detection:** `BoardChangeSnapshot.settings_digest` hashes every row, so the TUI reloads a changed zone, on-disk upgrade availability, or pending restart state on its normal poll with no restart.
- **Migration:** additive. The table is in `schema.sql` and `schema_is_current` requires it, so an existing Board gains it on the next `open_and_init`. Older clients never look for it and keep working on a migrated `board.db`.

### `role_circuit_breakers` & `schedule_state` (ADR 024)
Durable runtime state for custom reactive role loop backstops and declarative scheduled messages ([ADR 024](../decisions/024-custom-channels-roles-and-schedules.md), [`runtime.md`](runtime.md) §1 & §5). Both tables are additive.
- **`role_circuit_breakers`:** `role TEXT PRIMARY KEY`, `paused INTEGER NOT NULL DEFAULT 0`, `paused_at TEXT`, `reason TEXT`, `turns_in_window INTEGER NOT NULL DEFAULT 0`, `window_floor_at TEXT`, `resumed_by TEXT`, `resumed_at TEXT`, `updated_at TEXT NOT NULL`. Written by the supervisor when a reactive custom role or chat agent hits `max_turns_per_hour` (`paused = 1`, posting one `#escalations` `@director` notice; a chat agent instead gets one `system` notice in its own unarchived DM that wakes nobody, ADR 027 §3), and cleared by `ab role resume <name>` (`paused = 0`, `window_floor_at = now`).
- **`schedule_state`:** `name TEXT PRIMARY KEY`, `config_fingerprint TEXT NOT NULL` (hash of `(cron, effective_timezone, channel)`), `next_fire_at TEXT NOT NULL` (UTC RFC 3339), `last_fired_at TEXT`, `last_message_id INTEGER REFERENCES messages(id) ON DELETE SET NULL`, `fire_count INTEGER NOT NULL DEFAULT 0`, `updated_at TEXT NOT NULL`. Maintained by the supervisor under its ownership lease; brand-new schedules initialize `next_fire_at` strictly after `now`, config/timezone changes recompute `next_fire_at` strictly after `now`, and removed or disabled schedules have their row deleted so re-enabling starts cleanly from `now`. Manual `ab schedule run <name>` updates `last_fired_at`, `last_message_id`, and `fire_count` without altering `next_fire_at`.

---

## 3. Channel Context Compaction

To keep fresh reactive turns fast and bounded on long builds:
1. Each fresh `lead`, specialist, reactive `director`, and reactive custom role turn opens its generated context with `## Autobuild Setup` (the selected layout and absolute primary config, local overrides, skills and guide paths, [setup §3](setup.md)). Each `lead` turn receives: its `lead` skill (from the selected layout's skills directory), the current `builds` row, `channels.pinned_summary` (if set), any active/recently-finished `specialist_jobs`, any configured enabled custom specialists under `## Custom Specialists` (omitted when none), all unread messages in `#<slug>` since `actor_cursors.last_read_message_id` (capped with a tail window if huge), and — under `## Cross-Channel Mentions / Directives` — any deduplicated, non-self-authored messages outside `#<slug>` referenced by the turn's claimed wakes (e.g., `@lead:<slug>` directives in `#merges` or `#escalations`), without mutating `actor_cursors` on those external channels. Reactive `director` turns similarly receive active builds (each including its `ticket_id` alongside its `slug` so the Director can resolve user ticket-ID references like "ticket 31" or `#42` directly), any configured enabled custom channels and reactive roles under `## Custom Channels & Roles` (omitted when none), `#general`'s `pinned_summary` under `## Current Briefing` (bounded to `8 KiB` with an empty placeholder when unset), bounded unread repo-channel messages, and non-repo wake-referenced messages (e.g., an explicit `@director` mention inside `#<slug>` or a custom channel) under `## Cross-Channel Mentions / Directives` without mutating non-repo `actor_cursors`. Reactive custom role turns (`kind = "reactive"`, [ADR 024](../decisions/024-custom-channels-roles-and-schedules.md)) receive their role skill/prompt, `## Autobuild Setup`, `## Display Timezone`, `## Role Capabilities`, `## Pending Timers` (omitted when none), each responder channel's description, `pinned_summary` (bounded to `8 KiB`), and bounded unread messages, plus `## Cross-Channel Mentions / Directives` for wake-referenced messages outside their responder channel(s). Reactive Director and reactive custom role turns (fresh and resumed) also get `## Display Timezone`: the stored `display_timezone`, its source, and the current local time with its UTC equivalent, so they quote user-facing times in the user's zone; the interactive Director gets the same as a `Display timezone` bullet in its Live Session Context. Lead and specialist prompts do not. All reactive coordinators (`director`, `lead:<slug>`, and reactive custom roles) get `## Pending Timers` when they have one: their own pending timers (`target` = the actor; fallback-hold cooldown timers excluded), soonest first, capped at 20 lines, each with its ID, `fire_at`, channel and note, plus a reminder to `ab timer cancel <id>` any timer the turn supersedes. The section is omitted when there are none.
2. The `lead` SOP instructs the Lead to update `channels.pinned_summary` (`ab msg pin-summary ...`) whenever a major phase settles (e.g., plan approved, code review round complete), while the `director` SOP instructs the Director to maintain `#general`'s Briefing via `ab briefing set` only when open `NEEDS YOUR INPUT` items, non-obvious, high-signal `FYI` items, or the rolling 24-hour `RECENTLY SHIPPED` changelog actually change (omitting `FYI` by default during normal progress rather than repeating routine build status, and clearing with `ab briefing set --clear` only when all three are empty). Agents can inspect older history on demand via `ab msg read` (or the full Briefing via `ab briefing show`).

---

## 4. Internal Service Layer & `ab` CLI Contract

Every command below is implemented over a clean internal Rust service layer (`autobuild_core::service`) taking typed request structs and returning typed `Serialize` responses. Every `ab` subcommand supports `--json` for machine-readable output. This makes exposing an **MCP server facade** over the exact same operations straightforward later without duplicating Board logic.

### Actor Identity & Scoping
- Spawned agents receive `AB_ACTOR` (e.g., `lead:sqlite-board`, `coder:sqlite-board`), `AB_ROLE`, `AB_REPO_ROOT`, `AB_TURN_ID`, and — for build-scoped turns (`lead` and specialists) — `AB_BUILD`, `AB_BUILD_BRANCH`, and `AB_TARGET_BRANCH` in their environment (see [`docs/design/runtime.md`](runtime.md) §2 for the full environment contract across headless turns, `ab director`, and `ab verify`).
- Human invocations default to `user`; an interactive Director session runs with `AB_ACTOR=director` (e.g., via `ab director` or shell env).
- An empty `AB_ACTOR` counts as unset. The actor `user` is never resolved while `AB_TURN_ID` or `AB_ROLE` is set, whether by default or via an explicit `AB_ACTOR=user`. The command refuses (``refusing to act as `user` ``), so an agent turn that loses or blanks `AB_ACTOR` cannot post as the human. Likewise, an external agent actor (`external` or `external:<name>`) is never resolved under the same condition (``refusing to act as `external:…` ``), so agent turns cannot pose as an agent outside Autobuild either ([ADR 018](../decisions/018-external-agent-identity.md) §2.1). Inherited identity applies on whichever Board `AB_REPO_ROOT` names, and that root must match the current directory's repository ([`runtime.md`](runtime.md) §2 "Repository Root Resolution & Inherited-Environment Guard").
- Scope: this guard covers identity resolved from the environment by `Service::from_env` (every CLI command, plus `ab up` / `ab ui` startup). The TUI's human actions construct an explicit `user` service on purpose and are outside it. It is not an unqualified guarantee that no turn can ever produce a `user` message.
- **External agent messaging identity ([ADR 018](../decisions/018-external-agent-identity.md)):** External AI agents posting via `ab msg post` identify as `external:<name>` (valid `<name>`: ASCII `[a-zA-Z0-9][a-zA-Z0-9._-]{0,47}`, normalized to lowercase) or bare `external`. Resolution for `ab msg post` follows strict precedence:
  1. Inside an Autobuild-managed turn (`AB_TURN_ID` or `AB_ROLE` set): `--as` is refused and auto-detection is skipped; `AB_ACTOR` is required and may not be `user` or an external agent actor (ADR 012, ADR 018).
  2. Explicit `--as <actor>`: `user` posts as `user`; `external` posts as `external`; `external:<name>` or bare `<name>` normalizes to `external:<name>`; reserved internal actor names (`director`, `system`, `lead`, specialist roles, or other `:`-containing strings) are rejected.
  3. Explicit non-empty `AB_ACTOR` is honored verbatim.
  4. Auto-detection fallback inspects well-known agent-execution env vars (`ANTIGRAVITY_AGENT`, `CLAUDECODE` / `CLAUDE_CODE_ENTRYPOINT`, `CODEX_CI` / `CODEX_THREAD_ID` / `CODEX_SANDBOX`, `OPENCODE`, `CURSOR_AGENT`, `PI_CODING_AGENT` / `PI_AGENT`, `GEMINI_CLI`; never `TERM_PROGRAM`) and resolves `external:<harness>`. After all explicit harnesses, generic `AI_AGENT` is trimmed: empty, `0`, and case-insensitive `false` are ignored; a valid ASCII `<name>` (grammar above, original input validated before lowercase normalization) resolves `external:<name>`, except case-insensitive `1`/`true`/`yes`/`on`, `system`/`user`/`external`, and all internal roles are excluded. Any other non-empty value resolves bare `external`. Thus `amp`, `no`, and `off` are names; `true`, `director`, and `external:amp` are unnamed signals. Explicit harness variables keep their non-empty semantics, even `0`/`false`; overrides above remain unchanged. Only `ab msg post`, `ab inbox` and `ab wait` use this resolver (with `--as`, [ADR 019](../decisions/019-external-agent-mentions.md) §3); every other CLI command and the TUI composer (`user`) never consult auto-detection or accept `--as`. Setup mode in `ab init` / first-run `ab up` shares detection without changing Service attribution.
  5. Otherwise defaults to `user`.
  External agent posts wake `director` (repo channels) or `lead:<slug>` (`#<slug>`, unsuppressed by running specialists) with wake reason `external_agent_message`; an explicit `@director` / `@lead` mention instead produces the single `mention` wake, as for any author. CLI text outputs (`ab inbox`, `ab wait`, `ab msg read`, `ab tail`) append ` [external agent]` after external agent authors; JSON keeps the raw `author` string.
- **Addressing external agents ([ADR 019](../decisions/019-external-agent-mentions.md)):** A `@external:<name>` mention in any channel (including finished builds' channels) enqueues a wake for `external:<name>` (name lowercased; invalid names do not route) with reason `mention`; bare `@external` targets `external`. An external agent never wakes itself (compared case-insensitively, since `AB_ACTOR` is verbatim), and duplicate mentions yield one wake. The supervisor never dispatches `external:*` wakes, the Director health check and build health signals never count them, and they never appear in the Director's inbox or prompt; they stay `pending` until the external agent acknowledges them (`ab wait --ack` / `ab inbox --ack`). Unacknowledged wakes simply accumulate (expiry is `[OPEN]`). For `external:*` targets `ab inbox` / `ab wait` are wake-only: they report the target's pending wakes and the messages they reference in any channel, ignore repo-channel backlog, and never read or move cursors. A caller resolving to `external:<a>` may only inbox, wait on or ack `external:<a>`; acknowledging an `external:*` target's wakes requires that identity or `user` (any actor may read them).
- Commands enforce role authority deterministically (e.g., only `director` or `user` may call `ab merge approve`, `ab build budget`, `ab build abort`, `ab briefing set`, `ab timezone set`, or `ab restart`, unless a custom role is explicitly granted the matching capability in `[roles.<name>].allow`; see [ADR 024](../decisions/024-custom-channels-roles-and-schedules.md)).

### CLI Surface (Bootstrap)

| Command | Who Calls It | Behavior |
|---|---|---|
| `ab init [--shared] [--yes]` | `user` | Prepares the Board and selected setup, reports health and offers interactive guidance. Defaults to personal on fresh checkouts. `--shared` selects shared setup or promotes a personal one. See [setup](setup.md) and [runtime §7](runtime.md#ab-init-implemented). |
| `ab up` | `user` | Completes [first-run setup](setup.md) when needed, then starts the local supervisor daemon (runs reactive `lead` wakes, `specialist_jobs`, `timers`; respects `director` mode). Seeds an unset `display_timezone` from the host first (§2 `board_settings`), records `supervisor_runtime`, and supports durable self-restart (`ab restart`, [ADR 021](../decisions/021-update-alerts-and-restart.md)). |
| `ab restart [--now] [--cancel] [--reason <text>]` | `director`, `user` | Requests a clean in-place restart of the running `ab up` supervisor ([ADR 021](../decisions/021-update-alerts-and-restart.md)). Default (`when_idle`) stops new launches and waits until active turns finish and no TUI composer draft is unsent before re-execing; `--now` uses the normal graceful shutdown drain (interrupted turns auto-resume per ADR 010) and re-execs immediately, superseding a pending `when_idle`; `--cancel` clears a pending restart request. `--reason` defaults to `manual restart`. Refuses with ``no `ab up` supervisor is running (nothing to restart)`` and a non-zero exit when the supervisor lease is missing, expired, or eligible for takeover (except `--cancel`). Text: `Restart requested (<mode>) for supervisor pid <pid>: <reason>` (plus `; superseded pending <mode> request`), `Restart request cancelled`, or `No restart request pending`. JSON: `{action: "requested"|"cancelled"|"none_pending", request, previous, supervisor_runtime}`. |
| `ab director` | `user` | Launches the configured native interactive CLI (`claude`, `codex`, `agy`) with `AB_ACTOR=director` and the `director` skill loaded. |
| `ab status` | `user`, `director` | Renders concise overview of all active/recent Builds, running turns (marking resumed turns `↻ resumed from <turn_id>`), held turns with their hold reason (`held_turns`; a held `director` turn is shown as a repo-wide Director hold), pending merges, and escalations, plus active runner overrides (including a pending Director failover row, per-build rows and per-spawn jobs), any Director fallback hold, and any pending binary restart (`Restart ready: running <old> → <new> on disk` / `Restart pending (<mode>) by <actor> at <ts>: <reason>` from `board_settings`, only while the `ab up` they belong to is running (§2 live-lease rule); JSON adds `supervisor_runtime` and `restart_request`, `null` otherwise). The text `Pending wakes` count covers coordinator wakes only; pending `external:*` wakes are listed separately per actor as `External agent wakes (not dispatched): external:claude (2), …`. JSON `pending_wakes` keeps every pending wake with its raw target. JSON adds `runner_overrides`, `build_runner_overrides`, `spawn_runner_overrides` and `director_fallback_hold` (`{ until, timer_id }`). When hooks are configured, a `Hooks (N):` section lists each one: `ok · delivered N · last 2m ago`, `failing since <ts> · attempt N · next retry in 40s · <error tail>`, ``not started (starts with `ab up`)`` or `disabled`, each with `backlog ≈ N` (`MAX(board_events.id) − cursor`, a sequence-distance estimate, not an exact count). JSON `hooks: [{name, enabled, state, delivered, last_success_at, failing_since, attempts, next_attempt_at, last_error, backlog_estimate, log_path}]`. When custom channels, custom roles, or schedules are configured ([ADR 024](../decisions/024-custom-channels-roles-and-schedules.md)), `ab status` includes compact `Custom roles` (highlighting any paused by `role_circuit_breakers`) and `Schedules` (next fire time) summaries, and JSON exposes `custom_channels`, `custom_roles`, and `schedules`. |
| `ab runner override <scope> --runner <r> [--model <m>] [--arg <a>]... --ttl <dur> [--reason <text>]` / `ab runner clear <scope> \| --all` / `ab runner list` | `director`, `user` | Sets, clears, or lists ephemeral runner overrides (ADR 009) in one `IMMEDIATE` transaction with a wake-free `#general` notice. `--ttl` is required (> 0) for repo-wide overrides ([ADR 009 amendment (2026-12-21)](../decisions/009-director-runner-overrides.md#amendment-2026-12-21-required-expiry-for-repo-wide-overrides--director-prompt-visibility)); legacy rows without an expiry render `no expiry (legacy)` until cleared. Touching `director` (or `--all`) lifts an active Director fallback hold and supersedes a pending failover row. JSON outputs include `hold_lifted` and `superseded_pending`. |
| `ab runner override --build <slug> <scope> [--runner <r>] [--model <m>] [--arg <a>]... [--ttl <dur>] [--reason <text>]` / `ab runner clear --build <slug> <scope> \| --all` / `ab runner list --build <slug>` | `director`, `user` | Per-build partial overrides (ADR 009 amendment): `default` or a non-Director role, at least one of `--runner/--model/--arg`, active builds only. `--build` clears never lift the Director hold. Bare `ab runner clear --all` clears repo-wide **and** per-build rows. `ab runner list --build` limits per-build and per-spawn entries to that build (repo-wide rows always print) and errors on an unknown slug. |
| `ab inbox [--actor <a>] [--as <a>] [--ack]` | `director`, `user`, `lead:*`, `external:<name>` (own target only) | Shows unread messages across `#merges`, `#escalations`, `#intake`, and `#general`, plus any non-repo messages referenced by pending wakes (e.g., `@director` mentions in `#<slug>`). With `--ack`, advances repo-channel read cursors and completes pending wakes without mutating non-repo cursors. Text output lists each pending wake that has no message (e.g. the Director `health_check`) as `wake #N: <reason> (no message)`. The target defaults to the caller, resolved like `ab msg post` (`--as`, `AB_ACTOR`, harness auto-detection). For `external:*` targets the inbox is wake-only (pending wakes plus the messages they reference in any channel; no cursors read or moved) and `--ack` completes only those wakes; see Actor Identity & Scoping for permissions. In text output `ab inbox` and `ab wait` mark thread replies ` (thread #N)`. JSON is unchanged. `--ack` follows the write-then-ack ordering described for `ab wait`; JSON `pending_wakes[].status` is the status at read time (`pending`), even with `--ack`. |
| `ab wait [--for <a>] [--as <a>] [--ack] [--timeout <s>, 0 = none]` | `director`, `user`, `lead:*`, `external:<name>` (own target only) | Blocks until a new Wake or unread message arrives for the target (or the timeout expires; default 120s, `0` waits with no deadline), printing the trigger (including `wake #N: <reason> (no message)` lines for message-less wakes) so an interactive Project Lead can monitor live builds without polling loops. Use the instance address from `ab agent list` for `--for`. Without `--for` the target is the caller resolved like `ab msg post`; resolving to `user` is refused (pass `--for`). `external:*` targets fire only on their own pending wakes (wake-only, cursors untouched), so an external agent runs it as a background listener ([ADR 019](../decisions/019-external-agent-mentions.md)). `--ack` completes exactly the returned wakes by ID (wakes enqueued after the snapshot stay pending) and, for cursor-based targets, advances each returned repo channel's cursor to the newest returned message; text output ends with `Acknowledged wake(s): #N, ….` and JSON adds `acked_wake_ids` only when non-empty. Without `--ack` it is read-only. **Write, then ack:** with `--ack` (here and in `ab inbox`), the whole output is written and flushed before anything is acknowledged, and wake completion and cursor moves then commit in one transaction. If writing fails (e.g. the reader closed stdout, EPIPE), the command exits 1 with an error and no panic, wakes stay pending and cursors stay put, so a rerun delivers them again. JSON `wakes[].status` is the status at read time (`pending`), matching `ab --json inbox`. `acked_wake_ids` lists the wakes this command acknowledges in the printed snapshot; exit 0 confirms the ack committed. An ack commit error can still occur after the output was printed, and then the wakes are redelivered later as duplicates rather than lost. The guarantee covers command errors only: a process killed externally after the commit, output the pipe accepted but the reader then discarded (e.g. `\| head -n1` after a successful write), or output sent to `/dev/null`, cannot be detected, so pipe the output whole when every wake matters. A stdout closed at launch counts as `/dev/null` too: the Rust runtime reopens a closed fd 1 as `/dev/null` before `main`, so the write succeeds and the wakes are acked. |
| `ab ticket create\|list\|show\|update\|block\|unblock\|validate` | `user`, `director` | Manages tickets via the configured source (`local` SQLite Board or out-of-process stdio adapter such as `ab-tickets-github`), supporting `icebox`, `create_labels`, priority, assignees, blockers, and integration trees (see [`design/tickets.md`](tickets.md)). |
| `ab build start <ticket_id> [--slug <slug>] [--target <branch>] [--ignore-blockers]` | `director`, `user` | Refuses a ticket with unresolved blockers (naming them) unless `--ignore-blockers` is passed, which is recorded in the start post. Then acquires the ticket lease, creates Git worktree + `ab/<slug>` branch + `#<slug>` channel + `builds` row, and enqueues initial Wake for `lead:<slug>`. Slugs share one namespace with channel ids (ADR 028): an implicit slug that equals a repo channel, a `[channels.*]` name (enabled or not), an existing build or any existing channel gets `-2`, `-3`…, and one that would start with `dm-` or `build-` gets a `b-` prefix first (also on each `-N` candidate, so a taken bare `dm` becomes `b-dm-2`). An explicit `--slug` that is taken, or that starts with `dm-` / `build-`, is refused with an error naming the conflict. Text output prints the channel id; `ab build show` lists it as `channel:` (JSON: `channel`). |
| `ab build list\|show [slug]` | Any | Inspects Build record(s), latest Verify Receipt, Specialists (with `interrupted` status and lineage markers `↻ resumes job_x` / `⟲ fresh retry of job_x` / `→ fresh continuation of job_x`), the 20 most recent turns (`recent_turns`, newest first, with `outcome`/`outcome_cause` and `↻ resumed from <turn_id>`), and the Build's held turns (`held_turns`). |
| `ab build update --stage <s> --status <s> --summary <text> [--blocked <reason>] [--pr <url>] [--pr-number <n>] [--clear-pr]` | `lead`, `director`; PR-only for `coder`, `reconciler` | Updates Build status/stage/summary and optional linked PR metadata (see [`design/forge.md`](forge.md) §3.1). **PR-only authority (A1):** `coder:<slug>` and `reconciler:<slug>` may pass only the PR flags (`--pr`, `--pr-number`, `--clear-pr`) and only on their **own** build. Mixing in status/stage/summary/blocked (`coder:<slug> may only update PR linkage`) or writing another build is rejected. |
| `ab build budget <slug> --add <n>` | `director`, `user` | Grants additional turns to a paused/budget-capped Build and re-wakes its `lead`. |
| `ab build reconcile <slug> \| --director \| --role <name> --assume-dead --reason <text>` | `director`, `user` | Administrative resolution of **held** orphaned turns (unverifiable after a supervisor crash) for a build, the Director, a reactive custom role ([ADR 024](../decisions/024-custom-channels-roles-and-schedules.md)) or a chat agent (`--role <runner>-<n>`, [ADR 027](../decisions/027-agent-chats.md)). It prints each held turn's recorded process identity and refuses (exit `3`) if a read-only scan finds any verified live member. Otherwise it queues `reconcile_requests` that the running supervisor applies authoritatively: the turn becomes `interrupted` (cause `assumed-dead`, never auto-resumed), its holds are released, the build unblocks if the block reason is ours, and audit notices are posted. A no-op (exit `0`) when nothing is held. See [`runtime.md`](runtime.md) §1. |
| `ab build abort <slug> [--reason <text>]` | `director`, `user` | Marks an active or blocked Build `aborted`, cancels queued specialist jobs, drains pending `lead:<slug>` wakes, cancels pending build timers, releases its ticket lease, resets an `in_progress` ticket to `ready`, removes its worktree and `ab/<slug>` branch, and posts audit notices to `#<slug>` and `#general`. |
| `ab msg post <channel> <body...> [--as <actor>] [--thread <id>] [--attach <kind:ref>]` | Any | Appends a message to a channel/thread, parses `@mentions`, and enqueues appropriate Wakes. Resolves external agent identity via `--as`, `AB_ACTOR`, or messaging-only harness env auto-detection ([ADR 018](../decisions/018-external-agent-identity.md)); refuses `--as` inside Autobuild turns and rejects reserved internal role names. |
| `ab msg read <channel> [--thread <id>] [--since <id>] [--limit <n>]` | Any | Reads messages from a channel or thread, always in chronological (ascending id) order. Without `--since` it returns the newest `<n>` (default 50) and drops older ones. With `--since <id>` it pages forward: the oldest `<n>` messages with id greater than `<id>`. |
| `ab msg pin-summary <channel> <text>` | `lead`, `director`, `user`, or channel's configured `responder`; on a DM only `user` and its `peer` | Updates the channel's rolling summary used to seed fresh reactive turns. A custom reactive role may pin the summary on any custom channel where it is the configured `responder` ([ADR 024](../decisions/024-custom-channels-roles-and-schedules.md)). On a DM (`kind = 'dm'`) only the user and the peer may pin, and a read-only DM refuses ([ADR 025](../decisions/025-direct-messages.md)). Remains backward-compatible for `general` (sharing `#general`'s `pinned_summary` column with `ab briefing`; note that `lead:*` retains legacy write access via `pin-summary`, whereas `ab briefing set` strictly enforces `director`/`user` or `briefing` capability authority). |
| `ab channel list [--all]` | Any | Lists active channels (built-in repo channels, enabled declarative custom channels with description and `responder`, active build channels, then active DMs with `kind = dm` and their `peer` and no `responder`; text shows `[dm: <peer>]`). `--all` includes disabled/archived historical custom channels still in `board.db` ([ADR 024](../decisions/024-custom-channels-roles-and-schedules.md)) and read-only DMs (`archived: true`, text `(read-only)`), including archived chats (ADR 027 §4). |
| `ab dm open <peer>` | `user` | Creates the DM with `peer` if needed (idempotent) and prints its channel ID (use this ID for posts even after a rename); `--json` prints `{id, peer, kind, created_at}`. Use an active Project Lead (`project-lead` on fresh setups, `director` on legacy setups), reactive agent, Build Lead or unarchived chat agent. Invalid peer suggestions use preferred addresses. Aliases share one conversation and a leading `@` is ignored ([ADR 025](../decisions/025-direct-messages.md)). Reopening an archived Project Lead, reactive agent or Build Lead chat unarchives it, but only after the peer is checked: an archived chat whose peer is no longer DM-able stays archived and refused. A chat agent's archive is final (`start a new chat with ab dm new <runner>`; [ADR 027](../decisions/027-agent-chats.md) §4). |
| `ab dm new <runner> [--model <m>]` | `user` | Starts a chat agent on a raw harness (`claude` \| `codex` \| `agy`; the CLI must be on `PATH`): inserts a `chat_agents` row `<runner>-<n>` (`n` one past the highest ever used for that runner, skipping any taken channel id) and its DM `dm-<runner>-<n>`, and prints `<peer> <channel>`; `--json` prints `{peer, runner, model, id, created_at}`. `--model` omitted = the harness's own default ([ADR 027](../decisions/027-agent-chats.md) §1-§2). |
| `ab dm archive <peer>` | `user` | Archives the DM with `peer` (sets `channels.archived_at`; idempotent). A chat agent's pending wakes and timers are dropped and its running turn is cancelled by the supervisor (`interrupted`, cause `chat-archived`, never resumed); for any other peer only its pending wakes from this DM are dropped. The archived chat is read-only and hidden ([ADR 027](../decisions/027-agent-chats.md) §4). |
| `ab dm list [--archived]` | `user` | Lists unarchived DMs (`--archived`: only archived ones): `id`, `peer`, `state` (`active` \| `read-only` \| `archived`), `reason` (`build ended`, `role removed or disabled`), a chat agent's `runner` and `model`, `archived_at`, `last_message_at` and `created_at`. |
| `ab role list` | Any | Lists configured custom roles (`kind`, `enabled`, resolved runner/model, skill source, `responder_for` channels or `write_access`, `allow` capabilities, and circuit-breaker pause state; [ADR 024](../decisions/024-custom-channels-roles-and-schedules.md)). |
| `ab role resume <name>` | `director`, `user` | Clears a tripped `role_circuit_breakers` pause on a custom reactive role or a chat agent ([ADR 027](../decisions/027-agent-chats.md)), sets `window_floor_at = now`, and lets pending/new wakes dispatch ([ADR 024](../decisions/024-custom-channels-roles-and-schedules.md)). |
| `ab schedule list` | Any | Lists configured `[schedules.<name>]` entries (`enabled`, `cron`, configured and effective timezone, `channel`, `missed`, `next_fire_at`, `last_fired_at`, `fire_count`; [ADR 024](../decisions/024-custom-channels-roles-and-schedules.md)). |
| `ab schedule run <name>` | `director`, `user` | Immediately posts the schedule's configured `message` to its `channel` as `schedule:<name>` (for testing or ad-hoc runs), updating `last_fired_at`, `last_message_id`, and `fire_count` without altering `next_fire_at` ([ADR 024](../decisions/024-custom-channels-roles-and-schedules.md)). |
| `ab briefing show` | Any | Prints the current Director Briefing (`#general`'s `pinned_summary`, or `(no briefing set)` when unset/blank). |
| `ab briefing set [<text> \| --file <path> \| --stdin \| --clear]` | `director`, `user` | Replaces or clears the Director Briefing (`#general`'s `pinned_summary`), immediately refreshing TUI consumers. Inline `<text>` accepts leading `-` (e.g., FYI-only bullets); empty/whitespace input clears to `NULL`. |
| `ab spawn <role> [--build SLUG] [--change NAME] [--dir PATH] [--prompt <text>] [--thread <id>] [--force] [--fresh] [--runner <r>] [--model <m>] [--arg <a>]...` | `lead` (override flags: `lead:<slug>` on its own build, `director`, `user`; or a role with `allow = ["spawn"]`) | Queues a Specialist job (`planner`, `plan-reviewer`, `coder`, `code-reviewer`, `tester`, `reconciler`, or any enabled custom `kind = "specialist"` role from `[roles.<name>]`; [ADR 024](../decisions/024-custom-channels-roles-and-schedules.md)) in the current Build's worktree. Rejects duplicates when an active (`queued`/`running`) job for the same `(build_id, role, change_id)` already exists unless `--force` is passed. If the role's **latest** job is a resume-eligible `interrupted` job, the new job resumes its native session (`↻ resuming job_x`), reusing its assignment and thread unless `--prompt`/`--thread` are given. `--fresh` starts over instead, as does a latest interrupted job that is not resumable; both reuse that job's assignment and thread. Otherwise `--prompt` is required. `--runner/--model/--arg` record a per-spawn partial override on the job (ADR 009 amendment): `--model` alone keeps the resolved runner and args, a different `--runner` drops inherited model and args, and `--arg` replaces inherited args. A continuation inherits the interrupted job's override unless any of these flags is passed, which replaces it. |
| `ab timer set --in <duration> --note <text>` | `lead`, `director`, reactive custom roles | Schedules a future self-Wake. |
| `ab timer list [--status pending\|fired\|cancelled\|all] [--target <actor>\|all]` | any | Lists timers ordered by `fire_at` (default `--status pending`). Without `--target`, `user` sees every target and any other actor sees its own (`director`, `lead:<slug>`). `--json` prints an array of timer rows (`id`, `target`, `channel_id`, `note`, `fire_at`, `status`, `created_at`) plus `kind` (`scheduled` \| `fallback_hold`). |
| `ab timer cancel <id>` | any | Cancels a pending timer. Cancellation is not ownership-scoped: any actor may cancel any target's ordinary timer. An unknown, fired or already-cancelled timer is a no-op (`cancelled: false`). Refuses the active Director fallback-hold cooldown timer, since cancelling it would drop the scheduled recovery wake; lift the hold with `ab runner clear director` instead. |
| `ab timezone` | any | Prints the Board's display timezone, its source (`detected` \| `set by <actor>` \| `unset`) and the current time in that zone with its UTC equivalent. Read-only; never seeds. `--json`: `zone`, `source`, `set_by`, `updated_at`, `now_utc` (RFC 3339 `Z`), `now_local` (RFC 3339 with offset), `utc_offset` (`±HH:MM`), `abbreviation`. |
| `ab timezone set <zone>` | `director`, `user` | Stores an IANA zone (case-insensitive, stored canonically) as the display timezone (`source = set`). Rejects unknown names with `unknown timezone` and writes nothing. Display only: agent-facing CLI text, `--json` and stored data stay UTC. See §2 `board_settings`. |
| `ab verify` | `coder`, `lead`, `user` | Runs configured verification command(s) in the current Build worktree (`--build`, else `AB_BUILD`, else the actor's build, else the build worktree containing the current directory) and writes an immutable `verify_receipts` row bound to `HEAD` SHA. When the diff against the target touches `.agents/skills/`, first runs `ab skills upgrade --check` (a failure fails the receipt). |
| `ab skills upgrade [--check \| --ticket-body]` | any | Three-way merges the embedded default skills into the [selected skill tree](setup.md) (base = pristine baseline, local = live, incoming = default), applying clean outcomes and reporting conflicts with their inputs. Never invokes an agent. `--check` validates read-only (no conflict markers, frontmatter `name`, baseline equals the defaults, unchanged clean regions). Exit 1 on any conflict, block or violation. In shared mode `--ticket-body` prints the read-only, version-matched upgrade ticket body (Lead procedure, reconciler handoff, code-review checks). See [`runtime.md`](runtime.md) §4 "Skill Upgrades". |
| `ab merge approve <slug> [--local] [--waive-verify <reason>] [--allow-active-children] [--method <m>] [--auto]` | `director`, `user` | Refuses while the build (or the parent whose worktree it writes) has a held orphaned turn (`unreconciled orphaned turn <id>; see #escalations`). Enforces the active-children merge guard (refusing while non-merged, non-aborted children target `ab/<slug>` unless `--allow-active-children`), checks a clean passing Verify Receipt for `HEAD`, acquires `merge:<target_branch>` (and `worktree-write:<parent>` when targeting an active parent build), (the local path also takes the parent worktree `flock` and, if the lock is held, releases both leases and refuses), then either merges via the configured forge adapter (`pr.merge` with atomic `head_sha` check when a PR is linked and `--local` is unset) or merges locally (including directly into a clean checked-out linked worktree), and runs the shared durable finalization (`finalize_merged_build`: worktree/branch cleanup behind the fail-closed gate, ticket, refresh, parent integration, intake, notices). On an already-merged build it resumes an incomplete journal, or reports a completed one as a successful no-op (exit 0, `outcome = already_merged`). The held-turn guard (A12) applies here only, not to `merge complete` or `event.pr_merged`. See [`design/forge.md`](forge.md) §5.1 and §5.2. |
| `ab merge complete <slug> [--force]` | `director`, `user` | Manual fallback to run post-merge finalization for a PR already merged externally (confirming via `pr.get` unless `--force`). It never refuses because of held turns; cleanup is deferred instead. On an already-merged build it **resumes** an incomplete finalization journal (`resumed`), or reports a complete one as `already_merged`. It fails with "finalization … is in progress" while another executor holds the claim. See [`design/forge.md`](forge.md) §5.1 and §5.3. |
| `ab tail [channel] [--last <n>]` | Any | Prints the newest `--last` messages (default 20; `0` prints none), then streams new Board messages live in the terminal (simple polling tail for bootstrap observability). With `--json`, emits one compact JSON object per line (NDJSON), each the `Message` object `ab --json msg read` returns, for the initial window and every streamed message; `author` stays raw. Exits 0 quietly when the reader closes the pipe (e.g. piped into `head -n1`). |

ADR 024 custom channel routing accepts `director` or a configured reactive role
as responder, including disabled roles (which receive no new wakes). Enabled
reactive roles also receive explicit mentions, with self-wakes suppressed.
Config owns descriptions, responders and enabled state; SQLite owns identity and history.
Archived custom channels reject Service posts and pinned-summary changes, while
reads remain available. `channel list --all` includes retained custom history,
not finished build channels. Disabled channels without history are not provisioned.

ADR 025 DM routing (`kind = 'dm'`): the Board refuses any author other than
`user`, the channel's `peer` and `system` (failure and breaker notices, ADR 027
§3; `--as system` stays refused), before writing the message. A `system` post
wakes nobody. A `user` post wakes
the peer with reason `user_message` (dropped for the Lead of a finished build); a
peer post wakes nobody, and `@mentions` are stored but wake nobody. The Service
refuses posts and pins once the peer is no longer DM-able (`DM with <peer> is
read-only (<reason>)`), like an archived custom channel; an archived DM is read-only the same way
(`DM with <peer> is read-only (archived)`). `ab inbox` and `ab wait`
list DM wakes and their messages like any wake-referenced message; DM cursors
advance only through the peer's turn delivery.

ADR 024 custom specialists use the existing specialist job lifecycle without a
schema registry of role names. Running-job membership suppresses their mid-turn
Lead wakes; terminal completion uses the existing coalesced specialist_done wake.
Reactive custom roles are fully implemented: routing, own-responder-channel summary
authority, supervisor dispatch, lifecycle recovery, `role_circuit_breakers`,
`ab role resume` and `ab build reconcile --role`. Scheduled messages use the same
routing snapshot for automatic and manual posts. `ab inbox` for a reactive role
reads its responder channels plus wake-referenced messages, matching its prompt.
