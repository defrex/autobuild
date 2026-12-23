# ADR 029: Agents Pane and Single-Screen Dashboard

Product: Turn the Dashboard's Builds Gantt into an **Agents** pane of channels, and fold the Channels tab into the Dashboard beneath it.

- **Status:** Decided
- **Date:** 2026-12-23
- **Amends:** [interface.md](../design/interface.md) §2 (Dashboard, Channels and Controls), [ADR 025](025-direct-messages.md) / [ADR 027](027-agent-chats.md) (chats now live in the Dashboard's channel sidebar).

## Context

Builds are becoming "a ticket being worked". The Builds Gantt showed only build agents. The Director, reactive custom roles and chat agents ran out of sight, so the Channels sidebar grew an `AGENTS` list of running turns to show everything happening. With every agent on the Gantt, that list and the separate Channels tab are redundant. The Dashboard's `#general` frame was already a special case of the Channels view.

## Decision

1. **Agents pane.** The Gantt pane is titled `Agents`, and its first column is `CHANNEL`.
   - **Ticket rows** are labelled by their channel id (`#<slug>`, or `#build-<slug>` for legacy builds, per [ADR 028](028-build-channels-named-by-slug.md)). They show as before: active, queued, collecting, waiting and blocked.
   - **Channel rows** follow the ticket rows, with no divider: repo channels, custom channels, then chats.
     - A channel row shows only while an agent is running or queued in it, or when a turn in it overlaps the displayed time window. So zooming out reveals more channels.
     - A turn belongs to the channels of the wakes it claimed (`wakes.claimed_by_turn_id`). A turn with no channel falls back to its agent's home: `#general` for the Director, the channels a reactive role responds to, a chat agent's chat.
     - Cards use the Lead colour and are labelled by actor (`▎director`, `▎feedback`).
     - STATUS is `● <actor>` while running, cyan `QUEUED` for a pending wake, otherwise a dim `idle`.
2. **No row selection.** Clicking any row opens its channel below, with the composer focused. Clicking `◈` toggles an integration branch.
   - With the pane focused, `↑`/`↓` zoom the timeline and `←`/`→` scroll it (`[`/`]` still zoom). `PageUp`/`PageDown` scroll the rows.
3. **Single-screen Dashboard.**
   - The tabs are `Dashboard | Tickets`. The Channels tab and the Dashboard's dedicated `#general` frame and composer go away.
   - The Dashboard is the Agents pane over the channel UI (sidebar + selected channel + `Pinned`).
   - `#general` is selected at startup, so its `Pinned` panel is the Director briefing as before.
   - `Tab` cycles Agents → channel list → channel → Agents.
4. **No `AGENTS` sidebar section.**
   - The live `@agent` stream view stays in the code but is unreachable from the UI for now. It may come back, for example by clicking a card.
   - Transcripts are still captured as before.

## Consequences

- One screen shows every agent and every conversation. The UI is more compact and loses one tab.
- Raw agent output is not viewable in Mission Control until a new entry point is chosen (`[OPEN]` in interface.md §5).
- Dashboard-only code paths (the `#general` frame, its shared composer and draft, and build-row selection) are removed in favour of the channel view's.
