# ADR 028: Build Channels Named by Their Slug

Product: Name a new build's channel after its slug alone (`#1737-agent-chats`), not `#build-<slug>`.

- **Status:** Decided
- **Date:** 2026-12-23
- **Amends:** [ADR 024](024-custom-channels-roles-and-schedules.md) §2 (custom channel names and build slugs share one namespace). [board.md](../design/board.md) `channels` (build channel ids).

## Context

Builds are becoming "a ticket being worked", and Mission Control is moving toward one channel-centred view of agent activity (the Agents pane). There, every row is a channel. The `build-` prefix is noise: slugs already start with the ticket id (`1737-…`), so `#1737-agent-chats` reads as clearly as `#build-1737-agent-chats` and lines up with the ticket reference. Today code recognises a build channel by its `build-` prefix, so the prefix cannot simply be dropped from the name.

## Decision

1. **New builds:** the build channel id is exactly the build slug (`<slug>`). Existing builds keep their `build-<slug>` channel; nothing is migrated or renamed. Build channels are short-lived, so legacy names age out.
2. **Build channel ↔ build is a stored link, never a name pattern.**
   - A build channel is `channels.kind = 'build'` with `channels.build_id`.
   - Every place that derives or parses `build-<slug>` instead looks the channel up from the build (or the build from the channel): routing, lead wake targets, prompts, the CLI, hooks, the TUI and forge notices.
   - `board::build_channel_id(slug)` goes away in favour of a Board lookup that works for both naming forms.
3. **One namespace, optional numeric suffix.**
   - A new implicit slug is also "taken" when it equals:
     - any existing channel id (any kind);
     - any configured `[channels.<name>]` name (enabled or not);
     - a reserved repo channel (`general`, `intake`, `merges`, `escalations`).
   - A taken slug gets the existing `-2`, `-3`… suffix (`resolve_unique_implicit_slug`).
   - A slug that would start with `dm-` or `build-` gets a `b-` prefix first, so it can never collide with a chat (ADR 025) or a legacy build channel.
   - An explicit `--slug` that is taken is refused with an error that names the conflict.
4. **Custom channels:**
   - `[channels.<name>]` still may not use the `build-*` or `dm-*` prefixes.
   - Declaring a custom channel whose name is an existing build channel's id is a config error. `ab doctor` reports it; the channel sync refuses it with a clear message instead of the generic kind mismatch.
5. **Agents and docs never hard-code the form.**
   - Lead and specialist prompts and `ab build show` state the build's exact channel id.
   - Skills say "your build channel (its id is in your prompt)" instead of `#build-<slug>`.
6. **Display:** Mission Control shows every channel by its id: `#<slug>` for new builds, `#build-<slug>` for legacy ones.

## Consequences

- Channel names line up with ticket references everywhere, which the channel-centred Agents pane needs.
- Removing the name pattern makes build detection rely on the stored link, which is sturdier.
- For a while two forms coexist. Anything comparing channel ids to slugs must use the lookup.
