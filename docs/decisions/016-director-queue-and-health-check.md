# ADR 016: IC-Only Concurrency Cap, Director Queue Promotion, and Periodic Health Check

- **Status:** Decided
- **Date:** 2026-12-05

## Context

On 2026-12-05 seven unblocked `ready` tickets sat unstarted while only two builds ran. Three gaps combined to cause this:

1. **The Director is woken once per ready ticket.** An `#intake` ticket-ready notice wakes the Director once. If the Director decides "no room right now", nothing wakes it again when room opens up. A build ending does not wake it to start queued work.
2. **Coordinators compete with specialists for slots.** `[runtime].max_concurrent_turns` caps every CLI subprocess, `director` and `lead:<slug>` turns included. The specialist executor also runs before the wake dispatcher on each tick. With the cap full of specialists, a Director or Lead wake waits behind them, even though coordinator turns are short and only decide what to do next.
3. **Blockers lived only in prose.** T-27's spec said `**Depends on:** T-26`, but its `blocked_by` metadata did not list T-26. Only metadata is machine-visible: `ab ticket list`, `#intake` notices, and the TUI all treat T-27 as startable once its listed blockers resolve. `ab build start` also does not check blockers at all.

A second build-end wake was considered and rejected. The Director already acts at the moment a build ends: it runs `ab merge approve` (or `ab build abort`). Promotion belongs in that same turn, not in a new wake.

## Decision

1. **`max_concurrent_turns` caps IC (specialist) turns only.** The cap counts and gates only `specialist_jobs` turns (`planner`, `plan-reviewer`, `coder`, `code-reviewer`, `tester`, `reconciler`). Reactive `director` and `lead:<slug>` turns dispatch whenever they have a pending wake and their `turn:<actor>` lease is free. They neither count toward the cap nor wait for a free slot. Coordinator turns stay bounded: there is at most one `director` turn and one `lead:<slug>` turn per active build, enforced by their turn leases. The config key keeps its name for compatibility; its meaning narrows to "concurrent IC turns".
2. **Build capacity is the IC slot count.** The Director treats the repository as having room for another build when the number of `active` builds is below `max_concurrent_turns`. Builds paused on budget or `blocked` still count, because they will resume. This is guidance for the Director's judgment, not a deterministic gate: the Director may hold a ticket back when it would contend heavily with a running build (same files or subsystem), and may go one over for an `urgent` ticket, logging that in the Briefing `FYI`.
3. **The Director promotes from the queue whenever a build leaves.** The Director skill directs that after every `ab merge approve` or `ab build abort` the Director checks for unblocked `ready` tickets and starts them while there is room, highest priority first (`urgent` > `high` > `normal` > `low`), then oldest first. The same check runs on `#intake` notices and on health-check wakes (below). A merge can resolve blockers, so the check comes after the merge.
4. **Periodic Director health-check wake (backstop).** The supervisor enqueues a `director` wake with reason `health_check` when all of these hold:
   - `[director].health_check_interval_seconds` (default `1800`, `0` disables, hot-reloads) has elapsed since the latest Director turn *launch* (any reason) and since the latest `health_check` wake was enqueued;
   - no `director` wake is pending and no `director` turn is running;
   - at least one build is `active`, or at least one `ready` ticket has no unresolved blockers.

   Every input comes from Board state (`turn_runs`, `wakes`, `builds`, tickets). The health check needs no new timer rows, and restarting `ab up` neither resets nor doubles it. A busy Director is never health-checked, because its own turns keep resetting the interval. The wake follows normal Director dispatch: in `interactive` mode it stays visible in `ab inbox` and `ab wait`, and a fallback hold delays it like any other wake.

   A health-check turn's prompt includes a deterministic `## Health Check` section:
   - capacity (`active` builds / `max_concurrent_turns`);
   - unblocked `ready` tickets in promotion order;
   - for each active build: stage, its last `#build-<slug>` post time, and whether it has a running turn, a pending wake, or an armed timer.

   A build with none of the three is flagged **orphaned**, because nothing will ever wake its Lead again. The Director skill tells the Director to promote queued work if there is room and nudge `@lead:<slug>` for orphaned or long-silent builds. It also checks `#merges` for unanswered merge requests. When nothing needs action, the Director exits without posting or touching the Briefing.
5. **Blockers are metadata, and `ab build start` enforces them.**
   - The Director skill requires every prerequisite to be recorded as metadata: `--blocked-by` (repeatable) at create time, or `ab ticket block` afterwards. A `Depends on` line in a spec body is prose for humans and never replaces metadata. When blockers on an existing ticket change, the Director reconciles the metadata against the body.
   - `ab build start` refuses a ticket with unresolved blockers, naming them. `--ignore-blockers` overrides the refusal and records the override in the build's start post. This makes a missing blocker the only way to start blocked work by accident, and makes a blocker the Director deliberately skips visible.

## Consequences

- Coordinators can no longer be starved by specialists. Peak subprocess count rises to `max_concurrent_turns + active builds + 1` (Director). Coordinator turns are short, and the build count is itself bounded by decision 2.
- Queue promotion is agent judgment at well-defined moments (merge, abort, intake, health check), not a deterministic scheduler. The Director can weigh contention and priority. The health check backstops the case where it forgets.
- A healthy, busy repository costs no extra Director turns. An idle-but-nonempty one costs one Director turn per interval.
- Orphaned builds, where a Lead exited without a timer or pending specialist, become visible within one interval instead of sitting silently.
- Legacy tickets whose blockers live only in prose must be backfilled by hand. On adoption, the only mismatch was T-27, fixed by adding `blocked_by: T-26`.
