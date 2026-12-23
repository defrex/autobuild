# ADR 025: Direct Messages with Agents

Product: Let the user open a one-to-one conversation (a DM) with a single agent from Mission Control or the CLI.

- **Status:** Decided
- **Date:** 2026-12-21
- **Amends:** [ADR 024](024-custom-channels-roles-and-schedules.md) (channels are no longer only declarative: DM channels are created on demand; `dm-*` names are reserved).

## Context

Today the user reaches agents only through shared channels. `#general` reaches the Director, `#build-<slug>` reaches a Lead, and a custom channel reaches its configured `responder`. Asking one agent a side question means posting where every other reader sees it. Talking to a reactive custom role also needs a dedicated `[channels.<name>]` in config. A DM gives the user one private-by-default thread per agent. It needs no config, and it reuses the message → wake → turn loop unchanged.

## Decision

### 1. Data model

- New channel kind `dm` with nullable column `channels.peer TEXT`: the actor the user talks to. It is set for `kind = 'dm'` and NULL for every other kind.
  - Migration: the `kind` CHECK becomes `('repo', 'build', 'custom', 'dm')` and the column is added. Both happen in the existing `channels` table-rebuild step of `migrate_inner`, which drops event triggers before the rebuild and recreates them after.
- Channel ids are `dm-<peer>`, with `:` replaced by `-` (`dm-director`, `dm-feedback`, `dm-lead-t-103-webhook-retry-backoff`). Code reads the peer from `channels.peer` and never parses the id.
- There is one DM per peer (the user is always the other side). Opening a DM is idempotent and returns the existing channel when there is one.
- `[channels.<name>]` names may no longer start with `dm-`, matching the existing `build-*` reservation. A config that uses one is a config error and `ab doctor` reports it.

### 2. Who can be DM'd (v1)

- `director`.
- Every enabled reactive custom role (`[roles.<name>] kind = "reactive"`).
- `lead:<slug>` for every build that is not `merged` or `aborted`.

Specialists and external agents are not DM peers in v1 (see §7).

### 3. Creating and listing DMs

- The user always creates DMs. Agents never open them (see §7).
- CLI (user only; other actors are refused):
  - `ab dm open <peer>` creates the DM if needed and prints the channel id (`--json` supported).
  - `ab dm list` lists DMs with peer, active/read-only state and last message time.
- The TUI calls the same `Service` methods.
- `ab channel list` also shows DM channels, with `kind = dm` and their `peer`.

### 4. Posting, reading and waking

- Only `user` and the peer may post to a DM (`ab msg post dm-<…>`); the Board refuses any other author. Every actor may still read a DM (`ab msg read`), since the Board is local and transparent, but no other agent gets DM content in its context.
- A `user` post wakes the peer with reason `user_message`. A post by the peer wakes nobody.
- `@mentions` inside a DM wake nobody: a DM stays one-to-one. To involve another agent, the peer posts in a shared channel.
- A DM is **read-only** once its peer is no longer DM-able: the build ended (`lead:<slug>`), or the custom role was removed or disabled. It works like a disabled custom channel: the history is kept and posts are refused.
- Wake handling follows each peer's normal rules:
  - **Director:** a normal Director wake.
  - **Reactive custom role:** the turn counts toward `max_turns_per_hour` and respects the circuit breaker.
  - **Lead:** a normal Lead wake, delivered right away like a `user` post in `#build-<slug>`. DM wakes for finished builds are suppressed, like build-channel wakes.

### 5. Peer context and replies

- A peer's turn context gets a `## Direct Messages` section. It shows the DM's `pinned_summary` (capped at 8 KiB) and the bounded unread messages, the same treatment a responder channel gets. It tells the peer to reply with `ab msg post <dm-channel-id> "…"`.
- A peer may `ab msg pin-summary` its own DM.
- Interrupted-turn resume (ADR 010) and mid-turn message no-loss (ADR 011) cover DM wakes, just as they cover channel wakes.
- The `ab-director` and `ab-lead` skills and the reactive-role prompt preamble each get a short note: answer DMs in the DM, keep them one-to-one, and carry decisions that affect others into the right shared channel.

### 6. Mission Control

As specified in [`interface.md`](../design/interface.md) §2 Channels Tab, "Direct messages":

- a `DIRECT` sidebar section with a `+ New` row;
- a `Ctrl+N` "New chat" picker;
- an `@<peer>` feed with the inline composer and a reply indicator that follows the peer.

### 7. Deferred (`[OPEN]`)

- **[OPEN] Agent-initiated DMs:** whether the Director or a role may open a DM to ask the user something privately, and how that would interact with the Briefing's "needs your input" list.
- **[OPEN] Other peers:** DMs with running specialists (short-lived, build-scoped) and with external agents (ADR 018/019). Raw harness sessions (chat agents) and archiving are decided in [ADR 027](027-agent-chats.md).
- **[OPEN] Unread state:** Mission Control keeps zero passive unread badges (interface.md §2). Whether DMs are the exception (a reply you are waiting for) is left to field use.

## Consequences

- The user gets a private, zero-config way to talk to any repo-level agent or active Lead.
- ADR 024's rule that channels are only declarative now covers custom channels only. DMs are conversations, not workflow configuration.
- One more channel kind for every consumer of `channels.kind` to handle: TUI, `ab channel list`, hooks (DM posts already reach `board_events` as `message.other` with `data.channel`).
