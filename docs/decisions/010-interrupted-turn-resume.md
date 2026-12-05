# ADR 010: Native Session Resume for Interrupted Turns

- **Status:** Decided
- **Date:** 2026-12-04
- **Amends:** [ADR 002](002-reactive-builds.md) (native session resume was deferred as a prompt-cache optimization)

## Context

ADR 002 made every reactive turn a fresh CLI invocation reconstructed from the Board, and deferred native CLI session resume as an optional prompt-cache optimization. That works for turns that end normally. It works badly for turns that get **interrupted**:

- Long `coder` turns routinely run 30–40 minutes. When `turn_timeout_seconds` kills one, the next attempt starts from scratch. At best it inherits uncommitted, half-finished edits in the worktree with none of the reasoning that produced them. At worst it redoes the work.
- Stopping or crashing `ab up` kills every in-flight turn. Nothing reconciles the orphaned `turn_runs`, `wakes`, and `specialist_jobs` on restart (filed as T-35), and even with reconciliation a re-run would start fresh and lose the interrupted context.

Every supported harness persists sessions locally and can resume them by ID: `claude -p --resume <session_id>`, `codex exec resume <thread_id>`, and an equivalent for `agy` where its CLI supports one. Autobuild already parses those IDs from the stream (`TurnStreamEvent::Init`) but throws them away.

## Decision

1. **Fresh turns stay the default for turns that end on their own.** Success, non-zero exit, and spawn errors all lead to a fresh next turn, exactly as before. Resume is not a general prompt-cache optimization.
2. **Interrupted turns resume their native session.** A turn is *interrupted* when Autobuild ends it rather than the agent: `turn_timeout_seconds` expiry, `ab up` shutdown, or being orphaned by a supervisor crash and reconciled at the next startup. The next turn for the same actor resumes the captured session with a short continuation prompt instead of a rebuilt fresh prompt, provided the turn is **resume-eligible**: the session ID was captured, the effective runner and model are unchanged (including after overrides), the working directory still exists, the adapter supports resume, and the resume chain is below `runtime.max_resume_chain`.
3. **Who triggers the resumed turn depends on who caused the interruption.**
   - *Operator-caused (shutdown or crash):* the supervisor re-dispatches it automatically. Claimed wakes go back to `pending`, and interrupted specialist jobs are re-queued as resume jobs without a Lead turn. Stopping and restarting `ab up` should not change the workflow.
   - *Timeout:* an agent that hit the wall clock may be stuck, so the decision stays with the coordinator. Timed-out specialist jobs finish as `interrupted` and wake the Lead with a resumable notice. `ab spawn <role>` resumes only the **latest** job of `(build, role)`, and only if that job is an eligible `interrupted` job; queuing any later job of that role (a resume, `--fresh`, a new assignment, or a `--force` parallel) supersedes it. `--fresh` opts out. Timed-out `lead` turns keep the ADR 009 escalation path, and the next `lead` turn resumes if eligible.
4. **A resume failure falls back to fresh once, with no classification.** If a resumed invocation **fails** (outcome `failed`: unknown session, harness error, non-zero exit, or spawn error), the same work is re-dispatched once as a fresh turn, before any ADR 009 escalation or Director failover. A resumed turn that instead ends `timed_out` or `interrupted` is not a resume failure: it is an ordinary interruption handled by decision 3 and capped by `max_resume_chain`. ADR 009's "no error classification" rule still holds.
5. **Restart reconciliation is part of this decision.** On startup, `ab up` reconciles orphaned state from a previous supervisor (formerly T-35) as the entry point to (3). On graceful shutdown it terminates child process groups and records them as interrupted instead of leaving them for reconciliation.

Full semantics: [`design/runtime.md`](../design/runtime.md) §1 "Shutdown & Startup Reconciliation" and §2 "Fresh Turns by Default, Native Resume for Interrupted Turns".

## Implementation Decisions

These rulings (T-41, Director rulings D1–D4) settle how the decision above is implemented. Full semantics live in [`design/runtime.md`](../design/runtime.md) §1–§2 and [`design/board.md`](../design/board.md).

- **D1, outcome distinction.** Only a resumed turn with outcome `failed` is a resume failure. It gets exactly one `fresh_retry` (specialists) or a requeue whose next dispatch is fresh (coordinators), and ADR 009 escalation/failover is skipped for that turn. Resumed turns that end `timed_out` (including a Director liveness kill) or `interrupted` follow the normal interruption paths.
- **D2, latest job only.** See decision 3.
- **D3, session capture.** Fresh `claude` turns get a preassigned `--session-id <uuid v4>`, stored on `turn_runs` at launch. Other runners persist the ID mid-turn as soon as the stream yields it. Launch-known IDs go in the transcript header. IDs discovered mid-stream stay in the framed `out|` Init record and in `turn_runs`. IDs must be non-empty. A turn whose user-supplied runner args select a session or disable persistence (`--session-id`, `--resume`, `--continue`, `--fork-session`, `--no-session-persistence`, codex `--ephemeral`/`resume`/`--last`, agy `--conversation`/`--resume`) is not resumable.
- **D4, orphan safety.** After a supervisor crash, an orphaned turn's processes are proven dead, or killed and then proven dead, **before** its `worktree-write`/`turn:*` leases are released or its work is redispatched. On Linux this uses `/proc` (process group plus start time, and the per-turn `AB_TURN_ID` tag) and `pidfd` signalling. We never signal a process group or PID whose identity cannot be proven. Where that proof is impossible (non-Linux, `/proc` errors, unverifiable members, another host), the turn is **held** (fail closed): its leases are converted to non-expiring `orphan-hold:<turn_id>` holds, the build is blocked, and the Director is escalated. Holds are resolved by a later scan or by the administrative `ab build reconcile … --assume-dead`. `PR_SET_PDEATHSIG` is best effort only.
- **Supervisor lease.** `ab up` holds a fenced `supervisor` lease. A live owner always beats lease expiry. A supervisor on another host is an unsupported configuration: its unexpired lease is respected, and after expiry it is taken over with a loud warning. That cross-host case is explicitly **not fenced**.
- **Delivery and acknowledgement.** Each coordinator turn records exactly which messages it was shown (`turn_runs.prompt_delivery`). Read cursors advance only in the completion transaction, and never for an interrupted turn or a resume failure. A continuation prompt delivers exactly what the interrupted session has not yet seen.
- **Job lineage.** Successor jobs link to their predecessor through `retry_of_job_id`/`retry_mode` (`resume`, `fresh_retry`, `fresh_continuation`). At most one successor per job is enforced by the schema. `resume_of_job_id` is set exactly when `retry_mode = 'resume'`. Exactly one `specialist_done` wake is emitted per terminal attempt.

## Consequences

- The "zero hidden session drift" property of ADR 002 now holds only for turns that end on their own. A resumed session carries context the Board does not have. This is bounded by `max_resume_chain`, and the continuation prompt still injects all Board deltas (new unread messages and cross-channel mentions) since the interrupted turn started.
- Resume depends on harness-local session storage (for example `~/.claude/projects`, `~/.codex/sessions`). If that storage is gone, the resume fails and rule (4) falls back to a fresh turn.
- A runner or model override applied between the interruption and the next turn forces a fresh turn. This is intended, because a session cannot move across providers.
- Every adapter must declare whether it supports resume. Adapters that do not (including test `sh:` and `cmd:` runners, unless they opt in) always run fresh.
