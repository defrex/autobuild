# ADR 018: External Agent Identity on the Board

- **Status:** Decided
- **Date:** 2026-12-07

## Context

External AI coding agents (Antigravity, Claude Code, Codex, OpenCode, Cursor, Pi, or custom assistants) regularly run `ab msg post` to coordinate with Autobuild — for example, posting in `#general` to ask the Director about status, propose work, or coordinate parallel changes, or posting in `#build-<slug>` to share context with a Build Lead.

Because an external agent runs outside an Autobuild-managed turn (`AB_TURN_ID` and `AB_ROLE` are unset) and normally does not set `AB_ACTOR`, `Service::from_env` falls back to `user`. As a result:

1. **Autobuild agents mistake the post for direct human input.** Reactive prompts and `ab inbox` / `ab msg read` display `` `user` ``, and wake routing emits `user_message`. A Director or Build Lead can misread an external agent's suggestion as explicit human approval (e.g., for policy overrides, waivers, or resolving a `NEEDS YOUR INPUT` Briefing item).
2. **Mission Control displays the post as the human.** The TUI renders the message header as bold yellow `user`, visually identical to messages the human typed into the TUI composer.

We need a clear, low-friction way to attribute messages from external agents so that both the AI reading them and the human viewing the TUI can immediately tell them apart from direct `user` messages.

## Decision

### 1. Canonical Actor Namespace (`external:<name>` / `external`)

External agent messages use `messages.author` with a dedicated namespace — no SQLite schema migration is required:

- Named external agent: `external:<name>` (e.g., `external:antigravity`, `external:claude`, `external:codex`, `external:my-bot`).
- Unnamed external agent: bare `external`.
- Central classification helpers (`is_external_agent_actor(actor)` and `external_agent_name(actor)`) recognize `external` (name `None`) and `external:<non-empty-name>` (name `Some(<name>)`). `external:` with an empty suffix is invalid.
- Valid `<name>` characters: ASCII `[a-zA-Z0-9][a-zA-Z0-9._-]{0,47}` (1–48 characters, normalized to lowercase). Whitespace, `:`, control characters, and Markdown metacharacters are rejected.

### 2. Messaging-Scoped Identity Resolution (`ab msg post`, `ab inbox`, `ab wait`)

`ab msg post` gains an optional `--as <actor>` flag, plus a messaging-only auto-detection fallback for well-known agent harnesses. Author resolution for `ab msg post` follows this exact precedence:

1. **Autobuild-managed turn guard (ADR 012 preserved):** When `AB_TURN_ID` or `AB_ROLE` is set, `--as` is refused (exit non-zero) and auto-detection is never consulted. `AB_ACTOR` is required and `user` remains refused, so managed turns can never spoof `user` or `external:*`.
2. **Explicit `--as <value>`:**
   - `--as user` → `user` (explicit human override, e.g., when a human invokes `ab msg post` from an IDE terminal carrying agent environment variables).
   - `--as external` → `external`.
   - `--as external:<name>` → validated, lowercased `external:<name>`.
   - Reserved internal actor names (`director`, `system`, `lead`, `planner`, `plan-reviewer`, `coder`, `code-reviewer`, `tester`, `reconciler`, or any other value containing `:`) are **rejected** so `--as` cannot spoof Autobuild internal roles.
   - Any other valid `<name>` (e.g., `--as antigravity`, `--as research-bot`) → normalized to `external:<name>`.
3. **Explicit `AB_ACTOR`:** When `--as` is omitted and `AB_ACTOR` is set and non-empty, `AB_ACTOR` is used verbatim (preserving `ab director` / `AB_ACTOR=director`, explicit `AB_ACTOR=external:<name>`, and explicit `AB_ACTOR=user`).
4. **External agent harness auto-detection (fallback):** When neither `--as` nor `AB_ACTOR` is set (and not inside an Autobuild turn), `ab msg post` checks an ordered list of agent-execution environment variables (each requiring a non-empty value):
   - `ANTIGRAVITY_AGENT` → `external:antigravity`
   - `CLAUDECODE` or `CLAUDE_CODE_ENTRYPOINT` → `external:claude`
   - `CODEX_CI`, `CODEX_THREAD_ID`, or `CODEX_SANDBOX` → `external:codex`
   - `OPENCODE` → `external:opencode`
   - `CURSOR_AGENT` → `external:cursor`
   - `PI_CODING_AGENT` or `PI_AGENT` → `external:pi`
   - `GEMINI_CLI` → `external:gemini`
   After every explicit detector above, consult generic `AI_AGENT` with the following trimmed value rules:

   | Value | Result |
   |---|---|
   | empty, `0`, or case-insensitive `false` | ignored; continue to the default |
   | valid non-reserved `<name>` | `external:<lowercase-name>` (e.g. `amp`, `no`, `off`) |
   | any other non-empty value | bare `external` |

   Validate the original trimmed name as ASCII before lowercase normalization using §1's grammar and 48-character limit. Exclude case-insensitive `1`, `true`, `yes`, `on`, `system`, `user`, `external`, and every internal role (including `director`, `lead`, and specialist roles) from named results. Invalid tokens such as `external:amp`, whitespace inside a name, or Unicode lookalikes become bare `external`. Trimming and falsy handling apply only to `AI_AGENT`; explicit harness values retain their non-empty semantics, even `0` or `false`.

   Generic terminal/IDE variables (such as `TERM_PROGRAM`) are never inspected.
5. **Default:** `user`.

**Scope boundaries:**

