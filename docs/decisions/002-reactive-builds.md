# ADR 002: Reactive Build Leads and Dual-Mode Director

- **Status:** Decided
- **Date:** 2026-12-03

## Context

In an agent-coordinated system, a Build Lead manages multiple sequential and parallel specialists (`planner`, `plan-reviewer`, `coder`, `code-reviewer`, `tester`) over tens of minutes or hours. Keeping a dedicated long-lived CLI process open for every active build would waste memory, hold idle sessions open across reboots, degrade over long context windows, and tightly couple coordination to persistent local processes.

At the same time, the **Director** is the user's primary conversational partner. Before a dedicated chat UI exists, forcing the user to chat with a headless reactive Director via bare CLI flags is poor ergonomics; the user needs to open a live interactive native agent CLI (`claude`, `codex`, `agy`) in the Director role and converse directly.

## Decision

1. **Build Leads (`lead`) are always reactive:**
   - They run discrete, fresh CLI turns triggered by durable **Wakes** on the Board (incoming messages/`@mentions`, completed specialists, or budget alerts) and exit cleanly when their turn completes.
   - They have an explicit **Timer** affordance (`ab timer set`) to schedule a future self-wake when waiting on external conditions or sibling builds.
   - Reconstructing each turn from the durable Board (Build record + rolling summary + unread messages) is the default; native CLI session resume is used only for turns interrupted by timeout, shutdown, or crash (amended by [ADR 010](010-interrupted-turn-resume.md)).
2. **Director (`director`) supports two hosting modes over the exact same Board and CLI:**
   - **Interactive mode (bootstrap default):** The user chats directly with Director inside a native interactive coding CLI (`claude`, `codex`, `agy`) loaded with the `director` skill (optionally launched via `ab director`). While interactive mode is active, the daemon does not spawn competing headless `director` turns; the interactive Director reads `#merges`, `#escalations`, and `#intake` on demand via `ab inbox` / `ab msg read` (or blocks for events with `ab wait`).
   - **Reactive mode (unattended / UI mode):** Once a chat UI exists or when running unattended, the daemon wakes `director` reactively on `#general`, `#intake`, `#merges`, and `#escalations` using the exact same Wake mechanism as Build Leads.

## Consequences

- **Great UX on day one:** Users get an immediately fluent interactive Director without waiting for a custom chat UI.
- **Zero idle cost for builds:** Waiting builds consume no running LLM processes or tokens.
- **Crash and context resilience:** Every state transition lives on the Board (messages + Build record + Git branch), so a restarted Lead picks up seamlessly.
- **Single protocol across modes:** Because both interactive and reactive Directors interact strictly through the `ab` CLI and Board, switching modes requires zero changes to skills or Board logic.
