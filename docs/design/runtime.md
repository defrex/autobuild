# Design: Local Runtime & Guardrails

Product: [ADR 031](../decisions/031-multiple-directories.md) defines the coordination model. The Board supervises instances. Git operations and writer locks belong to individual changes.

## Instance dispatch and directory selection

### Build completion and abort

Checkout and profile supervisors replay pending Build effects after startup reconciliation and periodically under the supervisor fence and expiring finalizer claim. Reload replaces the profile bindings. The CLI defers while turns are open. The supervisor cancels or preempts its own workers, leaving held and foreign turns to reconciliation. Interrupted turns record `build-aborted` or `build-merged`. Finish stamped wakes with their turn and suppress successors and completion wakes even on restart.

Wait for quiescence even without owned worktrees. Under writer locks recheck the claim, registered checkout, worktree pin, Git binding and live consumers before bounded cleanup. Retain external resources and warn on unsafe replacements. Persist each cleanup result separately so retries skip finished rows.

### Concurrent Build specialists

Both dispatchers launch queued jobs within the shared assignment cap. Every admitted job consumes one turn from its Build budget in the launch transaction. A refusal consumes none. Check both directory pins, Git registration, checkout and branch before launch and again before exec. Hold queued jobs on branch drift. During execution, continue checking directory pins and Git registration and checkout identity, allowing temporary branch changes and detached HEAD during a rebase. Skip finished specialists during home scans.

A selected job carries `AB_CHANGE_ID`, `AB_BUILD_BRANCH` and `AB_TARGET_BRANCH`. Use `AB_INSTANCE_ID` and `AB_TURN_ID` to check the live binding. Omit the repository pair when the launch home is outside the selected repository. Fresh and resumed prompts identify the job, assignment, worktree and target.

Key writer leases and stable Board lock files by physical worktree (device and inode on Unix, canonical path elsewhere). Take the physical lock first and retain slug compatibility locks for single-change Builds. Parent Git children inherit both. Check open writers even after lease expiry. Convert persisted claims to orphan holds until reconciliation and release by holder. Distinct linked worktrees may run concurrently.

### Selecting verification work

Resolve the Build from the explicit slug, environment, actor or deepest live registered worktree. A live Build turn cannot switch Builds. A specialist job's recorded change ID selects its change even with a separate launch directory. An inherited read-only home cannot select a change. Without an assignment, require `--change NAME` unless exactly one change exists. Check `--repo KEY` against that choice. Reject conflicts, stale turns, unavailable targets, wrong branches and empty commands before creating logs.

Use the selected repository's verification commands, checkout for shared skill evidence, and change target for the diff. Run Git and commands in the registered worktree with its Board, profile, repository, home and branch bindings. Recheck directory identity, Git registration, branch, commit, tree and cleanliness when publishing. Record moving revisions as dirty history. Update only the selected change, and only if its earlier receipt pointer still matches. A slower run cannot replace a newer result.

### Adding a worktree

For change `NAME`, create branch `ab/<slug>-<NAME>` under the selected checkout’s isolated worktree root in directory `<slug>-<NAME>`. A custom path must be an unused direct child of that root. Reserve `_merge-*` for merge cleanup. Resolve the physical parent before creation, pin the new directory and create the ref exclusively with the attempt ID in its reflog. Use the checkout’s setup and default start sync policy unless an explicit base bypasses sync.

Each creator renews a separate lease every third of its TTL. Hold `change-<attempt>.lock` in Board state through provisioning and commit. Git writes and setup inherit the lock. A retry needs both an inactive lease and the lock. Verify the same request, physical path, directory identity, registration, branch, reflog and frozen commit before takeover. Before setup require a clean tree including ignored files. After durable setup completion retain generated files. Never replay interrupted setup or clean up after refused adoption.

### Build Lead homes

Both dispatchers check the recorded home before claiming a wake and again immediately before spawn. A missing or replaced home holds delivery until the original directory returns. A failed launch check interrupts the turn with `home-unavailable` and discards its preassigned session. The live turn binds the Lead, Build, role, launch directory identity and permission ceiling.

A profile Lead or a checkout Lead working outside its sole registered worktree receives Board identity, `AB_BUILD` and `AB_HOME` without the repository pair. Managed calls must stay within that home and cannot cross into nested foreign Git directories. Branch variables require a sole change. A checkout Lead in its sole worktree keeps the default checkout binding.

### Checkout role transitions

Start the migration-aware runtime on the old primary before landing. Startup, accepted reloads and interactive admission save validated primary and local sources in private, content-addressed snapshots under ignored checkout state (Git private storage if the exclusion is missing). During a pending transition or unfinished file recovery, independent commands and the UI use the active snapshot. Without a snapshot, drain and restart with the old primary first. Same-generation validation errors remain visible.

Only standalone admission under lifetime locks, exclusive transfer gates and an immediate Board transaction may change the binding. A busy gate, open turn, live interactive lease or outstanding worker defers activation. Keep serving the old generation and restart after draining. An address collision requires a reviewed safe address. Keep `AB_ACTOR`, `AB_ROLE` and the recorded actor equal to `director` across fresh, interactive and resumed turns. Check credentials against that identity and grants against the selected declaration.

### Assigned Project Leads in a checkout

Each active Project Lead runs in its instance home. On an explicit checkout, managed Project Lead and reactive commands must supply the canonical configured role home in `AB_HOME`. A home inside the checkout shares its Git binding. For an external home, commands must stay within that directory and cannot cross into a nested foreign Git repository. Any instance’s interactive lease blocks Board handoff. Its health interval, interactive lease, launch facts, fallback revision, cooldown and wake queue are independent. Only the selected intake Project Lead polls ready tickets. A separate reactive intake receives ticket wakes. Health scans include only owned Builds and count open specialist turns as activity. Interactive sessions use a fresh token whose digest holds the lease. Managed CLI calls verify the open turn or interactive lease before privileged operations.

Disabling a Project Lead stops dispatch. Existing Builds keep their owner, and new escalation, merge and mention wakes queue for reactivation. A human can reconcile held turns while the role remains declared with `enabled = false`.

With an explicit roster, internal authors must verify their turn or interactive session to post, pin, change timers or acknowledge wakes. Agents acknowledge only their own wakes. Even with wildcard grants, agents can change role overrides and reconcile roles only for their own instance. Shared runner scopes and checkout-wide clears require a human. Runner notices go to the affected instance or Build owner.

### Live Board admission

Resolve profile selection before Git discovery. Managed children carry `AB_BOARD_ID`, absolute `AB_BOARD_STATE` and `AB_HOME`, plus `AB_PROFILE` for a profile. A checkout adds both `AB_REPO` and `AB_REPO_ROOT`. Validate the entire binding against the Board, physical paths and cwd before mutations. Preserve actor, role, turn and Build checks independently. Selected hooks start at the source base with actor credentials removed. Profile envelopes include `board_id`, `board_state`, nullable `repo` and nullable `repo_root`. Logs and cursors belong to the Board.

Acquire exclusive nonblocking supervisor locks in physical path order on Board state and Git common directories, including prior state during handoff. Hold destination locks through drain. A separate ordered set of transfer locks excludes writers during changes of ownership. Ordinary writers hold shared transfer locks through their operations. On Unix these lock directory descriptors so a read-only plan leaves no lock files behind. A supervisor resuming an existing standalone Board without a transfer takes shared gates too. This preserves same-owner startup while a Git writer is suspended. The supervisor lifetime locks and SQLite lease still exclude competing supervisors. Recheck claims and leases under lock, commit Board identity, then atomically publish each checkout owner. A crash can leave a subset published. Retry the same setup and grant only the remaining foreign owners. Standalone writers before first supervision need no owner record. Never unlink stable locks. The SQLite lease, keeper and worker fencing still apply.

Watch profile and source contents including local overrides. Retain the last good snapshot on errors. Reconcile binding changes with a stopped supervisor. Existing default instances keep their declared homes across removal and re-enablement. Profile supervision activates selected hooks and channels, reactive defaults, assignments, chats and timers. It watches each distinct external tracker with an intake owner from its origin directory. Snapshots and removals affect only that tracker. It runs forge watches for selected repositories. It skips checkout setup, automatic Project Lead turns and schedule execution. The user starts profiled Builds after reviewing intake. Native and npm restart compare a private single-use record of the original Board and bindings before admission. Handoff flags are never replayed. Older wrappers require manual restart for profiles and transfers.

### Standalone profile turns

Only selected reactive roles can be instantiated outside Builds. Require `instantiable = true` even for the user. For managed creation require a live matching turn and spawn in both the stored grant ceiling and the current role. Reject Build, retry and runner override flags. Assignments and their follow-ups consume concurrency slots. Defaults and chats remain uncapped by that limit. Use the role-wide hourly breaker across siblings and a separate breaker per chat. Project Leads receive ticket intake while automated Project Lead dispatch remains deferred.

Resolve each requested home once from its source or the caller's cwd. Before claim and process launch, check the canonical path and, on Unix, device and inode. On drift retain wakes and show the instance hold in status. If the final pre-launch check fails, record an interruption with cause `home-unavailable` and discard any preassigned session ID. Restore only on exact match, independently of process reconciliation. Launch in that directory with Board state, profile, home, actor, role, turn and applicable assignment ID. Load skills from the original source, including its personal layout or embedded role fallback. Store transcripts under Board state. Keep reply destinations per wake across coalescing and resume.

### Instance model

In the single-checkout runtime, pending messages across channels coalesce by instance. Each instance owns its own cursor, timers, holds, lease and native session. Reactive instances share their configured role’s hourly limit. Each chat has its own limit and receives notices in its DM. Runner selection uses the role, while `AB_ACTOR` identifies the addressee. For specialists, keep the Build-scoped display label and use `AB_TURN_ID` to identify the exact running job. A stale turn cannot report for a sibling or link its PR.

1. Resolve the Board independently of cwd. Propagate its stable identity and state location to child commands. An inherited managed context cannot silently switch Boards on entering a checkout. Resolve repository-specific commands from an explicit or uniquely bound change. Keep legacy single-checkout discovery for standalone invocations. Expose Board, actor, role, home, assignment, setup paths and applicable repo/Build/change separately in launch context. Do not invent Git bindings for plain directories.
2. Addressing a bare role selects its configured default instance. A qualified address selects an existing instance. Preserve channel-local `@lead` shorthand for the linked Build Lead. Neither a mention nor a reply creates an assignment. Existing job admission and reactive wake rules still apply. Per-instance DMs and wakes follow the same identity across channels.
3. At creation check the caller's operation permissions and the role's `instantiable` flag (default false). Build creation provisions its lead. Authorized spawns can name an instance or request a generated address and select a directory. Reject duplicates, missing assignments and attempts to override privileges. Keep retries distinct from intentional concurrent jobs. Helpers outside builds can report back to the requester without a ticket, budget charged to a fictitious Build or Git setup. Enforce applicable runner, role and concurrency limits.
4. Resolve and persist one absolute directory at creation. Launch the native runner there for local instruction discovery. Resolve managed skills through the selected setup, respecting personal skill locations and embedded fallbacks. Never copy private configuration into a worktree. Treat a missing or rebound home as a visible hold. Resume sessions only for the same instance and binding. Quiesce jobs before retiring a worktree, cancel stale wakes and retain history.
5. Run Project Lead health checks, fallback, holds and interactive leases per configured instance. Route ticket events to the selected intake agent, and budget alerts, escalations and merge events to the recorded owner. Scope replies and briefings to their assigned channels. Require separate authorization for Board-wide operations such as restart. Preserve user overrides. Resolve hooks, runner overrides and scheduled destinations with explicit source context.