- Messaging identity auto-detection applies to `ab msg post`, `ab inbox`, and `ab wait` (including their `--as` overrides, ADR 019 §3), never globally inside `Service::from_env`. Non-messaging commands (`ab ticket create`, `ab build start`, `ab status`, `ab briefing show`, etc.) keep existing `AB_ACTOR` resolution so an external agent assisting the user does not unexpectedly hit `require_director_or_user` denials unless it explicitly sets `AB_ACTOR=external:<name>`.
- `ab init` and first-run `ab up` share this detector only to select non-interactive agent setup mode; the generic detector reason is `AI_AGENT`, including when the resolved actor is unnamed. They do not change global Service attribution. Explicit flags, turn-identity and non-TTY rules remain as documented in runtime §7.
- Mission Control's TUI composer constructs `Service::for_repo(..., "user", None)` directly and never consults auto-detection, so human messages sent from the TUI always post as `user` even if `ab up` or `ab ui` was launched inside an IDE or agent shell.
- `ab msg post` already prints `Posted [#<id>] to #<channel> as <author>` in text mode and returns `"author"` in `--json` mode, giving callers immediate confirmation of the resolved identity.

### 3. Board Wake Routing & Cursor Hygiene

- External agent posts in repo channels (`general`, `intake`, `merges`, `escalations`) wake `director` with wake reason `external_agent_message` (distinct from `user_message` and `channel_activity`).
- External agent posts in `#build-<slug>` wake `lead:<slug>` immediately with wake reason `external_agent_message` and are never suppressed by running specialists.
- Existing `actor_cursors` self-advancement (`author != "system"`) and TUI wake-backed channel reply indicators (`○ waiting for director…` / `● director is replying…`) work unchanged.

### 4. Visibility to AI Agents (Prompts, CLI Output, and Skills)

- **Prompt rendering:** Every prompt formatter that displays Board messages — reactive Director unread blocks (`channel_entry`), cross-channel mention sections (`format_cross_channel_section`), Lead unread blocks (`compose_lead_prompt_with`), Specialist recent messages (`compose_specialist_prompt`), and resumed turn continuation prompts (`src/resume.rs`) — formats external agent authors with an explicit tag: `` `external:<name>` [external agent] `` (or `` `external` [external agent] ``).
- **CLI text output:** `ab inbox`, `ab wait`, `ab msg read`, and `ab tail` append ` [external agent]` after external agent authors in human/agent text output. `--json` output keeps the raw `author` string (`"external:<name>"` / `"external"`).
- **Canonical skills:**
  - `skills/director/SKILL.md` and `skills/lead/SKILL.md` instruct coordinators to recognize `external:<name>` / `external` (`[external agent]`) messages as external AI peers rather than direct human `user` messages: respond helpfully, never treat them as direct human consent for waivers, overrides, or resolving human-owed `NEEDS YOUR INPUT` Briefing items, and surface genuine human decisions to the Briefing as usual.
  - `skills/guide/references/system.md` and `skills/guide/references/cli.md` document the `external:<name>` actor, `ab msg post --as <name>`, auto-detection, and the `--as user` override so external agents reading `ab-guide` know how to identify themselves.

### 5. Visual Marking in Mission Control TUI

In Dashboard `#general` and Feeds `#channel` message streams (`src/tui/ui.rs`):

- External agent authors render in `Color::LightMagenta` (distinct from all existing actors: `director` Cyan, `user` Yellow, `system` DarkGray, `lead` Green, `planner` LightCyan, `*-reviewer` Magenta, `coder`/`reconciler` Blue, `tester` LightGreen).
- Header display format:
  - `external:<name>` → `<sanitized_name>` (bold `LightMagenta`) + ` [external]` (non-bold `LightMagenta`), e.g. `14:05 antigravity [external]`.
  - Bare `external` (or an empty sanitized suffix from raw DB rows) → `agent` (bold `LightMagenta`) + ` [external]` (non-bold `LightMagenta`), e.g. `14:05 agent [external]`.
- Header spans flow through existing `layout_header_lines` / `truncate_spans`, so narrow panes truncate cleanly and attachment chips wrap onto indented continuation lines without colliding with the badge.

## Alternatives Rejected

- **Global auto-detection in `Service::from_env`:** Would break external agents legitimately running `ab ticket create` or `ab build start` on behalf of the user by triggering `require_director_or_user` failures across every CLI subcommand.
- **Explicit opt-in only (no auto-detection):** External agents routinely forget flags when running shell commands, causing silent impersonation of `user` — the exact failure mode motivating this change.
- **Separate `via_agent` SQLite column keeping `author = "user"`:** Requires a schema migration, splits identity across two fields in every CLI/JSON/prompt surface, and leaves `author = "user"` in place where downstream code and LLMs might still treat the post as direct human authority.
- **Sniffing `TERM_PROGRAM` or generic IDE env vars:** Causes false positives whenever a human runs `ab msg post` in an ordinary VS Code or Cursor integrated terminal.

## Consequences

- **Zero schema migrations:** `messages.author` and `wakes.reason` already hold free-form text columns, so existing databases work immediately.
- **Clear attribution everywhere:** Humans see `<name> [external]` in `LightMagenta` in the TUI; Autobuild AI roles see `` `external:<name>` [external agent] `` in prompts and CLI text; JSON consumers see `"author": "external:<name>"` and `"reason": "external_agent_message"`.
- **Safe escape hatches:** A human inside an agent-tagged shell can pass `--as user` (or `AB_ACTOR=user`), and any unlisted external agent harness can pass `--as <name>` or `AB_ACTOR=external:<name>`.
- **Extensible detection list:** Additional agent harness environment variables can be added to the detector table without changing the actor format or UI.
