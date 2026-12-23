# ADR 027: Agent Chats (Raw Harness Sessions and Archiving)

Product: Let the user start a chat with a raw agent harness (Claude Code, Codex, Antigravity) on a model of their choice, with no configured role, and archive any chat.

- **Status:** Decided
- **Date:** 2026-12-23
- **Amends:** [ADR 025](025-direct-messages.md) (new peer kind, archiving, "chat" in the UI) and [runtime.md](../design/runtime.md) §2 "Fresh Turns by Default" (chat agents resume their own native session every turn).

## Context

ADR 025 DMs only reach agents that already exist: the Director, reactive custom roles, and active Leads. The user also wants a plain agent for planning and documentation work. That means a raw harness session in the repository, on a chosen model, without declaring a `[roles.<name>]` first. The user also needs to put a chat away once it is done.

## Decision

### 1. Terminology

Mission Control calls DMs **chats**: the `CHATS` sidebar section, the `New chat` picker, the `+ New` sidebar row, "archive". The Board kind stays `dm` and the CLI stays `ab dm` (no migration rename).

### 2. Chat agents

- A **chat agent** is a raw harness session the user starts for one chat. It is a new DM peer kind next to ADR 025's Director, reactive roles and Leads.
- **Harnesses (v1):** the built-in runners `claude` (Claude Code), `codex` (Codex) and `agy` (Antigravity). A harness is offered only when its CLI is on `PATH`, the same probe `ab doctor` uses. Custom `sh:` / `cmd:` runners are `[OPEN]` (§6).
- **Model:**
  - the harness's own default (no model flag);
  - any model the config already pairs with that runner (`[director]`, `[director.fallback]`, `[roles.*]`, inheriting `[roles.default].runner`);
  - or any model name the user types. Autobuild does not validate it; a harness that rejects it fails the turn (§4).
- **Identity:**
  - The actor id is `<runner>-<n>` (`claude-1`, `codex-2`). `n` increases per runner and is never reused, even after archiving.
  - Custom role names matching `^(claude|codex|agy)-[0-9]+$` are reserved; using one is a config error and `ab doctor` reports it.
  - The chat's channel is `dm-<runner>-<n>`.
- **Storage:** a new table `chat_agents`, migrated online like other additive tables:
  - `peer TEXT PRIMARY KEY`, `runner TEXT NOT NULL`, `model TEXT` (NULL = harness default), `created_at TEXT NOT NULL`;
  - no session column: the native session to resume is derived from the chat's own `turn_runs`, like every resumable actor.
- **CLI (user only):**
  - `ab dm new <runner> [--model <model>]` creates the agent and its chat, then prints the peer and channel id (`--json`).
  - `ab dm list` shows chat agents with runner and model.
  - `ab dm archive <peer>` archives a chat (§4).

### 3. How a chat agent runs

- **Where:** in the main checkout (`repo_root`), like a reactive custom role. There is no worktree and no worktree-write lease. Chats are for planning and documentation, not builds.
- **Environment:** `AB_ACTOR=<peer>`, `AB_REPO_ROOT`, `AB_TURN_ID`, with ADR 012/018 identity guards.
- **Permissions:** the commands open to every actor by default (ADR 024 §3 "open by default"); every gated capability is refused.
- **Concurrency:** at most one turn per chat agent (`turn:<peer>` lease). Like reactive custom roles, these turns are **not** counted toward `[runtime].max_concurrent_turns`. The `max_turns_per_hour` backstop applies with the reactive-role default (20) and its circuit breaker.
- **Wake:** a `user` post in the chat wakes the agent (`user_message`), exactly as ADR 025 §4 describes.
- **Prompt:** a short preamble instead of a role skill:
  - who it is (a general-purpose agent the user started for a direct chat in this repository);
  - `## Autobuild Setup` and `## Display Timezone`;
  - the ADR 025 `## Direct Messages` section with the unread chat messages;
  - the rule to reply with `ab msg post <dm-id> "…"`, so the chat behaves like every other Autobuild conversation;
  - a note that the repository's own agent instructions (`AGENTS.md` / `CLAUDE.md`) apply as usual.
- **One native session per chat:**
  - Each turn resumes the agent's previous native session when the adapter supports resume (`claude`, `codex`, `agy` all do). This departs on purpose from runtime.md's "fresh turns by default": a chat is one continuous conversation.
  - If resume fails or the session is missing, the turn starts fresh with the bounded chat history and records the new session.
  - Compaction and memory are left to the harness.
- **Failures** post a short `system` notice into the chat itself (the harness error snippet), not to `#escalations`. Nobody else owns a chat agent. A circuit-breaker pause is announced the same way. The Board therefore accepts `system` as a DM author (it wakes nobody); `ab msg post --as system` stays refused.

### 4. Archiving chats

- Any chat (any peer kind) can be archived by the user. This adds a nullable `channels.archived_at TEXT` column (`kind = 'dm'` only), set by `ab dm archive <peer>`.
- **An archived chat:**
  - is read-only and hidden from the `CHATS` section;
  - has its history kept;
  - has pending wakes for it dropped;
  - has any running turn of a chat agent cancelled, the same way an aborted build's turns are: the turn ends `interrupted` with cause `chat-archived` and is never resumed or requeued.
- **Reopening:**
  - For the Director, a reactive role or a Lead, opening the same peer again (`ab dm open`, or picking it in `New chat`) clears `archived_at` and brings the chat back with its history. The peer is checked first: an archived chat with a disabled role or an ended build's Lead stays archived and refused.
  - A chat agent's archive is final; a new chat starts `<runner>-<n+1>`.
- `ab dm list --archived` lists archived chats.

### 5. Mission Control

As specified in [`interface.md`](../design/interface.md) §2 Channels Tab, "Direct messages":

- **New chat picker:** a `NEW AGENT` group (between `REPO AGENTS` and `BUILD LEADS`) lists `+ Claude Code` / `+ Codex` / `+ Antigravity` for the harnesses on `PATH` (probed once at startup; headless and test renders list all three so frames stay deterministic). Choosing one opens a model step titled `New chat · <harness>`.
- **Chat title:** a chat agent's chat is titled `@<peer> · <model>`, or `@<peer> · <runner> default`.
- **Archiving:**
  - a `×` on the hovered or selected chat row;
  - `x` in the Channels list;
  - `Ctrl+X` from any Channels pane, including the focused chat composer.

  There is no confirmation. Selection moves to the next chat, else the previous one, else `#general`.

### 6. Deferred (`[OPEN]`)

- **[OPEN] Custom runners:** offering configured `sh:` / `cmd:` runners as chat harnesses.
- **[OPEN] Naming:** renaming a chat agent (`@claude-1` → `@docs-helper`).
- **[OPEN] Chat-agent options:** choosing extra harness args, `allow` capabilities, or a skill for a chat agent.

## Consequences

- Talking to a plain agent needs no config, and it uses the same Board, wakes, transcripts and `@agent` streams as everything else.
- Chat agents are the first actors created at runtime rather than declared in config. Every place that lists actors (prompts, `ab status`, the TUI `AGENTS` list) must accept them.
- Every peer kind can now have its chat archived and read-only, not only Leads and disabled roles.