The [explicit checkout roster](setup.md#explicit-checkout-roles) supplies the launch settings for doctor and live startup. Validate the primary alone, then merge and validate local overrides. For version 1, local role overrides may tune only `runner`, `model` and `args` on declared entries (including a declared default), plus Project Lead `mode`, `fallback`, `fallback_after_seconds`, `fallback_cooldown_seconds` and `health_check_interval_seconds`. Merge fallback fields individually. Use the existing Director timer bounds and fallback runner checks. Keep the version, membership, home, skill and authority in the primary. Live runtime overrides and dispatch remain unchanged.

The [personal profile resolver](setup.md#personal-profiles) resolves each source independently. Apply active runner overrides by original role before renaming. Project Leads consult only their own scope. Others use existing role then default precedence. Supplied runtime rows for a source replace its Board lookup. Otherwise read only selected checkout scopes from an existing regular Board database without migration. Missing databases or override tables contribute no rows. Exclude per-build and per-spawn state. No adapters or commands run.

`ProfileSnapshot` stages the full candidate before replacing the last good result. Pin physical state (including existing ancestors of a missing directory), sources, layouts and declared role paths across reloads. Pass captured `LiveBindings` on load and reload to protect live aliases, checkout paths, targets, forge and tracker settings and route dependencies. Reconcile independently before replacing pins or starting a new snapshot with changed homes. The preview has no watcher or ownership handoff. Doctor uses empty live pins. It exposes selected names, paths, policy summaries and per-field source, file, key, layer and base. Omit command text, runner arguments, prompts, messages, private override values and parser excerpts even on failure.

Verification and writer admission follow the change even if a specialist launches elsewhere. Apply existing process fencing, orphan holds, locks and retry guarantees per resource. Charge all specialists in a Build to its shared budget. A completion must identify its job and wake its own lead even when another job remains active.

---

The **Runtime** is the deterministic local Rust binary (`ab`) that bridges the durable SQLite Board, local Git worktrees, native coding-agent CLIs, verification scripts, and hard safety guardrails.

---

## 1. Supervision & Reactive Dispatch (`ab up`)

[Setup §1–2](setup.md) governs layout resolution and first run before supervision; the first-run gate runs before anything below (§7 "`ab up` first run"). Throughout this spec, `autobuild.toml` means the selected primary. Agent launches carry the resolved paths in [setup §3](setup.md).

Running `ab up` after setup starts the local supervisor daemon over `.autobuild/board.db` with three small, zero-LLM loops:

1. **Timer wheel:** Promotes any `timers` row with `fire_at <= now()` into a pending `wakes` row and marks the timer `fired`. Pending timers are inspectable with `ab timer list`, and each coordinator prompt lists its own under `## Pending Timers` so a turn can cancel check-ins it supersedes.
2. **Wake dispatcher:** Picks runnable pending `wakes` (coalescing multiple pending wakes for the same `target`), respects per-target `turn:<actor>` leases, checks per-build turn budgets and reactive custom role circuit breakers (`max_turns_per_hour`), and spawns a CLI turn (fresh, or resumed for interrupted turns per §2). Coordinator (`director`, `lead:<slug>`) and reactive custom role (`[roles.<name>]` with `kind = "reactive"`, [ADR 024](../decisions/024-custom-channels-roles-and-schedules.md)) turns are **not** subject to `max_concurrent_turns` and never wait for a free slot; turn leases bound them to one Director turn, one Lead turn per active build, and one turn per reactive custom role ([ADR 016](../decisions/016-director-queue-and-health-check.md), [ADR 024](../decisions/024-custom-channels-roles-and-schedules.md)).
   - **Director health check:** Each tick, the supervisor enqueues a `director` wake with reason `health_check` when `[director].health_check_interval_seconds` (default `1800`, `0` disables, hot-reloads) has elapsed since both the latest Director turn launch and the latest `health_check` wake, no `director` wake is pending and no `director` turn is running, and at least one build is `active` or at least one `ready` ticket has no unresolved blockers. Eligibility is computed from Board state only, so restarts neither reset nor double it. The turn prompt gets a `## Health Check` section: capacity (`active` builds / `max_concurrent_turns`), unblocked `ready` tickets in promotion order (priority, then age), and per active build its stage, last `#<slug>` post time, and whether it has a running turn, pending wake, or armed timer. Builds with none of the three are flagged **orphaned**.
     - *"Active" builds* here (for capacity and for the work check) are all **non-terminal** builds: `active`, `waiting`, `blocked`, and `ready_to_merge`. Budget-paused and blocked builds still occupy capacity.
     - *Unblocked `ready` tickets* are `ready` tickets whose blockers are all resolved, from the configured ticket source (`local` rows when `[tickets].source = "local"`, otherwise only mirrored rows), and with no non-terminal build. There is no label, assignee, or ticket-lease gate. A ticket whose build was aborted becomes promotable again.
     - *First run:* with no Director launch and no `health_check` wake history, the interval is measured from `#general` creation (the Board's init time), so a fresh repository's first health check comes one interval after `ab init`. Failed and fallback Director launches count as launches. Timestamps are compared as parsed instants. An unparseable timestamp is logged and nothing is enqueued, and a future timestamp (clock skew) is not due.
     - *Atomicity:* the work check, the timing check, the pending/running checks, and the insert run in one `BEGIN IMMEDIATE` Board transaction. A concurrent enqueue therefore sees the first wake, and work that disappears before the tick never enqueues a stale wake.
     - *Prompt details:* the section's intro line says whether the health check is the turn's only trigger or was coalesced with other wakes. It is added to both fresh and resumed (continuation) Director prompts. Each build line also shows `queued_job` (a queued specialist job). This is informational and never clears the **orphaned** flag.
     - `ab inbox` / `ab wait` text output lists each wake that has no message (such as `health_check`) as `wake #N: <reason> (no message)`.
   - **Cross-channel wake delivery:** When claimed wakes reference messages outside a coordinator's primary channel(s) (the build's channel for `lead:<slug>`, repo channels for reactive `director`), the dispatcher loads those deduplicated, non-self-authored messages and injects them under `## Cross-Channel Mentions / Directives` without mutating external-channel `actor_cursors`, so neither coordinator wakes blind.
   - **Chat agents ([ADR 027](../decisions/027-agent-chats.md)):** A wake whose target has a `chat_agents` row dispatches a chat-agent turn in the main checkout under its `turn:<peer>` lease. Like reactive custom roles these turns are uncapped by `max_concurrent_turns` and pass the reactive-role circuit breaker with the default cap (20 turns/hour); a pause posts one `system` notice in the chat (never `#escalations`, no `director` wake), keeps the pending wakes, and `ab role resume <peer>` resumes it. Runner and model come from the row (no ADR 009 overrides or `[roles.default]` args). Each turn resumes the chat's native session (§2 "Chat agents: one native session per chat").
     - **Archived chats:** dispatch drops an archived chat agent's pending wakes. The launch transaction re-checks in `BEGIN IMMEDIATE` and refuses (`chat is archived`), retiring the actor's unowned wakes, so a launch racing `ab dm archive` either commits first (and is cancelled) or is refused. Each tick, before the restart step (so archiving a chat also unblocks a `when_idle` drain), the supervisor cancels its own registered, unheld open turns of archived chat agents, the same way finalization cancels a merged build's turns; they end `interrupted` with cause `chat-archived` and their claimed wakes complete.
   - **Direct messages ([ADR 025](../decisions/025-direct-messages.md)):** Once the user has opened a DM with a Project Lead, reactive agent or Build Lead, every fresh turn of that peer appends a `## Direct Messages` section: one-to-one guidance and the exact `ab msg post <dm-id> "..."` reply command, the DM's `pinned_summary` (capped at 8 KiB), its bounded unread messages and, when the read overflows, one `(<n> more unread in #<dm-id> after #<through>; run `ab msg read <dm-id> --since <through>`)` notice. The DM read is recorded in the turn's prompt delivery like a primary channel, so its cursor advances only to what was delivered (ADR 011), and a resumed turn (ADR 010) gets new DM messages as a `### #dm-…` delta plus the section without messages. The DM is excluded from cross-channel wake delivery, so its messages never appear twice.
   - **Legacy Director mode gating:** `[director].mode = "reactive"` is the default so `ab up` dispatches headless `director` turns automatically on incoming wakes alongside the Mission Control TUI. When `[director].mode = "interactive"` (retained for backward compatibility) or an active `director:interactive` lease exists, the daemon **does not** spawn background headless `director` turns; wakes targeting `director` remain visible in `ab inbox` / `ab wait --for director` for the interactive `ab director` session.
   - **Self-message unread & cursor hygiene:** Self-authored posts (such as `lead:<slug>`'s `Queued specialist ...` notices) never trigger self-wakes, are excluded from unread turn prompts and `ab inbox` / `ab wait` results, and advance `actor_cursors` past contiguous self-authored messages on post and at turn completion without skipping interleaved messages from other actors.
3. **Specialist executor:** Picks queued `specialist_jobs` (built-in specialists and enabled custom `kind = "specialist"` roles from `[roles.<name>]`, [ADR 024](../decisions/024-custom-channels-roles-and-schedules.md)) respecting the global IC cap (`max_concurrent_turns`, counting running specialist turns only), held builds (§1 "Held turns"), and per-build `worktree-write:<slug>` leases (ensuring at most one mutating specialist — `coder`, `reconciler`, or a custom specialist with `write_access = true` — edits a build worktree at a time while allowing read-only specialists safely).
   - **Worktree `flock` at write-specialist launch (T-63):** On Unix, a write-access specialist (`coder`, `reconciler`) also requires the build's worktree lock (`.autobuild/locks/worktree-<slug>.lock`, `flock(LOCK_EX|LOCK_NB)`), held only across the launch transaction. This is admission locking, distinct from the child-lifetime lock the A6 parent sync hands to its Git child ([`design/forge.md`](forge.md) §5.1.6).
     - When the lock is held, the job is refused like `WriteLeaseBusy`: it stays queued and is retried on later ticks. One "waits: worktree lock for `<slug>` held by …" log line is written per episode. A lock held for longer than 120s escalates once to `#escalations`, after the job has been refused by the lock in two different ticks with no successful acquisition in between. Admission makes a single `flock` attempt per job (no grace), and a single refusal can be a sibling thread's fork-to-exec window ([`design/forge.md`](forge.md) §5.1.6). This is a mitigation, not a guarantee (T-76).
     - Contention fails closed and never depends on the lock file's diagnostic pid or timestamp.
   - **Finished builds (T-63):**
     - The launch transaction refuses any turn or job for a `merged` or `aborted` build (`BuildFinished`), which closes the race between dispatch and finalization.
     - A Lead launch that backs out releases its claimed wakes through `release_unlaunched_lead_wakes`. Wakes of a finished build are retired, never requeued. The finalization commit's drain also retires running-unstamped wakes.
     - A turn cancelled by finalization ends `interrupted` with cause `build-merged`. It gets no automatic successor and no `specialist_done` wake.
     - `WorkerRegistry::preempt` tombstones a turn whose launch committed before its worker registered, so the worker cancels itself on registration. Tombstones are never evicted while their turn is open. The map is capped at 1024 entries; at the cap, preemption is retried on the next pass.
   - **Atomic duplicate-spawn guard:** `ab spawn <role>` checks inside a `BEGIN IMMEDIATE` transaction whether the build already has an active (`queued` or `running`) `specialist_jobs` row for the same `(build_id, role, change_id)` and rejects duplicate spawns by default (naming the existing job ID and status) unless `--force` is passed. Concurrent spawns of *different* specialist roles on the same build and spawns across different builds remain permitted.
   - **Single coalesced completion wake:** While a specialist job is `running`, posts by `<role>:<slug>` to `#<slug>` (both default channel routing and explicit `@lead` / `@lead:<slug>` mentions) suppress `lead:<slug>` wakes, and `ab verify` `system` posts to `#<slug>` suppress `lead:<slug>` wakes while any specialist job is `running` (or when `lead:<slug>` itself runs `ab verify`). Messages from `user`, `director`, or external agents (`external:<name>` / `external`) in `#<slug>`, `@director` escalations, and `@lead:<slug>` mentions from repo channels (e.g., `#merges`) still wake immediately. When a Specialist exits (success, failure, timeout, or launch error), the daemon finalizes `turn_runs` and `specialist_jobs` and releases the job's write lease (holder-checked) in one completion transaction. In that same transaction it checks via SQL whether `<role>:<slug>` posted to `#<slug>` since launch, posting a wake-suppressed fallback `system` notice if not. Because specialist actor identities are `<role>:<slug>`, overlapping `--force` jobs of the same role share an author string and cannot be attributed per-job by author alone. It then enqueues a single `specialist_done` Wake for `lead:<slug>`. Exactly one `specialist_done` is emitted per **terminal attempt**. A job that ends with an automatic successor (an operator-caused interruption resumes, and a failed resume gets one `fresh_retry`) emits none until its lineage reaches a terminal attempt (§2 outcome tables).
4. **Live config hot-reload:** For profiles, the supervisor stages valid edits and hook bindings until roster sync and custom channel provisioning succeed. On failure the previous in-memory profile and workers remain in use. The next tick retries the same input, including any Board operations already committed. Invalid edits wait for changed input.

   At the start of each tick, the supervisor checks both primary paths and `<repo_root>/.autobuild/local.toml` (§6 "Local Overrides") for changes and reloads the layered config without restarting `ab up`.
   - Valid updates apply immediately to the current and subsequent ticks (`channels.*`, `roles.*`, `schedules.*`, `director.*` including `director.fallback*`, `runtime.max_concurrent_turns`, `runtime.turn_timeout_seconds`, `runtime.poll_interval_ms`, and `runtime.lease_ttl_seconds`).
   - An observed non-empty → exactly 0-byte transition in the active primary (shared or personal layout) or local override holds the complete last-good layered `Config` until a follow-up tick confirms that file has stayed empty for at least 250 ms of monotonic time. Each file has its own confirmation window; while either is pending, hooks and their cursors remain active. Non-empty recovery cancels the pending window and reloads the current layered snapshot normally. Intentional persistent truncation applies as an empty layer after confirmation (local truncation reveals the primary; primary truncation retains the local overlay). Actual latency depends on tick cadence. Missing files still follow the deletion rules below; conflicts and read errors retain precedence and discard pending timing evidence. Only transitions observed by the running watcher are guarded: an initially empty or newly created empty file remains valid immediately, and startup/parser behavior is unchanged. Whitespace and comments are non-empty and reload immediately.
   - In-flight turns retain the runner, model, arguments, and timeout they were launched with (reactive Director turns also keep their launch-time `[director.fallback]` and `fallback_cooldown_seconds`). Existing builds retain their persisted `turns_budget` (`default_turns_budget` is applied only when starting new builds).
   - If either file cannot be read, fails TOML parsing, fails the local allowlist, or fails validation (including out-of-range timeouts or lease TTLs), the supervisor emits a deduplicated warning naming the file and continues running with the last known good `Config`. Unchanged rejected bytes are not re-reported each tick. While the foreground TUI owns the terminal, all supervisor status and warning logs route to the in-memory ring buffer and `.autobuild/supervisor.log` (see [`design/interface.md`](interface.md) §3); in headless mode they are written to `stderr`.
   - Unknown keys in `autobuild.toml` (including legacy Autobuild 1.x keys/sections) remain non-fatal and emit deterministic, deduplicated warnings with targeted 1.x → 2.0 migration hints. Every warning names the file it came from (unknown keys in `.autobuild/local.toml` are errors instead; see §6). Removed Web UI keys (`[ui].enabled`, `[ui].web`, `[ui].host`, `[ui].port`) are accepted with any value, ignored, and warned about the same way (the Web UI is not included in Autobuild 2.0). Key CLI entry points (`ab init`, `ab status`, `ab verify`, `ab build start`, and `ab ui` when not dumping a frame) print them to `stderr` in human mode (suppressed in `--json` mode so JSON `stdout` stays valid). The supervisor logs them via its log sink on startup and hot-reload, deduplicated by the active warning set so unchanged warnings are not re-emitted across unrelated config edits or parse-error recoveries.
   - Within the same layout, if `autobuild.toml` is deleted while `.autobuild/local.toml` remains, the supervisor reloads defaults plus the local layer. Only when both files are missing does it fall back to `Config::default()` and clear tracked config warnings; it re-reloads when either file is recreated.
5. **Skill upgrades (ADR 030 §3).** After the startup finalizer pass the supervisor plans upgrades against the pinned layout and applies the tier rules in §4. A busy repository lock defers detection to the background worker. Detection faults are logged and startup continues.
6. **Command hooks ([ADR 020](../decisions/020-command-hooks.md)):** `[hooks.<name>]` runs a shell command for selected Board events. Hooks are observe-only: they never block or steer the workflow.
   - **Config:** `command` (required when enabled), `events` (globs over the catalog; absent = default filter), `timeout_seconds` (default `30`, `1..=3600`), `enabled` (default `true`). At most 32 hooks; names match `^[A-Za-z0-9_-]{1,64}$`. All four keys are allowed in `.autobuild/local.toml` (§6). `url`/`secret_env` are a hard error. Every glob must match a current catalog name; `events = []` is an error. Hot-reloaded like the rest of the config; a failed reload keeps the last good hooks.
   - **Catalog:** `message.{general,intake,merges,escalations,build,other}` (messages trigger; `build-*` channels → `.build`), `briefing.{needs_input,updated,cleared}` (`#general` pinned summary; `needs_input` when any line is a `NEEDS YOUR INPUT`/`NEEDS INPUT` marker, `cleared` when blank), `build.started`, `build.{active,waiting,blocked,ready_to_merge,merged,aborted}` (status change), `build.stage_changed`, `build.orphaned` (one per orphaned build at each health-check enqueue; none when the interval is `0`), `director.{failover,gave_up}`. Default filter: `message.escalations`, `briefing.needs_input`, `build.merged`, `build.aborted`, `director.failover`, `director.gave_up`, `build.orphaned`.
   - **Journal:** events come from `board_events` (board.md §2), written in the same transaction as the change with a complete snapshot payload. Delivery never reads the referenced rows.
   - **Execution:** `sh -lc <command>`, cwd = main checkout, own process group. stdin = one envelope line `{"v":1,"seq","event","at","title","repo_root","build","ticket","data"}`, then EOF. stdout/stderr append to `.autobuild/hooks/<name>.log` (truncated above 1 MiB; the last ≤ 1 KiB of a failed run is its error). Env: inherited minus `AB_ACTOR`, `AB_ROLE`, `AB_BUILD`, `AB_BUILD_BRANCH`, `AB_TARGET_BRANCH`, `AB_TURN_ID`, `AB_RESUME_SESSION_ID`, `AB_RESUME_FROM_TURN_ID`, `AB_MODEL`, `AB_RUNNER`; plus `AB_HOOK`, `AB_REPO_ROOT`, `AB_EVENT`. Exit 0 within the timeout is success; timeout, stop or fence → TERM, KILL after `min(2 s, time left)`, reap. The group is killed after the leader exits; a command that daemonizes (`setsid`) is not supervised, and cannot block the hook.
   - **Delivery:** one worker thread and Board connection per enabled hook. A new hook starts from now (cursor = `MAX(board_events.id)`). Per hook: in `seq` order, at least once, never skipping; consumers dedup on `(repo_root, seq)`. A failed event is retried after 1 s, doubling to 300 s, and resets on success. Backoff and episode state persist in `hook_cursors` (UTC) and are rehydrated on restart with clamps (remaining backoff ≤ 300 s; episode age 0..24 h, future = 0); afterwards only monotonic time drives waits.
   - **Diagnostics:** each failure logs one `[ab up] hook <name>: …` line. After ≥ 5 min of continuous failure and ≥ 3 attempts, one `system` notice goes to `#escalations` per episode (mentions suppressed; wakes the Director with reason `hook_failing`). The first success after a reported episode posts one recovery notice (no Director wake). Both are `message.escalations` events, so other hooks hear about a broken one.
   - **Lifecycle:** `HookManager::sync` runs in `tick_once` after the forge watch and never does DB I/O or blocking joins; nothing starts without a held lease or while fenced.
     - *Config change* (`command`, `events`, `timeout_seconds`): the old worker is stopped and joined first (an in-flight run is cancelled and redelivered), then a new one resumes the same cursor. Never two deliveries in flight.
     - *Remove or `enabled = false`:* once the worker has quiesced, its cursor is deleted. Re-added before quiescence → resumes; after → starts from now. Rename = remove + add.
     - *Retirement* is the only cursor deletion: explicit `(hook, incarnation)` targets executed by the `ab-hooks-housekeeper` thread in one supervisor-guarded transaction, coalesced with at most one request outstanding and reissued on failure with backoff. A target exists only while its hook cannot start a worker, so other hooks are never affected. A startup inventory targets cursor rows of hooks no longer configured.
     - *Spawn failure or worker panic:* backoff 5 s doubling to 60 s, then restart (or retire by name if no longer desired).
     - *Lease loss:* workers observe it within one slice; an in-flight command is TERM'd, KILLed after the grace (`min(2 s, time left)`, so cleanup can take that much longer) and reaped by its own worker (the command poll watches the shared fence flag, independent of the tick or drain); guarded writes and retires are refused; the cursor stays put and the next supervisor resumes and redelivers.
   - **Bounded:** every hook SQLite call, including opening the connection, uses a stop-aware busy handler with a 250 ms slice (`Board::open_with`, board.md §1); waits are Condvar-sliced. `request_background_stops` stops every hook thread with the drain deadline and `drain` joins them; a thread unfinished at the deadline is logged at error level and detached (a bug, never expected). A delivery that finished just before a stop still records its cursor (one no-wait attempt).
   - **Housekeeping:** every 10 min the housekeeper prunes `board_events` rows at or below the lowest cursor (or all, with no hooks) and older than 1 h, in 500-row transactions.
   - **Status:** `ab status` lists configured hooks (board.md §4).
7. **Update checks, on-disk binary probe & self-restart ([ADR 021](../decisions/021-update-alerts-and-restart.md)):**
   - **Release checker:** Runs on its own `ab-update-check` thread, only where Mission Control renders (the `ab up` TUI and live `ab ui`; never headless `ab up`), on startup and every `[updates].check_interval_seconds` (default `21600` = 6h, `300..=604800`, `0` disables periodic re-checks; `[updates].check = false` or non-empty `AB_NO_UPDATE_CHECK` disables all checks; unconditionally disabled in `--fixture`, `--dump-frame`, and tests). Fetches `GET https://api.github.com/repos/defrex/autobuild/releases?per_page=100` via `ureq` + `rustls` (5s timeout, conditional `If-None-Match` ETag) and writes atomically (temp file + rename, no lock) to `$XDG_CACHE_HOME/autobuild/update-check.json` (fallback: `$HOME/.cache/autobuild/update-check.json` on Linux, `~/Library/Caches/autobuild/update-check.json` on macOS), capping each release `body` at 16 KiB. Track-aware semver comparison: stable binaries alert only on newer stable releases; pre-release binaries (`-beta.*`, `-alpha.*`, `-rc.*`) alert on newer stable releases or newer pre-releases on the same track. Failures are silent and never block ticks or UI.
     - **Config reload:** the checker re-reads `[updates]` from both config layers every 5s and keeps the last good value on a read or validation error. `check = false` clears the snapshot; turning it back on checks at once. Hot-reloaded intervals count from the last check.
     - **Snapshot:** each check first adopts the newest known release list (the cache, or the list already adopted in memory; a future-dated cache ranks below memory, ties go to the cache) and publishes its selection, then revalidates over the network when that list is stale. A failed fetch, or a missing, corrupt, older or unwritable cache, never clears or downgrades the snapshot; only a successful response (an empty one clears it) or `check = false` does. A failed fetch never advances `checked_at`, so other processes retry.
     - **Cache:** `{v: 1, checked_at, etag, releases}`, holding the 20 highest non-draft semver-tagged releases across all tracks, shared by every repository and process. A corrupt file or unknown `v` counts as absent.
     - **Versions:** stable vs pre-release comes from the tag's semver (one leading `v` stripped), not GitHub's `prerelease` flag. Precedence is SemVer 2.0 (the `semver` crate; build metadata ignored), with core numbers limited to `u64`. The track is the first alphanumeric pre-release identifier, matched case-insensitively (`2.0.0-Beta.3` is on `beta`); a numeric-only pre-release has no track and sees only stable releases.
     - **Shutdown:** dropping the checker with the TUI waits up to 250ms for the worker, then detaches it; a detached worker publishes nothing more and starts no new request.
   - **Launch capture:** First thing in `ab up`, the runtime captures `argv`, `cwd` and its launch executable. `argv[0]` is resolved **lexically**: a path containing `/` is made absolute against `cwd` without `canonicalize`, and a bare name takes the first executable regular file on `PATH`. It never reads `/proc/self/exe` (which gains ` (deleted)` after an atomic replacement), and a Homebrew or `node_modules/.bin` symlink keeps pointing at whatever is installed next.
   - **On-disk version probe:** `ab up` records `supervisor_runtime` at startup (`running_version` = `CARGO_PKG_VERSION`, `on_disk_version = null`) and runs the probe on its own thread with its own stop-aware Board connection (never on the tick).
     - **Command:** under `ab.js` (all of `AB_NPM_WRAPPER_NODE`, `AB_NPM_WRAPPER_ANCHOR`, `AB_NPM_WRAPPER_PKG` set) it runs the npm resolver (`src/restart/npm_resolve.js`, the same source `ab.js` embeds) in a fresh `node`, then `<bin> --version`; otherwise `<launch exe> --version`. One 2 s budget. A resolver failure is a failed probe, never a stale fallback. An older `ab.js` passes no anchor, so `ab up` probes its own launch path, which under pnpm only ever reports the old version (no false "ready").
     - **Bounded:** each subprocess runs in its own process group with stdout in an anonymous temp file (never a pipe); the group is killed before the leader is reaped on every outcome (exit, deadline, stop), so no descendant survives and none can block a read.
     - **When:** at start, every 30 s (backstop), and within ~2 s of either trigger: a `board_events` `build_status` row whose `to` is `merged` or `aborted` (merges and zero-diff completions, independent of `build_finalizations`), or a change in the set of `done`/`closed` tickets titled `Upgrade Autobuild …`.
     - **Write:** `on_disk_version` is the probed version only when it is strictly newer (semver) than `running_version`, else `null`. The row is rewritten (ownership-guarded) only when that value changes, so `checked_at` is when it last changed and the TUI is not reloaded every 30 s. A failed, timed-out or unparseable probe keeps the previous value. Mission Control, `ab status`, and reactive Director prompts (`## Restart Ready`) / health checks (`Restart ready: …`) read it from `board_settings`.
   - **Durable restart (`ab restart`):** `director` or `user` writes `restart_request` to `board_settings` stamped with the active supervisor's lease holder as `incarnation`. The write transaction checks that the `supervisor` lease is unexpired and that startup would refuse to take it over. `--cancel` works even without a live supervisor. Startup deletes a request aimed at another incarnation. Each tick, after reconcile, timers and override expiry and before the health check, the supervisor acts on a request aimed at itself:
     - **`when_idle`** (Director default): enters draining-for-restart (no new wakes, specialist jobs or health checks; timers still fire into wakes for the successor) and waits until **supervisor-owned** running turns (coordinators included; external CLI or interactive sessions are not ours to wait on) reach zero **and** the foreground TUI's unsent-draft flag is clear (interface.md "Draft-safe auto-restart"). A cancelled request resumes dispatch on the next tick.
     - **`now`** (`↻ Restart` or `ab restart --now`, which supersedes a pending `when_idle`): goes straight to the decision.
     - **Decision:** the supervisor deletes the request (guarded, only if still ours), then triggers the same bounded shutdown drain as `q` / Ctrl-C (interrupted turns auto-resume per ADR 010). The TUI then exits and restores the terminal.
     - **Re-exec only after a real release:** `ab up` restarts only if the drain finished every turn and **actually deleted** the `supervisor` lease row. Otherwise (drain deadline, lease lost, release error) it prints `restart requested, but ab up did not drain and release the supervisor lease; not restarting. Run ab up again.` and exits 1: the kept lease names our own pid and start time, so a successor would refuse it as a live owner. A user quit wins over the restart (no re-exec): a `q` / `Ctrl-C` key in the TUI, or a termination signal, at any point up to the end of the drain. The TUI itself ending because the restart shut the supervisor down (which happens before the drain finishes, to restore the terminal) is not a quit.
   - **Exit:** the drain's lease release also deletes our `supervisor_runtime` and our `restart_request`, in one transaction and only while the lease is still ours (#1613). A restart's successor writes a fresh row at startup. A kept lease (drain deadline) or a lost one keeps the rows.
   - **Stale rows:** rows left by a `SIGKILL`, crash or power loss stay in `board_settings`, but out-of-process readers (`ab status`, the `ab restart` echo, Mission Control) apply the startup takeover rule to the lease holder they name and read them as absent (board.md §2).
   - **In-place re-exec:** Under `npm/autobuild/bin/ab.js` (`AB_NPM_WRAPPER=1`), `ab up` exits with code **`75`** (`AB_EXIT_RESTART`). `ab.js` computes its install anchor from the launch path as typed (`process.argv[1]`, falling back to its own file): the directory above `node_modules/.pnpm` or `node_modules/.bun` when present, else above the last `node_modules`. On exit 75 it re-resolves `@defrex/autobuild` fresh from that anchor, then the platform package from the fresh wrapper's real directory, in a fresh `node` process, and respawns with identical `argv` and inherited stdio (no stacking; a new wrapper's own code takes effect on the next full launch). If resolution fails it exits 1 with `could not re-resolve …`, never respawning the old binary. For direct native binaries (standalone, Homebrew, cargo, PATH), `ab up` calls Unix `CommandExt::exec` on the captured launch path with the original `argv[0]`, `argv` and `cwd` (same PID and TTY); a failed `exec` prints a diagnostic and exits 1. Turns never inherit `AB_NPM_WRAPPER*` or `AB_RESTART_COUNT`.
   - **Loop guard:** each restart passes `AB_RESTART_COUNT`. A restart within 30 s of the process starting is rapid: the count increments; a slower one resets it to 1. With 3 rapid restarts already behind it, the next rapid restart is refused (diagnostic on stderr, exit 1). `ab.js` applies the same rule to its respawns.
8. **Declarative custom channels, custom roles & scheduled messages ([ADR 024](../decisions/024-custom-channels-roles-and-schedules.md)):**
   - **Channel sync:** On startup and config reload, the supervisor ensures every enabled `[channels.<name>]` exists in `channels` (`kind = 'custom'`). Disabled or removed channels stay in SQLite as read-only history and stop auto-routing. A `[channels.<name>]` whose name is already a build's channel id is a config error: sync refuses it naming the build (`custom channel [channels.<name>] conflicts with build `<slug>`'s channel #<name>; …`) and `ab doctor` reports `config.channel_conflict:<name>` (a warning when the entry is disabled). Each custom channel has at most one optional `responder` (`"director"` or a `kind = "reactive"` custom role); non-self posts wake that responder, while other roles wake only via `@<name>` mentions.
   - **Custom reactive roles (`kind = "reactive"`):** Dispatched in step 2 alongside `director` and `lead:<slug>`, running in the main checkout (`repo_root`) with `AB_ACTOR=<name>`, `AB_ROLE=<name>`, `AB_REPO_ROOT`, `AB_TURN_ID`. Not gated by `max_concurrent_turns`; bounded to one concurrent turn per role via `turn:<name>` lease and protected by `max_turns_per_hour` (§5). Failed turns post a snippet to `#escalations` mentioning `@director` (no `[director.fallback]`). Interrupted turns auto-resume per ADR 010 and held orphans reconcile via `ab build reconcile --role <name> --assume-dead`.
   - **Custom build specialists (`kind = "specialist"`):** Enqueued via `ab spawn <name>`, executed in step 3 in the build worktree with actor `<name>:<slug>`, `write_access` from config (default `false`), counted toward `max_concurrent_turns` and the build's `turns_budget`, with full parity on duplicate-spawn guards, worktree-write locking, mid-turn Lead wake suppression, `specialist_done` completion, and ADR 009 runner overrides.
   - **Scheduled messages (`[schedules.<name>]`):** Evaluated each tick (fenced by the supervisor lease, after `health_check`, paused during `when_idle` restart drains) against `schedule_state` (board.md §2). Uses 5-field cron (plus `@hourly`/`@daily`/`@weekly`/`@monthly`) evaluated with `chrono-tz` in explicit `timezone` or, when omitted, the Board's `display_timezone` (falling back to `UTC`). Spring-forward skipped times fire once at the first valid instant after the gap; fall-back repeated times fire once at the earliest UTC instant. Due schedules post `message` to `channel` with author `schedule:<name>` (mentions parsed normally); schedules targeting a locally disabled channel skip quietly until re-enabled. Missed runs while `ab up` was down follow `missed = "once"` (default: one catch-up post), `"skip"` (advance past `now` without posting), or `"each"` (replay missed slots chronologically, capped at 100 most-recent posts per episode with a single `#escalations` truncation warning). Brand-new, edited, or re-enabled schedules start from `now` (next occurrence strictly after `now`), and removed/disabled schedules drop their `schedule_state` row.

### Messages Arriving Mid-Turn
A coordinator (`director`, `lead:<slug>`, or a repo-level reactive custom role) can receive a new message while one of its turns is already running. See [`decisions/011-mid-turn-messages.md`](../decisions/011-mid-turn-messages.md).

- **No-loss guarantee (decided).** These messages are never dropped:
  1. Every post that targets an actor enqueues a fresh `pending` wake for it. A running turn completes only the wakes it claimed at launch.
  2. At turn completion, `actor_cursors` advance only to the launch-time unread snapshot, plus contiguous self-authored posts. Anything posted after launch stays unread.
  3. When the `turn:<actor>` lease is released, the remaining pending wake dispatches a follow-up turn whose prompt includes the new message.

  This behavior is pinned by regression tests for both `director` and `lead:<slug>`: a post made during an active turn produces exactly one follow-up turn, and that turn's prompt contains the post.
- **Staleness is handled by role skills.** The running turn does not see the new message, so it can act on intent that is now out of date. For example, the user says "hold X" while the Director is already approving X. The Director and Lead skills tell agents to check for newer messages without acking them before an irreversible action (`ab merge approve`, `ab build abort`, `--waive-verify`, or a Lead posting its merge request to `#merges`) and before exiting. The check is read-only (never `--ack`): list pending wakes with `ab --json inbox`, then read each wake-referenced message with `ab msg read <channel_id> --since <message_id-1> --limit 1` and confirm the returned ID matches the wake's `message_id`. The exact fetch is needed because `ab inbox` caps each repo channel at the oldest 100 unread messages and omits wake-referenced repo-channel messages beyond that cap. Then page through newer messages with `ab msg read <channel> --since <id> --limit 50` (`#general` for the Director, `#<slug>` for a Lead). A pending wake whose message cannot be resolved (missing `channel_id`/`message_id`, a failed command, no result, or a different ID) is treated as unknown, not as clearance. The check is only a stop signal. If a newer message changes or contradicts what the agent is about to do, the agent skips the action and leaves the message to the follow-up turn. It does not ack the message or handle it in the current turn, because that would make the follow-up turn handle it a second time.
- **Deterministic unseen-message guard (`[OPEN]`, deferred).** One option is for irreversible commands to refuse when the acting agent has unseen `user`/`director` messages posted after its turn started, printing them and requiring `--ack-unseen` to proceed. This is deferred until real use shows the skill guidance is not enough.
- **Live mid-turn injection (`[OPEN]`).** Another option is to stream new messages into the running turn. Today only `claude` stream-json input supports this, so it would not work on every runner.

### Shutdown & Startup Reconciliation
See [`decisions/010-interrupted-turn-resume.md`](../decisions/010-interrupted-turn-resume.md) and its implementation decisions (D1–D4).

#### Supervisor lease
- `ab up` holds the Board lease `resource = 'supervisor'` with holder `sup|<hostname>|<boot_id>|<pid>|<starttime>|<nonce>`. On Linux, `boot_id` comes from `/proc/sys/kernel/random/boot_id` and `starttime` is field 22 of `/proc/self/stat`. On other platforms both are `-`.
- **Startup precedence.** The lease is checked before reconciliation or any dispatch:
  1. No lease row: acquire.
  2. Same host, different `boot_id`: the old holder's host rebooted, so it is dead. Take over.
  3. Same host and boot: check the holder PID's start time. A match means the owner is **live: refuse, even if the lease has expired** (a live owner always beats expiry). Only proof of death permits takeover: `/proc/<pid>/stat` absent (`ENOENT`/`ESRCH`) or a successfully read, different start time. Any other read failure (`EACCES`, `EPERM`, `EIO`, …) or a malformed stat line is **uncertain and refuses like a live owner** (fail closed), leaving the lease and all turn state untouched. On non-Linux same-host, `kill(pid, 0)` success or `EPERM` means refuse, `ESRCH` means dead, and any other error refuses (a reused PID can only cause a false refusal, never a takeover).
  4. Different hostname (unsupported configuration): refuse while the lease is unexpired. After expiry, take over with a loud warning, logged and posted to `#escalations`. This case is **not fenced**.
- **Atomic takeover.** One `BEGIN IMMEDIATE` transaction re-reads the holder. If it no longer equals the observed one, the attempt reports `Raced`, and the caller re-observes (up to 3 times) before refusing. Otherwise it deletes exactly the observed row and inserts ours. Generic lease acquisition and unconditional release refuse to touch `supervisor`, so no expiry path can remove it.
- **TTL and renewal.** `TTL = 30s`, with checked timestamp arithmetic. A dedicated lease-keeper thread with its own connection renews every 5s using `UPDATE … WHERE holder = <ours>`. It waits on the shutdown signal, never on tick or poll work. Zero rows updated means the lease is lost. Busy or SQL errors are retried and are not treated as loss.
- **Ownership-guarded writes.** Every launch, completion, process-identity, session-capture, reconciliation, forge-routing and finalization transaction begins by checking that the `supervisor` lease row still carries our holder. If it does not, the transaction rolls back and logs `fenced: skipped`. Turn updates also require `ended_at IS NULL`.
- **Lease loss.** The supervisor stops dispatching and cancels every worker (TERM, grace, then KILL of its process group) within the drain deadline. Workers' completion transactions then no-op, and their write and turn leases are left for the successor to release after its own orphan scan. `ab up` exits non-zero.

#### Graceful shutdown
- **Trigger.** `ab up` stops on Ctrl-C, SIGTERM or SIGHUP (the signal handlers are installed before startup), or TUI quit. The supervisor waits on a shutdown signal, never a plain sleep, so it reacts within one wait slice. A second signal exits immediately and leaves the rest to the next startup's reconciliation.
- **Readiness.** Once the lease, reconciliation and signal handlers are in place, the supervisor logs `[ab up] supervisor ready (pid N)`.
- **Drain.** Shutdown stops dispatching and cancels every in-flight turn. One drain deadline (`15s` from the start of shutdown) bounds everything:
  - TERM grace is `min(5s, remaining − 5s)`, then SIGKILL of the whole process group, then reap.
  - The TERM grace is measured from the moment turn groups are signalled. Background adapter threads (ticket watch, forge watch, finalizer) are only *asked* to stop at the start of drain, and they are joined after the TERM grace and SIGKILL escalation. Their adapter teardown overlaps the grace, so it can never defer turn SIGKILL escalation. A stop during an adapter's `initialize` / `watch.start` handshake is observed within about 100ms, so a hung handshake is torn down in roughly the adapter teardown bound (a couple of seconds) instead of the 30s RPC timeout. These joins still take some time before exit; they are bounded, not free.
  - The remaining time is recomputed before every blocking operation: SQLite `busy_timeout` is set to it before each statement, reader/writer threads are joined only after they signal completion (and are detached on timeout), and the worker registry lock is never held across I/O.
- **Finalization.** Each cancelled turn is finalized as `interrupted` (transcript footer `interrupted: shutdown`). Coordinator wakes it claimed return to `pending`. Its `turn:` and `worktree-write` leases are released, and specialist jobs become `interrupted` with an automatic successor (§2).
- **Lease release.** When every worker has finished, the supervisor deletes its own lease. If the deadline passes first, it **keeps** the lease and returns. Stragglers are fenced by the ownership guard and `ended_at IS NULL`, and the next startup takes over from the dead holder and reconciles them.

#### Startup reconciliation
Before its first dispatch, and only after acquiring the supervisor lease (a second concurrent `ab up` never reconciles a live supervisor's turns), `ab up` reconciles state orphaned by a crashed or killed predecessor. Every step is a separate guarded transaction and is safe to rerun.
1. **Pending `ab build reconcile` requests** are processed first (R1 below).
2. **Open turns** (`ended_at IS NULL`) go through the orphan scan below.
   - **Proven dead (or killed and then proven dead):** the outcome comes from the transcript's authoritative footer when a complete one exists (§2 footer grammar), so a turn that finished before the crash gets completion semantics. Otherwise the outcome is `interrupted` with cause `orphaned`, and an `interrupted: orphaned` footer is appended. A missing `runner_session_id` is backfilled from the transcript header or Init record. The turn is then completed by the same completion transaction the workers use (§2 outcome tables).
   - **Not provable:** the turn is **held** (see "Held turns" below).
3. **Running specialist jobs whose linked turn has already ended** are finalized from that turn's outcome, never blindly resumed. A legacy running job with no linked turn becomes `interrupted` with no automatic successor, a notice, and exactly one `specialist_done` wake.
4. **Running wakes.** Wakes with no owning turn (a crash between claim and launch) go back to `pending`. Wakes owned by a held turn are left untouched. Wakes owned by an already-ended turn are requeued if that turn was interrupted (except with cause `chat-archived`), and completed otherwise.
5. **Stale leases.**
   - A `turn:*` lease is deleted only if its holder is `supervisor:%` and no open turn records it as its `lease_holder`.
   - A `worktree-write:*` lease is deleted only if its holder is a specialist job ID whose job is not `running`.
   - `orphan-hold:*`, unknown holders (such as a CLI merge holder, left to its own TTL), `merge:*`, `ticket:*`, `director:interactive` and `supervisor` are never touched.
6. **Resume incomplete finalizations** (T-63). Every incomplete `build_finalizations` journal row is resumed synchronously by the finalization executor under the Supervisor's cleanup gate ([`design/forge.md`](forge.md) §5.1.3). The pass honours shutdown, so `ab up` still exits promptly. After startup, a dedicated **finalizer thread** keeps resuming due rows (1s poll, with `next_attempt_at` backoff).
7. `ab status` and Mission Control then show no phantom running turns. Interrupted work resumes through the normal dispatch path according to §2.

Every tick then runs **R1** (pending reconcile requests) followed by **R2**, which re-scans held turns with the ordinary orphan reaper. When R2 proves a held turn dead, it finishes reconciliation through the normal path (cause `orphaned`, auto-resume eligible), releases the holds and unblocks the build if the block reason is ours.

#### Orphan scan (Linux `/proc`)
- **Recorded identity.** Turns spawn in their own process group (`process_group(0)`), and the leader sets `PR_SET_PDEATHSIG(SIGKILL)` on a best-effort basis. Immediately after spawn, the runner records `proc_pgid`, `proc_starttime` and `proc_boot_id` on the turn through a guarded write. If that write fails, the group is killed and the turn records a spawn error.
- **Host and boot.** A turn recorded by a supervisor on another host is `Unknown("recorded on host X")`. On the same host, a recorded `boot_id` that differs from the current one is **proven dead**.
- **Candidates.**
  - Processes whose process group is the recorded `proc_pgid`.
  - Any same-uid process whose `/proc/<pid>/environ` contains `AB_TURN_ID=<turn_id>`. This is a unique per-turn tag, and it catches `setsid` escapes.
  - Processes in state `Z` or `X` count as dead.
- **Verification.** A candidate is verified when either:
  - it is the leader (`pid == pgid`) and its start time matches the record exactly; or
  - its start time is at or after the recorded leader start time **and** it carries the turn tag (or the leader is verified alive).
  
  A process-group member with no tag while the leader is gone is **unverifiable**, because the group number can be reused once a group empties.
- **Classification** (read-only, signal-free). In precedence order:
  1. `AnyVerifiedAlive` if any member is verified alive, even when other members or the enumeration itself are unknown.
  2. `Unverifiable` if anything is unknown.
  3. `ProvenDead` otherwise. "No candidates" requires a **complete** scan.
- **Known limitation.** The permission-error exception below covers only processes **older** than the recorded leader. On a desktop host, sandboxed non-dumpable processes (for example browser renderers) start continuously. One that starts after the leader makes the turn `Unverifiable`, so after a crash the turn is held (fail closed) until those processes exit or `--assume-dead` resolves it. The reaper also never signals a turn that has any unknown member. Parent age, executable name and ancestry of the current reconciler do not prove nonmembership; no parent-based permission-error exception is permitted. (An older subreaper in the original supervisor's ancestry can adopt an escaped descendant, while a restarted supervisor has no such ancestor.) Per-turn cgroups are follow-up scope.
  - **Verified-live plus unknown.** A turn with a verified live member **and** an unknown one is `AnyVerifiedAlive`. That both blocks reaping (the reaper never signals while anything is unknown) **and** refuses `--assume-dead` (exit `3`, live PIDs printed). The operator must first stop the verified members (the printed PID/start-time pairs), then override the remaining uncertainty with `ab build reconcile … --assume-dead`.
  - **Tests.** Real-`/proc` recovery tests run inside fresh user + PID + mount namespaces with a namespace `/proc` (`unshare --user --map-current-user --pid --fork --mount-proc`), with the test process as namespace init outliving any SIGKILLed supervisor. Unavailable isolation fails the test; it is never a passing skip. This includes any test whose later supervisor startup reconciles a turn left open by an earlier fenced or killed supervisor (for example a stolen supervisor lease), because an unrelated non-dumpable host process would hold it (#1623). Production code never filters `/proc`; hold behaviour is tested with fixtures.
- **Errors fail closed.**
  - A `/proc` enumeration error, or any non-`ENOENT`/`ESRCH` error reading a process's `stat`, `status` or `environ` (`EACCES`, `EPERM`, `EIO`, parse failure, …), makes the scan unknown. `ENOENT`/`ESRCH` mean the process exited mid-scan. One exception: a permission error (`EACCES`/`EPERM` only) reading the `environ` of a same-uid, parsed, non-`Z`/`X` process that is **not** a pgid member (or the recorded pgid is NULL) and started **strictly before** the recorded leader start time (which must be recorded) is skipped. Equal start times, a missing leader start time, pgid membership, `EIO` and every other errno stay unknown. Such a process cannot be an escape of the turn, and non-dumpable agents (for example `ssh-agent` or `gpg-agent`) would otherwise hold every turn on a real machine.
  - A different-uid process-group member is unverifiable.
  - `pidfd_open` `ENOSYS`/`EPERM` is unknown.
- **Reaping.** The ordinary reaper (startup and R2) signals only verified PIDs, through `pidfd_open` → re-verify → `pidfd_send_signal`, which never hits a recycled PID. The sequence is SIGTERM, a poll of up to 5s, SIGKILL, then a re-scan to catch forks, within an overall 10s limit. Any survivor fails closed. **We never `killpg` a group whose identity we have not proven.**
- **Missing identity.** A turn with no recorded `proc_pgid` (a crash before the identity write) gets only the tag scan. If it is proven dead that way and has no transcript Init record, it is not resumable: reconciliation clears any preassigned `runner_session_id`, because the CLI never started that session.
- **Other platforms.** Non-Linux hosts (including macOS) always fail closed.

#### Held turns (fail closed)
- **Marking.** A turn that cannot be proven dead keeps `ended_at NULL` and gets `turn_runs.reconcile_hold = <reason>`.
- **Lease conversion.** In the same transaction, its `turn:<actor>` and `worktree-write:<slug>` leases are converted to holder `orphan-hold:<turn_id>`. If a slot has a foreign live holder (for example an `ab merge approve` that took an expired write lease during the crash window), the conversion is retried every tick. The durable hold still blocks dispatch in the meantime.
- **`orphan-hold:` leases never expire.** Lease expiry never deletes them, unconditional `release_lease` never deletes them, and lease lookups always report them as active. Only the holder-checked hold release (`orphan-hold:<turn_id>` exactly) removes them, and the lease keeper does not renew them.
- **Build-scoped holds.** A held turn of build B blocks **every** launch for B, as step 1b of every launch transaction. That includes the Lead, write specialists, **and read-only specialists**: a worktree that an unverifiable writer may still be mutating is not a safe review input. Wakes for a held target are never claimed or completed; they stay `pending`. The build is set to `blocked` with reason `orphaned turn <id> unverifiable: <reason>`, and one deduplicated `@director` post goes to `#escalations`. `ab merge approve` refuses while the build, or the parent whose worktree it writes, has a held turn.
- **Repo-scoped Director holds.** A held `director` turn has no build to block. It blocks every reactive Director launch, including the Director fallback runner, and Director wakes stay `pending`. One deduplicated notice goes to `#escalations` **and** `#general`. Neither @-mentions the Director, because the Director is the held actor. Each notice names the turn, the reason and the resolution (kill the process, or `ab build reconcile --director --assume-dead --reason …`). Interactive `ab director` is unaffected.

#### `ab build reconcile <slug> | --director --assume-dead --reason "<text>"`
This is the administrative escape for held turns.
- **Authorization.** `user` or `director` only, the same check as `ab merge approve`.
- **Required flags.** `--assume-dead` and `--reason` are both required. There is no bare form.
- **Scope.** It acts only on that build's (or the Director's) turns with `ended_at IS NULL AND reconcile_hold IS NOT NULL`. With none, it prints `no held turns for <target>; nothing to do`, exits `0`, and changes and posts nothing.
- **Preflight (CLI, advisory).** The CLI prints each held turn's ID, actor, recorded host, pgid, member PIDs found, start time, `boot_id` and hold reason. It then classifies every held turn with the read-only classifier. If any turn is `AnyVerifiedAlive`, it prints the live PID/start-time pairs and refuses with exit code `3`, writing no request rows and posting nothing. Otherwise it inserts one `reconcile_requests` row per held turn, all sharing one `batch_id`. The CLI never writes reconciliation state itself.
- **R1: supervisor processing (authoritative).** This runs at startup before any dispatch, and at the start of every tick before R2. Each pending batch is processed as a unit:
  1. **Supersede sweep.** A request whose turn has already ended, or is no longer held, becomes `superseded`. Its result names the resolving outcome.
  2. **Classify.** Every remaining turn in the batch is classified with the read-only classifier. **No signals are sent.** Request processing has no signalling capability at all.
  3. **Refuse.** If any turn is `AnyVerifiedAlive`, one transaction marks the whole batch `refused` (the result lists the live PIDs and unknown reasons) and posts one refusal notice to `#escalations` with no @-mentions. Nothing else is written: no turn, hold, lease, wake, job or build change, and no footer. R2 may later reap and resolve those turns through the normal path (cause `orphaned`), independently of the request.
  4. **Unverifiable → apply.** One guarded transaction does everything below. If either compare-and-set matches no row, the whole transaction rolls back and the request becomes `superseded`.
     - CAS the request from `pending` to `applied`.
     - CAS the turn (`ended_at IS NULL AND reconcile_hold IS NOT NULL`) to outcome `interrupted` with cause `assumed-dead` and a `reconcile_note` holding actor, reason and request.
     - Requeue coordinator wakes by owner. A specialist job becomes `interrupted` with **no successor** and exactly one `specialist_done`.
     - Release the `orphan-hold:` leases (holder-checked).
     - Unblock the build only if its block reason is ours.
     - Post the audit notices: the build's channel and `#escalations` (only `#escalations` if the build's channel row is missing), or `#escalations` and `#general` for the Director form. They name actor and reason and carry no @-mentions.
     
     An `assumed-dead` turn is **never auto-resumed**. The next coordinator turn runs fresh, and `ab spawn <role>` reuses the job's assignment and thread fresh.
  5. **Proven dead → no action in R1.** The request stays `pending`, R2 resolves the turn through the normal proven-dead path, and the end-of-tick sweep marks the request `superseded`.

  The `interrupted: assumed-dead (manual: <actor>)` footer is appended after commit, best effort and informational. The database columns are authoritative.
- **CLI result.** The CLI polls up to 20s:
  - `applied` → exit `0`;
  - `refused` → exit `3`, printing the result;
  - `superseded` → exit `0`, with `resolved by normal reconciliation: <cause>`.
  
  If the batch is still `pending` after 20s, it prints the batch ID and exits `0`; the supervisor processes it on a later tick. If no live supervisor holds the lease, it prints `queued; will apply when ab up starts` and exits `0`. Request processing holds no generic leases and releases only `orphan-hold:<turn_id>` rows.

When no builds are active and no wakes are pending, `ab up` consumes negligible CPU and zero model tokens.

---

## 2. Local CLI Runner Adapters

Autobuild 2.0 invokes native local CLIs on the host machine so users leverage their existing subscriptions, toolchains, and logins.

### Initial Built-in Adapters (Bootstrap)
- **`claude`** — Claude Code CLI (non-interactive headless turns via `claude -p --dangerously-skip-permissions --output-format stream-json --verbose [--session-id <uuid> | --resume <id>] [--model <model>] <args...>` with prompt on stdin; when user-supplied `args` already pass `--output-format` / `--output-format=...`, core omits the default `--output-format stream-json --verbose` pair so explicit overrides still work, and when `args` already include `--verbose`, core does not duplicate it; interactive Director via `claude` with initial prompt/skill).
- **`codex`** — OpenAI Codex CLI (headless turns via `codex exec --json ...`; interactive Director via `codex`).
- **`agy`** — Antigravity CLI (headless turns via `agy --dangerously-skip-permissions --output-format stream-json [--model <model>] <args...> -p=<prompt>`; interactive Director via `agy`).
- **Fake / script runner (for tests)** — Deterministic local command adapter (`sh:` / `cmd:`, below) so unit/integration tests exercise the full Board + daemon + worktree loop with zero live LLM calls.

### Custom Runner Adapters (`cmd:` / `cmd+resume:` / `sh:` / `sh+resume:`)
Autobuild 2.0 supports third-party and customer-authored agent CLIs without compiling new adapters into core `ab` via an out-of-process exec/env/NDJSON contract:

- **Configuration:** Set `runner = "cmd:<path>"` (or `"cmd+resume:<path>"` when the adapter supports native session resume) or `"sh:<cmd>"` / `"sh+resume:<cmd>"` in `[roles.<role>]`, `[director]`, `[director.fallback]`, `ab runner override`, or `ab spawn --runner`.
- **Invocation & environment:**
  - `cmd:<path>` / `cmd+resume:<path>` executes `<path>` directly with configured `args` as `argv[1..]`.
    - **Path rule:** `<path>` should be absolute, or a bare name resolved on `PATH` (which has the `ab` binary's directory prepended). A relative path containing `/` is platform-dependent (`Command::current_dir` + relative program): Linux resolves it against the build worktree, macOS against `ab up`'s cwd. A script that is uncommitted or configured only in `.autobuild/local.toml` is also absent from build worktrees. Repo-local scripts therefore go through `sh:`: `sh+resume:exec "$AB_REPO_ROOT/scripts/<name>" "$@"`.
  - `sh:<cmd>` / `sh+resume:<cmd>` runs `sh -lc <cmd> sh <args...>` (`$0` is always `sh`; configured `args` are positional parameters `$1..$N`).
  - The full UTF-8 turn prompt is delivered verbatim on `stdin` (closed with EOF).
  - In addition to the standard turn environment variables above (`AB_ACTOR`, `AB_ROLE`, `AB_REPO_ROOT`, `AB_TURN_ID`, `AB_BUILD`, `AB_BUILD_BRANCH`, `AB_TARGET_BRANCH`, `AB_RESUME_SESSION_ID`, `AB_RESUME_FROM_TURN_ID`), core explicitly sets:
    - `AB_MODEL`: the resolved `model` string verbatim when configured (explicitly unset otherwise);
    - `AB_RUNNER`: the effective raw runner spec string (after `ab runner override`, per-spawn `--runner` and Director failover).

    Built-in runners (`claude`, `codex`, `agy`, which receive the model as a flag) and the interactive Director have both variables explicitly unset.
  - **Exit code is the outcome.** Exit `0` is `succeeded`; anything else is `failed`. An adapter must map the wrapped CLI's in-stream terminal failures (an errored or aborted final response, an auth error reported only as an event) to a non-zero exit, or the turn is recorded as succeeded (wakes complete, cursors advance, Director failover and the rejected-resume fresh retry are skipped).
- **Structured stdout NDJSON stream (optional, backward-compatible):**
  - Any stdout line that parses as a JSON object with a recognized `"ab_event"` custom-runner envelope is decoded natively by `src/stream.rs` into `TurnStreamEvent`s and `TurnUsage`:
    - `{"ab_event":"init","session_id":"<non-empty-id>"}` → records `runner_session_id` mid-turn (`TurnStreamEvent::Init`) for interrupted-turn resume;
    - `{"ab_event":"text","text":"..."}` → assistant output text (`TurnStreamEvent::Text`);
    - `{"ab_event":"tool_use","name":"...","input":...}` / `{"ab_event":"tool_result","name":"...","output":"...","is_error":false}` → live tool-call streaming in Mission Control;
    - `{"ab_event":"usage","input_tokens":N,"output_tokens":N,"cached_tokens":N,"total_tokens":N}` → persisted `TurnUsage` / `BuildTelemetry`.
  - **Fields.** Only lines whose first non-blank character is `{` are decoded, and only for `sh*:`/`cmd*:` runners (built-in parsers never decode `ab_event`).

    | `ab_event` | Required | Optional |
    |---|---|---|
    | `init` | `session_id` (string, non-empty after trimming) | `model` |
    | `text` | `text` (string; empty → no event) | `delta` (bool, default `false`) |
    | `tool_use` | `name` (non-empty string) | `input` (any JSON), `id` (→ `call_id`), `summary` (string; shown on Mission Control's tool line; core derives one from `name` + `input` when omitted) |
    | `tool_result` | — | `name`, `id` (→ `call_id`), `output` (string, or other JSON stored as its JSON text), `is_error` (bool, default `false`), `exit_code` (i32), `duration_ms` (integer ≥ 0) |
    | `usage` | at least one of `input_tokens` / `output_tokens` / `cached_tokens` / `total_tokens` (integers) | `final` (bool, default `false`) |

    JSON `null` for any field means absent. A missing `total_tokens` is backfilled per event as input + output. Non-final `usage` events are increments and are summed; a `"final": true` event is an authoritative cumulative total that replaces the sum (the same accumulator as `claude`/`agy` `result.usage`).
  - **Fallback.** Invalid JSON, a non-object, a missing / non-string / unknown `ab_event`, or a known event with a missing or wrong-typed required (or typed optional) field keeps the line verbatim: the legacy `ab-session-id: ` marker check runs next, then `TurnStreamEvent::Raw`. Nothing is dropped and a malformed line never fails the turn.
  - Plain text lines (and the legacy test marker `ab-session-id: <id>`) remain valid and fall back to `TurnStreamEvent::Raw` / `Init`, so minimal shell scripts work with zero boilerplate while full adapters get TUI streaming, token telemetry, and interrupted-turn resume.
- **Reference smoke test & customer documentation:** A reference **Pi** adapter, `examples/runners/pi-runner` (Python 3 stdlib, implemented out-of-process using `cmd+resume:` the same way a customer writes one, rather than compiled into core), exercises every part of this contract (fresh turn, `AB_MODEL` routing, extra `args`, streaming progress + token usage, in-stream failure → non-zero exit, interrupted-turn resume via `AB_RESUME_SESSION_ID` → `pi --session <id>`). `tests/custom_runner_pi.rs` runs that exact file through real `ab up --no-ui` against a stub `pi`, and checks it byte for byte against the copy embedded in the customer-facing guide (`skills/guide/references/custom-runners.md`).
  - **Pi failure mapping.** `pi --mode json` exits `0` even when the final assistant response errored or was aborted. The adapter tracks the *latest* assistant `message_end` `stopReason` and `agent_settled.aborted`: a final `error`/`aborted`, an aborted settle, or no assistant reply at all exits `1` with the error on stderr; an earlier error recovered by Pi's auto-retry still exits `0`. A signal death of `pi` exits `128 + signal`. Pi compaction usage is not counted.

### Adapter Contract
Every headless turn receives:
- Working directory: the Build's worktree path (or repo root for `director`)
- Environment contract (set explicitly on the child process, overriding any stale values inherited from parent shells):

  | Variable | Build-scoped headless turn (`lead` & specialists) | Repo-scoped headless turn (reactive `director`) | Interactive Director (`ab director`) |
  |---|---|---|---|
  | `AB_ACTOR` | `<role>:<slug>` (e.g., `lead:auth`, `coder:auth`) | `director` | `director` |
  | `AB_ROLE` | Role name (`lead`, `planner`, `coder`, etc.) | `director` | `director` |
  | `AB_REPO_ROOT` | Main repository root path | Main repository root path | Main repository root path |
  | `AB_BUILD` | `build.slug` | Explicitly unset | Explicitly unset |
  | `AB_BUILD_BRANCH` | `build.branch` (e.g., `ab/<slug>`) | Explicitly unset | Explicitly unset |
  | `AB_TARGET_BRANCH` | `build.target_branch` (base branch or parent integration branch) | Explicitly unset | Explicitly unset |
  | `AB_TURN_ID` | Current `turn_runs.id` | Current `turn_runs.id` | Explicitly unset |
  | `PATH` | Prepends the directory of the running `ab` binary | Prepends the directory of the running `ab` binary | Prepends the directory of the running `ab` binary |
  | `AB_RESUME_SESSION_ID` / `AB_RESUME_FROM_TURN_ID` | Set on resumed turns (the native session ID and the interrupted turn ID); explicitly unset on fresh turns | Same | Explicitly unset |
  | `AB_MODEL` / `AB_RUNNER` | Custom runners (`sh*:`/`cmd*:`): the configured model (unset when none) and the effective runner spec; built-in runners: explicitly unset | Same | Explicitly unset |
- Prompt payload: role skill + Build state / active builds + pinned summary (for `lead`/specialists) or `## Current Briefing` (for reactive `director`, loaded from `#general`'s `pinned_summary` and bounded to `8 KiB` via `PROMPT_BRIEFING_MAX_BYTES` on UTF-8 character boundaries with an empty placeholder when unset and a truncation notice pointing to `ab briefing show`) + recent specialist jobs + specialist assignment (always preserved in full), plus byte-bounded channel message windows:
  - Primary recent/unread channel message blocks are capped at `32 KiB` (`PROMPT_MESSAGES_MAX_BYTES`; multi-channel director blocks use water-filling fair allocation across channels) and cross-channel mention blocks are capped at `16 KiB` (`PROMPT_CROSS_CHANNEL_MAX_BYTES`). Within the supplied message slice, the newest messages are retained verbatim in chronological order; omitted older messages and oversized individual messages are bounded on UTF-8 character boundaries with notices pointing to `ab msg read <channel>` (plus `--thread <id>` when thread-scoped). External agent messages (`external:<name>` / `external`, [ADR 018](../decisions/018-external-agent-identity.md)) render their author with an explicit `[external agent]` marker (e.g., `` `external:antigravity` [external agent] ``) in all fresh and resumed prompts so coordinators and specialists never mistake them for direct `user` messages.
  - `agy` receives the prompt inline as a single final bound `-p=<prompt>` argument up to `64 KiB` (`AGY_PROMPT_INLINE_MAX_BYTES`) and reads EOF from null stdin. If the assembled `agy` prompt exceeds `64 KiB`, the runner writes the full prompt verbatim to `.autobuild/artifacts/prompts/<turn_id>.md` (after timeout validation) and passes a compact `-p=...` instruction referencing that absolute path so `agy` never hits Linux `execve()` `MAX_ARG_STRLEN` (`E2BIG`) even from a build worktree. `claude`, `codex`, `sh:`, and `cmd:` receive the prompt unchanged through piped stdin.
  - **`## Pending Timers` section (#1592):** reactive Lead and Director prompts list the actor's own pending timers (`target` = `lead:<slug>` / `director`) as `` - `<id>` fires `<fire_at>` in `#<channel>` — <note> `` lines, soonest first. Notes are collapsed to one line and cut at 200 characters, at most 20 timers are shown (then a `(... N more; run ab timer list)` line), and a footer points to `ab timer cancel <id>`. Fallback-hold cooldown timers are excluded. The section is omitted when there are none. The timers are read once after the wakes are claimed and feed both prompt variants; a read error is handled like a compose error (wakes requeued, turn lease released).
  - **`## Autobuild Setup` section (#1666, [setup §3](setup.md)):** fresh Lead, specialist and reactive Director prompts open their generated context (right after the `---` header) with the selected layout and the absolute main-checkout paths of the primary config, `.autobuild/local.toml`, the skills directory, the installed guide (`Guide:`) and the installed `ab-tickets` skill (`Tickets:`), each annotated when absent (`not present; defaults apply`, `not present`, `not installed; embedded defaults apply`, `not installed`). The layout line tells personal agents to edit the ignored files in the main checkout and never copy or commit them, and shared agents to edit the committed copy in their worktree. The interactive Director gets the same section before `## Live Session Context`, and the `ab init` setup agent right after its opening line. A relative `AB_REPO_ROOT` is made absolute against the current directory. Continuation (resume) prompts do not repeat it; the layout is pinned for the session. With no pinned layout (an unresolved dual-primary conflict) the compose fails like any compose error.
  - **`## Display Timezone` section (#1599):** reactive Director prompts (fresh: after `## Autobuild Setup`, before `## Active Builds`; resumed: appended to the continuation) state the Board's stored `display_timezone`, its source, and the current local time with its UTC equivalent, and tell the Director to quote user-facing times in that zone while keeping `ab` inputs and Board times in UTC. The interactive Director gets the same as a `- Display timezone:` bullet in `## Live Session Context`. It is read once per launch; a read error falls back to `UTC` (`unset`) rather than blocking the turn. Lead and specialist prompts never carry it ([`board.md`](board.md) §2 `board_settings`).
  - **`## Forge` section (T-63, A11):** when `[forge].provider` is not `local`, Lead and Director prompts (reactive and interactive) include a short `## Forge` section naming the provider, `merge_policy` and repo. The Lead's section also carries the build's `- Linked PR:` line (`#<n> [<state>] \`<url>\` (forge head \`<sha7>\`)`, or `none yet` with a pointer to `gh pr create` + `ab build update --pr <url>`) (T-65). Director active-build lines append ` PR #<n> [<state>] \`<url>\`` when a PR is linked. With the local provider, the section is omitted. Specialist prompts never carry a `## Forge` section: the Lead passes a `Forge:` line in each `coder` / `reconciler` assignment, and the specialist SOPs fall back to `ab build show` (`pr:`) and `[forge] provider` in the primary config named in `## Autobuild Setup`.
- Timeout: configured `turn_timeout_seconds`

Every turn produces:
- Exit status and wall-clock duration
- Full live-streamed stdout/stderr transcript saved under `.autobuild/artifacts/runs/<turn_id>.log`:
  - Created with an atomically flushed v2 metadata header (`# Autobuild Turn Transcript`, `format: v2`, `turn_id`, `actor`, `runner`, optional `model`, optional `session_id`/`resumed_from`, `started`, `=== STREAM ===`) **before** spawning the child process.
  - Pure safe Rust `std::thread::spawn` reader threads stream fixed 8 KiB stdout/stderr chunks incrementally under a shared file mutex and immediately `flush()` each record using unambiguous v2 prefixes (`out| ` / `out+ ` for stdout lines/chunks, `err| ` / `err+ ` for stderr lines/chunks), preventing sentinel spoofing and preserving intact JSON stdout lines across interleaved stderr writes.
  - Prompt delivery on piped `stdin` runs concurrently on a dedicated writer thread under the `turn_timeout_seconds` deadline loop, and any transcript write or pipe read error is latched, drains remaining pipes during teardown, and propagates as an error rather than silently succeeding.
  - **Process groups (Unix).** Every headless turn runs in its own process group (`process_group(0)`). On Linux the leader also sets `PR_SET_PDEATHSIG(SIGKILL)` (best effort: it fires when the spawning worker thread dies). The leader is observed with `waitid(…, WNOWAIT)`, so it stays unreaped and its PGID stays pinned until the group has been killed. A PGID is never signalled after the leader is reaped.
    - **Timeout or cancellation** (shutdown, lease loss, liveness): SIGTERM to the group, a grace period (`5s`, or less near the shutdown drain deadline), then SIGKILL to the group, then reap.
    - **Normal leader exit (every role, including the Director):** leader exit is the turn's completion signal. If a descendant still holds stdout/stderr (`cargo run &`, dev servers), the runner drains the pipes until `min(leader_exit + PIPE_DRAIN_GRACE (2s), turn deadline)`, keeping the leader unreaped. If the grace ends first, it SIGKILLs the remaining group, keeps the leader's own exit status and sets footer `pipe_drain_timeout=true`. If the deadline comes first, the turn really hit its deadline and is recorded `timed_out` (exit `124`, `pipe_drain_timeout=true`). Once the pipes reach EOF, any leftover group members are SIGKILLed the same way. A hung leader (one that never exits) is still bounded by the deadline/liveness timeout above.
    - **I/O errors and early returns:** SIGKILL the remaining group at once while the leader is still unreaped.
    - **Non-Unix:** leader-only `kill()`.
    - **Bounded joins.** Reader and prompt-writer threads are joined with a bound (5s, capped by the drain deadline). A descendant that escaped the group (e.g. via `setsid`) and still holds a pipe only detaches its reader. The transcript is closed when the footer is written, so a detached reader can never append after it.
  - **Footer (grammar v2).** On completion the runner appends a footer block, built as one string and written with a single write and flush:
    ```
    === FOOTER ===
    [spawn_error: <text>]
    [interrupted: shutdown|lease-lost]
    [cancel: liveness|timeout]
    exit_code: <i32> timed_out=<bool> duration_ms=<u64>
    ended: <rfc3339>
    ```
    - `interrupted:` is written for a shutdown or lease-loss cancel.
    - A timeout or liveness cancel writes `timed_out=true` plus a `cancel:` line. Plain wall-clock expiry writes `timed_out=true` with no `cancel:` line.
    - Reconciliation appends its own block when no complete footer exists: `interrupted: orphaned`, or `interrupted: assumed-dead (manual: <actor>)`, with `exit_code: -1 timed_out=false`. Its `duration_ms` is the wall-clock time from the turn's launch (`started_at`) to its reconciliation, and its `ended` is the reconciliation time; both are identical to the finalized `turn_runs` row (`duration_ms`, `ended_at`). Whenever a complete footer already exists, finalization takes `ended_at` from the footer's `ended`, so a reconciliation retried after a crash between appending the footer and committing the row still agrees with it. For a turn orphaned by a supervisor crash this **includes supervisor downtime**, so it is an upper bound on how long the agent actually ran, not a measured run time.
    - **Authoritative footer.** The authoritative footer is the **last** `=== FOOTER ===` block that has exactly one `exit_code:` line and one valid `ended:` line, has its known keys only in grammar order, and ends with `\n` with nothing after it. A truncated or garbled last block is ignored, and legacy v1 footers still parse.
    - **Outcome precedence** (shared by live workers and reconciliation):
      1. `interrupted:` present → `interrupted`, with that cause. This holds even with `timed_out=true` or a non-zero exit, since a shutdown kill produces both.
      2. Else `timed_out=true` → `timed_out`, with the `cancel:` value as cause (default `timeout`).
      3. Else `spawn_error:` present or `exit_code != 0` → `failed`.
      4. Else → `succeeded`.
  - Runner-aware stream parsing (`src/stream.rs`) extracts structured `TurnStreamEvent`s and non-double-counted `TurnUsage` (`input_tokens`, `output_tokens`, `cached_tokens`, `total_tokens`) from `claude` `stream-json` (with plain-text `Raw` fallback for legacy transcripts or explicit `--output-format text` overrides), `agy` `stream-json`, `codex` `--json`, and shell/custom runners (`ab_event`).
    - **Usage accounting (`UsageAccumulator`):** shared by live turn persistence, the TUI's live token total, and offline transcript extraction (`extract_usage_from_transcript`).
      - An authoritative final total (`Usage { final_total: true }`: Claude or agy `result.usage`) replaces every increment.
      - Without one (a turn interrupted or timed out before its `result` frame), Claude's per-content-block `assistant` frames, which all repeat one message's `message.id` and cumulative `message.usage`, are deduplicated per `message.id` by field-wise max, and distinct messages are summed. A blank `message.id` counts as absent.
      - Increments with no message id are summed as-is: agy steps, codex `turn.completed`, custom `ab_event` usage, and any Claude `assistant` frame that omits `message.id`. An id-less Claude frame repeated per content block can therefore still over-count; current Claude CLIs always send `message.id`.
      - Orphan reconciliation does not extract usage: it finalizes orphaned turns without token counts.
    - **Tool-call summaries:** `parse_stdout_line` populates a concise human-readable `ToolCall.summary` across all built-in runners (and custom `ab_event` `tool_use` frames) whenever the wire event omits an explicit summary, derived deterministically from tool name and `input` parameters (e.g., command line for shell/bash tools, file path and optional line range for read/write/edit tools, pattern + path for grep/glob/search tools, target paths for `codex` `file_change`, or a compact key-value fallback for other tools).
    - **Streamed fragments:** `Text { delta: true }` and `Thinking { delta: true }` mark fragments that continue the previous one (agy `text_delta`, and `thinking_delta` or a `text_delta` under a `thinking` step). Complete blocks (Claude and Codex reasoning, agy full `thinking` fields, and a full `text` field under a `thinking` step) have `delta: false`. agy `agent_response` text comes only from `text_delta`: a full `text` field there (never observed) is ignored, because the stateless per-line parser cannot rule out it repeating deltas already streamed, and the final answer arrives in `result.response`. `Thinking.delta` is additive: serialized only when true, and absent means false.
    - **Claude `stream-json` hygiene:** `parse_claude_line` decodes `system/init`, `assistant` (`thinking`, `text`, `tool_use`, `usage`), `user` (`tool_result`), and `result`, while silently ignoring benign Claude control/status frames (non-`init` `system` subtypes such as `hook_started`, `hook_response`, `status`, `task_started`, `task_progress`, `task_notification`; `rate_limit_event`; and `user` frames carrying no `tool_result` blocks) instead of emitting raw JSON blobs as `TurnStreamEvent::Raw`. Plain non-JSON lines still fall back to `TurnStreamEvent::Raw`.
  - Stateless offset tailing (`read_transcript_events_from_offset`) supports v2 framed transcripts, legacy v1 (`=== STDOUT ===` / `=== STDERR ===`) transcripts, and raw JSONL files across arbitrary poll boundaries without breaking on partial trailing lines. To keep its public offset API stateless and correctness-first in T-6, it performs a lightweight zero-JSON-parse `O(total transcript bytes)` sequential prefix scan of `0..offset` before streaming the newly appended suffix incrementally via `BufReader` (working I/O and logical-line buffers are bounded by `O(MAX_LINE_PARSE_BYTES)`, while the returned event vector scales with events emitted from the new suffix; future consumers (e.g. a Web UI) may layer a stateful cursor if large-transcript polling warrants it).
- Recorded `turn_runs` row on the Board (with `transcript_path` populated immediately at turn start while `ended_at IS NULL`, and extracted token counts persisted on completion)

### Repository Root Resolution & Inherited-Environment Guard
Every `ab` command except `ab ui --fixture` resolves its repository root and actor through `Service::from_env` before loading configuration, opening the Board, or writing any file. Agent turns export `AB_REPO_ROOT` (and the other variables above), so any `ab` process an agent or its tests spawn from a scratch directory inherits the live repository root. An inherited root is therefore honored only when it matches where the process actually runs ([ADR 012](../decisions/012-inherited-env-guard.md)):

1. `AB_REPO_ROOT` unset or empty: discover the main repository root from the current directory via Git's common directory (linked worktrees resolve to the main root).
2. `AB_REPO_ROOT` set but not resolvable to a directory: **refuse**. A nonexistent path is reported as `AB_REPO_ROOT does not exist`. Other failures (permission denied, symlink loop, a non-directory path component, a regular file) are reported as `AB_REPO_ROOT could not be resolved: <error>`. This is fail-closed: a stale nonexistent root no longer falls back to the current directory.
3. The current directory is inside a Git repository: allow only if that repository's main root is `AB_REPO_ROOT` (compared canonically, so symlinked roots work). Git discovery wins over path prefixes, so a nested independent repository inside the live tree is refused. A plain non-Git directory inside the live tree is refused too, because Git discovers the outer repository.
4. The current directory is outside Git: allow only if it is `AB_REPO_ROOT` itself. This is the explicit opt-in for a non-Git scratch board.

When allowed, the `AB_REPO_ROOT` value is used verbatim. Turn working directories (repo root for `director`, the build worktree or any subdirectory of it for build-scoped turns) and `ab verify` commands (cwd = worktree, `AB_REPO_ROOT` = main root, §4) always satisfy rule 3, so legitimate flows are unchanged. A refusal exits non-zero with `refusing to run: inherited AB_REPO_ROOT=<env> does not match the repository at the current directory <cwd> (<reason>)` plus a remedy: unset `AB_REPO_ROOT`, or set it to the current directory when that directory is the root of its own Git repository or outside any Git repository (e.g. `cd "$(mktemp -d)" && git init -q && AB_REPO_ROOT="$PWD" ab init`; a personal `ab init` needs Git, so a non-Git scratch directory uses `ab init --shared`). Inherited `AB_ACTOR`/`AB_BUILD` still apply on a scratch board chosen this way. The companion actor guard (a process carrying `AB_TURN_ID` or `AB_ROLE` cannot act as `user` or an external agent actor) is specified in [`board.md`](board.md) §4 "Actor Identity & Scoping".

Residual limitations:
- A process whose cwd is inside the live repository **and** whose `AB_REPO_ROOT` matches (or is absent) is indistinguishable from a legitimate turn or a human, so it is allowed. This covers an agent that strips every `AB_*` variable, and a test or script that spawns `ab` from inside the live worktree without pinning its cwd. There is no source lint for unsafe spawns. Test suites should launch `ab` only through their shared sanitizing helpers, which strip all inherited `AB_*` and pin both cwd and `AB_REPO_ROOT` to the test's temp repository.
- `GIT_DIR` / `GIT_WORK_TREE` leakage is out of scope.

### Fresh Turns by Default, Native Resume for Interrupted Turns
Reactive turns (`lead`, and `director` in reactive mode) and specialist turns that **end on their own** (success, non-zero exit, or spawn error) are always followed by a **fresh CLI invocation** rebuilt from the Board (`builds` row, `pinned_summary`, unread messages, and any cross-channel messages referenced by the wake that are outside the primary channels). Crash recovery therefore behaves exactly like normal operation, and no hidden session state builds up across normal turns.

Turns that Autobuild **interrupts** resume their native CLI session instead, so a long `coder` turn killed at minute 35 keeps its context (see [`decisions/010-interrupted-turn-resume.md`](../decisions/010-interrupted-turn-resume.md)):

- **Session capture (D3).**
  - **Fresh `claude` turns** get a preassigned `--session-id <uuid v4>`. It is stored in `turn_runs.runner_session_id` at launch (`session_source = 'preassigned'`), so it survives a crash from the first instant even before `claude` emits its `system/init` frame. If `system/init` later reports a different non-empty UUID, mid-stream capture overwrites it (`observed`) as below.
  - **Mid-stream capture.** As soon as the stream yields the runner's session identifier, the runner persists it to `turn_runs.runner_session_id` mid-turn through a guarded write. The identifier comes from `TurnStreamEvent::Init`: `claude` `session_id`, `codex` `thread.started` `thread_id`, or `agy` `init` `conversation_id`. A different non-empty observed ID overwrites a preassigned one (`observed`).
  - **Resumed turns** record the ID they resumed (`resumed`).
  - **Validation.** IDs must be non-empty; `claude` IDs must be UUIDs.
  - **Transcript.** IDs known at launch (preassigned, or resumed) go in the transcript header as `session_id:`, together with `resumed_from:` for resumed turns. IDs discovered mid-stream stay in the framed `out|` Init record and in `turn_runs`.
  - **Not resumable.** A turn is not resumable (and gets no preassigned ID) when the user-supplied runner args select a session or disable persistence: `claude` `--session-id`, `-r`/`--resume`, `-c`/`--continue`, `--fork-session`, `--no-session-persistence`; `codex` `--ephemeral`, `resume`, `--last`; `agy` `--conversation`/`-r`/`--resume`. Matching covers the exact token, `--flag=value`, and short options alone, with an attached value, or inside a short-option cluster. It is conservative: a false positive only makes a turn non-resumable.
- **Turn outcome.** `turn_runs.outcome` records one of:
  - `succeeded`;
  - `failed` (non-zero exit or spawn error);
  - `timed_out` (wall-clock expiry, or a Director liveness kill);
  - `interrupted` (shutdown, lease loss, or orphaned).
  
  `turn_runs.outcome_cause` keeps the cause (`shutdown`, `lease-lost`, `orphaned`, `assumed-dead`, `timeout`, `liveness`, `build-merged`, `chat-archived`, `home-unavailable`, or `terminated`). Legacy rows with a NULL outcome are never resume-eligible. Only `timed_out` and `interrupted` can be resumed, and never with cause `assumed-dead` or `terminated`.
- **Resume eligibility.** A turn is resume-eligible when *all* of these hold:
  1. its outcome is `timed_out` or `interrupted` (and its cause is not `assumed-dead`),
  2. a `runner_session_id` was captured,
  3. the runner adapter declares resume support (args are not compared, but session-selecting/persistence-disabling args make an adapter unsupported, see D3 above),
  4. the effective runner **and** model resolved for the next turn (after repo-wide, per-build and per-spawn overrides) equal the interrupted turn's,
  5. the working directory (build worktree or repo root) still exists,
  6. the resume chain (count of consecutive `resumed_from_turn_id` links, computed with a bounded recursive query that never truncates below the cap; a broken link means ineligible) is `< runtime.max_resume_chain`, and
  7. `runtime.resume_interrupted` is `true`.
  
  For coordinators, the candidate is the actor's latest finished turn. For specialists, it is the turn linked to the job being resumed (`specialist_jobs.turn_id`).
- **Resume invocation.** Each adapter maps resume to its native form:
  - `claude -p --dangerously-skip-permissions --output-format stream-json --verbose --resume <id> [--model m] <args>` (omitting the default `--output-format stream-json --verbose` pair when `<args>` already specifies `--output-format`, and avoiding duplicate `--verbose`; prompt on stdin);
  - `codex exec resume --dangerously-bypass-approvals-and-sandbox --json [-m m] <args> <id> -`;
  - `agy --dangerously-skip-permissions --output-format stream-json [--model m] <args> --conversation=<id> -p=<prompt>`.
  
  `codex exec resume` rejects some `exec` flags (`-s/--sandbox`, `-C/--cd`, `--add-dir`, `-p/--profile`, `--oss`, `--local-provider`, `--color`). Role args containing them make the resumed invocation fail, which triggers the single fresh retry. Args are never filtered.
  
  Resumed turns use the same model, env contract, cwd, and `turn_timeout_seconds` as a fresh turn. They get a **continuation prompt** instead of the full rebuilt prompt, made of:
  - an interruption notice: the old turn ID, the cause, how long the interrupted turn ran (`turn_runs.duration_ms`; for a reconciled turn this wall-clock span includes any supervisor downtime) and when it ended, the new `AB_TURN_ID`, and a reminder to check `git status`/`git diff` for uncommitted work first;
  - `## Updated Assignment`, when `ab spawn` supplied a new `--prompt`;
  - the Board delta the session has not yet seen.
  - for the Director, `## Health Check` when a health wake was claimed;
  - for coordinators, a fresh `## Pending Timers` snapshot (the same launch-time read as the fresh variant, Scheduled timers only), omitted when there are none, so a timer cancelled since the interrupted turn no longer appears.
  
  The new `turn_runs` row sets `resumed_from_turn_id`.

  Both prompts (fresh, and continuation when the pre-check passes) are composed **before** the launch transaction, so a compose error changes no state. The launch transaction re-validates the candidate: it must have ended, no other turn may already have resumed it, and for coordinators it must still be the actor's latest turn. It then writes either the resumed variant (session, `session_source=resumed`, cumulative delivery record) or the fresh one, and the caller runs the matching prompt. Specialists skip the "latest turn" rule, so parallel `--force` lineages each resume their own session.
- **Custom runners opt in.** The custom runners `sh+resume:<cmd>` and `cmd+resume:<path>` behave exactly like `sh:`/`cmd:`, but they support resume. On resume they receive `AB_RESUME_SESSION_ID`/`AB_RESUME_FROM_TURN_ID` and the continuation prompt; a non-zero exit is a rejected resume (one fresh retry). The session ID comes from an `{"ab_event":"init","session_id":"<id>"}` line or the legacy `ab-session-id: <id>` line from any `sh*`/`cmd*` runner. Plain `sh:`/`cmd:` never resume.
- **Delivery and acknowledgement.** Each coordinator turn records in the launch transaction exactly what it was shown, in `turn_runs.prompt_delivery`:
  `{"v":1,"channels":[{"channel":"build-x","through":<id>}],"cross":[<message ids>]}`.
  - **`through`** is the last row actually read for that channel (or the cursor if none). It is never a high-water mark. The Lead has one entry, and the Director has one per repo channel.
  - **Fresh reads** are unchanged: an oldest-first read of up to 100 rows after the cursor. Backlog beyond the read stays unread, and the prompt notes `N more unread after #<through>`.
  - **Continuation delta**, computed per channel: read from `max(cursor, previous through)` with the same bounds. This respects any `ab inbox --ack` the session ran.
  - **Cross-channel mentions on resume** include the messages of every newly claimed wake, regardless of age, except those already in the previous record's `cross`. Those are listed by ID only.
  - **Cumulative record.** The resumed turn's record is cumulative (`through = max(previous, last delta row)`, `cross = previous ∪ new`).
  - **Wake ownership.** Claimed wakes are stamped with `wakes.claimed_by_turn_id` in the launch transaction. Completion and recovery act on exactly the owned set, and a wake that arrives after launch is never consumed by the older turn.
  - **Cursors** advance only in the completion transaction, per recorded channel (`MAX` upsert to `through`, then past contiguous self-authored posts). They advance for `succeeded`, non-resumed `failed`, and `timed_out`. They **never** advance for `interrupted` or a resume failure. Only the coordinator's own primary-channel cursors are written.
- **Outcome tables (D1).** A *resume failure* is a resumed turn whose outcome is `failed`. A resumed turn that ends `timed_out` or `interrupted` is an ordinary interruption, capped by `max_resume_chain`.

  Specialist jobs:

  | Turn outcome | Job status | Successor | `specialist_done` |
  |---|---|---|---|
  | `succeeded` / `failed` (not a resume failure, including a finished `fresh_retry`) | `completed` / `failed` | none | 1 |
  | `timed_out` (any) | `interrupted`, plus a resumable / not-resumable notice | none (the Lead decides with `ab spawn <role>` or `--fresh`) | 1 |
  | `interrupted` (shutdown, lease loss, orphaned) | `interrupted` | `resume`, or `fresh_continuation` if the pre-check fails | 0 |
  | `interrupted` (`assumed-dead`) | `interrupted` | none | 1 |
  | resume failure | `failed` | one `fresh_retry` (never resumed, never retried again) | 0 (the retry's completion sends it) |

  If the build is `merged` or `aborted` when a successor would be created, the job becomes `cancelled` with no successor and no wake. A successor that is already queued when its build merges or aborts is cancelled the same way at dispatch. Successors copy the prompt, thread, `assignment_updated` flag and write access, so an updated assignment and the thread survive fallback.

  Coordinators (`lead:<slug>`, reactive `director`):

  | Turn outcome | Claimed wakes | Cursor ack | ADR 009 |
  |---|---|---|---|
  | `succeeded` | complete | yes | none |
  | `failed` (not a resume failure) | lead: complete / Director: per the fallback outcome (Superseded and FailedOver requeue, GaveUp completes) | lead: yes / Director: no | lead escalation / Director failover |
  | `timed_out`, resumed or not (also a Director liveness kill) | same as `failed` | same as `failed` | lead escalation, and the next lead turn resumes if eligible / Director failover unchanged (the fallback runner is never eligible, so it runs fresh) |
  | `interrupted` | requeue (`pending`, owner cleared) | no | none |
  | resume failure | requeue | no | **skipped**. The next dispatch is fresh because a `failed` candidate is never eligible, so this survives a restart. |

  The ADR 009 transitions run inside this completion transaction, using facts the worker supplies (status line, bounded transcript snippet and, for the Director, the launch-time runner capture plus the fallback config snapshotted at launch). When startup recovery or reconcile finalizes a failed coordinator turn, the worker's facts are gone. A `lead` turn still escalates: the status line (`exit N` / `timed out (exit N)`) comes from the footer, and the snippet comes from the turn's transcript tail, the same bounded tail the live path quotes. The snippet is empty only when there is no readable, decodable stream output (a missing or unreadable transcript, a footer-only or empty stream, or a legacy unframed transcript). A reactive Director turn's launch facts survive instead: the launch-time runner capture (runner, model, args, full selected override, `director` scope revision) and the `[director.fallback]` / `fallback_cooldown_seconds` snapshot are persisted as versioned JSON in `turn_runs.director_launch` inside the launch transaction. Recovery runs the same Superseded / FailedOver / GaveUp transaction from them as a live completion: the status line (`exit N` / `timed out (exit N)`) comes from the footer, the snippet from the turn's transcript tail, the primary snippet of a failed fallback attempt from the primary turn's transcript tail (the launched-with override's `source_turn_id`, falling back to that override's persisted `reason` when the transcript is gone), and the cooldown is measured from the footer's end time (so after a long outage the hold may already have expired and the timer fires on the next tick). An `interrupted` or resume-failure outcome still bypasses failover. Only legacy rows without facts (and rows whose facts are malformed, of an unknown version, or carry a cooldown outside `1..=MAX_LEASE_TTL_SECONDS`) requeue their wakes on the current selection without failover; that costs one extra retry on the primary before it fails over live under [ADR 009](../decisions/009-director-runner-overrides.md).
- **Who triggers the resume.**
  - *Operator-caused interruption* (`ab up` shutdown, lease loss or supervisor crash): the supervisor re-dispatches automatically. Claimed wakes return to `pending`, so the next `lead`/`director` dispatch resumes. Interrupted `specialist_jobs` get an automatic `resume` successor with the original assignment and thread preserved, and no Lead turn is spent.
  - *Timeout:* timed-out specialist jobs end `interrupted` with a `system` notice in `#<slug>`, which says whether the native session is resumable, followed by the normal `specialist_done` wake for `lead:<slug>`.
    - `ab spawn <role>` considers only the **latest** job of `(build, role)`. It resumes that job only if the job is `interrupted` and passes the pre-check, which repeats eligibility points 1–7 against the job's linked turn. A later job of that role (a resume, `--fresh`, a new assignment, or a `--force` parallel) supersedes it.
    - Without `--prompt`, the new job reuses the interrupted job's assignment. With `--prompt`, that text becomes the assignment and renders as `## Updated Assignment`. Without `--thread`, the interrupted job's thread is reused.
    - `--fresh`, or a latest interrupted job that is not resumable, starts a `fresh_continuation` that reuses the assignment and thread. In every other case `--prompt` is required.
    - The continuation inherits the interrupted job's per-spawn request unless `--runner/--model/--arg` replace it (§2 "Per-build and per-spawn overrides").
    - Eligibility is re-checked at dispatch. If it now fails, the job runs fresh with its full prompt plus a note that the previous attempt was interrupted.
  - Timed-out `lead` turns keep the §2 failure escalation to Director, and the next `lead:<slug>` turn resumes if eligible. Timed-out reactive `director` turns follow the Director fallback below. A fallback onto a different runner or model is never resume-eligible, so it runs fresh.
- **Resume failure.** If a resumed invocation **fails** (outcome `failed`), the supervisor re-dispatches the same wakes or job once as a **fresh** turn, with no error classification, before any ADR 009 escalation or Director failover. A fresh turn that follows a failed resume never resumes.
- `ab status`, `ab build show`, and Mission Control mark resumed turns (for example `↻ resumed from <turn_id>`) and job lineage (`↻ resumes job_x`, `⟲ fresh retry of job_x (resume failed)`, `→ fresh continuation of job_x`), and show held turns with their reasons.

### Chat agents: one native session per chat
A chat agent ([ADR 027](../decisions/027-agent-chats.md)) departs on purpose from "fresh turns by default": a chat is one continuous conversation, so **every** turn resumes the agent's previous native session, not only interrupted ones.

- **Session.** The chat's session is the `runner_session_id` of the agent's latest finished turn, captured exactly as above (preassigned for `claude`, observed mid-stream for `codex`/`agy`, `resumed` afterwards). There is no separate column. Resumed turns set `resumed_from_turn_id`, so a chat's turns form one chain; `max_resume_chain` and the eligibility list above do not apply.
- **Candidate.** The latest finished turn is resumed unless:
  - it was reconciled `assumed-dead` (never auto-resumed);
  - it was itself a resumed turn that `failed` (a resume failure);
  - it has no session ID.
  
  In those cases the turn starts fresh. A resume failure is requeued silently like any coordinator's, so the next dispatch is the **fresh fallback**; it records the new session, and only if it fails too does the chat get a notice.
- **Prompts.** A fresh turn gets a short preamble (who the agent is, that the repository's `AGENTS.md`/`CLAUDE.md` apply, the reply rule `ab msg post <dm-id> "…"`), `## Autobuild Setup`, `## Display Timezone`, `## Earlier in this chat` (the newest already-read chat messages of both authors within 32 KiB, with an `ab msg read` pointer when older ones are dropped; omitted when empty) and the ADR 025 `## Direct Messages` section. A resumed turn gets `# Autobuild: new chat message` with only the new DM messages, the reply rule and the refreshed timezone; after an interruption whose message was already delivered it says to continue where it left off. Compaction and memory are left to the harness.
- **Outcomes.** As for coordinators, except: `interrupted` with cause `chat-archived` completes its wakes (the chat is closed), and a failed or timed-out turn that is not a resume failure posts a `system` notice into the chat (``Turn `trn_…` failed (<status>):`` with the fenced error snippet and "Send another message to retry."), skipped when the chat is archived, never in `#escalations`.

### Runner Selection, Director-Driven Overrides & Director Fallback

Autobuild 2.0 does **not** rebuild 1.x's per-role `alternates` failover chain or provider-specific error classification. Model/provider policy is soft and owned by the Director (see [`decisions/009-director-runner-overrides.md`](../decisions/009-director-runner-overrides.md)); the runtime supplies three narrow deterministic primitives.

**1. Ephemeral runner overrides (Board-backed).**
- Stored in a Board table `runner_overrides` (`scope`, `runner`, optional `model`, optional `args`, optional `expires_at`, `set_by`, `reason`, `created_at`, plus `source_turn_id`, `activated_at`, and `pending_ttl_seconds` for automatic Director failover rows; see [`board.md`](board.md)) — never in `autobuild.toml`, so temporary swaps never dirty git or require commits to the base branch.
- `scope` is `director`, `default`, or a role name (`lead`, `coder`, `code-reviewer`, ...). At most one override per scope; setting a scope replaces its prior override.
- For `ab build reconcile --director` and repo-wide `ab runner override` and `ab runner clear`, a Board binding for `director` takes precedence even when disabled. Without a binding, `director` selects the sole active Project Lead. Ambiguous selections require a name (use `--role <name>` for reconciliation). Per-build runner commands validate the supplied scope directly.
- CLI (caller must be `director` or `user`):
  - `ab runner override <scope> --runner <runner> --ttl <duration> [--model <model>] [--arg <a>]... [--reason "<text>"]` (`--ttl` is required and must be `> 0`, with no hard upper cap; permanent role/model changes belong in `autobuild.toml` or `.autobuild/local.toml`, which hot-reload. See [ADR 009 amendment (2026-12-21)](../decisions/009-director-runner-overrides.md#amendment-2026-12-21-required-expiry-for-repo-wide-overrides--director-prompt-visibility).)
  - `ab runner override --build <slug> <scope> [--runner <runner>] [--model <model>] [--arg <a>]... [--ttl <duration>] [--reason "<text>"]` (per-build, partial; `--ttl` is optional because per-build rows are already bounded by the build's lifetime and deleted on `merged`/`aborted`; see "Per-build and per-spawn overrides" below)
  - `ab runner clear [--build <slug>] <scope> | --all`
  - `ab runner list [--build <slug>]` (also surfaced in `ab status`, `ab build show`, Mission Control, and reactive Director prompts)
  - `--runner` accepts `claude`, `codex`, `agy`, `sh:<cmd>`, `cmd:<path>`, `sh+resume:<cmd>`, or `cmd+resume:<path>` (one shared parser also validates `[director.fallback].runner`); shell/exec payloads are kept verbatim and must be non-empty.
- **Legacy `NULL`-expiry rows:** `Board::set_runner_override` always writes a non-null `expires_at`, while SQLite keeps the column nullable for pending system failover rows and backward compatibility with existing databases. Any pre-existing activated row with `expires_at IS NULL` stays active and clearable via `ab runner clear`, and renders as `no expiry (legacy)` in human output.
- **Director prompt visibility (`## Active Runner Overrides`):** reactive Director turns (both fresh and resumed/continuation prompts) include a `## Active Runner Overrides` section whenever any active repo-wide override, active per-build override, or active Director fallback hold exists (omitted when none exist, matching `## Pending Timers` and `## Restart Ready`). It lists active repo-wide overrides (including pending system failover rows), active per-build overrides, and any active fallback hold, and reminds the Director to clear overrides early with `ab runner clear` once no longer needed. A Board read error omits the section rather than blocking dispatch.
- **Resolution at turn launch** (re-read for every launch; in-flight turns keep what they launched with):
  - `director` turns: `director` override → `[director]` config. The `default` override never applies to Director.
  - Build-scoped roles (`lead` + specialists): per-spawn request → per-build `<role>` → per-build `default` → repo-wide `<role>` override → repo-wide `default` override → `[roles.<role>]` / `[roles.default]` config.
  - "Config" is always the effective, layered config: `.autobuild/local.toml` merged over `autobuild.toml` (§6 "Local Overrides"). Every Board override layer therefore sits above a local `[roles.<name>]` or `[director]` setting.
  - A repo-wide override replaces `runner`, `model`, and `args` **wholesale**; omitted `model`/`args` mean "runner default / none" and are never inherited from config, so an incompatible model is never carried across a runner change. Per-build and per-spawn layers are **partial** (below).
- Human countdowns (`expires in …` in `ab runner list`/`ab runner override`/`ab status`, the fallback hold's `retry in …`, and the TUI overrides line) round **up** to the displayed unit with carry (`29m59.5s` → `30m`, `59m01s` → `1h00m`), so an active countdown never under-reports or shows `0s`; a reached expiry renders `expired`. `--json` output carries the exact RFC 3339 `expires_at`/`until` timestamps and `pending_ttl_seconds`.
- Expired overrides (`expires_at <= now`) are ignored at resolution and pruned by the supervisor tick. Set, clear, and expiry each post a wake-suppressed, mention-suppressed `system` notice to `#general` naming scope, runner/model, actor, reason, and TTL.
- Set and clear each run in one `BEGIN IMMEDIATE` Board transaction that also bumps the per-scope revision counter `runner_override_rev:<scope>` exactly once. An explicit clear bumps every named scope even when it has no row (nothing set, or already pruned), and `clear --all` always bumps `director` along with every cleared row's scope. A clear is a selection change, so a primary Director turn that fails after `ab runner clear director` is Superseded and does not fail over. Expiry pruning and Director-fallback activation never bump it, so a failing turn's transition can tell a real human/Director selection change from a TTL lapse.
- **Launch capture:** every dispatch resolves the effective runner, activates a pending Director failover row (below), and inserts the `turn_runs` row in **one** `IMMEDIATE` transaction, capturing the full selected override and the scope revision. A reactive Director launch also persists its launch facts (that capture plus the fallback/cooldown snapshot) as `turn_runs.director_launch` in the same transaction, so recovery can run the Director fallback transition (§2). For headless dispatch this is the §2 atomic launch transaction (`Board::launch_turn_captured`): dispatch first previews the effective runner and composes the prompt, launch mode and resume eligibility for it (so a changed runner or model is never resumed), and the transaction re-captures and refuses the launch (`RunnerChanged`, retried next tick) if the selection changed in between. `Board::begin_turn_launch` remains the capture-only primitive. In-flight turns keep that provenance even if the override is pruned mid-turn. If launch capture fails, the claimed work is released: Lead/Director wakes are requeued and the turn lease released; a specialist job is finalized as failed and its write lease released; the interactive Director lease is released.
- Every `turn_runs` row (`override_scope`) and transcript header (`override: <scope>`) records the effective `runner`/`model` and the repo-wide override scope it came from (if any). `turn_runs.runner_args` records the effective args and `turn_runs.override_layers` the per-build / per-spawn layers that contributed (below).

**Per-build and per-spawn overrides** ([ADR 009 amendment](../decisions/009-director-runner-overrides.md#amendment-2026-12-08-per-spawn-and-per-build-overrides)).
- **Per-spawn:** `ab spawn <role> [--runner <spec>] [--model <model>] [--arg <a>]...` routes one specialist job. `--runner` is validated with the same `RunnerSpec` rules as `ab runner override`, and a blank `--model` is refused. The request is stored as JSON on `specialist_jobs.spawn_override`.
- **Per-build:** `ab runner override --build <slug> <scope> ...` routes one build, Lead included, without touching sibling builds. The scope is `default` or a non-Director role, and the row needs at least one of `--runner/--model/--arg`. `director` is refused: the Director is repo-wide. The build must exist and be active; this is re-checked inside the upsert transaction, so a concurrent finish cannot interleave. Rows live in `build_runner_overrides`. There is no revision counter, and the Director fallback hold is never touched.
- **Fold:** resolution starts from the repo-wide result (first match, wholesale). It then applies the per-build `default` row, the per-build `<role>` row and the per-spawn request, in that order, each with the partial rule. Only active (unexpired) rows apply. The Director ignores both layers.
- **Partial rule** (each layer, against what resolved below it):

  | Layer sets | Runner | Model | Args |
  |---|---|---|---|
  | nothing (no flags) | kept | kept | kept |
  | `--model` only | kept | replaced | kept |
  | `--arg` only | kept | kept | replaced |
  | `--runner` = resolved runner | kept | kept, or `--model` | kept, or `--arg` |
  | `--runner` ≠ resolved runner | replaced | `--model` or none | `--arg` or none |

  - A runner change drops every inherited model and arg.
  - `--arg` replaces inherited args and never appends. Inherited args survive only when no `--arg` is passed.
  - **Known limitation:** clearing inherited args while keeping the runner is not supported.
- **Continuations:**

  > **Override flags on a re-spawn replace the previous job's override.** An automatic resume or fresh retry, and `ab spawn <role>` with **no** override flag over an interrupted job, inherit the predecessor's request. Any of `--runner/--model/--arg` replaces the whole previous request (never merged). It folds over the lower layers **as they are now**. So `ab spawn coder --model m3` after a job spawned with `--runner codex --model m2` requests `{model: m3}`, and the runner reverts to whatever build/repo/config resolve. To keep codex, pass `--runner codex --model m3`. The queued notice says `replacing previous override …`.

  - A brand-new (non-continuation) job never inherits.
  - Resume eligibility (point 4 above) compares the **folded** runner and model, so a changed request makes the continuation `fresh_continuation`.
- **Authority:** Director and User may use every scope. A Lead may pass override flags only to `ab spawn` on its own build. `lead:a` with `--build b` is refused before any job row or notice is written. `ab runner *` stays Director/User-only.
- **Launch:** the target (role, build, spawn request) is built once per dispatch decision and shared by the preview and the in-transaction capture. The capture compares the full runner, model and args, so a per-build or per-spawn change between preview and capture refuses with `RunnerChanged` (an args-only change included). The persisted `runner_args` / `override_layers` always come from the transaction's own capture, even when the values match the preview. A per-build `lead` row applies to the Lead's next turn; in-flight turns keep their runner.
- **Clear:** `ab runner clear --build <slug> <scope>` or `--build <slug> --all` deletes only that build's rows, with no revision bump, hold lift or wake. Bare `--all` deletes every repo-wide **and** per-build row in the same `IMMEDIATE` transaction as the repo-wide revision bumps, hold lift and notices.
- **Pruning:** expired per-build rows are pruned with a `#general` expiry notice. Rows of `merged`/`aborted` builds are deleted silently; turn history keeps the provenance.
- **Observability:** `ab runner list` prints three sections, `Runner overrides`, `Build overrides` and `Spawn overrides`. The last two appear only when non-empty.
  - A running job shows its launch-captured runner, model, args and layers.
  - A queued job shows a labelled preview (`would resolve now`).
  - `ab status`, `ab build show` (job lines `override: …`, turn lines `runner … (spawn ← build coder ← repo default)`) and the TUI show the same data.
- **Version skew:** a dispatcher running an older binary tolerates the new table and columns but does **not** honour per-build or per-spawn overrides. It launches the repo-wide or config runner. Restart `ab up` after upgrading.

**2. Failed `lead` turns escalate to Director.**
- When a `lead:<slug>` turn ends unsuccessfully for **any** reason (non-zero exit, launch/spawn error, or timeout), except a resume failure (a resumed turn with outcome `failed`, which first gets one fresh retry per §2), the supervisor posts a `system` message to `#escalations` mentioning `@director` with the build slug, turn ID, exit status, and a bounded tail (≤ 4 KiB) of the transcript's stderr/stdout. There is no error classification — Director reads the snippet (e.g., `"Resets in 33m"`) and decides whether to apply an override, set a timer, and nudge `@lead:<slug>`.
- The tail is decoded from the framed transcript stream (seeking into large transcripts drops the partial leading record; only unprefixed `=== STREAM ===` / `=== FOOTER ===` lines are structural, so runner output cannot spoof them) and truncated on a UTF-8 boundary; launch-error text plus tail are bounded together to 4 KiB. The escalation is posted with mentions suppressed (transcript text cannot wake other actors) and wakes `director` with reason `lead_turn_failed`.
- Turn finish, the escalation, wake completion, and the turn-lease release commit in one transaction. The consumed wake is not retried automatically; the escalation is what prevents the build from silently stalling. No escalation is posted if the build is already `merged`/`aborted`.
- A turn interrupted by `ab up` shutdown is not a failure and is never escalated (see **Shutdown interruption** below).

**3. Deterministic Director fallback (no error classification).**
- Optional config: `[director.fallback]` with `runner`, optional `model`, optional `args`, plus `[director]` `fallback_after_seconds` (default `600`) and `fallback_cooldown_seconds` (default `1800`).
- Applies to reactive headless `director` turns only (never to interactive `ab director`, which honours a `director` override — and activates a pending one, but only once the interactive CLI has spawned — but never fails over; an unsupported runner (the `sh:`/`cmd:` forms) or a spawn failure leaves the row pending and releases the interactive lease), and never while a Director turn is held (§1 "Held turns"). A resume failure (a resumed Director turn with outcome `failed`) first gets one fresh retry on the same runner (§2); only a failure of that retry fails over. A reactive Director turn **fails** when either:
  - it ends unsuccessfully for any reason (non-zero exit, launch/spawn error, or timeout), or
  - it has not completed within `fallback_after_seconds` of launch (liveness timeout) — the supervisor terminates its process group. This liveness deadline (`min(turn_timeout_seconds, fallback_after_seconds)`) applies to **every** reactive headless Director turn, whether or not `[director.fallback]` is configured.
- A failed Director turn never advances Director cursors, so the next attempt re-reads the same unread input. In-flight turns use the `[director.fallback]` and `fallback_cooldown_seconds` values snapshotted at their launch; hot reloads affect turns launched afterwards. The snapshot is persisted with the launch capture (`turn_runs.director_launch`), so it survives a supervisor crash and a recovered failed turn resolves with the same values the live worker would have used.
- Each failure is resolved by exactly one atomic Board transaction (turn finish, override write, wake requeue/completion, timer, hold, notice, and turn-lease release), guarded by "turn still open" (a repeat is a no-op) and by a compare-and-swap on the `director` scope revision captured at launch:
  - **Superseded** — a human/Director `ab runner override|clear director` committed during the turn: wakes are requeued and the next dispatch runs whatever resolves now; no override is written.
  - **FailedOver** — a fallback is configured and this was not a fallback attempt: the supervisor writes an automatic `director` override (`set_by = system`, `source_turn_id` = the failed turn) recorded **pending** (`activated_at` NULL, `pending_ttl_seconds` = the launch-time `fallback_cooldown_seconds`), requeues the claimed wakes, and posts a `#general` notice with the failure snippet. A replaced `director`/`user` override is named in the notice. The next tick dispatches Director on the fallback through the normal path.
  - **GaveUp** — a fallback attempt failed, or no fallback is configured (including a liveness kill): the supervisor computes one `retry_at = now + cooldown` and writes it to a one-shot `director` timer, a `director:fallback-hold` lease (holder `timer:<id>`) that gates reactive Director dispatch, and — if the launched-with system override still exists — that override's `expires_at` (a pruned row is never recreated). It completes the wakes and posts a `system` notice to `#general` (user-facing, since Director itself is down) with both failure snippets (the primary's from the override's `source_turn_id`). No automatic retry happens before `retry_at`; wakes arriving during the hold stay pending and coalesce into the timer-fired turn, which resolves to the primary `[director]` again.
- **Pending failover handoff:** a pending row is never pruned and resolution treats it as active, so it survives ticks, slow polling, a busy dispatcher, and `ab up` restarts. Its TTL **starts when the first fallback turn launches**: launch capture sets `activated_at = launch time` and `expires_at = activated_at + pending_ttl_seconds` atomically with the `turn_runs` insert under a revision CAS (without bumping the revision). After that, ordinary expiry applies. A human/Director `ab runner override|clear director` before activation supersedes the pending row through the normal path (revision bump, notice saying a pending fallback was superseded); a later dispatch launches whatever resolves then.
- **Shutdown interruption:** a reactive Director turn (primary or fallback) or a `lead:<slug>` turn that `ab up` shutdown interrupts is neither Superseded, FailedOver, GaveUp, nor escalated. It finalizes through the shared completion transaction (§2) as outcome `interrupted`, cause `shutdown`: that one transaction closes the turn run, requeues its claimed wakes (owner cleared), and releases the turn lease. It writes no override row, hold, timer, notice, or escalation, and it advances no cursors, so the next `ab up` replays the same input on the same selection (an already-activated fallback row keeps its ordinary expiry) and, when the turn is resume-eligible, resumes its session (ADR 010). Because requeue and resume both come from this single `interrupted` row, there is exactly one requeue and no extra successor. Interrupted specialist jobs get their `resume` successor the same way. The runner attributes this itself, when it observes the leader's exit or kill, and the supervisor never infers it from the registry's state after the runner returns. A turn is interrupted only if it did not succeed **and** the process registry was already closing at that moment (`TurnOutput::shutdown_interrupted`, or a `TurnInterruptedByShutdown` marker on an error returned after the turn ran), or if a closing registry refused its launch (always marked). Exit `-1` alone never qualifies, and neither does an ordinary launch/spawn error that merely returns while shutdown is in progress. A leader that crashed, or a transcript I/O failure that was observed, before shutdown began keeps its normal failure semantics, even when shutdown starts during the bounded cleanup that precedes the result (e.g. a pipe drain held by a lingering descendant).
- **Early recovery:** `ab runner override director`, `ab runner clear director`, and `ab runner clear --all` lift an active fallback hold in the same transaction: the hold lease is deleted, its cooldown timer is cancelled, and a `director` wake (`fallback_hold_lifted`) is enqueued so the repaired Director promptly re-reads its unread input. Clearing `director` lifts the hold even when no override row exists (the no-fallback case). The cooldown timer is left out of `## Pending Timers`, and `ab timer cancel` refuses it while the hold is active: cancelling would drop the scheduled recovery wake at `retry_at` (the hold lease itself still expires). `ab timer list` shows it as `kind = fallback_hold`.

---

## 3. Git Worktrees & Local Merge Execution

- **Isolated worktree root (1.x parity):**
  - New build worktrees are created **outside** the repository checkout so language toolchains (Node/Bun/TypeScript `node_modules` resolution, ESLint, Vite, Next.js, Cargo, Python) cannot walk up parent directories into the main checkout's dependencies, `.env`, or configs:
    `<state_home>/autobuild/worktrees/<sanitized-repo-name>-<sha256(state_dir)[:12]>/<slug>`
    where `<state_home>` is `$XDG_STATE_HOME` (when set, non-blank, and absolute) else `$HOME/.local/state`, `<sanitized-repo-name>` is the checkout's basename with each run of characters outside ASCII `[A-Za-z0-9._-]` replaced by one `-` and leading `.`/`-` stripped (fallback `"repo"`), and `<state_dir>` is the canonical `<repo_root>/.autobuild` path (ensuring two checkouts of the same repo never collide). The key matches 1.x, so a leftover 1.x worktree with the same slug makes `ab build start` fail closed with a remove-and-`git worktree prune` hint. The state home is resolved from the environment of the process running `ab build start`; with neither `XDG_STATE_HOME` nor `HOME` usable, the start fails before claiming the ticket.
  - **Temporary merge worktrees** (`_merge-<id>`, used only when the merge target is checked out nowhere; see Local Merge Execution) live under the same per-checkout root. That root is resolved only in that case, so merges into a checked-out target never need a state home, and a resolution failure returns before any Git write with every merge lease released. A failure to resolve or create the root (no usable state home, an unwritable or non-UTF-8 path) is a typed `TempMergeWorktreeError` carrying its cause: `#merges` gets the cause and a note that this is an environment problem on the merging host (fix it and retry; no rebase is needed), with mentions and wakes suppressed, instead of the `@lead:<slug> please rebase` request.
  - **Backward compatibility for existing 2.0 builds:** `builds.worktree_path` has recorded the absolute worktree path at build start since the first 2.0 schema, and every command (verify, merge, abort, finalization cleanup, turns, status) reads the recorded path. Pre-upgrade builds therefore keep using their `<repo_root>/.autobuild/worktrees/<slug>` and verify, merge, and abort cleanly across the upgrade; no migration or on-disk probe is needed. `ab init` no longer creates `.autobuild/worktrees/`, and `ab doctor` flags leftovers in both locations: in-repo worktrees (`git.legacy_worktrees`) and state-home worktrees plus stray `_merge-*` directories (`git.worktrees`).

- **Provisioning (`ab build start`):**
  0. Fetches and mirrors the fresh ticket, then refuses with an error naming the blockers if that ticket has unresolved blockers, unless `--ignore-blockers` is passed. Nothing else has been written at that point. An override is recorded in the build's start post ([ADR 016](../decisions/016-director-queue-and-health-check.md)).
  1. Acquires `ticket:<id>` lease.
  2. Creates branch `ab/<slug>` from `<target_branch>` and provisions a Git worktree at the isolated worktree root above (recording its path on the build row).
  3. Runs optional `[commands].setup` inside the worktree if configured.
  4. Inserts `builds` + `channels` rows (channel id = the slug, linked by `build_id`; ADR 028) and enqueues the initial `build_created` Wake for `lead:<slug>`. The slug was allocated against the shared channel namespace ([board.md](board.md) `ab build start`); an id taken between allocation and insert fails with `channel #<slug> already exists (kind <k>)`.
- **Local Merge Execution (`ab merge approve <slug> [--waive-verify <reason>] [--allow-active-children]` — Bootstrap):**
  1. Enforces caller identity (`director` or `user` only) and refuses builds that are already `merged` or `aborted`.
  2. **Active-children merge guard (preflight):** Checks whether any non-merged, non-aborted child builds still target `ab/<slug>`. If any exist and `--allow-active-children` was not passed, refuses immediately with an actionable error listing each active child (`<slug> (<status>/<stage>)`). Running this guard before the Verify Receipt check ensures an integration parent whose receipt was invalidated by earlier child landings still surfaces the pending children first.
  3. Inspects `HEAD` of the build worktree (requiring a clean working tree) and verifies an immutable, **clean, passing** `verify_receipts` row exists matching that exact `commit_sha` and `tree_sha` (unless an explicit `--waive-verify "<reason>"` override is supplied by `user`/`director`, which is logged publicly to `#merges`).
  4. Acquires the `merge:<target_branch>` lease using holder `merge:<slug>` (so concurrent merges into the same target branch are serialized even when invoked by the same actor). If an active parent build owns `<target_branch>`, also acquires `worktree-write:<parent_slug>` with holder `merge:<slug>` before touching Git, preventing a child merge from racing with a write-access specialist (`coder` or `reconciler`) running in the parent worktree.
  5. Executes the local merge (`git::merge_branch_locally`) and releases `worktree-write:<parent_slug>` (if acquired) immediately afterward:
     - **Target cleanliness (ADR 014):** A target checkout is clean when `git status --porcelain=v1 -z --untracked-files=all` lists no blocking entries. Only **untracked** (`??`) entries can be exempt, and only two kinds of them. First, anything under `.autobuild/`, which is reserved local state whose contents are deliberately not inspected. Second, pristine installed skill artifacts of every distributed skill (the roles and the non-role `ab-guide`; amended by #1563): a `.claude/skills/ab-<name>` symlink whose target is exactly (byte-for-byte, not merely lexically equivalent) `../../.agents/skills/ab-<name>`, a regular live file `.agents/skills/ab-<name>/<file>` for a distributed file of that skill (such as `SKILL.md` or `references/cli.md`) whose bytes equal the embedded file, and (amended by ADR 017 §5) a regular pristine baseline file `.agents/skills/.ab-pristine/ab-<name>/<file>` under the same condition. Every ancestor of a live or baseline file, nested directories such as `references/` included, must be a real directory, and the leaf must not be a symlink. A baseline that differs from the embedded default is a pending upgrade and blocks like a customized skill, as does anything else under `.ab-pristine/`. Every other entry blocks. That includes tracked, staged, deleted, or typechanged entries on managed paths, customized or replaced skills, untracked `autobuild.toml`, non-UTF-8 paths, and malformed status output. The `DirtyTargetWorktreeError` lists up to five offending entries (`?? notes.txt, M README.md (+N more)`). The same predicate re-checks the target after a conflict's `git merge --abort`. If the source branch adds a path that exists untracked in the target, Git itself refuses the merge without touching the untracked copy. No merge is started (no `MERGE_HEAD`), so there is nothing to abort; the error reports Git's refusal and the worktree is still verified clean at its pre-merge `HEAD`. The build-worktree check (step 3) and `ab verify`'s before/after check stay strictly `git status --porcelain`-empty.
     - **Target checked out in `repo_root`:** Requires a clean working tree (as defined above) and no in-progress Git operation (`MERGE_HEAD`, `REBASE_HEAD`, `CHERRY_PICK_HEAD`, `REVERT_HEAD`); otherwise returns a typed `DirtyTargetWorktreeError` (which surfaces the actionable error directly without posting a misleading `@lead:<slug> please rebase` message to `#merges`).
     - **Target checked out in a linked worktree:** Detects the worktree via `git worktree list --porcelain` (matching exact `refs/heads/<target_branch>`). Supports active parent Integration Branch worktrees as well as any other clean linked worktree (even one not managed by Autobuild). Requires a clean working tree (as defined above) and no in-progress Git operation (`DirtyTargetWorktreeError` if dirty), runs `git merge --no-edit -m ...` directly inside that worktree, and on conflict runs `git merge --abort` and verifies the worktree is clean at its pre-merge `HEAD` before failing and notifying `@lead:<slug>` in `#merges`. Stale/prunable missing worktrees are pruned automatically before falling back to a temporary worktree, unless the entry is `locked` (which fails with an actionable unlock/prune error).
     - **Target not checked out anywhere:** Merges inside a short-lived temporary `_merge-<id>` worktree under the isolated worktree root (resolved only here) and removes it on both success and failure. A root that cannot be resolved or created fails with `TempMergeWorktreeError` before any Git write; `#merges` reports the cause without asking the Lead to rebase (see "Temporary merge worktrees" above).
     - **Parent worktree `flock` (T-63):** On Unix, after acquiring `worktree-write:<parent_slug>`, the local merge also takes the parent's worktree lock and holds it in-process until the Git merge returns. If the lock is held (for example by an A6 parent sync's Git child), it releases both its `merge:` and parent leases and refuses with an error naming the holder. **Known limit:** the lock is held by this CLI process, not inherited by its Git children, so a CLI killed mid-merge releases it. See [`design/forge.md`](forge.md) §5.1.6.
  6. **Finalization** delegates to the shared durable `finalize_merged_build` ([`design/forge.md`](forge.md) §5.1). One transaction marks the Build `merged`, releases `merge:<target_branch>` (also released on every error path), drains pending work, and inserts the finalization journal. The executor then runs:
     - worktree and `ab/<slug>` cleanup, behind the fail-closed gate, which defers if any turn is open;
     - the ticket transition;
     - parent bookkeeping;
     - intake;
     - notices to `#merges` and `#<slug>` (recording any `--waive-verify` or `--allow-active-children` overrides).

     Each step runs exactly once, and an interrupted run is resumable.
  7. **Parent integration bookkeeping (best-effort):** If an active parent build owns `<target_branch>`, atomically updates the parent's `head_sha`, invalidates any stale `verify_status` (`verify_status != 'none'` with `verify_sha != merged_sha`, resetting `verify_status = 'none'`, clearing `verify_sha`/`verify_receipt_id`, and reverting `status` from `ready_to_merge` to `active`), computes `(landed/total)` child counts excluding `aborted` children (matching TUI counts), and posts a landing notice mentioning `@lead:<parent_slug>` in the parent's build channel (waking the parent Lead and warning that any in-flight review/verify/acceptance is now stale). Because the Git merge and child `merged` transition have already committed, failures during parent bookkeeping or posting are recorded in `parent_update_error` and posted as a warning to `#merges` rather than failing the merge command.
  8. **Concurrent parent read-only activity:** If `ab verify` is running concurrently in a parent worktree when a child lands, `ab verify`'s post-check detects the `HEAD` change (`clean = false`, recording a `dirty` receipt) and `ab merge approve` always checks live `HEAD` and `tree_sha`; read-only specialists (`code-reviewer`, `tester`) may observe files changing under them, so the parent landing notice directs the parent Lead to re-verify and re-run review/acceptance against the new integrated `HEAD`.
- **Teardown (`ab build abort <slug> [--reason <text>]`):**
  1. Enforces caller identity (`director` or `user` only) and refuses already-`merged` or already-`aborted` builds.
  2. Atomically marks the Build `aborted` (recording actor/reason in `summary` and clearing `blocked_reason`), cancels queued `specialist_jobs`, drains pending `lead:<slug>` wakes, cancels pending timers targeting `lead:<slug>` or the build's channel, releases the build-held `ticket:<id>` lease, and resets an `in_progress` linked ticket back to `ready`.
  3. Removes the Git worktree (at its recorded path, which is the legacy `.autobuild/worktrees/<slug>` for builds started before the move) and local branch (`ab/<slug>`) if present, recording any post-commit cleanup failures as warnings without rolling back committed Board state.
  4. Posts audit notices to `#<slug>` and `#general`. Message routing (`post_message`) suppresses new lead wakes for `merged` or `aborted` builds; if an already-running specialist completes after abort and directly enqueues a `specialist_done` wake, the supervisor drains it without launching a turn.
- **Forge PR Landing & Auto-Finalization:** GitHub Pull Request merging, external-merge auto-finalization, and inbound PR event waking layer onto this seam via the out-of-process forge adapter protocol specified in [`design/forge.md`](forge.md) and [`decisions/015-forge-adapters.md`](../decisions/015-forge-adapters.md).

---

## 4. Tamper-Evident Verification (`ab verify`)

The repository declares deterministic verification command(s) in `autobuild.toml`. Any agent (normally `coder`) or human runs `ab verify` inside a build worktree:

1. Checks `git status --porcelain` before running (`clean_before`).
2. Records `HEAD` `commit_sha` and `tree_sha` (`git rev-parse HEAD` and `git rev-parse HEAD^{tree}`).
3. **Skills auto-check (ADR 017 §4.5).** If `git diff --name-only <target_branch>...HEAD -- .agents/skills/` lists any path, runs `ab skills upgrade --check` in-process against the worktree's shared tree (with the main root's shared retained merge evidence, see "Skill Upgrades" below) before the configured commands. Personal skills are Git-ignored and never appear in a build diff, so the auto-check is shared-only in both layouts. It logs `==> $ ab skills upgrade --check (auto: diff touches .agents/skills/)` and every violation, and records a `CommandResultRecord` named `ab skills upgrade --check` (exit 0 or 1). A failure sets `passed = false`, skips the configured commands, and still records the receipt. If the diff probe itself fails, the check runs anyway (`auto: diff probe failed: <err>; running check conservatively`), so a passing check still gives a passing receipt. The check is read-only, so cleanliness and commit/tree binding are unaffected.
4. Executes each configured command in order inside the worktree, explicitly setting `AB_BUILD` (`build.slug`), `AB_BUILD_BRANCH` (`build.branch`), `AB_TARGET_BRANCH` (`build.target_branch` — matching the build's target branch even for integration-branch child builds), and `AB_REPO_ROOT` (main repository root path) on every command subprocess to override any stale inherited shell values, while streaming combined output to `<board_state>/artifacts/verify/<receipt_id>.log`.
5. Checks `git status --porcelain` and `HEAD` again after running (`clean_after`, ensuring verification neither started dirty nor mutated tracked files).
6. Writes an immutable `verify_receipts` row (`clean = clean_before && clean_after && head_unchanged`, `passed = all exit codes 0`) and conditionally updates the selected change’s `head_sha`, `verify_receipt_id`, `verify_sha` and `verify_status`.

**Build resolution:** `--build <slug>`, then `AB_BUILD`, then the actor's `<role>:<slug>`, then the non-finished build whose recorded worktree contains the current directory (its root or any subdirectory; paths are canonicalized and compared per component, and the deepest worktree wins). Otherwise `ab verify` fails with ``build slug is required: pass `--build <slug>`, set AB_BUILD, or run `ab verify` inside a build worktree``.

**Log path:** the receipt's `log_path` stays relative to `<board_state>/artifacts/` (`verify/<receipt_id>.log`). The human output (`log=<path>`) and the `#<slug>` post print the absolute path, so it opens from an external worktree's cwd, and `--json` adds it as `log_file` next to the receipt fields.

`code-reviewer`, `tester`, `lead`, `director`, and `ab merge approve` check the Receipt for `HEAD` rather than trusting prose claims.

### Skill Upgrades (`ab skills upgrade`)

Specified by [ADR 017](../decisions/017-skill-upgrades.md). `ab skills upgrade` merges the embedded default skills into the vendored ones. `ab skills upgrade --check` validates the result. `ab skills upgrade --plan` classifies a pending upgrade without writing anything ([ADR 030](../decisions/030-tiered-deterministic-upgrades.md) §2; see [Dry-run plan](#dry-run-plan---plan) below). Artifacts and retained merge evidence always go under the **main** checkout's `.autobuild/` (reserved local state, ADR 014). The command never invokes an agent and never touches the Board; startup and repo-pinned landing own the Board lifecycle.

The selected layout ([setup §1, §3](setup.md)) picks the tree:

| | Shared | Personal |
|---|---|---|
| Tree | `.agents/skills/` of the Git toplevel of the current directory (a linked build worktree, or the main checkout) | the **main checkout's** `.autobuild/skills/`, from any directory, build worktrees included |
| Parents that must be real directories | `.agents`, `.agents/skills`, `.agents/skills/.ab-pristine` | `.autobuild`, `.autobuild/skills`, `.autobuild/skills/.ab-pristine` |
| Evidence records | `.autobuild/skills-upgrade/pending/` | `.autobuild/skills-upgrade/personal/pending/` |
| Run artifacts | `.autobuild/artifacts/skills-upgrade/sku_…/` | `.autobuild/skills-upgrade/personal/artifacts/sku_…/` |
| `.claude/skills` sync | after installs or adoptions, as in `ab init` | never |
| Prune of records for vanished roots | yes | never (a personal record for another root means the checkout moved; only the operator removes it) |
| `--ticket-body` | prints the ticket body | prints the local procedure to stderr, exits 1 |
| `--plan` | plans the shared tree | plans the main checkout's personal tree, from any directory |
| `ab up` notice | `#intake`, wakes the Director | `#general`, wakes no one |

The stores are separate directories, so a personal and a shared record for the same main checkout never collide (no `ambiguous` fault) and neither claims the other's. Shared paths and the record format (`version: 1`) are unchanged, so existing shared evidence loads as before, and older binaries, which scan only `pending/*.json`, never see personal records. Personal artifacts sit outside the disposable `.autobuild/artifacts/`, so all personal evidence lives in one directory users back up. Each store is fail-closed on its own: a faulty personal record refuses only personal upgrades, and vice versa. The upgrade and `--check` reports carry `layout` (`personal` / `shared`) and `skills_dir` (absolute); human output for a personal tree opens with `layout: personal (skills: <dir>)`. Run one upgrade per tree at a time; for a personal tree that includes runs started from several build worktrees, since all of them target the same files.

Paths below show the shared layout; substitute the personal tree and store from the table.

#### Distributed skills

Autobuild distributes one skill per role in `ALL_ROLES` (a single `SKILL.md` each) plus the **non-role** skills in `NON_ROLE_SKILLS`: `ab-guide` (`SKILL.md` and `references/*.md`, the 2.0 reference, cookbook and 1.x migration guide) and `ab-tickets` (`SKILL.md`, universal ticket-authoring guidance; [ADR 026](../decisions/026-ticket-authoring-and-external-skill-discovery.md)). A non-role skill is vendored to `.agents/skills/ab-<name>/` (shared) or `.autobuild/skills/ab-<name>/` (personal), baselined, upgraded, checked, linked from `.claude/skills/ab-<name>` (shared) and exempted by the merge guard exactly like a role skill, file by file, nested references included. It is never an actor: actor eligibility comes from `ab spawn` (`is_valid_specialist`), `[roles.*]` (`guide` and `tickets` are unknown role keys) and runner-override scope validation, none of which accept it. `load_skill` is not an eligibility gate; it reads any vendored `SKILL.md` from the selected layout's skills directory in the main checkout (`.autobuild/skills/` personal, `.agents/skills/` shared), never the other tree and never a build worktree's copy, and falls back to the embedded default when the file is absent (a dangling link counts as absent; any other unreadable entry is an error). Below, "skill" means any distributed skill and "role" a role skill. Product authoring rules for non-role skills are in [`skills/README.md`](../../skills/README.md). External-agent discovery for `NON_ROLE_SKILLS` (`ab skills install/uninstall --user` and `--local`, implemented in `external_skills`) is specified in [`setup.md`](setup.md) §5 and [ADR 026](../decisions/026-ticket-authoring-and-external-skill-discovery.md). The CLI dispatches both before `Service::from_env`, like `ab init` and `ab doctor`: `--user` works outside any repository, and neither needs the Board.

#### Baseline and path safety

- **Pristine baseline.** `.agents/skills/.ab-pristine/ab-<name>/<file>` holds the exact bytes Autobuild last installed or adopted for every distributed file. It is repository content and is meant to be committed. It is never edited by hand, never loaded as a skill, and never linked from `.claude/skills/`.
- **`ab init`** records the baseline for every file it writes. It never records one for a customized live file it leaves alone. `--overwrite-skills` also resets the skill's baseline, which removes extra files. The leftover-1.x warning flags only `.ab-pristine/` entries that are not distributed 2.0 skills, or the whole path when `.ab-pristine` is not a directory. `ab-guide` and `ab-tickets` exist in both 1.x and 2.0, so neither they nor their baselines are flagged by name; 1.x copies surface through `ab doctor` content detection (`skills.ab_guide_1x`, `skills.ab_tickets_1x`) as well as the normal upgrade signals (detection drift, a `conflicted` `SKILL.md` without a baseline, or the `preserved existing non-symlink .claude/skills/ab-<name>` warning), and `references/migrate-1x.md` tells operators how to replace them.
- **No writes through links.** Every read, write and delete in either skill tree goes through `skill_fs`:
  - each ancestor must be a real directory;
  - leaves are opened `O_NOFOLLOW` and must be regular files;
  - writes are temp-file-and-rename after re-checking the expected bytes (new files get 0644, overwrites keep the mode);
  - any other I/O error is an error, never "absent".

  This is **not a lock**: a writer racing between the check and the rename is not detected. Run one upgrade per tree at a time.

| Fault | `ab init` | `ab skills upgrade` | `--check` |
|---|---|---|---|
| `.agents` or `.agents/skills` is a symlink or not a directory | warns `skipped installing Autobuild skills: …`, installs nothing | refuses the run (CLI error, nothing written) | `unsafe_path`; tree rules skipped |
| `.agents/skills/.ab-pristine` redirected or unreadable | warns `baseline not recorded: …`; live install proceeds | refuses the run | `unsafe_path` / `io_error` |
| Live skill dir, nested dir or leaf redirected or not a regular file | warns `skipped installing ab-<name>: …`, skips the skill (live and baseline) | file `blocked unsafe_path` | `unsafe_path` |
| Other live I/O error | init fails | file `blocked io_error` | `io_error` |
| Pristine skill dir, nested dir or leaf fault | warns, skips that skill's baseline | file `blocked` | `unsafe_path` / `io_error` |

Behavior change: a repository that deliberately symlinks `.agents`, `.agents/skills` or a role skill now gets an init warning (exit 0) instead of writes through the link. A personal install applies the same rules to `.autobuild`, `.autobuild/skills` and `.autobuild/skills/.ab-pristine`. `ab init` exits 0 with warnings; human mode prints them as `warning: …` on stderr, and `--json` lists them first in `warnings`. Reading skills (`load_skill`) applies no path rules beyond selecting the tree.

#### Outcomes

Each distributed skill is upgraded per file. Base = pristine, local = live, incoming = embedded default. The file set is the distributed files plus any regular files under the skill's baseline. Live-only extra files, `ab-*` skills that are not distributed, `.ab-pristine/<x>` that is not distributed (e.g. 1.x `ab-plan`), and non-`ab-` skills are never read or written. Outcomes are decided for every file first, then applied live first, then pristine.

| `outcome` | When | Writes |
|---|---|---|
| `current` | Incoming equals pristine and live is present | none |
| `adopted` | Live equals pristine, or live is missing (restore) | live ← incoming, pristine ← incoming |
| `adopted` | No baseline and live equals incoming (record the baseline) | pristine ← incoming |
| `adopted` | Resolution completion: retained evidence validates, its incoming equals the current one, and pristine still equals its base (absent for two-way) | pristine ← incoming |
| `merged` | Clean three-way merge | live ← merged, pristine ← **incoming** (never the merge) |
| `conflicted` | Overlapping edits, or no baseline and live ≠ incoming (two-way, `base` omitted) | none; evidence recorded |
| `installed` | Neither live nor pristine exists | live ← incoming, pristine ← incoming |
| `removed` | Upstream dropped the file and live is unedited (equals pristine) or already gone | delete live (if present) and pristine |
| `released` | Upstream dropped the file and live is customized | delete pristine only; live becomes a repository-local file |
| `blocked` | An operator-fixable failure; see `kind` below | none beyond what was already applied |

`removed`, `released` and `blocked` are additive to the ADR table. `blocked.kind` is one of:

- `unsafe_path`: a symlink or non-file in either tree;
- `io_error`: any other I/O error;
- `merge_failed`: the merge tool failed to spawn, was killed by a signal, exited > 127, or produced output that does not parse; or every marker size collides;
- `live_changed`: live or pristine changed between decision and write;
- `unresolved_evidence`: retained evidence fails validation;
- `evidence_corrupt`: retained evidence artifacts are missing or corrupt.

When a pristine write fails after its live write, the `reason` says "live already updated; rerun".

**Merge mechanics.**
- Inputs are copied into a temp directory and the merge runs there, so Git never sees live paths. The command is `git -c merge.conflictStyle=merge merge-file -p --marker-size=<N> -L live -L pristine -L incoming local base incoming`. Two-way merges use an empty base labelled `empty`.
- Exit 0 means clean and 1–127 means that many conflicts. Anything else is `merge_failed`.
- `N` starts at 32 and doubles up to 1024 until no input line begins with `N` copies of `<`, `=`, `>` or `|`. The output is parsed on exact whole-line markers, and the hunk count must equal the exit code.
- There is no `--ours`/`--union`. The merge is local-biased only in that local edits survive wherever they do not collide.

**Exit code.** Every applicable outcome is applied and the full report printed. The exit is 1 if any file is `conflicted` or `blocked`, or if the final evidence-record write failed. A refused run (shared-parent fault, unreadable evidence) is a CLI error. Human output lists each non-`current` file (and any file with an `evidence` value), the artifact paths for conflicts, counts, and `report: <path>`; it prints `All Autobuild skills are current.` when nothing changed. `--json` prints the report, on failure too. After installs or adoptions the `.claude/skills` links are re-synced as in `ab init`.

#### Artifacts and resolution

Each run writes `<main root>/.autobuild/artifacts/skills-upgrade/sku_<12 hex>/`. The directory is created fresh and never rewritten.

- `report.json`: `{ ok, layout, skills_dir, root, state_root, run_id, report_path, files: [{ skill, file, outcome, kind?, reason?, live_path, pristine_path, conflict?, evidence?, evidence_run?, evidence_supersedes? }], counts, warnings }`. Every path in it is absolute.
- Per conflicted file `ab-<name>/<file>`:
  - `.local`, `.base` (three-way only), `.incoming`;
  - `.conflict`: the plain merge with standard 7-character markers, whose hunks are exactly the evidence hunks;
  - `.diff3`: a context view with the base section;
  - `.merged`: the marker-size-`N` output used as evidence.
- Per file that writes live while carrying validated evidence: `.written` (the exact bytes this run writes) and `.incoming`.

For `conflicted` and evidence-`blocked` files, `conflict` points at the artifacts of the evidence that must be resolved.

**Resolution contract.**
1. Write the resolved content to `live_path`. Change text only inside `.conflict`'s hunks and/or after an intact `## Repository Customizations` heading.
2. Copy `.incoming` to `pristine_path`.
3. Run `ab skills upgrade --check`.

Rerunning `ab skills upgrade` after step 1 also works: it validates the resolution, does step 2 itself (resolution completion) and retires the evidence. A rerun on an untouched conflict (live still equals `.local`) reports `conflicted` again with `evidence: carried`.

#### Retained merge evidence

A textual merge can hide an edit made outside the conflict. `--check` therefore needs the merge to validate a resolution against. Upgrade keeps it in **one record per root**: `<main root>/.autobuild/skills-upgrade/pending/skp_<12 hex>.json`. The record is rewritten in place atomically and deleted when empty:

```
{ version: 1, record_id, root: <canonical root>, updated_run,
  entries: [{ skill, file,
              obligation: { kind: "merge", run_id, two_way, marker_size, local, base?, incoming, merged, conflict }
                        | { kind: "exact", run_id, written, incoming },
              pending_write?: { run_id, written, incoming },
              supersedes?: <run_id> }] }
```

- There is exactly one entry per `(skill, file)` in every record ever written.
- A `merge` obligation requires live to match `merged`'s clean-region pattern (below).
- An `exact` obligation requires live to equal `written`. It is left behind when a live write landed but its pristine write did not.
- `pending_write` is an *alternative*: live also satisfies the entry if it equals `pending_write.written`. It exists only between a run's prospective record and its final record, or after the run saw live change under it.
- `supersedes` is informational.

**Invariant.**
- *Soundness:* every obligation is derived from live bytes that satisfied the obligation then in force, or from a file with no evidence. So no obligation can encode an unvalidated out-of-hunk edit.
- *Controlled change:* only `upgrade` changes an entry. It retires an entry once the end-of-run re-probes show the validated bytes, the bytes it wrote from them, or (for removals) absence. It supersedes an entry under R1–R3. It adds a sound `pending_write`. Or it narrows the entry to the effective or `exact` obligation.
- `--check`, blocked outcomes, faults, crashes and recomputation never remove an entry.

**Loading is fail-closed** and shared by upgrade and `--check`.
- A missing `pending/` (or ancestor) means no evidence. Names not ending in `.json` (writer temp files) are ignored.
- Every `*.json` is parsed with unknown fields denied, because a broken one might belong to this root. Each of these is an `EvidenceFault` (`unreadable`, `malformed` or `ambiguous`):
  - a non-directory or symlinked `pending/`, or a scan error;
  - a non-regular or unreadable file;
  - invalid JSON or unknown fields, or `version ≠ 1`;
  - a file name ≠ `<record_id>.json`;
  - `two_way` inconsistent with `base`;
  - a `skill` that is not `ab-*`, or a `file` that is absolute or contains `..`;
  - a duplicate `(skill, file)`;
  - an artifact path that is not absolute, contains `..` (rejected before the prefix check), or is not under the store's artifact directory (`<main root>/.autobuild/artifacts/skills-upgrade/` shared, `<main root>/.autobuild/skills-upgrade/personal/artifacts/` personal);
  - two records for the same root.
- Valid records for other roots are ignored. A shared upgrade prunes those whose root no longer exists; a personal upgrade never prunes.
- An `EvidenceFault` refuses the whole upgrade, naming the file and saying "repair or remove it". `--check` reports it as a `clean_regions` violation, and so `ab verify` fails. It is never treated as "no evidence".

**Artifact validation** runs before any rule reads an entry, in both upgrade and `--check`.
- It checks every named artifact: `merged`, `incoming`, `base` (three-way), `local`, `conflict`; `written` and `incoming` for `exact`; and `pending_write.written` and `.incoming`.
- Each must read as a regular file with no symlink anywhere under the main root, and `merged` must parse at its recorded `marker_size`.
- Every failing path is listed. Upgrade reports `blocked evidence_corrupt` and carries the entry; `--check` reports `merge evidence missing/corrupt (<path>): <err>` per path.

**Gate.** Before its outcome-table row applies, every file with an entry (in or out of the run's file set) is gated by these rules in order:

| Rule | Condition | Result |
|---|---|---|
| B1 | Path fault probing live (or pristine for a distributed skill) | `blocked unsafe_path\|io_error`; entry carried |
| B2 | Artifact validation fails | `blocked evidence_corrupt`; carried |
| B3 | Outside the run (skill not distributed, or file in neither the distribution nor the baseline) and live present | validates → retire candidate; fails → `blocked unresolved_evidence`, carried |
| B4 | Upstream no longer ships the file and live is absent | baseline present → `removed` (delete pristine only), retire when both are gone; otherwise no writes, retire if live stays absent. Uses the existing entry until retirement |
| B5 | Unresolved: a `merge` entry with no pending write, live byte-equal to its `.local`, and pristine not yet equal to its `.incoming` | `conflicted` (unresolved), carried; no writes. Checked before validation, because a never-edited live can satisfy the clean-region pattern when every upstream change lies inside a hunk; a rerun must not "resolve" it as keep-local. With pristine already copied, live == `.local` is a deliberate keep-local resolution and falls through |
| B6 | Entry validates | the outcome table applies with the effective obligation (`exact` of the pending write when that is what matched) |
| B7 | Entry fails | `blocked unresolved_evidence` (naming the first changed clean range or "live missing"), carried. No merge is recomputed from a live that fails its entry |

**No merge is ever recomputed for a file whose entry fails.** Recomputing from invalid live would absorb an out-of-hunk edit as "local". The same rule keeps a customized live from being `released` while its evidence fails.

**Phases.**
- **A.** Refusal checks and evidence load.
- **B.** Gate and decide (read-only).
- **C.** Write the run's artifacts.
- **D.** Write a **prospective record**, before any tree write. A failure here aborts with no tree writes, and `report.json` marks every file `blocked io_error` ("evidence record not written").
- **E.** Apply.
- **F.** Re-probe live and pristine, then write the final record (or delete it when empty). A failed final write is a warning and exits 1; the prospective record stays valid on its own.

**Supersession** (`Eff` is the effective obligation from B6, `W` this run's pending write):

| Class | Prospective entry (D) | Final entry (F) |
|---|---|---|
| X: blocked or unresolved (B1, B2, B3 fail, B5, B7, or a blocked table row, including a failed live write) | old entry, byte-identical | same (`carried`) |
| N: no writes (`current`, B3 pass, B4 without baseline) | `Eff` | live unchanged → retired; else `Eff` (`carried`) + warning |
| P: pristine-only (resolution completion, record-baseline `adopted`, `released`, B4 `removed`) | `Eff` (B4: old entry) | live unchanged and pristine as intended → retired; else `carried` |
| L: live write (`merged`, `adopted`) | `Eff` + `pending_write: W` | live = written and pristine = incoming → retired; live = written, pristine not → `exact(written)` (`carried_exact`); live unchanged → `Eff` (`carried`); otherwise `Eff` + `W` (`carried_pending`) + warning |
| R: live delete (`removed` with live present) | `Eff` | both absent → retired; else `carried` (a later B4 finishes it) |
| C: new conflict from live that passed the old entry | new entry `E2` with `supersedes`, **replacing** the old one | `E2` (`superseded`); a warning if live changed during the run |
| New conflict, no prior entry | `E2` | `E2` (`recorded`) |

`E2` may replace the old entry in the prospective record because three conditions hold before phase D:
- **R1:** live passed the old entry.
- **R2:** `E2.local` equals that live, and `E2` was computed from (live, pristine, incoming).
- **R3:** `E2`'s artifacts were written and re-validated.

The old entry is not kept as an alternative. Doing so would let copying `.incoming` to pristine, without resolving `E2`, retire the evidence. Class L keeps `Eff` alongside `W`, so a crash before or after the live write always leaves a live that validates.

**Crash windows.** After any interruption, the remedy is to rerun `ab skills upgrade`. No window needs a manual edit:

| Stop point | Restart behavior |
|---|---|
| Before D completes | identical to a fresh run |
| After D, before apply | class L/N/P revalidate and converge; class C sees live = `E2.local` → `conflicted` (carried) |
| Between a live write and its pristine write | live matches `W` → `exact` → re-merge converges (`merged`/`current`) and retires |
| After apply, or the final write failed | live = written / unchanged, pristine = incoming → `current` → retired |
| Between a live delete and the pristine delete | B4 → `removed` → retired |

**Operator override.** Only an `EvidenceFault` or `evidence_corrupt` needs one: delete the record file by hand. That is an explicit operator action. Agents escalate rather than delete evidence. Evidence is local state, so this is no weaker than any other local-state edit.

#### `ab skills upgrade --check`

It is read-only and exits 1 on any violation. `--json` prints `{ ok, layout, skills_dir, root, violations: [{ path, rule, problem }], notes }`. A distributed skill with neither a live nor a pristine directory is skipped, so a repository that has not yet upgraded to a newly distributed skill (such as `ab-guide`) still passes, and so does `ab verify`'s automatic check. Rules:

1. **`conflict_marker`:** a line in any regular file under the live or pristine `ab-<name>/` starts with `<<<<<<<`, `|||||||` or `>>>>>>>` followed by a space or end of line. A bare `=======` (setext underline) is not flagged.
2. **`frontmatter`:** live `SKILL.md` exists, opens and closes with `---`, and has `name:` equal to the incoming name.
3. **`baseline`:** the baseline file set equals the distribution byte for byte (`missing baseline`, `differs from embedded default`, `extra file`).
4. **`clean_regions`:** for every entry in this root's record (distributed or not):
   - an `EvidenceFault`, or each corrupt artifact (which skips the rest for that entry);
   - `interrupted upgrade (run <id>); rerun ab skills upgrade` for an `exact` obligation or a `pending_write`;
   - `stale merge evidence (incoming changed since run <id>); rerun ab skills upgrade` when the distribution changed or dropped the file;
   - `unresolved conflict (run <id>): resolve <conflict>` when the gate's unresolved condition holds (live still equals `.local` and pristine has not been advanced to `.incoming`);
   - otherwise a failed validation: `ab-<name>/<file>: clean lines A–B of the merge were changed` (in `.conflict` line numbering) or `live missing`.

   With no record for the root, the rule passes vacuously with the note `clean_regions: no pending merge evidence`. That covers clean merges (upgrade-authored, so the baseline rule is the whole check), never-upgraded trees, and other clones or CI. The rule protects resolutions made in the checkout (or its worktrees) that ran the upgrade.
5. **`unsafe_path` / `io_error`:** any path fault in either tree. A shared-parent fault skips rules 1–3, but evidence loading still runs.

**Clean-region match.** `merged` parses into `C0 H1 C1 … Hk Ck` (clean segments, conflict hunks). Live lines `R` pass iff `R = C0 ++ r1 ++ C1 ++ … ++ rk ++ Ck` for arbitrary `ri`.
- `C0` is an exact line prefix and `Ck` an exact line suffix, and the two do not overlap.
- Each middle `Ci` is found greedy-leftmost, which is exact for wildcard-only patterns.
- Comparison is whole lines, byte for byte, so CRLF and final-newline changes count.
- Because the match is by anchors, edits to lines adjacent to a hunk are attributed to that hunk (a documented property).

**Customization section (R9).** If a *clean* segment contains a line equal to `## Repository Customizations` (ignoring trailing whitespace/CR), the pattern is cut after its first such line and ends in a wildcard.
- The heading must survive unchanged (modulo that tolerance), and everything before it stays strict.
- A heading that appears only inside a hunk gives no exemption.
- Limitation: moving clean-merged text from upstream sections into the customization section is a removal outside the hunks, so it fails. Make such moves in a follow-up change after the evidence retires.

**Lifecycle.**
1. An upgrade build runs `ab skills upgrade`, which records evidence for conflicts.
2. The reconciler resolves them.
3. `ab verify` runs `--check`, which validates and leaves the record in place.
4. An optional rerun of `ab skills upgrade` retires the evidence. A shared record also goes away once the worktree is removed and a later shared upgrade prunes it.

A personal upgrade has no build: the user (or an agent the user asks) resolves in the main checkout, reruns `ab skills upgrade` and runs `--check`. Personal evidence stays until a rerun retires it.

In a resolved upgrade worktree, edits to that skill outside the hunks or the customization section fail `--check`. Other skill edits belong in a separate build.

#### Dry-run plan (`--plan`)

`ab skills upgrade --plan` ([ADR 030](../decisions/030-tiered-deterministic-upgrades.md) §2) classifies the pending upgrade into a tier for `ab up` and `ab upgrade` to act on. It conflicts with `--check` and `--ticket-body`.

**Read-only.**
- It runs Phases A and B exactly as an apply does: the parent-dir refusals, the fail-closed evidence load, the probes, the gate, and the `git merge-file` simulation (in an OS temp dir, outside the repository).
- It then stops. No artifact directory, evidence record, live, pristine or `.claude/skills` write, and no `report.json`.
- The shared prune of records for vanished roots is skipped; the next apply does it.
- A refused run fails like an apply, with the prefix `refusing to plan the skill upgrade:`.

**`customization_only`** is set on `merged` files only. It is `true` iff all of these hold:
- the file is a skill's top-level `SKILL.md` (references and other files have no customization slot);
- both pristine and live contain a `## Repository Customizations` heading line (first occurrence, trailing whitespace/CR ignored, no leading whitespace, as in R9);
- live before its heading line is byte-identical to pristine before its heading line.

Bytes after the heading are ignored. Incoming is not consulted.

**Tiers.**

| `tier` | `tier_name` | When |
|---|---|---|
| 0 | `none` | Every file is `current` (including the empty set, and a retained record whose files are all `current`, which only an apply retires) |
| 1 | `mechanical` | Otherwise, when every non-`current` file is `adopted`, `installed`, `removed`, or `merged` with `customization_only: true` |
| 2 | `agent` | Any file is `conflicted`, `blocked` or `released`, or `merged` with `customization_only: false` |

`auto_merged_skills` lists, sorted and deduplicated, every skill with a `merged` file whose `customization_only` is `true`. It is filled in every tier; consumers gate on `tier`.

**Output.** `--json` prints `{ ok, fingerprint, layout, skills_dir, root, tier, tier_name, auto_merged_skills, files: [{ skill, file, outcome, customization_only?, kind?, reason?, live_path, pristine_path }], counts, warnings }`. `ok` is always `true`. `files` lists every file in upgrade-report order, `current` included. Human output lists the non-`current` files (marking merges `(customizations only)`, `(edits above ## Repository Customizations)` or `(no customization slot)`), then counts, `tier: <n> (<name>)`, any `auto-merged:` skills, and `plan only: nothing was written`.

**Exit code.** 0 for every tier. Non-zero only for a refused run (a shared- or personal-parent fault, or a corrupt or unreadable evidence store).

#### Detection in `ab up` (ADR 017 §4.1)

`Supervisor::startup` runs detection once, after the startup finalizer pass and before the first dispatch. Any future binary-reload path should call the same hook (`notify_skill_upgrade_if_pending`). There is none today, so a replaced `ab` binary needs an `ab up` restart; `ab restart` re-execs a fresh process whose startup runs detection (§1 item 7).

- **Detection** is read-only and reuses `--check` rule 3 on the main checkout's tree for the pinned layout (`.agents/skills` shared, `.autobuild/skills` personal; the other tree is never consulted), in two passes so the result never depends on distribution order. Pass 1 probes the live and baseline directories of **every** distributed skill and fails on any fault. Pass 2 decides: a skill present in either tree is compared as usual; a skill absent from both trees is `no baseline` when any other distributed skill is present (a newly distributed skill such as `ab-guide` in a repository that vendored only the roles, or a deleted one, which `ab skills upgrade` then installs), and skipped otherwise, so a repository that never vendored skills gets no notice. A skill with no baseline file at all is `no baseline`; any other mismatch (changed, partly missing or extra files) is `baseline differs`. Any path fault (a symlinked tree parent such as `.agents` or `.autobuild`, the live tree, `.ab-pristine`, a skill directory, nested directory or leaf, or an I/O error) is a fault, never "current". With no pinned layout (an unresolved dual-primary conflict) startup skips detection.
- **Planning.** A read-only plan includes the distribution `fingerprint`. Never-vendored repositories are skipped. Refusal or invalid evidence leaves the notice state intact. Tier 0 silently clears stale notices for this layout.
- **Personal Tier 1 and 2.** Apply in place. Check a mechanical result and report any violations. Preserve conflicts and evidence under `.autobuild/skills-upgrade/personal/` while applying clean siblings. Refresh only installed user-level non-role skills without force. The quiet local notice identifies customization merges, unresolved files and upstream edits.
- **Shared Tier 1.** Plan again in an isolated worktree on `ab/upgrade-skills-<ver>` off the configured base, apply, check and commit managed files. A local checkout must be clean under ADR 014, on the original base tip and free of in-progress operations. Fast-forward to the exact commit or leave the branch ready with instructions. A forge uses the [mechanical PR lifecycle](forge.md#mechanical-upgrade-prs). Customization merges prompt an FYI in `#general`. Human merge policy keeps general notices quiet, including combined manual review requests. Escalations to `#intake` remain actionable.
- **Mechanical upgrade routing.** For notices that wake an agent, use the intake responder. On explicit rosters without one, use `tickets.project_lead` or, when unset, the sole active default Project Lead. A stale selection or missing or ambiguous owner fails the transition before the notice is recorded. The message and its single `skill_upgrade` wake share a recipient. Mentions in the text never trigger additional wakes.
- **Shared Tier 2.** Post the existing self-contained fast-track procedure to `#intake` with the version, affected skills and fingerprint. Wake the Director with reason `skill_upgrade`. A failed skill check, unsupported PR creation or confirmed publication failure uses the same escalation with available refs.
- **Personal notice.** Report local results quietly to `#general` without waking the Director. No personal ticket, build, commit or PR follows.
- **Deduplication.** The notice and its `skill_upgrade_notices` row (keyed by `SkillDistribution::fingerprint`, FNV-1a-128 over every length-prefixed skill, path and byte; `personal:<fingerprint>` for the personal notice) commit in one transaction, so restarts never repost for the same embedded defaults. A new embedded set posts again even while an older upgrade is pending; the Director folds it into the open ticket. Rows are cleared only when detection finds every skill current, so the next stale baseline notifies again. Clears and lists are scoped by layout (case-sensitive `GLOB 'personal:*'`), so a personal row never suppresses or clears a shared notice for the same embedded defaults, or the reverse. There is no automatic reminder after an upgrade ticket is abandoned (iceboxed, closed or aborted) for the same embedded defaults.
- **Fencing.** Both the post and the clear check the supervisor holder inside their `BEGIN IMMEDIATE` transaction (`supervisor_guard_tx`). A supervisor that lost its lease writes and clears nothing.
- **Log lines.** `[ab up] skill upgrade pending (<skills>); posted #intake notice #N`, `… already notified`, `[ab up] skill upgrade notice fenced: skipped`, `[ab up] skill upgrade detection fault: <err>`, and a line when stale rows are cleared. Personal lines read `[ab up] personal skill upgrade (<skills>); posted #general notice #N` (or `… already notified`), `[ab up] personal skill upgrade notice fenced: skipped`, `[ab up] personal skill upgrade detection fault: <err>` and `[ab up] personal skills match the embedded defaults; cleared <n> personal skill upgrade notice record(s)`. Nothing is logged when current with nothing to clear.
- **Binary updates** use the same detection in both layouts. Personal pins defer local skill handling to startup.

**`ab skills upgrade --ticket-body`** prints the version-matched upgrade ticket body for the current tree (read-only: it writes no file and never opens the Board; `--json` prints `{ version, fingerprint, roles: [{ skill, kind }], body }`; a path fault exits non-zero; it conflicts with `--check`). In a personal layout it first runs the same fail-closed detection on the personal tree (a path fault is the error), then fails with `` `ab skills upgrade --ticket-body` is for shared setups; personal skills upgrade locally: `` followed by the local procedure (embedded template `src/skill_upgrade/personal_procedure.md`: why personal skills upgrade locally, the two commands, the resolution contract with two-way conflicts compared against `incoming` directly since ignored files have no history, never hand-editing evidence, and what to back up). Either way stdout stays empty and the exit code is 1, `--json` included, so `--body "$(ab skills upgrade --ticket-body)"` never gets a body. The body is one embedded template (`src/skill_upgrade/upgrade_procedure.md`) and is the single source of truth for the procedure:

- `## Lead procedure`: the Lead runs `ab skills upgrade --json` itself and commits the deterministic outcomes before any write-access specialist runs (an explicit exception to "never implement the code yourself"), reading the JSON even on a non-zero exit. It then escalates `blocked` files, hands `conflicted` files to `reconciler`, requires `--check` and a passing `ab verify`, runs `code-reviewer`, and skips acceptance unless a change looks risky.
- `## Reconciler handoff`: the resolution contract above, including R9 (the customization exemption needs the heading in a clean segment) and the keep-local case (copy `incoming` to `pristine_path` before rerunning).
- `## Code review`: semantic checks that `--check` cannot do.

The procedure ships in the binary because the live skills are pre-upgrade by definition: the first upgrade must work for a Director, Lead, `reconciler` and `code-reviewer` whose vendored skills predate these instructions. The canonical skills summarize it and point at `--ticket-body`.

### Binary Upgrade (`ab upgrade`)

Specified by [ADR 030](../decisions/030-tiered-deterministic-upgrades.md) §1 (implemented in `src/upgrade/`). `ab upgrade [--version <ver>] [--dry-run] [--no-restart] [--json]` upgrades the `ab` binary deterministically for the way it was installed. It never invokes an agent, never switches install methods, and never writes the update cache. The CLI dispatches it before `Service::from_env`, so it works outside any Git repository; the main checkout and the current worktree are looked up best-effort.

**Install detection** (pure over `LaunchContext` plus filesystem probes; first match wins):

| # | Rule | Result |
|---|---|---|
| 1 | npm wrapper env (`AB_NPM_WRAPPER_*`) and the anchor is a package-runner cache (`_npx`, `bunx-*`, `.bun/install/cache`, `dlx`/`dlx-*` under a `pnpm` directory) | `manual` (pin it as a dev dependency or install globally) |
| 1b | wrapper env, canonical anchor inside the main checkout or current worktree (most specific root wins; worktrees can sit inside `.autobuild/worktrees/`) | `repo_pinned_npm` when that `package.json` declares `@defrex/autobuild` in `dependencies`, `devDependencies` or `optionalDependencies`; otherwise `manual` (Autobuild never adds dependencies). Lockfile walking up to the root picks the manager: `bun.lock`/`bun.lockb` → bun, `pnpm-lock.yaml` → pnpm, `yarn.lock` → yarn, else npm |
| 1c | wrapper env, anchor outside the repository | `global_npm`: a `.bun` component or a `bun*` node → bun; a `pnpm` component → pnpm; a `yarn` component → `manual`; else npm (the `npm` next to `node` when executable) |
| 2 | no wrapper env, `ab` under `<root>/node_modules/` and that root's `package.json` declares the dependency | `repo_pinned_npm` |
| 3 | `exe` or its resolved path has a `node_modules` component or is a runner cache | `manual` (terminal: never standalone) |
| 4 | no resolvable `exe` | `manual` |
| 5 | resolved path under a Homebrew root (`/opt/homebrew`, `/home/linuxbrew/.linuxbrew`, `/usr/local/Cellar`, `/usr/local/Homebrew`, `$HOMEBREW_CELLAR`, `$HOMEBREW_REPOSITORY`, `$HOMEBREW_PREFIX/{Cellar,Homebrew}`, `$HOMEBREW_PREFIX` unless it is the shared `/usr/local`) or containing `Cellar/autobuild` | `homebrew` when `brew list --formula autobuild` succeeds, else `manual` |
| 6 | a Cargo `target/{debug,release}` or `target/<triple>/{debug,release}` tree | `manual` (`cargo build`) |
| 7 | `/usr/bin`, `/bin`, `/usr/sbin`, `/sbin`, `/nix/store`, `/snap`, `/run/current-system` | `manual` (`nix profile upgrade autobuild` for Nix) |
| 8 | `$CARGO_HOME/bin` (default `~/.cargo/bin`) without all three companions | `manual` (`cargo install`) |
| 9 | the resolved file is not named `ab` | `manual` (an in-place upgrade would leave it unchanged) |
| 10 | not a regular file, or the file or its directory is not writable | `manual` (the tarball URL, with `sudo` guidance) |
| 11 | no release for the platform (linux x86_64/aarch64 → `-unknown-linux-musl`, macOS → `-apple-darwin`) | `manual` |
| 12 | otherwise | `standalone`, operating on the symlink target's directory |

**Target.** `--version` (strict SemVer, optional leading `v`) skips the network and the cache entirely. Otherwise one request to the GitHub Releases list (falling back to the shared update cache, read-only) feeds the track-aware `select_update`. A target that does not beat the installed version (SemVer precedence, so build metadata never counts) is `already_current`; `ab upgrade` never downgrades. The installed version comes from the same probe `ab up` uses (`probe_command`), falling back to the running version. No list from the network or the cache is an error suggesting `--version`.

**Lock.** Global npm, Homebrew and standalone real runs hold an exclusive `flock` at `$XDG_CACHE_HOME/autobuild/binary-upgrade.lock`, else `$HOME/.cache/autobuild/binary-upgrade.lock` (each candidate must be non-blank and absolute). It waits up to 120 s with one stderr note, then fails naming the lock. No resolvable path fails closed. Dry runs, repo-pinned and manual installs never take it. After acquiring it, the installed version is probed again; if another repository already reached the target, the outcome is `already_current`.

**Actions.**
- *Global npm:* `bun add -g` / `pnpm add -g` / `npm install -g @defrex/autobuild@<ver>`, then the npm resolver probe from the anchor must report `<ver>` (otherwise an error naming a possibly different global prefix and the command).
- *Homebrew:* prereleases and a formula whose `versions.stable` (`brew info --json=v2 autobuild`) is not `<ver>` are `manual_required` (`brew update && brew upgrade autobuild`); otherwise `brew upgrade autobuild`, then the probe must report `<ver>`.
- *Standalone:* download (over the update checker's `ureq` + `rustls` client, `updates::Downloader`, so core HTTP stays in `src/updates/`) `SHA256SUMS.txt` (64 KiB cap) and `autobuild-v<ver>-<target>.tar.gz` (256 MiB cap) from `$AB_UPGRADE_DOWNLOAD_URL` (default `https://github.com/defrex/autobuild/releases/download`)`/v<ver>/`; the tarball's SHA-256 must match its entry (a missing entry or mismatch fails closed). Each destination (`ab`, `ab-tickets-github`, `ab-tickets-linear`, `ab-forge-github`) must be a regular file or absent before any download. The archive is read in-process and staged in `.ab-upgrade-*` inside the install directory; the staged `ab --version` must report `<ver>`. Existing binaries are hard-linked to `.prev` copies, then each is renamed into place (`0755`), companions first and `ab` last. Any rename failure restores the `.prev` copies and removes binaries that did not exist before.
- *Archive safety:* every entry, whatever its name, must have a relative path without `..`, root or prefix components, and must be a regular file or a directory (symlinks, hard links, devices, FIFOs and sparse files fail closed; pax global headers are skipped as metadata). Each accepted name must appear once, at the archive root, under 256 MiB; other regular files and directories are skipped with a warning. The decompressed stream, skipped entries included, is capped at 1 GiB. On every failure each destination is byte-identical to before (or still absent) and no staging directory remains.
- *Repo-pinned.* Real runs serialize with startup and PR recovery under `.autobuild/locks/repo-upgrade.lock`. The CLI runs synchronously without owning the supervisor lease. It opens an existing Board directly. Without one it warns that durable tracking and automatic landing are unavailable. In a temporary worktree on `ab/upgrade-<ver>` off the configured base, run the manager’s add command preserving the dependency section and exact pins. Verify the new binary version and read its JSON skill plan. Shared Tier 0 and 1 pins include checked skill updates alongside the manifest and lockfile. Shared Tier 2 needs a combined agent build. Personal pins commit only dependency files and defer local skills to startup. Remove the worktree, retaining commits needed for recovery or manual landing. Local fast-forward runs the manager’s install and verifies the version before the restart handoff, respecting `--no-restart`. PR publication never requests a restart. Repeating the command for a merged pin with pending sync checks the local manifest and checkout, then installs and verifies dependencies before restart handoff. A busy merge lease or transient forge preflight failure defers startup until retry without recording a notice.
- *Manual:* nothing changes; `manual_command` and `reason` say what to run.

**Mission Control** uses the startup launch context and the selected version with quiet subprocesses and `no_restart`. The worker returns the verified version immediately. For global, Homebrew or standalone success it requests `when_idle` as `user` only with a live supervisor, no live request, no running turns and no non-Update input in this session. The foreground supervisor independently defers execution for all input, including the modal and job. Attached sessions cannot observe other sessions’ drafts. A verified local pin offers Restart. The supervisor owns PR monitoring, dependency sync and probe updates.

Only Mission Control routes Tier 2 to locked ticket filing. A direct escalation skips the engine notice and dedup record. Reserved PRs must first transition to escalated under the existing revision guard without an intake post. The ready ticket supplies the sole announcement. CLI and supervisor escalations retain the intake notice and Director wake.

**Restart handoff** (after `upgraded` for global npm, Homebrew and standalone): `--no-restart` → `skipped`; no main checkout, no Board file or no live supervisor lease → `not_supervised` (never creates a Board); a caller without the `restart` capability (`director`, `user` or a role allowed `restart`) → `ready` with a note; any running turn other than the caller's own (`AB_TURN_ID`) or on the caller's own build (`AB_BUILD` slug resolved to its `bld_*` id; an unknown slug excludes nothing) → `ready`; otherwise `ab restart`'s `when_idle` request with reason `ab upgrade to <ver>` → `requested`. A failure along the way is `ready` plus a warning; the handoff never fails the upgrade. A supervisor whose binary differs from the upgraded one may still restart into the same version (a known limitation).

**User-level skills.** After `upgraded` (not repo-pinned), when `ab skills install --user` copies already exist under `$HOME/.agents/skills/`, the upgraded binary runs `--json skills install --user` (never `--force`). Exit 0 or 1 with a JSON report is recorded as `user_skills: { refreshed: true, ok, preserved, report }`, listing kept local edits; anything else is a warning. Nothing is installed uninvited.

**Output.** `--json` prints `{ ok, outcome, dry_run, install: { kind, … }, running_version, installed_version, target_version, target_source, actions, manual_command?, reason?, restart?, user_skills?, repo_pinned?, mechanical?, warnings }`. `outcome` is `already_current`, `planned` (dry run), `upgraded`, `pr_open`, `branch_ready`, `escalate_tier2` or `manual_required`; `target_source` is `flag`, `release_check` or `release_cache`. A real run that is `manual_required`, `branch_ready` or `escalate_tier2` exits `1` (`ok: false`); every other report exits `0`, a dry-run `manual_required` included; errors exit `1` and invalid arguments `2`. `AB_UPGRADE_RELEASES_URL` and `AB_UPGRADE_DOWNLOAD_URL` override the release URLs (tests).

---

## 5. Budgets & Circuit Breakers

Hard deterministic caps configured in `autobuild.toml`:
- `max_concurrent_turns` — Global cap on simultaneous IC (specialist) turns across all active builds (`>= 1`), covering both built-in specialists and custom `kind = "specialist"` roles. Coordinator turns (`director`, `lead:<slug>`) and reactive custom roles (`kind = "reactive"`) neither count toward nor wait on it. The Director also treats it as build capacity: there is room for another build while `active` builds number fewer than this ([ADR 016](../decisions/016-director-queue-and-health-check.md), [ADR 024](../decisions/024-custom-channels-roles-and-schedules.md)).
- `max_turns_per_hour` (per reactive custom role on `[roles.<name>]`, default `20`, `0..=1000`, `0` disables; hot-reloads) — Runaway `@mention` loop backstop for `kind = "reactive"` custom roles ([ADR 024](../decisions/024-custom-channels-roles-and-schedules.md)). Before launching a turn, the supervisor counts turns for that actor started since `max(now - 1h, window_floor_at)`, excluding `shutdown`, `orphaned`, `terminated` and `home-unavailable` interruptions. Hitting the cap sets `role_circuit_breakers.paused = 1`, halts dispatch for that role, and posts one `#escalations` `@director` notice until `director` or `user` runs `ab role resume <name>`. Chat agents ([ADR 027](../decisions/027-agent-chats.md)) use the same breaker with the default cap; their one notice goes into the chat itself (when it is not archived) and wakes nobody.
- `default_turns_budget` (default `75`) — Runaway backstop: maximum turns (`lead` + Specialists) per Build (`>= 1`) before the daemon pauses wakes for that Build and posts to `#escalations`. Every launched turn counts, including interrupted, resumed, and timer-only turns. The cap is set high on purpose so healthy builds never reach it ([ADR 013](../decisions/013-turn-budget-backstop.md)). The budget is fixed when the Build is created.
- `review_turns_interval` (default `25`, `>= 0`; `0` disables; hot-reloads) — Soft review mark. Each time `turns_used` reaches a multiple of the interval below the hard budget, the daemon posts one `@director` review notice to `#escalations` and does **not** pause the Build. The Director decides whether the turns are producing progress. The Lead also sees `turns_used/turns_budget` in its prompt and escalates on its own if it is churning without progress. The notice is posted (as `system`, mentioning only `@director`) inside the atomic launch transaction that brings `turns_used` to the mark, after every refusal check. It therefore commits exactly when the counted turn does: each mark is posted once across restarts, requeued or resumed turns, and budget top-ups, and a refused launch posts nothing. A top-up that lifts the cap above a not-yet-reached mark lets that mark fire when it is reached. An interval change applies from the next launch, with no retroactive catch-up.
- `turn_timeout_seconds` — Hard wall-clock timeout per CLI invocation, validated to `1..=2592000` seconds (30 days); checked monotonic-clock arithmetic in the runner is the final safety check against platform clock overflow before spawning a subprocess (terminates the process cleanly on expiry).
  - **Bounded teardown:** on unix each headless turn leads its own process group, and every kill path (deadline, transcript I/O failure, wait error, shutdown) SIGKILLs the whole group, so pipe-holding descendants cannot outlive the turn. Pipe reader and stdin threads then get a bounded 2 s grace before being detached; the transcript sink is closed under its lock when the footer is written, so detached readers can never write after the footer. If the leader exits but a descendant keeps the pipes open, the runner waits for EOF until `min(leader_exit + PIPE_DRAIN_GRACE (2 s), turn deadline)`, then kills the group. If the grace ends first, the turn keeps the leader's exit status with footer `pipe_drain_timeout=true` (for the Director, a leader that exited 0 is a completed turn, not a liveness failure, so there is no failover). If the deadline comes first, the turn is recorded as timed out (exit `124`, footer `pipe_drain_timeout=true`). Once supervisor shutdown has begun, the wait is also cut to `shutdown start + 2 s`. This bounds the case where a descendant escaped the group (e.g. via `setsid`) and still holds stdout, which no group signal can reach. The runner then kills the group, gives readers the 2 s grace, detaches any still blocked, and finalizes the turn with the leader's own exit status (footer `pipe_drain_timeout=true shutdown=true`, not a timeout). Interactive `ab director` keeps the terminal's foreground group.
  - **Process registry:** the supervisor owns a registry of live turn process groups. A leader is never reaped while registered — exit is observed with `waitid(WNOWAIT)`, so the zombie keeps its PID (and PGID) reserved and no group signal can hit a recycled PGID; the turn deregisters before reaping, and an RAII guard does the same on panic or early return. Registration and shutdown share one mutex: `ab up` shutdown (Ctrl-C/SIGINT, SIGTERM, or SIGHUP; `ctrlc` is built with its `termination` feature so all three take the same path) marks the registry closing and SIGTERMs every registered group, waits up to 5 s for workers, then SIGKILLs any that remain; a turn spawned after shutdown began is killed immediately. After the SIGKILL it waits a bounded worker grace (`3 × 2 s + 1 s`) for every worker to close its transcript sink, deregister and reap its leader, and finish Board bookkeeping. Because pipe drains observe shutdown, an escaped pipe holder cannot keep a worker, or its registry entry, alive past that bound. Coordinator turns ended this way are recorded as shutdown interruptions (§2), not failures. They leave no open `turn_runs` row, no turn lease, and no orphan process group.
- `lease_ttl_seconds` — Lease duration validated to `1..=31536000` seconds (365 days); supervisor turn and `worktree-write` leases use an effective TTL of `max(lease_ttl_seconds, turn_timeout_seconds + 60)` computed with checked arithmetic, and the Board enforces checked timestamp addition with a 4-digit RFC3339 year (`<= 9999`) guard.
- `resume_interrupted` (default `true`) and `max_resume_chain` (default `3`, `>= 0`; `0` disables resume) control native session resume for interrupted turns (§2). Both hot-reload. A resumed turn counts against the build's turn budget like any other turn. Shutdown timings are fixed constants: the drain deadline (`15s`) and the TERM grace (`5s`) are not configurable.
- `director` or `user` can unblock a budget-paused Build with `ab build budget <slug> --add <n>`.

---

## 6. Minimal `autobuild.toml` Schema (Bootstrap)

The example here describes an **unversioned checkout**. New personal and shared installations use the [generated roster](setup.md#explicit-checkout-roles). Put Project Lead options under `[roles.project-lead]` and fallback under `[roles.project-lead.fallback]`. Startup and reload report each named Project Lead mode. A profile supplies only the selected definitions.

```toml
base_branch = "main-v2"

[director]
mode = "reactive"         # "reactive" (default) | "interactive"
runner = "claude"         # default CLI for reactive Director turns and `ab director`
model = "claude-opus-4-5" # optional model override
fallback_after_seconds = 600     # liveness deadline for every reactive Director turn (default 600)
fallback_cooldown_seconds = 1800 # TTL of the auto director override, counted from the first fallback launch; also the give-up retry delay (default 1800)
health_check_interval_seconds = 1800 # periodic Director health-check wake while builds are active or unblocked work is queued; 0 disables (ADR 016)

[director.fallback]       # optional deterministic Director fallback (any failure or liveness timeout)
runner = "codex"
model = "gpt-6.1-sol"

[runtime]
max_concurrent_turns = 4   # IC (specialist) turns only; coordinators are uncapped (ADR 016)
default_turns_budget = 75   # hard runaway backstop (ADR 013)
review_turns_interval = 25  # soft @director review notice, no pause; 0 disables
turn_timeout_seconds = 1800
resume_interrupted = true # resume native CLI sessions of timed-out / interrupted turns (ADR 010)
max_resume_chain = 3      # max consecutive resumes of one session before forcing a fresh turn

[verify]
commands = [
  "cargo fmt --check",
  "cargo clippy --all-targets -- -D warnings",
  "cargo test",
]

[roles.default]
runner = "claude"

[roles.plan-reviewer]
runner = "codex"

[roles.code-reviewer]
runner = "codex"

[channels.user-feedback]    # declarative custom channel (§1 item 8, ADR 024)
description = "Incoming user feedback and proposals"
responder = "feedback"      # optional; at most one role ("director" or reactive custom role)
enabled = true

[roles.feedback]            # custom reactive role (ADR 024)
kind = "reactive"           # "reactive" | "specialist" (required for custom roles)
description = "Pulls and triages user feedback"
skill = "feedback"          # defaults to <skills_dir>/<name>/SKILL.md (outside ab-*)
# prompt = "..."            # optional inline markdown
# allow = []                # optional opt-in capabilities: briefing|builds|merge|spawn|runners|restart|timezone|*
max_turns_per_hour = 20     # reactive-only loop backstop; 0 disables
enabled = true

[roles.security-reviewer]   # custom build specialist (ADR 024)
kind = "specialist"
description = "Audits diffs for auth, injection, and secret-handling issues"
write_access = false        # specialist-only; default false
runner = "codex"

[schedules.check-feedback]  # cron-scheduled channel message (§1 item 8, ADR 024)
cron = "0 9,15 * * *"       # 5-field cron or @hourly/@daily/@weekly/@monthly
channel = "user-feedback"   # enabled custom channel or built-in repo channel
message = "Time to check user feedback."
# timezone = "America/Toronto" # optional IANA zone; defaults to Board's display_timezone
missed = "once"             # "once" (default) | "skip" | "each" (capped at 100)
enabled = true

[hooks.notify]            # observe-only command hook (§1 item 6, ADR 020)
command = "./scripts/notify.sh"
events = ["build.merged", "message.escalations"] # optional globs; absent = default filter
timeout_seconds = 30      # 1..=3600
enabled = true

[updates]                 # periodic release update check (§1 item 7, ADR 021)
check = true              # false (or AB_NO_UPDATE_CHECK=1) disables all checks
check_interval_seconds = 21600 # 300..=604800 (6h default); 0 disables periodic re-checks
```

### Local Overrides (`.autobuild/local.toml`)

An untracked, per-checkout layer for personal settings, merged over `autobuild.toml`.

- **Location:** `<repo_root>/.autobuild/local.toml`, where `repo_root` is the main checkout (§2 "Repository Root Resolution"). Commands run from a build worktree read the main checkout's file, like `board.db`. It is never committed: `.autobuild/` is ignored, and `ab init` excludes it.
- **Allowed keys** (`<name>` is any role name; there is no "all keys" form):
  - `[director]`: `mode`, `runner`, `model`, `args`, `fallback_after_seconds`, `fallback_cooldown_seconds`, `health_check_interval_seconds`
  - `[director.fallback]`: `runner`, `model`, `args`
  - `[runtime]`: `max_concurrent_turns`, `default_turns_budget`, `review_turns_interval`, `turn_timeout_seconds`, `poll_interval_ms`, `lease_ttl_seconds`, `resume_interrupted`, `max_resume_chain`
  - `[ui]`: `tui`
  - `[roles.<name>]`: `runner`, `model`, `args`, plus custom-role keys (`kind`, `description`, `skill`, `prompt`, `write_access`, `allow`, `max_turns_per_hour`, `enabled`; ADR 024)
  - `[channels.<name>]`: `description`, `responder`, `enabled` (ADR 024)
  - `[schedules.<name>]`: `cron`, `channel`, `message`, `timezone`, `missed`, `enabled` (ADR 024)
  - `[tickets]`: `ready_assignee`, `create_assignee`, `intake_wake`, `poll_interval_seconds`
  - `[forge]`: `poll_interval_seconds`
  - `[hooks.<name>]`: `command`, `events`, `timeout_seconds`, `enabled` (`<name>` is any hook name; a local `enabled = false` turns off a committed hook for this checkout)
  - `[updates]`: `check`, `check_interval_seconds`
- **Primary-only** (full personal or shared configuration). In the local layer they are rejected with `` `<key>` can only be set in <primary> (the primary config) ``, naming the selected primary (`autobuild.toml` or `.autobuild/autobuild.toml`; both on a dual-primary conflict):
  - `base_branch`
  - `[tickets]`: `source`, `command`, `scope_label`, `create_labels`, `ready_labels`; `[tickets.github]`: `repo`, `state_labels.*`
  - `[forge]`: `provider`, `command`, `merge_policy`; `[forge.github]`: `repo`, `merge_method`, `auto_merge`, `delete_branch_on_merge`, `ignore_bot_comments`
  - `[commands]`: `setup`; `[verify]`: `command`, `commands`
- **Rule:** only the keys listed as allowed may appear. Everything else is rejected: committed keys, typos, and any setting added in a later release until this list allows it. Allowing a key locally is an explicit change to this list and to the classification table (`CONFIG_KEY_RULES`) in `src/config.rs`; a test fails if a setting is left unclassified. Keys match by real TOML path segments, so a quoted `"tickets.ready_assignee"` key is one unrecognized segment, not a nested path. If a release removes an allowed key, it becomes inert (warned and ignored) so existing local files keep loading.
- **Inert:** deprecated `[ui]` keys (`enabled`, `web`, `host`, `port`) and unknown role names warn, as they do in `autobuild.toml`.
- **Merge:** tables merge recursively; scalars and arrays replace the whole value. The result is as if the keys were written into `autobuild.toml` (so a local `[roles.coder]` with no `[roles]` in `autobuild.toml` replaces the default role map). A local file can add or change keys but cannot remove them.
- **Validation and diagnostics:** `autobuild.toml` is validated alone, then the merged result. Errors the local layer introduces, and warnings from it, name `.autobuild/local.toml`. A disallowed key is a hard error wherever config loads; during hot-reload it keeps the last good config.
- **Presence:** both primaries and `.autobuild/local.toml` are probed by directory entry (`symlink_metadata`), never by a successful read. A directory, dangling symlink or unreadable path counts as present, so reading it is an error naming the path rather than "absent" (a missing file or a non-directory parent such as a regular-file `.autobuild` is absent).
- **Runner overrides:** Board runner overrides (`ab runner override`, `ab spawn --runner/--model/--arg`; §2 "Runner Selection, Director-Driven Overrides & Director Fallback") sit above the merged config, so precedence for a build-scoped role is per-spawn → per-build → repo-wide → `.autobuild/local.toml` → `autobuild.toml`.
- **1.x:** 1.x hook keys `url`, `secret_env`/`secretEnv` and `timeoutSeconds` are rejected with migration hints (in `autobuild.toml`, `timeoutSeconds`/`secretEnv` only warn; `url`/`secret_env` are an error in both files). 1.x local keys (`capacity`, `ticketScanIntervalSeconds`, `[accounts]`, `[operator]`, `[upgrade]`, `[profiles]`, `plugins`, `[orchestrator]`, including their sub-keys, and `roles.<name>.{runtime,alternates,account,sessionBudgetSeconds}`) are rejected with migration hints. In `autobuild.toml`, 1.x keys warn with a hint (`baseBranch`, `capacity`, `ticketScanIntervalSeconds`, `[policy]`, `[[merge]]`, `[[landing]]`, `[finalize]`, `[workspace]`, `[accounts]`, `[store]`, `[[generated]]`, `[pr]`, `[profiles]`, `plugins`, `[orchestrator]`, `[upgrade]`, `[operator]`, the camelCase `[tickets]` keys including `triageState`/`proposalState`, `tickets.url`, `tickets.dir`, the 1.x role names `plan`, `plan-review`, `implement`, `code-review`, `reconcile`, `finalize`, `propose`, `harvest`, `harvest-review`, `judge`, `slug`, `upgrade`, and `roles.<name>.{runtime,alternates,account,sessionBudgetSeconds}`), while `tickets.source = "file" | "hosted"` and scalar `forge = "…"` are errors (`tickets.source = "linear"` is a supported 2.0 source, [`tickets.md`](tickets.md) §6).

---

## 7. Initialization (`ab init`), Diagnostics (`ab doctor`) & Post-Bootstrap Extensions

[Setup §1–4](setup.md) governs selection, first run, conflicts and promotion. The ADR 022 sequence below covers both layouts: a fresh checkout gets the personal setup unless `--shared` is given. Personal setup checks exclusion first, uses the personal paths for all writes and diagnostics, and omits link syncing. Both reports include the setup fields in §2 of that spec.

- **Agent-driven `ab init` & `ab doctor` ([ADR 022](../decisions/022-agent-driven-init-and-doctor.md)):** `ab init` always runs its mechanical scaffolding first (board DB, starter config when absent, 2.0 skills + pristine baselines, `.claude/skills/ab-*` symlinks, `.git/info/exclude`) without failing on invalid or 1.x `autobuild.toml` / `.autobuild/local.toml`, then delegates health reporting to read-only `ab doctor [--json]` (replacing `ab init --validate`). In agent / non-TTY / `--no-agent` / `--json` mode it prints the structured doctor report so the calling agent can repair or migrate the repo; in an interactive human TTY it probes installed CLIs (`claude`, `codex`, `agy`) and launches a guided setup agent session.

### `ab init` (implemented)

`ab init [--shared [--yes]] [--overwrite-skills] [--no-agent] [--validate]` is ADR 022 §1 with the ADR 023 layouts and promotion ([setup §4](setup.md)). The CLI handles it before `Service::from_env` (which loads the config), resolving the main checkout with the same inherited-`AB_REPO_ROOT` guard as every command (ADR 012).

- **Target layout** (`init::target_layout`), from the [setup §1](setup.md) resolution before any write:

  | Basis | `ab init` | `ab init --shared` |
  |---|---|---|
  | conflict | refuse | refuse |
  | personal primary | personal | promotion (below); the library refuses (`PromotionRequired`) |
  | shared primary / shared repair | shared | shared |
  | fresh | personal | shared |

- **Mechanical phase** (`init::run_mechanical`), in order:
  0. Refuses while an interrupted promotion is unresolved (below), then resolves the layout and picks the target (above). A refusal writes nothing.
  1. Personal only, the preflight (every step but d is read-only):
     a. the main checkout is inside a Git work tree;
     b. `.autobuild`, `.autobuild/skills` and `.autobuild/artifacts` are absent or real directories, and `.autobuild/board.db` is absent or a regular file (a symlink, dangling or not, or the wrong kind refuses);
     c. `git ls-files` lists none of `.autobuild/autobuild.toml`, `.autobuild/skills/` or `.autobuild/board.db{,-wal,-shm}` (other tracked `.autobuild/` content, such as 1.x `tickets/`, is allowed);
     d. adds `/.autobuild/` to `.git/info/exclude` unless `git check-ignore` already ignores `.autobuild/` (a failed write refuses);
     e. verifies `.autobuild/autobuild.toml`, `.autobuild/skills/ab-guide/SKILL.md` and `.autobuild/board.db` are ignored (and still untracked).
  2. Creates `.autobuild/artifacts/` and opens `.autobuild/board.db`. Resolve the starter or existing configuration before seeding. Only legacy and migration-marker checkouts need the original Director identity. On invalid input defer seeding until repair.
  3. Writes the starter primary (`.autobuild/autobuild.toml` personal, `autobuild.toml` shared) only when no primary entry exists at either location (presence-probed, then `create_new`, so a dangling symlink is never written through and a personal primary is never shadowed).
  4. Installs the 10 embedded skills (8 roles + `ab-guide`, `ab-tickets`) and their baselines (unchanged install rules) into the target layout's tree: `.autobuild/skills/` or `.agents/skills/`.
  5. Loads the effective config. An error is kept as `config_error` and never fails the command.
  6. Shared only: syncs `.claude/skills/ab-*` when `.claude` exists, or when the config loaded and a role uses `claude`, then adds `/.autobuild/` to `.git/info/exclude` unless Git already ignores it (a failed write is a warning). A personal install never creates, syncs or removes discovery links.
  7. Scans the target tree for leftover 1.x skills (`.claude/skills` only for shared; a warning).
  8. Resolves the layout again for `InitResponse.layout`.

  Refusals (steps 0-1) and I/O failures in steps 2-4, 6 and 7 are fatal; a config error (step 5) is captured. The library `Service::init` runs this phase only (no doctor, no network) and follows the CLI default; `Service::init_with(&InitOptions { shared: true, .. })` picks shared.
- **Refusals** (`init::InitRefusal`): each has a message and a remedy. Human output prints `error: <message>` and `hint: <remedy>` on stderr; `--json` prints `{ "error", "remedy", "layout" }` on stdout, where `layout` is the unchanged checkout's resolution (the same object as `InitResponse.layout` and doctor's `layout`, with both candidates on a conflict). Both exit `1`. The only write a refusal can leave behind is the step-1d exclude line, which never shows in `git status`.

  | Refusal | Remedy |
  |---|---|
  | both primaries present | run `ab doctor` to inspect both, then move the unwanted one aside |
  | an interrupted promotion | review changed paths, run the printed cleanup commands, re-run |
  | personal outside a Git work tree | run `git init` first, or use `ab init --shared` for a non-Git scratch board (ADR 012) |
  | unsafe destination | replace the directory with a real one (or remove it); remove a non-regular `board.db` |
  | tracked destinations | `git rm --cached -r <paths>` yourself (this changes the index), or use `ab init --shared` |
  | exclude write failed | add `/.autobuild/` to `.git/info/exclude` or a global excludes file yourself |
  | a read-only Git check failed | make sure `git status` works in the checkout |
  | still not ignored | remove the overriding rule, named as `<source>:<line>:<pattern>` when `git check-ignore -v` reports it (or add `/.autobuild/` after it) |

- **Promotion** (`init::promote`, [setup §4](setup.md)): `ab init --shared` on a `personal primary` basis. The CLI orchestrates it; `Service::init_with` keeps refusing (`PromotionRequired`), so the library stays non-interactive.
  1. Refuses `--overwrite-skills` and an interrupted promotion, then `promote::plan` builds the preview read-only (every refusal leaves the checkout and the Board byte-identical):
     - the supervisor: a `.autobuild/board.db` that is a link refuses; its lease is read through a read-only connection (`board::read_supervisor_lease`; no `leases` table means none), an unreadable Board refuses (fail closed), and a lease `decide_lease` would refuse means another process holds the supervisor lease;
     - the source: the personal primary alone and the effective config (primary plus `local.toml`) must load; no personal or shared skill upgrade may be unresolved (`skill_upgrade::unresolved_evidence`, fail closed); the personal skill trees must hold no links;
     - the export: the primary verbatim; per distributed skill, only the files the embedded distribution ships that exist in the personal tree, edits kept, plus their baselines (a missing baseline or skill is a warning); everything else under `.autobuild/` stays private;
     - the destinations: `.agents`, `.agents/skills` and `.agents/skills/.ab-pristine` are real or absent; `autobuild.toml`, `.agents/skills/ab-<n>` and `.agents/skills/.ab-pristine/ab-<n>` are absent, and Git tracks none of them (nor a planned link); `.claude/skills/ab-<n>` links are planned when the primary or the effective config uses `claude` or `.claude` exists, with the shared link rules (exact links kept, anything else at a link path a collision, a `.claude` or `.claude/skills` link aliasing `.agents/skills` needs none, any other link skips them with a warning);
     - retired `ab skills install --local` links ([setup §5](setup.md)): every exact link (`skills::is_local_discovery_link`: real parents, byte-exact `../../.autobuild/skills/ab-<n>` target) for both non-role skills in `.agents/skills/` and `.claude/skills/` (a dangling one for an unexported skill included) and every managed `/.agents|.claude/skills/ab-<n>` line present in `.git/info/exclude` are scheduled for retirement. A retired path is never a collision (a retired `.claude/skills/ab-<n>` becomes a planned shared link), but a tracked one is; directories at or under it are planned as absent; the Git-ignore warning checks the link path itself (Git will not look beyond a link) and drops only matches `git::info_exclude_decides` attributes to a retired line;
     - personal-value hints: lines with `$HOME`'s path, `~/`, or a credential-like key with a string value, in the primary and customized skill files.
  2. Consent: `--yes`; otherwise a `[y/N]` prompt when the mode (with `--no-agent` and `--validate` ignored) is interactive and `--json` is off; otherwise refuse (`ConfirmationRequired`) with the preview. Text prints the preview on stdout; `--json` puts it only in the JSON.
  3. `promote::execute`, ignoring `SIGINT`: opens the Board (creating it if absent) and holds the supervisor lease, re-plans, and refuses if the plan's files, links, directories or retirements changed. Then, recording each write: creates `.autobuild/promoted/<UTC yyyymmddThhmmssZ>[-n]/promotion.json` (state `exporting`, SHA-256 of every planned file; journal version 1 with optional `retired_links` / `retired_excludes`, absent in older journals), retires the `--local` links (each is verified before any is removed; a mismatch rolls back) and removes their exclude lines (`git::remove_info_exclude_lines`: an atomic rewrite keeping every other byte and the file's mode), creates the planned directories, the files (no-clobber), the links, then `autobuild.toml` (briefly a §1 conflict), and renames the personal primary into that directory (the commit point; the checkout resolves shared). Finally the journal becomes `complete` (a failure there is only a warning).
  4. A failure before the commit point removes exactly what was recorded, in reverse, only while it still holds the written bytes or link target, then recreates each retired link (when its path is absent and its parent a real directory) and re-appends the removed exclude lines (ignored again; byte-identical when they were LF lines at the end of the file); the journal goes last. A clean rollback exits `1` with nothing changed; anything changed or not removable is kept and reported with recovery commands.
  5. On success it runs `ab doctor` and prints the report (backup, files to review, hints grouped under `personal values to review:` when present, warnings, restore commands) and the doctor summary; `--json` prints `InitResponse` with `promotion: { preview, report }`. `--validate` still exits `1` on an unhealthy report. It never launches the setup agent, and never stages, commits or pushes.
  - **Interruption:** `promote::unfinished` reads every `.autobuild/promoted/*/promotion.json` (a link there refuses; an unparsable journal or one with an unknown version or path refuses). Doctor surfaces unfinished or unreadable journals as a read-only `setup.promotion` error with existing recovery guidance, regardless of config validity or layout conflicts. Completed journals and exporting journals with the retired-primary backup do not block. A journal still `exporting` without its backup blocks `ab init` and promotion with `PromotionInterrupted`, listing the matching and changed paths and the cleanup commands (`rm` the matching files, links and `autobuild.toml`; `rmdir` the created directories; `rm -r` the journal directory; then, when the journal retired `--local` links, the bare `ab skills install --local`, explained by a separate `note` that the remedy appends as prose and `setup.promotion` shows as its detail). Paths at or under a retired link that is still in place (a crash mid-retirement) are read through it, so they are neither matching nor changed and never in a cleanup command.
- **Doctor:** the CLI then runs `ab doctor` and sets `doctor` plus `guide`: the repo-relative paths that exist among `<skills>/ab-guide/SKILL.md` and, for `legacy_1x`, `<skills>/ab-guide/references/migrate-1x.md`, where `<skills>` is the report's layout's skills directory (`.agents/skills` without one). The `Next:` lines and the setup prompt use the same paths.
- **Mode** (first match wins):

  | Input | Mode |
  |---|---|
  | `--no-agent`, then `--json`, then `--validate` | agent |
  | a non-empty external-agent harness variable (ADR 018 detectors, e.g. `CLAUDECODE`, `CODEX_THREAD_ID`) | agent |
  | generic `AI_AGENT`, after all explicit harness detectors: trimmed non-empty value other than `0` or case-insensitive `false` (ADR 018; reason `AI_AGENT`) | agent |
  | a non-empty turn-identity variable: `AB_TURN_ID`, `AB_ROLE`, `AB_ACTOR`, `AB_BUILD` (not `AB_REPO_ROOT`, `AB_NO_UPDATE_CHECK` or the npm wrapper's `AB_NPM_WRAPPER*`) | agent |
  | stdin or stdout not a terminal | agent |
  | otherwise | interactive |

- The shared detector preserves explicit harness non-empty semantics and precedence. `AI_AGENT` trims values; empty, `0`, and case-insensitive `false` are unset. Valid non-reserved ASCII names become `external:<lowercase-name>` for messaging (including `no`/`off`); booleans `1`/`true`/`yes`/`on`, internal roles, `system`/`user`/`external`, and invalid names become bare `external`. Both named and unnamed affirmative signals select agent setup mode. Identity overrides remain unchanged; `AB_ACTOR=user` is still a turn-identity input for mode selection, not an interactive override. Detection does not change global Service identity.
- **Agent mode:** human output prints the init lines (warnings on stderr), the doctor report, then `Next:` lines: the migration checklist first for `legacy_1x`, then the guide and "re-run `ab doctor` until it is healthy" (or `Autobuild is healthy; nothing to set up.`). `ab init` retry hints say "re-run `ab init` after config changes". First-run `ab up` unfinished hints instead say "re-run `ab up` after fixes or config changes to resume setup and start Autobuild once healthy". The shared setup prompt still asks for `ab init` after shared config changes to sync `.claude/skills` links. `--json` prints exactly one `InitResponse`.
- **Interactive mode:** the same output, then:
  - `healthy`: prints `Autobuild is healthy; nothing to set up.` and launches nothing.
  - Otherwise it picks a CLI. Prefer the intake runner, or without intake use the configured ticket owner or sole eligible Project Lead. Unversioned setups use `[director].runner`. If unavailable or unsupported try `claude`, `codex`, then `agy` on `PATH`.
  - It runs the CLI in the repository root with inherited stdio and waits for it: `claude <prompt>`, `codex <prompt>` or `agy -i <prompt>`, with no model or args forwarded.
  - The prompt carries `## Autobuild Setup` (including both `Guide:` and `Tickets:` paths) for the report's layout (shared without one) and points at `ab-guide` (and `references/migrate-1x.md` first for `legacy_1x`, noting when `skills.ab_guide_1x` or `skills.ab_tickets_1x` reports an installed skill is still 1.x). It states the goal (`ab doctor` reports `healthy`; explain and confirm each change to the selected primary; set `[verify].commands` from the project's existing commands without adding tooling; keep the local ticket source and forge unless the user chooses GitHub or Linear; re-run `ab doctor`, and for shared `ab init` after config changes so `.claude/skills` links sync; ask before deleting anything) and carries the rendered report, truncated to 64 KiB. A personal prompt adds the edit boundary (only `.autobuild/autobuild.toml`, `.autobuild/local.toml` and `.autobuild/skills/` directly, plus the user-chosen external-agent discovery command if requested; never tracked files, `.gitignore`, `AGENTS.md`/`CLAUDE.md` or the index) and, when neither user-level nor `--local` non-role skills are installed yet, instructs the setup agent to ask the user how they want outside coding agents to discover `ab-tickets` and `ab-guide` (`ab skills install --user` recommended, `ab init --shared`, `ab skills install --local`, or skip; [ADR 026](../decisions/026-ticket-authoring-and-external-skill-discovery.md)). When `InitResponse.repair` is set, it asks to preserve the existing settings and skill customizations.
  - The session env sets `AB_REPO_ROOT` and a `PATH` with this `ab` first. It removes `AB_ACTOR`, `AB_ROLE`, `AB_TURN_ID`, `AB_BUILD`, `AB_BUILD_BRANCH`, `AB_TARGET_BRANCH`, `AB_RESUME_*`, `AB_MODEL`, `AB_RUNNER` and the `ab up` launch variables, so the setup agent is no role and its posts auto-detect as `external:<cli>` (ADR 018).
  - While it runs, `ab init` ignores `SIGINT` (the child gets the default back, so Ctrl-C reaches the agent only); `SIGTERM` / `SIGHUP` are untouched.
  - With no supported CLI on `PATH`, or when the launch fails (a warning), it prints the `Next:` lines and how to proceed.
- **Exit:** `0` once the mechanical phase succeeds, whatever the doctor state or the session's exit code (the report is the input to setup, not a verdict). `--validate` exits `1` iff the report is not `ok`.
- **Human output** starts with `Initialized Autobuild 2.0 in <root>`, then `layout: <kind>` (with `(repair)` when `repair`), `board:`, and `created: <primary, repo-relative>` when the starter was written.
- **`InitResponse`** (`--json`): `repo_root`, `db_path`, `layout` (the post-write [setup §1](setup.md) resolution, the same shape as doctor's `layout`, also from the library `Service::init`), `repair` (`true` when the pre-init basis was not `fresh`), `config_created`, `skills_installed`, `claude_skills_synced`, `legacy_skills_detected`, `git_excludes_added`, `warnings`, plus `config_error` and `guide` (omitted when empty), `doctor`, and, under `--validate` only, `ticket_validation` / `forge_validation`. Config warnings appear once, in the report, never on stderr.

### `ab up` first run (implemented)

[Setup §2](setup.md) ¶3. The CLI runs a gate (`first_run::classify`) for `ab up` before `Service::from_env`, the Board, the supervisor lease, dispatch, launch capture and the TUI. It resolves the main checkout first, so the inherited-`AB_REPO_ROOT` guard refuses before any write.

| Basis ([setup §1](setup.md)) | Pending marker | Gate |
|---|---|---|
| conflict | any | doctor report (stdout; `--json`: the report only), then `error:` / `hint:` as `ab init`'s conflict refusal on stderr; exit `1` |
| shared repair | any | `error: this checkout has shared Autobuild files (<indicators>) but no autobuild.toml` and `hint: run \`ab init\` to repair the shared setup, then \`ab up\`` (`--json`: `{ error, remedy, layout }`); exit `1` |
| fresh | any | first run |
| personal primary | present | first run (resume) |
| personal primary | absent | normal startup |
| shared primary | any | normal startup (a stale marker is ignored) |

Conflict and shared repair write nothing. A **first run**:

1. Logs `[ab up] no Autobuild setup found; preparing a personal setup` (or `[ab up] resuming unfinished Autobuild setup`) on stderr.
2. Runs `ab init`'s mechanical phase and doctor with default options (personal on a fresh checkout, a repair on a resumed one, so edited config and skills are kept). A refusal prints exactly as `ab init`'s and exits `1` with nothing written (no marker).
3. Writes the pending marker `.autobuild/first-run.json` (`{ version: 1, started_at, layout: "personal" }`, through a PID-suffixed temp file and a rename). Any later exit, or a crash, leaves it, so the next `ab up` resumes. Presence alone counts; the content is informational.
4. Prints the `ab init` lines and the doctor report (`--json`: exactly one `InitResponse` on stdout).
5. If the report is `ok` (what makes `ab doctor` exit `0`), it removes the marker, logs `[ab up] setup complete; starting Autobuild.` and continues into normal startup in the same process. This holds in every mode.
6. Otherwise it picks the mode as `ab init` does (`--json`, harness and turn-identity variables, and non-TTY stdin/stdout mean agent mode):
   - **Agent mode:** prints the `Next:` lines and `Then run \`ab up\` again …` (human output only), then exits `1`. It never launches a child.
   - **Interactive:** picks a CLI like `ab init` and launches the same setup session (prompt, environment and `SIGINT` handling). With no supported CLI on `PATH`, or when the launch fails (a warning), it prints the `Next:` lines and how to resume, then exits `1`.
     - A session that exits unsuccessfully (non-zero, or killed by a signal such as Ctrl-C) is a **cancellation**: `Setup was cancelled; nothing was started. Your edits are kept in .autobuild/; re-run \`ab up\` to resume.`, exit `1`, with no re-check.
     - Otherwise it re-runs doctor. If the report is still not `ok`, it prints the report, the `Next:` lines and `Setup is not finished; re-run \`ab up\` to resume setup.`, then exits `1`. If it is `ok`, it continues as in step 5.

Every unsuccessful exit happens before the Board is opened by `ab up`, so there is no lease, dispatch, timezone seeding or TUI. `launch_setup_agent` returns the child's `ExitStatus` so a signal kill is not success. `ab init` still ignores the session's status.

### `ab doctor` (implemented)

`ab doctor [--json]` is the read-only health report of ADR 022 §2. It resolves the main checkout like every command but never loads config fail-fast, so it reports on broken and 1.x repositories too.

- **Output:** `{ state, ok, checks: [{ id, category, status, summary, detail?, hint?, commands? }], layout? }`. `layout` is the [setup §1](setup.md) resolution: `kind` (`personal` / `shared`, `null` on conflict), `basis` (`{ kind: personal_primary | shared_primary | shared_repair | fresh | conflict }`, with `indicators` for a shared repair), `primary`, `primary_present`, both `candidates` (`{ layout, path, present }`), `local`, `skills_dir`, `pristine_dir`, `guide`, `tickets` and `claude_links`. It is omitted only when the main checkout cannot be resolved. Empty `detail` / `hint` / `commands` are omitted. `--json` prints exactly this document; the human form prints a `Autobuild doctor: <state> (<n> errors, <n> warnings)` header, then (when `layout` is present) a `layout: <kind> (fresh | personal primary | shared primary | shared repair)` block with indented `primary:` (`(missing)` when absent), `local:` (`(not present)` when absent), `skills:`, `guide:` and `tickets:` paths, or `layout: conflict (never merged)` with both `personal:` and `shared:` paths, then each category's checks (`[status] id  summary`, indented detail, `hint:` and `$ command` lines), ASCII only. For `legacy_1x` it ends with a footer pointing at the selected layout's migration checklist (`<skills>/ab-guide/references/migrate-1x.md`) when it exists, and otherwise saying to run `ab init` first to install it (it adds missing skill files only, so a 1.x `ab-guide` gains the checklist without being overwritten).
- **Status:** `ok | info | warn | error | skipped`. A check whose prerequisite failed is still emitted as `skipped`, with the reason as its summary.
- **`ok` and exit:** `ok` = zero `error` checks. Exit `0` iff `ok`, else `1`; the full report is always printed first.
- **Outside a repository:** when the main checkout cannot be resolved (not inside Git, or an inherited `AB_REPO_ROOT` that does not match the current directory), `--json` prints a report with the single `setup.repo` `error` check (state `uninitialized`, exit `1`, nothing on stderr); human output prints the error on stderr and exits `1`.
- **State** (precedence order): any 1.x artifact → `legacy_1x`; else a missing `.autobuild/board.db` or no vendored skill at all → `uninitialized`; else any `error` → `partial`; else `healthy`. A `legacy_1x` repo whose 1.x findings are all warnings is `ok` but not `healthy`.
- **Check ids** are `<category>.<check>` with an optional `:<subject>` suffix. Core checks are always emitted; artifact checks only when the artifact exists.

| Category | Checks |
|---|---|
| `setup` | `setup.promotion` (artifact-only error for unfinished or unreadable promotion journals, with recovery guidance and safe cleanup commands when available); `setup.repo` (`--json` only, when the repository cannot be resolved: `error`, with the resolution error as detail); `setup.board` (`board.db` exists; never opened read-write or migrated); `setup.legacy_1x_store` (`.autobuild/autobuild.sqlite`: `warn` + 1.x unless config is migrated, then `info`) |
| `config` | `config.autobuild_toml` (the selected primary, named in the summary; missing or fails to load: `error`; both primaries present: `error` listing both paths, with `config.effective` and `config.verify_commands` `skipped`); `config.local_toml` (validated alone: every disallowed key with its 1.x hint); `config.effective` (the merged result; `skipped` unless both layers loaded); `config.verify_commands` (empty: `error`, since `ab verify` refuses); `config.legacy_1x:<file>:<key>` (every 1.x finding in either file: blocking `tickets.source` / scalar `forge` / `hooks.*.{url,secret_env}` are `error` and reported even when the file does not parse, the rest `warn`); `config.warning:<file>:<key>` (other unknown or deprecated keys) |
| `skills` | Every check inspects only the selected layout's tree (`.autobuild/skills/` or `.agents/skills/`); on a dual-primary conflict each repo-tree check below is emitted `skipped`. `skills.installed` (missing vendored skills); `skills.drift` (`ab skills upgrade` pending); `skills.check` (`ab skills upgrade --check` rules other than `baseline`; `info` instead of `ok` when `skills.ab_guide_1x` or `skills.ab_tickets_1x` fires, since those rules do not detect 1.x content); `skills.legacy_1x` (leftover 1.x `ab-*` skills); `skills.ab_guide_1x` (1.x content under the 2.0 `ab-guide` name, in the selected tree, its pristine baseline, or (shared) a non-managed `.claude/skills/ab-guide`: `error`); `skills.ab_tickets_1x` (1.x content under the 2.0 `ab-tickets` name, in the selected tree, its pristine baseline, or (shared) a non-managed `.claude/skills/ab-tickets`: `error`; [ADR 026](../decisions/026-ticket-authoring-and-external-skill-discovery.md)); `skills.claude_links` (shared only, never emitted for a personal setup; when `.claude` exists or a role uses `claude`: missing, dangling or wrong links `warn`, preserved non-symlink entries `info`); `skills.user_skills` (checks `$HOME/.agents/skills/` for installed `NON_ROLE_SKILLS`, with `HOME` from the doctor environment; `skipped` when it is unset, empty or relative and on a conflict; installed: `ok` when the baselines are current (`pending_upgrade`), every distributed live file is present and, when `$HOME/.claude` exists, its links are healthy or it aliases `~/.agents/skills`; `warn` with `$ ab skills install --user` on drift, a missing live file, or missing, dangling or wrong links; `warn` without a command for a non-symlink `~/.claude/skills/ab-<n>` (remove it, then rerun) or a non-aliasing symlinked `~/.claude`; never `error`, and never `info` once installed; not installed: `info` naming the three choices (`ab skills install --user` recommended) only in a personal layout without `--local` links, which is the setup prompt's signal, otherwise not emitted; [setup §5](setup.md)); `skills.local_links` (personal only, emitted only when an exact `--local` link exists: `ok` when both `.agents/skills/ab-<n>` links, plus `.claude/skills/ab-<n>` when `.claude` exists, a role uses `claude` or a `.claude` link exists, are exact, resolve, are ignored and untracked; a `.claude` or `.claude/skills` aliasing `.agents/skills` needs no `.claude` links, and a non-aliasing one is a detail note without a command; otherwise `warn` with `$ ab skills install --local`) |
| `runners` | `runners.cli:<program>` (each distinct executable of `[director]`, `[director.fallback]` and every role: `claude` / `codex` / `agy` / bare `cmd:<name>` on `PATH`, `cmd:` paths relative to the repository root must be executable, `sh:` checks `sh` only); `runners.spec:<runner>` (an invalid runner spec, e.g. 1.x `antigravity` → `agy`); `runners.gh` (GitHub adapters only: `gh` missing is `warn`); `runners.dotenv` (a repo-root `.env` while `GITHUB_TOKEN` / `GH_TOKEN` are unset: `warn` if it defines one, else `info`; only key names are read); `runners.linear_api_key` (`tickets.source = "linear"` only: `LINEAR_API_KEY` unset is `warn`, naming where to create a personal API key, plus the "2.0 does not load `.env`" hint when a repo-root `.env` defines it; deep auth is the adapter's `ticket.validate`) |
| `tickets` | `tickets.validate` (`local`: no adapter, never opens the Board; otherwise the adapter's `initialize` + `ticket.validate`); `tickets.validate_warnings` (adapter warnings, with every `gh label create …` command in `commands`); `tickets.legacy_dir` (`.autobuild/tickets/`) |
| `forge` | `forge.validate` (`local`: no adapter; otherwise `initialize` + `forge.validate`); `forge.validate_warnings` |
| `git` | `git.base_branch` (local branch, or only `origin/<b>`: `warn` with `git branch --track`, or missing: `error`, its hint naming the selected primary); `git.state_ignored` (shared: `.autobuild/` not ignored is `warn`; personal: `error` outside a Git work tree, when any of `.autobuild/autobuild.toml`, `.autobuild/skills/`, `.autobuild/board.db*` is tracked (checked even when `.autobuild/` is ignored), or when the primary, a skill file or the Board is not ignored, naming the deciding rule); `git.legacy_worktrees` (entries under the legacy in-repo `.autobuild/worktrees/`: active builds' are `info`, others `warn` with `git worktree remove` / `git worktree prune`); `git.worktrees` (entries under this checkout's state-home root `<state_home>/autobuild/worktrees/<name>-<hash12>/`, listed by absolute path: silent when every entry belongs to an active build; leftovers and stray `_merge-*` temporary merge directories are `warn` with `git worktree remove` (`--force` for a registered `_merge-*`, whose failed merge may have left it dirty) and `git worktree prune`, commands only for registered worktrees, plus a hint that a running local merge owns its `_merge-*`; `skipped` when no state home resolves from `XDG_STATE_HOME` / `HOME`); `git.stale_branches` (local `ab/*` branches no active build owns: `warn` with `git branch -d`, at most 20 listed) |

- **Initialization remedies:** in a fresh directory outside Git, missing board, config and skills hints offer `git init` followed by `ab init` for personal setup, or `ab init --shared` for a non-Git scratch board, without standalone `ab init` commands. The personal `git.state_ignored` check offers these same choices without asking to move an absent primary; when the personal primary exists, switching to shared still requires moving it aside. When Git reports an overriding rule for an unignored personal setup, the hint names the rule and requires removing or adjusting it before retrying `ab init`; adding the local exclude line alone cannot fix that override.
- **Read-only:** doctor never opens the Board read-write, migrates, installs or links skills, edits `.git/info/exclude`, or creates directories. Active builds are read at most once, and only when there are worktree entries (in either location) or `ab/*` branches to match, through a read-only SQLite connection (`query_only`, a 1 s busy timeout, and `immutable=1` when no `-wal` file exists so no side files appear). Without `board.db` (an unmigrated repository) every leftover is unowned; an unreadable Board downgrades all three checks (`git.legacy_worktrees`, `git.worktrees`, `git.stale_branches`) to `info` with no cleanup commands. Adapters receive only `initialize` and `validate`, whose GitHub implementations issue GET requests only and whose Linear implementation issues read-only GraphQL queries. Git commands are `show-ref`, `for-each-ref`, `check-ignore`, `ls-files`, `rev-parse` and `worktree list`.
- **`ab init --validate`** is a deprecated alias: it prints a deprecation notice on stderr and runs `ab init` in agent mode (which already ends with the doctor report). `--json` emits one `InitResponse` whose `doctor` field holds the report, also keeping `ticket_validation` (config warnings first, `local` for the local source) and `forge_validation` (absent for the local forge); human output prints the init lines, then the report. Like `ab init`, it never fails on a config that does not load; it exits `1` iff the report is not `ok`.
- **Removed 1.x commands:** `ab dispatch` is not a subcommand; invoking it prints what replaces it (`ab up`) and exits `2`. `ab upgrade` is a 2.0 command again ([§4 "Binary Upgrade"](#binary-upgrade-ab-upgrade)).

- **Out-of-process ticket adapters (decided):** Specified in [`design/tickets.md`](tickets.md) and [`decisions/008-ticket-adapters.md`](../decisions/008-ticket-adapters.md) (stdio JSON-RPC 2.0 NDJSON bridge with adapter-owned ingestion pushing events to the `ab up` supervisor, with the first-party `ab-tickets-github` and `ab-tickets-linear`).
- **Out-of-process forge adapters (decided):** Specified in [`design/forge.md`](forge.md) and [`decisions/015-forge-adapters.md`](../decisions/015-forge-adapters.md) (stdio JSON-RPC 2.0 NDJSON push bridge with `ab-forge-github`, agent + `gh` outbound PR workflow, consistent `ab merge approve` + `--local` fallback, and deterministic auto-finalization on `event.pr_merged`).
- **Out-of-process custom runners (decided):** Specified in §2 ("Custom Runner Adapters") via `cmd:` / `cmd+resume:` / `sh:` / `sh+resume:` with `AB_MODEL`, `AB_RUNNER`, forwarded `args`, and optional stdout `ab_event` NDJSON streaming/session/usage reporting, validated by a reference customer-style Pi adapter smoke test.
- **Native CLI session resume (decided):** Limited to interrupted turns (timeout, shutdown, or crash). See §2 and [`decisions/010-interrupted-turn-resume.md`](../decisions/010-interrupted-turn-resume.md). General resume of completed turns as a prompt-cache optimization is not planned.
- **Mid-turn message staleness (`[OPEN]`):** Deciding whether to add a deterministic unseen-message guard on irreversible commands, or live mid-turn injection, waits on how well the skill-level check works in practice. See §1 "Messages Arriving Mid-Turn" and [`decisions/011-mid-turn-messages.md`](../decisions/011-mid-turn-messages.md).

ADR 024 channel responders may be `director` or a reactive custom role. Channel
provisioning must succeed before a candidate reload is published, and failed
provisioning is retried even if config bytes are unchanged.

ADR 024 reactive custom roles are implemented. Each tick validates the role is still an
enabled `kind = "reactive"` definition; wakes for disabled or removed roles stay pending.
Breaker pause and actor-scoped holds are checked before claiming wakes and again inside
the fenced launch transaction, which trips the breaker (one `#escalations` notice plus one
Director wake) without claiming wakes. Fresh and resumed prompts are both composed before
launch; the resumed variant refreshes `## Display Timezone`, `## Role Capabilities`,
`## Pending Timers` and responder channel context after the continuation delta.

ADR 024 specialist foundation is implemented: custom-role validation, selected-layout
skill/inline sources, capability gates, role discovery, and build-specialist
execution share existing budgets, write locks, overrides and interruption lineage.
Queued admission retains persisted write access; disabled/removed queued roles
fail terminally, and running jobs drain. Reactive dispatch and circuit breakers
remain deferred.

### Schedule execution boundaries

Product: Each tick shares one cumulative second of cooperative evaluation time
across all schedules for cron parsing, next-fire searches and missed occurrences.
SQLite waits, message posting and state updates do not consume this allowance.
Cancellation checks continue during replay and immediately before commit.
Budget exhaustion, shutdown, fencing, or posting failures roll back the whole tick,
including messages, wakes and cursor changes. Exact supervisor holder checks run
at entry and before commit; disk/SQLite stalls are not a real-time guarantee.
Disabled targets retain due cursors; disabled schedules discard them. Manual runs
initialize missing state but preserve existing cadence, including overdue cursors.

### Historical custom coordinator recovery

Lifecycle completion identifies repo-level coordinators from persisted turn and job records,
independent of current role configuration. Removing or disabling a role does not prevent wake
settlement, interruption requeue, cursor acknowledgement, failure escalation, or holder-checked
lease release. An unverifiable repo-level turn holds only its own actor, even after lease expiry;
other reactive roles and the Director remain eligible. Restore a removed role in configuration
(disabled is sufficient) before operator role reconciliation.
