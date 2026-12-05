# Design: Local Runtime & Guardrails

The **Runtime** is the deterministic local Rust binary (`ab`) that bridges the durable SQLite Board, local Git worktrees, native coding-agent CLIs, verification scripts, and hard safety guardrails.

---

## 1. Supervision & Reactive Dispatch (`ab up`)

Running `ab up` in a repository starts the local supervisor daemon over `.autobuild/board.db` with three small, zero-LLM loops:

1. **Timer wheel:** Promotes any `timers` row with `fire_at <= now()` into a pending `wakes` row and marks the timer `fired`.
2. **Wake dispatcher:** Picks runnable pending `wakes` (coalescing multiple pending wakes for the same `target`), respects global concurrency limits and per-target `turn:<actor>` leases, checks per-build turn budgets, and spawns a CLI turn (fresh, or resumed for interrupted turns per §2).
   - **Cross-channel wake delivery:** When claimed wakes reference messages outside a coordinator's primary channel(s) (`#build-<slug>` for `lead:<slug>`, repo channels for reactive `director`), the dispatcher loads those deduplicated, non-self-authored messages and injects them under `## Cross-Channel Mentions / Directives` without mutating external-channel `actor_cursors`, so neither coordinator wakes blind.
   - **Director mode gating:** `[director].mode = "reactive"` is the default so `ab up` dispatches headless `director` turns automatically on incoming wakes alongside the Mission Control TUI. When `[director].mode = "interactive"` (retained for backward compatibility) or an active `director:interactive` lease exists, the daemon **does not** spawn background headless `director` turns; wakes targeting `director` remain visible in `ab inbox` / `ab wait --for director` for the interactive `ab director` session.
   - **Self-message unread & cursor hygiene:** Self-authored posts (such as `lead:<slug>`'s `Queued specialist ...` notices) never trigger self-wakes, are excluded from unread turn prompts and `ab inbox` / `ab wait` results, and advance `actor_cursors` past contiguous self-authored messages on post and at turn completion without skipping interleaved messages from other actors.
3. **Specialist executor:** Picks queued `specialist_jobs` respecting global concurrency and per-build `worktree-write:<slug>` leases (ensuring at most one mutating specialist — `coder` or `reconciler` — edits a build worktree at a time while allowing read-only specialists safely).
   - **Atomic duplicate-spawn guard:** `ab spawn <role>` checks inside a `BEGIN IMMEDIATE` transaction whether the build already has an active (`queued` or `running`) `specialist_jobs` row for the same `(build_id, role)` and rejects duplicate spawns by default (naming the existing job ID and status) unless `--force` is passed. Concurrent spawns of *different* specialist roles on the same build and spawns across different builds remain permitted.
   - **Single coalesced completion wake:** While a specialist job is `running`, posts by `<role>:<slug>` to `#build-<slug>` (both default channel routing and explicit `@lead` / `@lead:<slug>` mentions) suppress `lead:<slug>` wakes, and `ab verify` `system` posts to `#build-<slug>` suppress `lead:<slug>` wakes while any specialist job is `running` (or when `lead:<slug>` itself runs `ab verify`). Messages from `user` or `director` in `#build-<slug>`, `@director` escalations, and `@lead:<slug>` mentions from repo channels (e.g., `#merges`) still wake immediately. When a Specialist exits (success, failure, timeout, or launch error), the daemon first releases any write lease and finalizes `turn_runs` and `specialist_jobs`, checks via SQL whether `<role>:<slug>` posted to `#build-<slug>` since launch (posting a wake-suppressed fallback `system` notice if not; note that because specialist actor identities are `<role>:<slug>`, overlapping `--force` jobs of the same role share an author string and cannot be attributed per-job by author alone), and enqueues a single `specialist_done` Wake for `lead:<slug>`.
4. **Live `autobuild.toml` hot-reload:** At the start of each tick, the supervisor checks `<repo_root>/autobuild.toml` for changes and reloads it without restarting `ab up`.
   - Valid updates apply immediately to the current and subsequent ticks (`roles.*`, `director.*` including `director.fallback*`, `runtime.max_concurrent_turns`, `runtime.turn_timeout_seconds`, `runtime.poll_interval_ms`, and `runtime.lease_ttl_seconds`).
   - In-flight turns retain the runner, model, arguments, and timeout they were launched with (reactive Director turns also keep their launch-time `[director.fallback]` and `fallback_cooldown_seconds`). Existing builds retain their persisted `turns_budget` (`default_turns_budget` is applied only when starting new builds).
   - If `autobuild.toml` cannot be read, fails TOML parsing, or fails validation (including out-of-range timeouts or lease TTLs), the supervisor emits a deduplicated warning and continues running with the last known good `Config`. While the foreground TUI owns the terminal, all supervisor status and warning logs route to the in-memory ring buffer and `.autobuild/supervisor.log` (see [`design/interface.md`](interface.md) §3); in headless mode they are written to `stderr`.
   - Unknown keys in `autobuild.toml` (including `[ui].enabled` and legacy Autobuild 1.x keys/sections) remain non-fatal and emit deterministic, deduplicated warnings with targeted 1.x → 2.0 migration hints. Key CLI entry points (`ab init`, `ab status`, `ab verify`, `ab build start`, and `ab ui` when not dumping a frame) print them to `stderr` in human mode (suppressed in `--json` mode so JSON `stdout` stays valid). The supervisor logs them via its log sink on startup and hot-reload, deduplicated by the active warning set so unchanged warnings are not re-emitted across unrelated config edits or parse-error recoveries.
   - If `autobuild.toml` is deleted, the supervisor falls back to `Config::default()`, clears tracked config warnings, and re-reloads if the file is later recreated.

### Messages Arriving Mid-Turn
A coordinator (`director` or `lead:<slug>`) can receive a new message while one of its turns is already running. See [`decisions/011-mid-turn-messages.md`](../decisions/011-mid-turn-messages.md).

- **No-loss guarantee (decided).** These messages are never dropped:
  1. Every post that targets an actor enqueues a fresh `pending` wake for it. A running turn completes only the wakes it claimed at launch.
  2. At turn completion, `actor_cursors` advance only to the launch-time unread snapshot, plus contiguous self-authored posts. Anything posted after launch stays unread.
  3. When the `turn:<actor>` lease is released, the remaining pending wake dispatches a follow-up turn whose prompt includes the new message.

  This behavior is pinned by regression tests for both `director` and `lead:<slug>`: a post made during an active turn produces exactly one follow-up turn, and that turn's prompt contains the post.
- **Staleness is handled by role skills.** The running turn does not see the new message, so it can act on intent that is now out of date. For example, the user says "hold X" while the Director is already approving X. The Director and Lead skills tell agents to check for newer messages without acking them before an irreversible action (`ab merge approve`, `ab build abort`, `--waive-verify`, or a Lead posting its merge request to `#merges`) and before exiting. The check is read-only (never `--ack`): list pending wakes with `ab --json inbox`, then read each wake-referenced message with `ab msg read <channel_id> --since <message_id-1> --limit 1` and confirm the returned ID matches the wake's `message_id`. The exact fetch is needed because `ab inbox` caps each repo channel at the oldest 100 unread messages and omits wake-referenced repo-channel messages beyond that cap. Then page through newer messages with `ab msg read <channel> --since <id> --limit 50` (`#general` for the Director, `#build-<slug>` for a Lead). A pending wake whose message cannot be resolved (missing `channel_id`/`message_id`, a failed command, no result, or a different ID) is treated as unknown, not as clearance. The check is only a stop signal. If a newer message changes or contradicts what the agent is about to do, the agent skips the action and leaves the message to the follow-up turn. It does not ack the message or handle it in the current turn, because that would make the follow-up turn handle it a second time.
- **Deterministic unseen-message guard (`[OPEN]`, deferred).** One option is for irreversible commands to refuse when the acting agent has unseen `user`/`director` messages posted after its turn started, printing them and requiring `--ack-unseen` to proceed. This is deferred until real use shows the skill guidance is not enough.
- **Live mid-turn injection (`[OPEN]`).** Another option is to stream new messages into the running turn. Today only `claude` stream-json input supports this, so it would not work on every runner.

### Shutdown & Startup Reconciliation
- **Graceful shutdown.** When `ab up` stops (Ctrl-C, TUI quit, SIGTERM), the supervisor stops dispatching, sends SIGTERM to each in-flight turn's child process group, waits a short grace period, then sends SIGKILL. It finalizes each turn as `interrupted` (with a transcript footer `interrupted: shutdown`), releases its leases, and returns that turn's claimed wakes to `pending`. Specialist jobs are marked `interrupted` and flagged for automatic resume (§2).
- **Startup reconciliation.** Before its first tick, and only after acquiring the supervisor lease (a second concurrent `ab up` never reconciles a live supervisor's turns), `ab up` reconciles state orphaned by a crashed or killed predecessor:
  1. `turn_runs` with `ended_at IS NULL` are finalized as `interrupted`, with a transcript footer `interrupted: orphaned` added if one is missing.
  2. `wakes` left `running` go back to `pending`.
  3. `specialist_jobs` left `running` are marked `interrupted`, their `worktree-write` leases are released, and they are re-queued as resume jobs (or as fresh jobs if not resume-eligible). A wake-suppressed `system` notice goes to `#build-<slug>`.
  4. `ab status` and Mission Control then show no phantom running turns.
- Interrupted work then resumes through the normal dispatch path according to §2's resume rules.

When no builds are active and no wakes are pending, `ab up` consumes negligible CPU and zero model tokens.

---

## 2. Local CLI Runner Adapters

Autobuild 2.0 invokes native local CLIs on the host machine so users leverage their existing subscriptions, toolchains, and logins.

### Initial Built-in Adapters (Bootstrap)
- **`claude`** — Claude Code CLI (non-interactive headless turns via `claude -p ...` with stream/JSON output capture; interactive Director via `claude` with initial prompt/skill).
- **`codex`** — OpenAI Codex CLI (headless turns via `codex exec --json ...`; interactive Director via `codex`).
- **`agy`** — Antigravity CLI (headless turns via `agy --dangerously-skip-permissions --output-format stream-json [--model <model>] <args...> -p=<prompt>`; interactive Director via `agy`).
- **Fake / script runner (for tests)** — Deterministic local command adapter so unit/integration tests exercise the full Board + daemon + worktree loop with zero live LLM calls.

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
- Prompt payload: role skill + Build state / active builds + pinned summary (for `lead`/specialists) or `## Current Briefing` (for reactive `director`, loaded from `#general`'s `pinned_summary` and bounded to `8 KiB` via `PROMPT_BRIEFING_MAX_BYTES` on UTF-8 character boundaries with an empty placeholder when unset and a truncation notice pointing to `ab briefing show`) + recent specialist jobs + specialist assignment (always preserved in full), plus byte-bounded channel message windows:
  - Primary recent/unread channel message blocks are capped at `32 KiB` (`PROMPT_MESSAGES_MAX_BYTES`; multi-channel director blocks use water-filling fair allocation across channels) and cross-channel mention blocks are capped at `16 KiB` (`PROMPT_CROSS_CHANNEL_MAX_BYTES`). Within the supplied message slice, the newest messages are retained verbatim in chronological order; omitted older messages and oversized individual messages are bounded on UTF-8 character boundaries with notices pointing to `ab msg read <channel>` (plus `--thread <id>` when thread-scoped).
  - `agy` receives the prompt inline as a single final bound `-p=<prompt>` argument up to `64 KiB` (`AGY_PROMPT_INLINE_MAX_BYTES`) and reads EOF from null stdin. If the assembled `agy` prompt exceeds `64 KiB`, the runner writes the full prompt verbatim to `.autobuild/artifacts/prompts/<turn_id>.md` (after timeout validation) and passes a compact `-p=...` instruction referencing that absolute path so `agy` never hits Linux `execve()` `MAX_ARG_STRLEN` (`E2BIG`) even from a build worktree. `claude`, `codex`, `sh:`, and `cmd:` receive the prompt unchanged through piped stdin.
- Timeout: configured `turn_timeout_seconds`

Every turn produces:
- Exit status and wall-clock duration
- Full live-streamed stdout/stderr transcript saved under `.autobuild/artifacts/runs/<turn_id>.log`:
  - Created with an atomically flushed v2 metadata header (`# Autobuild Turn Transcript`, `format: v2`, `turn_id`, `actor`, `runner`, optional `model`, `started`, `=== STREAM ===`) **before** spawning the child process.
  - Pure safe Rust `std::thread::spawn` reader threads stream fixed 8 KiB stdout/stderr chunks incrementally under a shared file mutex and immediately `flush()` each record using unambiguous v2 prefixes (`out| ` / `out+ ` for stdout lines/chunks, `err| ` / `err+ ` for stderr lines/chunks), preventing sentinel spoofing and preserving intact JSON stdout lines across interleaved stderr writes.
  - Prompt delivery on piped `stdin` runs concurrently on a dedicated writer thread under the `turn_timeout_seconds` deadline loop (process-group kill on timeout or transcript I/O error; see §5 bounded teardown), and any transcript write or pipe read error is latched, drains remaining pipes during teardown, and propagates as an error rather than silently succeeding.
  - Appends an atomic `=== FOOTER ===` block (`exit_code`, `timed_out`, `duration_ms`, `ended`) on completion (or `spawn_error` footer if spawning fails).
  - Runner-aware stream parsing (`src/stream.rs`) extracts structured `TurnStreamEvent`s and non-double-counted `TurnUsage` (`input_tokens`, `output_tokens`, `cached_tokens`, `total_tokens`) from `agy` `stream-json`, `codex` `--json`, `claude` stream JSON (with plain-text `Raw` fallback), and shell runners.
  - Stateless offset tailing (`read_transcript_events_from_offset`) supports v2 framed transcripts, legacy v1 (`=== STDOUT ===` / `=== STDERR ===`) transcripts, and raw JSONL files across arbitrary poll boundaries without breaking on partial trailing lines. To keep its public offset API stateless and correctness-first in T-6, it performs a lightweight zero-JSON-parse `O(total transcript bytes)` sequential prefix scan of `0..offset` before streaming the newly appended suffix incrementally via `BufReader` (working I/O and logical-line buffers are bounded by `O(MAX_LINE_PARSE_BYTES)`, while the returned event vector scales with events emitted from the new suffix; T-7 SSE tailers may layer a stateful cursor if large-transcript polling warrants it).
- Recorded `turn_runs` row on the Board (with `transcript_path` populated immediately at turn start while `ended_at IS NULL`, and extracted token counts persisted on completion)

### Repository Root Resolution & Inherited-Environment Guard
Every `ab` command except `ab ui --fixture` resolves its repository root and actor through `Service::from_env` before loading configuration, opening the Board, or writing any file. Agent turns export `AB_REPO_ROOT` (and the other variables above), so any `ab` process an agent or its tests spawn from a scratch directory inherits the live repository root. An inherited root is therefore honored only when it matches where the process actually runs ([ADR 012](../decisions/012-inherited-env-guard.md)):

1. `AB_REPO_ROOT` unset or empty: discover the main repository root from the current directory via Git's common directory (linked worktrees resolve to the main root).
2. `AB_REPO_ROOT` set but not resolvable to a directory: **refuse**. A nonexistent path is reported as `AB_REPO_ROOT does not exist`. Other failures (permission denied, symlink loop, a non-directory path component, a regular file) are reported as `AB_REPO_ROOT could not be resolved: <error>`. This is fail-closed: a stale nonexistent root no longer falls back to the current directory.
3. The current directory is inside a Git repository: allow only if that repository's main root is `AB_REPO_ROOT` (compared canonically, so symlinked roots work). Git discovery wins over path prefixes, so a nested independent repository inside the live tree is refused. A plain non-Git directory inside the live tree is refused too, because Git discovers the outer repository.
4. The current directory is outside Git: allow only if it is `AB_REPO_ROOT` itself. This is the explicit opt-in for a non-Git scratch board.

When allowed, the `AB_REPO_ROOT` value is used verbatim. Turn working directories (repo root for `director`, the build worktree or any subdirectory of it for build-scoped turns) and `ab verify` commands (cwd = worktree, `AB_REPO_ROOT` = main root, §4) always satisfy rule 3, so legitimate flows are unchanged. A refusal exits non-zero with `refusing to run: inherited AB_REPO_ROOT=<env> does not match the repository at the current directory <cwd> (<reason>)` plus a remedy: unset `AB_REPO_ROOT`, or set it to the current directory when that directory is the root of its own Git repository or outside any Git repository (e.g. `cd "$(mktemp -d)" && AB_REPO_ROOT="$PWD" ab init`). Inherited `AB_ACTOR`/`AB_BUILD` still apply on a scratch board chosen this way. The companion actor guard (a process carrying `AB_TURN_ID` or `AB_ROLE` cannot act as `user`) is specified in [`board.md`](board.md) §4 "Actor Identity & Scoping".

Residual limitations:
- A process whose cwd is inside the live repository **and** whose `AB_REPO_ROOT` matches (or is absent) is indistinguishable from a legitimate turn or a human, so it is allowed. This covers an agent that strips every `AB_*` variable, and a test or script that spawns `ab` from inside the live worktree without pinning its cwd. There is no source lint for unsafe spawns. Test suites should launch `ab` only through their shared sanitizing helpers, which strip all inherited `AB_*` and pin both cwd and `AB_REPO_ROOT` to the test's temp repository.
- `GIT_DIR` / `GIT_WORK_TREE` leakage is out of scope.

### Fresh Turns by Default, Native Resume for Interrupted Turns
Reactive turns (`lead`, and `director` in reactive mode) and specialist turns that **end on their own** (success, non-zero exit, or spawn error) are always followed by a **fresh CLI invocation** rebuilt from the Board (`builds` row, `pinned_summary`, unread messages, and any cross-channel messages referenced by the wake that are outside the primary channels). Crash recovery therefore behaves exactly like normal operation, and no hidden session state builds up across normal turns.

Turns that Autobuild **interrupts** resume their native CLI session instead, so a long `coder` turn killed at minute 35 keeps its context (see [`decisions/010-interrupted-turn-resume.md`](../decisions/010-interrupted-turn-resume.md)):

- **Session capture.** As soon as the stream yields the runner's session identifier (`TurnStreamEvent::Init`: `claude` `session_id`, `codex` `thread_id`, and `agy` where exposed), the runner persists it to `turn_runs.runner_session_id` mid-turn, not at completion, so it survives a crash. It also goes in the transcript header area as a `session_id:` record. Headless invocations must not disable harness session persistence.
- **Turn outcome.** `turn_runs.outcome` records one of `succeeded` | `failed` (non-zero exit or spawn error) | `timed_out` | `interrupted` (shutdown or orphaned). Only `timed_out` and `interrupted` can be resumed.
- **Resume eligibility.** A turn is resume-eligible when *all* of these hold:
  1. its outcome is `timed_out` or `interrupted`,
  2. a `runner_session_id` was captured,
  3. the runner adapter declares resume support,
  4. the effective runner **and** model resolved for the next turn (after `runner_overrides`) equal the interrupted turn's,
  5. the working directory (build worktree or repo root) still exists,
  6. the resume chain (count of consecutive `resumed_from_turn_id` links) is `< runtime.max_resume_chain`, and
  7. `runtime.resume_interrupted` is `true`.
- **Resume invocation.** Each adapter maps resume to its native form (`claude -p --resume <id> …`; `codex exec resume <id> --json …`; `agy`'s equivalent if one exists, otherwise unsupported). Resumed turns use the same flags, model, env contract, cwd, and `turn_timeout_seconds` as a fresh turn. They get a **continuation prompt** instead of the full rebuilt prompt: an interruption notice (turn ID, cause, elapsed time, and a reminder to check `git status` for uncommitted work) plus the Board delta since the interrupted turn started (new unread primary-channel messages and cross-channel mentions, with the same byte bounds as fresh turns). The new `turn_runs` row sets `resumed_from_turn_id`, and the transcript header records `resumed_from` and `session_id`.
- **Who triggers the resume.**
  - *Operator-caused interruption* (`ab up` shutdown or supervisor crash): the supervisor re-dispatches automatically. Claimed wakes return to `pending`, so the next `lead`/`director` dispatch resumes. Interrupted `specialist_jobs` are re-queued as resume jobs with the original assignment preserved, and no Lead turn is spent.
  - *Timeout:* timed-out specialist jobs end `interrupted` with a `system` notice in `#build-<slug>` saying the session is resumable, followed by the normal `specialist_done` wake for `lead:<slug>`. `ab spawn <role>` resumes the most recent resume-eligible interrupted job of that role in the build (keeping its assignment unless a new one is given), and `ab spawn <role> --fresh` starts over. Timed-out `lead` turns keep the §2 failure escalation to Director, and the next `lead:<slug>` turn resumes if eligible. Timed-out reactive `director` turns follow the Director fallback below. A fallback onto a different runner/model is never resume-eligible, so it runs fresh.
- **Resume failure.** If a resumed invocation ends unsuccessfully for any reason, the supervisor re-dispatches the same wakes or job once as a **fresh** turn, with no error classification. A fresh turn that follows a failed resume never resumes.
- `ab status`, `ab build show`, and Mission Control mark resumed turns (for example `↻ resumed from <turn_id>`).

### Runner Selection, Director-Driven Overrides & Director Fallback

Autobuild 2.0 does **not** rebuild 1.x's per-role `alternates` failover chain or provider-specific error classification. Model/provider policy is soft and owned by the Director (see [`decisions/009-director-runner-overrides.md`](../decisions/009-director-runner-overrides.md)); the runtime supplies three narrow deterministic primitives.

**1. Ephemeral runner overrides (Board-backed).**
- Stored in a Board table `runner_overrides` (`scope`, `runner`, optional `model`, optional `args`, optional `expires_at`, `set_by`, `reason`, `created_at`, plus `source_turn_id`, `activated_at`, and `pending_ttl_seconds` for automatic Director failover rows; see [`board.md`](board.md)) — never in `autobuild.toml`, so temporary swaps never dirty git or require commits to the base branch.
- `scope` is `director`, `default`, or a role name (`lead`, `coder`, `code-reviewer`, ...). At most one override per scope; setting a scope replaces its prior override.
- CLI (caller must be `director` or `user`):
  - `ab runner override <scope> --runner <runner> [--model <model>] [--arg <a>]... [--ttl <duration>] [--reason "<text>"]`
  - `ab runner clear <scope> | --all`
  - `ab runner list` (also surfaced in `ab status` and Mission Control)
- **Resolution at turn launch** (re-read for every launch; in-flight turns keep what they launched with):
  - `director` turns: `director` override → `[director]` config. The `default` override never applies to Director.
  - Build-scoped roles (`lead` + specialists): `<role>` override → `default` override → `[roles.<role>]` / `[roles.default]` config.
  - An override replaces `runner`, `model`, and `args` **wholesale**; omitted `model`/`args` mean "runner default / none" and are never inherited from config, so an incompatible model is never carried across a runner change.
- Expired overrides (`expires_at <= now`) are ignored at resolution and pruned by the supervisor tick. Set, clear, and expiry each post a wake-suppressed, mention-suppressed `system` notice to `#general` naming scope, runner/model, actor, reason, and TTL.
- Set and clear each run in one `BEGIN IMMEDIATE` Board transaction that also bumps the per-scope revision counter `runner_override_rev:<scope>` exactly once. An explicit clear bumps every named scope even when it has no row (nothing set, or already pruned), and `clear --all` always bumps `director` along with every cleared row's scope. A clear is a selection change, so a primary Director turn that fails after `ab runner clear director` is Superseded and does not fail over. Expiry pruning and Director-fallback activation never bump it, so a failing turn's transition can tell a real human/Director selection change from a TTL lapse.
- **Launch capture:** every dispatch resolves the effective runner, activates a pending Director failover row (below), and inserts the `turn_runs` row in **one** `IMMEDIATE` transaction (`Board::begin_turn_launch`), capturing the full selected override and the scope revision. In-flight turns keep that provenance even if the override is pruned mid-turn. If launch capture fails, the claimed work is released: Lead/Director wakes are requeued and the turn lease released; a specialist job is finalized as failed and its write lease released; the interactive Director lease is released.
- Every `turn_runs` row (`override_scope`) and transcript header (`override: <scope>`) records the effective `runner`/`model` and the override scope it came from (if any).

**2. Failed `lead` turns escalate to Director.**
- When a `lead:<slug>` turn ends unsuccessfully for **any** reason (non-zero exit, launch/spawn error, or timeout), the supervisor posts a `system` message to `#escalations` mentioning `@director` with the build slug, turn ID, exit status, and a bounded tail (≤ 4 KiB) of the transcript's stderr/stdout. There is no error classification — Director reads the snippet (e.g., `"Resets in 33m"`) and decides whether to apply an override, set a timer, and nudge `@lead:<slug>`.
- The tail is decoded from the framed transcript stream (seeking into large transcripts drops the partial leading record; only unprefixed `=== STREAM ===` / `=== FOOTER ===` lines are structural, so runner output cannot spoof them) and truncated on a UTF-8 boundary; launch-error text plus tail are bounded together to 4 KiB. The escalation is posted with mentions suppressed (transcript text cannot wake other actors) and wakes `director` with reason `lead_turn_failed`.
- Turn finish, the escalation, wake completion, and the turn-lease release commit in one transaction. The consumed wake is not retried automatically; the escalation is what prevents the build from silently stalling. No escalation is posted if the build is already `merged`/`aborted`.
- A turn interrupted by `ab up` shutdown is not a failure and is never escalated (see **Shutdown interruption** below).

**3. Deterministic Director fallback (no error classification).**
- Optional config: `[director.fallback]` with `runner`, optional `model`, optional `args`, plus `[director]` `fallback_after_seconds` (default `600`) and `fallback_cooldown_seconds` (default `1800`).
- Applies to reactive headless `director` turns only (never to interactive `ab director`, which honours a `director` override — and activates a pending one — but never fails over). A reactive Director turn **fails** when either:
  - it ends unsuccessfully for any reason (non-zero exit, launch/spawn error, or timeout), or
  - it has not completed within `fallback_after_seconds` of launch (liveness timeout) — the supervisor terminates its process group. This liveness deadline (`min(turn_timeout_seconds, fallback_after_seconds)`) applies to **every** reactive headless Director turn, whether or not `[director.fallback]` is configured.
- A failed Director turn never advances Director cursors, so the next attempt re-reads the same unread input. In-flight turns use the `[director.fallback]` and `fallback_cooldown_seconds` values snapshotted at their launch; hot reloads affect turns launched afterwards.
- Each failure is resolved by exactly one atomic Board transaction (turn finish, override write, wake requeue/completion, timer, hold, notice, and turn-lease release), guarded by "turn still open" (a repeat is a no-op) and by a compare-and-swap on the `director` scope revision captured at launch:
  - **Superseded** — a human/Director `ab runner override|clear director` committed during the turn: wakes are requeued and the next dispatch runs whatever resolves now; no override is written.
  - **FailedOver** — a fallback is configured and this was not a fallback attempt: the supervisor writes an automatic `director` override (`set_by = system`, `source_turn_id` = the failed turn) recorded **pending** (`activated_at` NULL, `pending_ttl_seconds` = the launch-time `fallback_cooldown_seconds`), requeues the claimed wakes, and posts a `#general` notice with the failure snippet. A replaced `director`/`user` override is named in the notice. The next tick dispatches Director on the fallback through the normal path.
  - **GaveUp** — a fallback attempt failed, or no fallback is configured (including a liveness kill): the supervisor computes one `retry_at = now + cooldown` and writes it to a one-shot `director` timer, a `director:fallback-hold` lease (holder `timer:<id>`) that gates reactive Director dispatch, and — if the launched-with system override still exists — that override's `expires_at` (a pruned row is never recreated). It completes the wakes and posts a `system` notice to `#general` (user-facing, since Director itself is down) with both failure snippets (the primary's from the override's `source_turn_id`). No automatic retry happens before `retry_at`; wakes arriving during the hold stay pending and coalesce into the timer-fired turn, which resolves to the primary `[director]` again.
- **Pending failover handoff:** a pending row is never pruned and resolution treats it as active, so it survives ticks, slow polling, a busy dispatcher, and `ab up` restarts. Its TTL **starts when the first fallback turn launches**: launch capture sets `activated_at = launch time` and `expires_at = activated_at + pending_ttl_seconds` atomically with the `turn_runs` insert under a revision CAS (without bumping the revision). After that, ordinary expiry applies. A human/Director `ab runner override|clear director` before activation supersedes the pending row through the normal path (revision bump, notice saying a pending fallback was superseded); a later dispatch launches whatever resolves then.
- **Shutdown interruption:** a reactive Director turn (primary or fallback) or a `lead:<slug>` turn that `ab up` shutdown interrupts is neither Superseded, FailedOver, GaveUp, nor escalated. One transaction (`Board::turn_interrupted_by_shutdown`) closes the turn run, requeues its claimed wakes, and releases the turn lease. It writes no override row, hold, timer, notice, or escalation, and it advances no cursors, so the next `ab up` replays the same input on the same selection (an already-activated fallback row keeps its ordinary expiry). The runner attributes this itself, when it observes the leader's exit or kill, and the supervisor never infers it from the registry's state after the runner returns. A turn is interrupted only if it did not succeed **and** the process registry was already closing at that moment (`TurnOutput::shutdown_interrupted`, or a `TurnInterruptedByShutdown` marker on an error returned after the turn ran), or if a closing registry refused its launch (always marked). Exit `-1` alone never qualifies, and neither does an ordinary launch/spawn error that merely returns while shutdown is in progress. A leader that crashed, or a transcript I/O failure that was observed, before shutdown began keeps its normal failure semantics, even when shutdown starts during the bounded cleanup that precedes the result (e.g. a pipe drain held by a lingering descendant).
- **Early recovery:** `ab runner override director`, `ab runner clear director`, and `ab runner clear --all` lift an active fallback hold in the same transaction: the hold lease is deleted, its cooldown timer is cancelled, and a `director` wake (`fallback_hold_lifted`) is enqueued so the repaired Director promptly re-reads its unread input. Clearing `director` lifts the hold even when no override row exists (the no-fallback case).

---

## 3. Git Worktrees & Local Merge Execution

- **Provisioning (`ab build start`):**
  1. Acquires `ticket:<id>` lease.
  2. Creates branch `ab/<slug>` from `<target_branch>` and provisions a Git worktree at `.autobuild/worktrees/<slug>`.
  3. Runs optional `[commands].setup` inside the worktree if configured.
  4. Inserts `builds` + `channels` rows and enqueues the initial `build_created` Wake for `lead:<slug>`.
- **Local Merge Execution (`ab merge approve <slug> [--waive-verify <reason>] [--allow-active-children]` — Bootstrap):**
  1. Enforces caller identity (`director` or `user` only) and refuses builds that are already `merged` or `aborted`.
  2. **Active-children merge guard (preflight):** Checks whether any non-merged, non-aborted child builds still target `ab/<slug>`. If any exist and `--allow-active-children` was not passed, refuses immediately with an actionable error listing each active child (`<slug> (<status>/<stage>)`). Running this guard before the Verify Receipt check ensures an integration parent whose receipt was invalidated by earlier child landings still surfaces the pending children first.
  3. Inspects `HEAD` of the build worktree (requiring a clean working tree) and verifies an immutable, **clean, passing** `verify_receipts` row exists matching that exact `commit_sha` and `tree_sha` (unless an explicit `--waive-verify "<reason>"` override is supplied by `user`/`director`, which is logged publicly to `#merges`).
  4. Acquires the `merge:<target_branch>` lease using holder `merge:<slug>` (so concurrent merges into the same target branch are serialized even when invoked by the same actor). If an active parent build owns `<target_branch>`, also acquires `worktree-write:<parent_slug>` with holder `merge:<slug>` before touching Git, preventing a child merge from racing with a write-access specialist (`coder` or `reconciler`) running in the parent worktree.
  5. Executes the local merge (`git::merge_branch_locally`) and releases `worktree-write:<parent_slug>` (if acquired) immediately afterward:
     - **Target checked out in `repo_root`:** Requires a clean working tree and no in-progress Git operation (`MERGE_HEAD`, `REBASE_HEAD`, `CHERRY_PICK_HEAD`, `REVERT_HEAD`); otherwise returns a typed `DirtyTargetWorktreeError` (which surfaces the actionable error directly without posting a misleading `@lead:<slug> please rebase` message to `#merges`).
     - **Target checked out in a linked worktree:** Detects the worktree via `git worktree list --porcelain` (matching exact `refs/heads/<target_branch>`). Supports active parent Integration Branch worktrees as well as any other clean linked worktree (even one not managed by Autobuild). Requires a clean working tree and no in-progress Git operation (`DirtyTargetWorktreeError` if dirty), runs `git merge --no-edit -m ...` directly inside that worktree, and on conflict runs `git merge --abort` and verifies the worktree is clean at its pre-merge `HEAD` before failing and notifying `@lead:<slug>` in `#merges`. Stale/prunable missing worktrees are pruned automatically before falling back to a temporary worktree, unless the entry is `locked` (which fails with an actionable unlock/prune error).
     - **Target not checked out anywhere:** Merges inside a short-lived temporary `_merge-<id>` worktree and removes it on both success and failure.
  6. Marks the Build `merged`, removes the build worktree and `ab/<slug>` branch, releases `merge:<target_branch>` (also released on every error path), and posts confirmation to `#merges` and `#build-<slug>` (recording any `--waive-verify` or `--allow-active-children` overrides).
  7. **Parent integration bookkeeping (best-effort):** If an active parent build owns `<target_branch>`, atomically updates the parent's `head_sha`, invalidates any stale `verify_status` (`verify_status != 'none'` with `verify_sha != merged_sha`, resetting `verify_status = 'none'`, clearing `verify_sha`/`verify_receipt_id`, and reverting `status` from `ready_to_merge` to `active`), computes `(landed/total)` child counts excluding `aborted` children (matching TUI counts), and posts a landing notice mentioning `@lead:<parent_slug>` in `#build-<parent_slug>` (waking the parent Lead and warning that any in-flight review/verify/acceptance is now stale). Because the Git merge and child `merged` transition have already committed, failures during parent bookkeeping or posting are recorded in `parent_update_error` and posted as a warning to `#merges` rather than failing the merge command.
  8. **Concurrent parent read-only activity:** If `ab verify` is running concurrently in a parent worktree when a child lands, `ab verify`'s post-check detects the `HEAD` change (`clean = false`, recording a `dirty` receipt) and `ab merge approve` always checks live `HEAD` and `tree_sha`; read-only specialists (`code-reviewer`, `tester`) may observe files changing under them, so the parent landing notice directs the parent Lead to re-verify and re-run review/acceptance against the new integrated `HEAD`.
- **Teardown (`ab build abort <slug> [--reason <text>]`):**
  1. Enforces caller identity (`director` or `user` only) and refuses already-`merged` or already-`aborted` builds.
  2. Atomically marks the Build `aborted` (recording actor/reason in `summary` and clearing `blocked_reason`), cancels queued `specialist_jobs`, drains pending `lead:<slug>` wakes, cancels pending timers targeting `lead:<slug>` or `#build-<slug>`, releases the build-held `ticket:<id>` lease, and resets an `in_progress` linked ticket back to `ready`.
  3. Removes the Git worktree (`.autobuild/worktrees/<slug>`) and local branch (`ab/<slug>`) if present, recording any post-commit cleanup failures as warnings without rolling back committed Board state.
  4. Posts audit notices to `#build-<slug>` and `#general`. Message routing (`post_message`) suppresses new lead wakes for `merged` or `aborted` builds; if an already-running specialist completes after abort and directly enqueues a `specialist_done` wake, the supervisor drains it without launching a turn.
- **Post-Bootstrap Forge:** GitHub pull request creation and merge will layer onto this exact seam once Autobuild 2.0 is self-hosting.

---

## 4. Tamper-Evident Verification (`ab verify`)

The repository declares deterministic verification command(s) in `autobuild.toml`. Any agent (normally `coder`) or human runs `ab verify` inside a build worktree:

1. Checks `git status --porcelain` before running (`clean_before`).
2. Records `HEAD` `commit_sha` and `tree_sha` (`git rev-parse HEAD` and `git rev-parse HEAD^{tree}`).
3. Executes each configured command in order inside the worktree, explicitly setting `AB_BUILD` (`build.slug`), `AB_BUILD_BRANCH` (`build.branch`), `AB_TARGET_BRANCH` (`build.target_branch` — matching the build's target branch even for integration-branch child builds), and `AB_REPO_ROOT` (main repository root path) on every command subprocess to override any stale inherited shell values, while streaming combined output to `.autobuild/artifacts/verify/<receipt_id>.log`.
4. Checks `git status --porcelain` and `HEAD` again after running (`clean_after`, ensuring verification neither started dirty nor mutated tracked files).
5. Writes an immutable `verify_receipts` row (`clean = clean_before && clean_after && head_unchanged`, `passed = all exit codes 0`) and atomically updates `builds.head_sha`, `builds.verify_receipt_id`, `builds.verify_sha`, and `builds.verify_status`.

`code-reviewer`, `tester`, `lead`, `director`, and `ab merge approve` check the Receipt for `HEAD` rather than trusting prose claims.

---

## 5. Budgets & Circuit Breakers

Hard deterministic caps configured in `autobuild.toml`:
- `max_concurrent_turns` — Global cap on simultaneous CLI subprocesses across all active builds (`>= 1`).
- `default_turns_budget` — Maximum turns (`lead` + Specialists) per Build (`>= 1`) before the daemon pauses wakes for that Build and posts to `#escalations`.
- `turn_timeout_seconds` — Hard wall-clock timeout per CLI invocation, validated to `1..=2592000` seconds (30 days); checked monotonic-clock arithmetic in the runner is the final safety check against platform clock overflow before spawning a subprocess (terminates the process cleanly on expiry).
  - **Bounded teardown:** on unix each headless turn leads its own process group, and every kill path (deadline, transcript I/O failure, wait error, shutdown) SIGKILLs the whole group, so pipe-holding descendants cannot outlive the turn. Pipe reader and stdin threads then get a bounded 2 s grace before being detached; the transcript sink is closed under its lock when the footer is written, so detached readers can never write after the footer. If the leader exits but a descendant keeps the pipes open, the runner waits for EOF only until the turn deadline, then kills the group and records the turn as timed out (exit `124`, footer `pipe_drain_timeout=true`). Once supervisor shutdown has begun, that wait is cut to `shutdown start + 2 s` instead of the turn deadline. This bounds the case where a descendant escaped the group (e.g. via `setsid`) and still holds stdout, which no group signal can reach. The runner then kills the group, gives readers the 2 s grace, detaches any still blocked, and finalizes the turn with the leader's own exit status (footer `pipe_drain_timeout=true shutdown=true`, not a timeout). Interactive `ab director` keeps the terminal's foreground group.
  - **Process registry:** the supervisor owns a registry of live turn process groups. A leader is never reaped while registered — exit is observed with `waitid(WNOWAIT)`, so the zombie keeps its PID (and PGID) reserved and no group signal can hit a recycled PGID; the turn deregisters before reaping, and an RAII guard does the same on panic or early return. Registration and shutdown share one mutex: `ab up` shutdown (Ctrl-C/SIGINT, SIGTERM, or SIGHUP; `ctrlc` is built with its `termination` feature so all three take the same path) marks the registry closing and SIGTERMs every registered group, waits up to 5 s for workers, then SIGKILLs any that remain; a turn spawned after shutdown began is killed immediately. After the SIGKILL it waits a bounded worker grace (`3 × 2 s + 1 s`) for every worker to close its transcript sink, deregister and reap its leader, and finish Board bookkeeping. Because pipe drains observe shutdown, an escaped pipe holder cannot keep a worker, or its registry entry, alive past that bound. Coordinator turns ended this way are recorded as shutdown interruptions (§2), not failures. They leave no open `turn_runs` row, no turn lease, and no orphan process group.
- `lease_ttl_seconds` — Lease duration validated to `1..=31536000` seconds (365 days); supervisor turn and `worktree-write` leases use an effective TTL of `max(lease_ttl_seconds, turn_timeout_seconds + 60)` computed with checked arithmetic, and the Board enforces checked timestamp addition with a 4-digit RFC3339 year (`<= 9999`) guard.
- `resume_interrupted` (default `true`) and `max_resume_chain` (default `3`, `>= 0`; `0` disables resume) control native session resume for interrupted turns (§2). A resumed turn counts against the build's turn budget like any other turn.
- `director` or `user` can unblock a budget-paused Build with `ab build budget <slug> --add <n>`.

---

## 6. Minimal `autobuild.toml` Schema (Bootstrap)

```toml
base_branch = "main-v2"

[director]
mode = "reactive"         # "reactive" (default) | "interactive"
runner = "claude"         # default CLI for reactive Director turns and `ab director`
model = "claude-opus-4-5" # optional model override
fallback_after_seconds = 600     # liveness deadline for every reactive Director turn (default 600)
fallback_cooldown_seconds = 1800 # TTL of the auto director override, counted from the first fallback launch; also the give-up retry delay (default 1800)

[director.fallback]       # optional deterministic Director fallback (any failure or liveness timeout)
runner = "codex"
model = "gpt-6.1-sol"

[runtime]
max_concurrent_turns = 4
default_turns_budget = 25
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
```

---

## 7. `[OPEN]` Post-Bootstrap Extensions

- **Out-of-process ticket adapters (decided):** Specified in [`design/tickets.md`](tickets.md) and [`decisions/008-ticket-adapters.md`](../decisions/008-ticket-adapters.md) (stdio JSON-RPC 2.0 NDJSON bridge with adapter-owned ingestion pushing events to the `ab up` supervisor, starting with `ab-tickets-github`).
- **Out-of-process custom runners & forge adapters (`[OPEN]`):** Define analogous out-of-process contracts for custom agent runners and GitHub PR creation/merge once ticket adapters stabilize.
- **Native CLI session resume (decided):** Limited to interrupted turns (timeout, shutdown, or crash). See §2 and [`decisions/010-interrupted-turn-resume.md`](../decisions/010-interrupted-turn-resume.md). General resume of completed turns as a prompt-cache optimization is not planned.
- **Mid-turn message staleness (`[OPEN]`):** Deciding whether to add a deterministic unseen-message guard on irreversible commands, or live mid-turn injection, waits on how well the skill-level check works in practice. See §1 "Messages Arriving Mid-Turn" and [`decisions/011-mid-turn-messages.md`](../decisions/011-mid-turn-messages.md).
