# ADR 002: Reactive Build Leads and Director Turns

- **Status:** Decided
- **Date:** 2026-12-03

## Context

In an agent-coordinated system, a Build Lead manages multiple sequential and parallel specialists (`planner`, `plan-reviewer`, `coder`, `code-reviewer`, `tester`) over tens of minutes or hours. Keeping a dedicated long-lived CLI process open for every active build would waste memory, hold idle sessions open across reboots, degrade over long context windows, and tightly couple coordination to persistent local processes.

## Decision

Coordinating roles (`director` and `lead`) execute **reactively**:
- They run discrete turns triggered by durable **Wakes** on the Board (incoming messages/`@mentions`, completed specialists, ticket intake events, or budget alerts).
- They exit cleanly when their turn completes.
- They have an explicit **Timer** affordance (`ab timer set`) to schedule a future self-wake when waiting on external conditions or sibling builds (e.g., checking back on a merge hold after 10 minutes).

## Consequences

- **Zero idle cost:** Waiting builds consume no running LLM processes or tokens.
- **Crash and context resilience:** Every state transition must live on the Board (messages + Build record + Git branch), so a restarted Lead picks up seamlessly.
- **Portability:** Because coordinators do not rely on persistent idle processes, the architecture remains compatible with stateless or remote/cloud execution environments in the future.
