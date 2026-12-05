# ADR 011: Messages Arriving Mid-Turn — Skill Guidance Before Code Enforcement

- **Status:** Decided
- **Date:** 2026-12-04

## Context

A coordinator (`director` or `lead:<slug>`) can receive a new message while one of its turns is running. The runtime already makes sure that message is not lost. The post enqueues a fresh pending wake, the running turn completes only the wakes it claimed at launch, and read cursors advance only to the launch-time snapshot. A follow-up turn then picks the message up. No test pins this behavior, though.

The remaining gap is **staleness**. The running turn cannot see the new message, so it can act on intent that is now out of date. For example, the user says "hold X" while the Director is already running `ab merge approve X`.

We considered four mitigations:

1. A regression test pinning no-loss delivery.
2. A deterministic CLI guard: irreversible commands refuse when the acting agent has unseen `user`/`director` messages, with `--ack-unseen` to override.
3. Role-skill guidance to check for newer messages before irreversible actions and before exiting.
4. Live mid-turn injection of new messages into the running session.

## Decision

Do (1) and (3) now. Defer (2) and (4) as `[OPEN]`.

- The test makes the no-loss guarantee a contract for both `director` and `lead:<slug>`.
- The skill check is only a stop signal. Agents read newer messages without acking them. If one changes or contradicts the pending action, the agent skips the action and leaves the message to the follow-up turn. This keeps exactly one turn responsible for each message, so nothing gets handled twice.
- The guard is a real behavior change to irreversible commands and adds new override surface. We want evidence that the skill check is not enough before we add it.
- Live injection works only with `claude` stream-json input today, so it would not be portable across runners.

Full semantics: [`design/runtime.md`](../design/runtime.md) §1 "Messages Arriving Mid-Turn".

## Consequences

- Staleness protection is best-effort. It depends on agents following their skills. A turn that skips the check can still act on stale intent.
- If stale actions show up in practice (seen in `#general` or in build audit notices), revisit (2) first. It is runner-agnostic and narrow.
