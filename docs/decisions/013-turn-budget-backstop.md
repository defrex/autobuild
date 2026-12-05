# ADR 013: Turn Budget as a Runaway Backstop, Not a Work Meter

- **Status:** Decided
- **Date:** 2026-12-05

## Context

Every Build gets a hard turn budget (`[runtime].default_turns_budget`, previously `25`). When `turns_used` reaches it, the daemon pauses wakes for the Build and asks the Director to top it up.

At 25 the cap paused healthy builds. T-29 needed three top-ups. T-48 proposed counting turns more precisely: skip turns interrupted by `ab up` shutdown, launches refused during shutdown, and Lead turns woken only by a stale timer. That approach means chasing a growing list of exceptions in deterministic code. Autobuild 2.0 instead moves judgment into agents (VISION §2). Whether a build's turns are well spent is a judgment call, not something the daemon can measure.

Removing the hard cap is not an option. VISION lists hard turn budgets as a deterministic invariant. A runaway loop is also exactly when an agent's own judgment is least reliable: a Lead stuck in a loop will not notice it is looping.

## Decision

Split the budget into a soft review mark and a hard backstop.

1. **Hard backstop.** `default_turns_budget` defaults to `75`, about three times a normal build. Reaching it still pauses wakes for the Build and posts to `#escalations`. Only `director` or `user` can raise it (`ab build budget <slug> --add <n>`). Every launched turn counts, with no exceptions for interrupted, resumed, or timer-only turns.
2. **Soft review mark.** New `[runtime].review_turns_interval` (default `25`, `0` disables). Each time `turns_used` reaches a multiple of the interval below the hard budget, the daemon posts an `@director` review notice to `#escalations` once. That post wakes the Director. The Build does **not** pause. The Director checks whether the turns are producing progress and then lets it run, nudges `@lead:<slug>`, or aborts.
3. **Agent self-monitoring.** The Lead prompt already shows `turns_used/turns_budget`. The Lead skill tells the Lead to watch for churn (repeated failed verify or review cycles with no new progress, timer-only wake loops) and to escalate to `@director` instead of spending more turns.

T-48 is closed without a fix. Turns that did no build work still count. The higher cap absorbs them.

## Consequences

- Healthy builds no longer pause at 25. The Director gets a review wake there instead.
- A runaway that the Lead and Director both miss can still spend up to 75 turns before the hard pause. That is the accepted cost of not pausing healthy builds.
- Budgets are fixed when a Build is created. Builds started before the change keep their old budget.
- The review notice is a Board post, so it is visible in `#escalations` and audit history like any other escalation. It does not need a new wake reason.
