# ADR 020: Observe-Only Command Hooks

- **Status:** Decided
- **Date:** 2026-12-08

## Context

Autobuild 1.x had `[hooks]` that called a URL or command on workflow events, so operators could be told about escalations and merges without watching the TUI.
2.0 reserved `[hooks.*]` in `.autobuild/local.toml` (#1566) but delivered nothing.
Without hooks, a user away from the terminal learns about an escalation, a stuck build or a merge only by polling `ab status`.

A hook system for 2.0 must respect three constraints:

1. **The Board is the source of truth.** Events must be derived from Board writes, not from a second bookkeeping path that can drift from them.
2. **Nothing a hook does may slow or steer the workflow.** A hung command, a crashing script or a locked database must not delay a tick, a dispatch, a verify or a merge, and a hook's exit status must not feed any decision.
3. **Shutdown stays bounded.** `ab up` already guarantees a bounded drain (runtime.md §5). Hook threads must not weaken that.

## Decision

### 1. A trigger-fed event journal with snapshot payloads

- A `board_events` table (id = `seq`, `source`, `build_id`, `payload_json`, `created_at`) is written by `AFTER` triggers on `messages` (insert), `builds` (insert; update of `status`/`stage`) and `channels` (`general`'s `pinned_summary`), plus explicit Rust rows for events that are not a single row change: `build.orphaned` (health-check enqueue), `director.failover` and `director.gave_up` (`failover.rs`).
- Every row is written **in the transaction of the change it observes**. Delivery never reads `builds`, `tickets`, `messages` or `channels`: the payload is a complete event-time snapshot, including the ticket title. A later edit or deletion cannot change or drop an event.
- `AUTOINCREMENT` ids become visible in commit order under SQLite's single writer and are never reused, so a cursor `id > last` cannot miss a late-committing lower id.
- The table has no FK, CHECK or UNIQUE constraint beyond the primary key, and every NOT NULL column is always supplied. Ordinary data therefore cannot make the journal insert fail. A storage failure (disk full, I/O error) fails the observed write, like any other statement in its transaction.
- *Why triggers:* every current and future writer of these tables emits events without remembering to. Explicit rows are used only where no single row change carries the event.

### 2. Command-only, observe-only, at-least-once

- v1 runs a shell `command` per hook (`sh -lc`, cwd = the main checkout, own process group) with one envelope JSON line on stdin. `url` and `secret_env` are a **hard error** in either config file, not warn-and-drop, so a notification hook never goes missing silently; `curl` in a command covers webhooks.
- **Observe-only:** the hook subsystem writes only `hook_cursors`, prunes `board_events`, and makes two diagnostic `#escalations` posts (failure, recovery). The failure notice is the narrow exception that wakes the Director (reason `hook_failing`); the recovery notice suppresses the wake. Both suppress mentions because they carry untrusted output. A hook's exit status and output never reach a workflow decision. A hook that runs `ab` acts as the user; the docs say not to write to the Board from a hook, and this is not enforced.
- **Delivery:** per hook, in `seq` order, at least once, never skipping. A crash, stop or fence between the command's exit and the cursor commit redelivers the event. Consumers dedup on `(repo_root, seq)`. A failing event is retried with backoff (1 s doubling to 300 s) and holds the hook's position.
- **Start from now:** a new hook's cursor starts at `MAX(board_events.id)`. Replaying history into a freshly added notifier would flood it.
- **Trust model:** the same as `[commands].setup` and `[verify].commands`. A committed hook runs on every checkout that runs `ab up`; `enabled = false` in `.autobuild/local.toml` turns one off for a checkout.

### 3. Filters: catalog-checked globs

- Events are named `<noun>.<verb>` (`message.escalations`, `build.merged`, `briefing.needs_input`, …). `events` is a list of globs (`*` any run, dots included; `?` one character). Absent means the default filter: `message.escalations`, `briefing.needs_input`, `build.merged`, `build.aborted`, `director.failover`, `director.gave_up`, `build.orphaned`.
- Every glob must match at least one name in the current catalog, and `events = []` is an error. This is policy, not a delivery need: it catches typos such as `build.merge` that would leave a hook silent forever. The cost is that a name only a newer release emits cannot be subscribed to; a family glob (`build.*`) matches any current name and picks up new names after an upgrade. The Autobuild version is pinned per repository, so committed config and binary move together.

### 4. Isolation: one thread per hook, bounded everywhere

- Each enabled hook gets its own worker thread (`ab-hook-<name>`) and its own Board connection. A slow hook never delays another hook or the supervisor tick. The tick-side `HookManager::sync` does no DB I/O and never blocks: in-memory transitions, stop requests, joins of finished handles, `try_recv` and `thread::spawn` only.
- **Command execution** is single-threaded and cancellable: output goes to an append-mode log file (`.autobuild/hooks/<name>.log`, truncated above 1 MiB), so there are no pipes to drain; stdin is a non-blocking pipe written in 50 ms `poll` slices. A stop, timeout or supervisor-lease fence (checked every slice, independently of the supervisor tick) sends TERM, then KILL after `min(2 s, time left)`, and reaps. An escaped `setsid` descendant holding stdin cannot block the return. A command that daemonizes is not supervised.
- **Bounded connections.** Every SQLite call made by hook code, including opening the connection, runs under a stop-aware deadline:
  - `Board::open_with(path, &OpenOptions)` installs a busy *handler* immediately after `Connection::open`, before any PRAGMA. `Board::open` keeps today's exact behaviour (5 s busy timeout, 40 × 25 ms WAL retries).
  - The hook handler reads a thread-local call context: it gives up when the stop flag is set or the call's 250 ms slice (capped at the drain's hard deadline) ends. The WAL retry is cancellable. `SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE` is set before anything that can fail, so dropping a hook connection — including after a failed open — never runs a checkpoint on the stopping thread.
  - Retries outside SQLite are Condvar waits woken by a stop.
- **Drain:** `request_background_stops` stops every hook thread with the drain's hard deadline; `drain` joins them all. A thread still running at the deadline is a bug, logged at error level and detached only so shutdown can complete; tests assert it never happens. A stop does not drop a write that would succeed at once: the last cursor write gets one attempt with no busy wait.

### 5. Explicit retirement targets, not keep-set sweeps

- The only cursor deletion is a housekeeper `Retire` request naming explicit `(hook, incarnation?)` targets: `DELETE … WHERE hook = ? AND (? IS NULL OR incarnation = ?)` in one supervisor-guarded transaction. There is no "delete everything not in the desired set".
- **Invariant:** a target for a hook exists only while that hook's slot is `AwaitingSweep`, and such a slot never starts a worker. So no worker for that hook can be live while its delete can run, and a retire never names another hook. Hooks added, started or advanced while a retire is queued, blocked, failed or reissued are untouched.
- Each cursor row carries a random `incarnation`. A target carries the incarnation the exiting worker observed, so a row recreated meanwhile is never deleted. `None` (a panicked worker) deletes by name, which the invariant makes safe in-process; a foreign process cannot race it because the guarded transaction is refused after lease loss.
- **Startup inventory:** rows of hooks removed while `ab up` was stopped are found by listing `hook_cursors` and targeting names that have no slot and are not desired when the reply is processed. Starts are not gated on it.
- **Quiescence decides.** Remove or disable deletes the cursor once the worker has finished; re-adding before that resumes the cursor, after it starts from now. A config change (`command`, `events`, `timeout_seconds`) waits for the old worker, keeps the cursor and redelivers an in-flight event under the new config; a hook never has two deliveries in flight.
- *Why not a sweep:* a keep-set delete computed from one moment's config races every add that lands while it is queued or blocked on the write lock, deleting a live hook's cursor.

### 6. Timing survives restarts

- `attempts`, `last_attempt_at`, `next_attempt_at`, `failing_since` and `failure_reported` persist as UTC. On resume, the remaining backoff is `clamp(next_attempt_at − now, 0, 300 s)` and the episode age is `clamp(now − failing_since, 0, 24 h)` (a future timestamp counts as 0). After that only monotonic time drives retries and thresholds, so a wall-clock jump never shortens or lengthens a wait.
- The failure notice fires once per episode, after ≥ 5 min of continuous failure and ≥ 3 attempts, in the transaction that sets `failure_reported`, so it is deduped across restarts.

### 7. Schema evolution and version skew

- `migrate_inner` drops the four `…_v1` event triggers **first** and recreates the journal objects **last**, inside its one `BEGIN IMMEDIATE` transaction. Every table rebuild in between runs with no trigger referencing `tickets` or `builds`, and no other writer can land between the drop and the recreate.
- This covers rebuilds that live inside `migrate_inner`. A rebuild elsewhere, or a change to a column a trigger reads, must drop and recreate (or re-version) the triggers itself.
- **Older binaries:** their `schema_is_current` ignores the new objects; their writes still fire the triggers (triggers live in the database). Their conditional rebuilds run only when their own expected DDL is missing, which cannot happen on a database a newer binary migrated, so an older binary never rebuilds `tickets` under the new triggers (an assumption this ADR records). Older binaries never prune; the next newer supervisor does.
- **Retention:** the housekeeper prunes `id <= MIN(cursor)` (or `MAX(id)` with no cursors) older than one hour, every 10 minutes in 500-row transactions.

## Consequences

- Operators get notifications from any shell command, with Board-consistent ordering and no workflow coupling.
- Every Board write to the observed tables pays one small insert. With no hooks configured the journal stays about an hour deep.
- A failing hook holds the prune floor until it recovers or is removed; a stale cursor holds it only until the startup inventory retires it.
- `url` transport, signed payloads and per-hook concurrency are deferred; the envelope is versioned (`"v": 1`) so a later transport can reuse it.
