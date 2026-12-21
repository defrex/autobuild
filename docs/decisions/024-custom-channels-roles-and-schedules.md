# ADR 024: Declarative Custom Channels, Custom Roles, and Scheduled Messages

Product: Extend the Board and Runtime with user-defined channels, custom reactive and specialist roles, and cron-scheduled channel messages.

- **Status:** Decided
- **Date:** 2026-12-18
- **Amends:** [ADR 016](016-director-queue-and-health-check.md) (concurrency scope for custom roles) and [ADR 009](009-director-runner-overrides.md) (runner overrides and failure handling for custom roles).

## Context

Autobuild 2.0's core architecture — a durable local Board, reactive turns woken by messages and timers, and SOPs living in Markdown skills — already covers the software delivery loop (`director`, `lead`, and six build specialists across `#general`, `#intake`, `#merges`, `#escalations`, and `#build-<slug>`).

Teams also need recurring and domain-specific workflows around that loop:
- **Inputs:** periodically pulling user feedback and filing proposals, grooming `triage` tickets daily, or reviewing error logs and filing bugs.
- **Outputs:** generating daily or weekly summaries of landed work and posting them to a channel where an existing `[hooks.<name>]` command hook can forward them to Slack or email.
- **Build-time domain specialists:** custom reviewers or workers (e.g., security auditor, performance benchmarker, docs writer) that a Build Lead can `ab spawn` inside a build worktree alongside the six built-in specialists.

Adding a narrow Director-only cron feature would couple recurring tasks to the Director's context and prompt, clutter `#general`, and force a redesign as soon as users want dedicated roles or channels. Instead, three small, composable primitives unlock all of these workflows through the existing Board message → wake → turn loop:

1. **Custom channels** (`[channels.<name>]`) on the Board.
2. **Custom roles** (`[roles.<name>]`) — both repo-level **reactive** roles and per-build **specialists**.
3. **Scheduled messages** (`[schedules.<name>]`) — cron triggers that post a message to a channel, waking whatever role responds to that channel or is `@mentioned` in it.

## Decision

### 1. Fully Declarative Configuration

Custom channels, custom roles, and schedules are declared exclusively in config (`autobuild.toml` / `.autobuild/autobuild.toml` and `.autobuild/local.toml`). There are no imperative `ab channel create` or `ab role create` commands.

- **Sync without deletion:** `ab up` and CLI commands (via `Service`) ensure enabled `[channels.<name>]` rows exist in SQLite `channels` (`kind = 'custom'`). Removing a channel from config or setting `enabled = false` stops routing to it and hides it from active channel lists, but **never deletes** its SQLite row or message history.
- **Local overrides:** All keys of `[channels.<name>]`, `[roles.<name>]`, and `[schedules.<name>]` are allowed in `.autobuild/local.toml` (matching `[hooks.<name>]`, ADR 020), so an individual checkout can add personal workflows or mute a committed channel, role, or schedule with `enabled = false`.
- **Hot-reload:** Changes to `[channels.*]`, `[roles.*]`, and `[schedules.*]` hot-reload in `ab up` like the rest of the config; an invalid reload keeps the last good config.

### 2. Custom Channels (`[channels.<name>]`) & Single-Responder Rule

```toml
[channels.user-feedback]
description = "Incoming user feedback and proposals"
responder = "feedback" # optional: at most one role auto-wakes on non-self posts
enabled = true         # default true
```

- **Names:** `^[a-z0-9][a-z0-9_-]{0,63}$`; at most 64 tables. Reserved names (`general`, `intake`, `merges`, `escalations`, and any `build-*` or `dm-*` prefix ([ADR 025](025-direct-messages.md))) are rejected.
- **At most one auto-responder per channel:** Putting scalar `responder` on `[channels.<name>]` makes the rule structural in TOML.
  - `responder` may name `"director"` or any configured `kind = "reactive"` custom role (never a specialist or built-in non-director actor).
  - If `responder` names a custom role whose `enabled = false`, the config stays valid and the channel simply has no active auto-responder while that role is disabled.
  - Omitting `responder` creates a mention-only or broadcast channel (e.g., `#announcements` or a shared room where any role is addressed with `@<role>`).
  - One role may be the `responder` for multiple channels.
- **Wake routing:** Posting a non-self message to an enabled custom channel wakes its active `responder` (if any) with reason `user_message` (`user`), `external_agent_message` (`external` / `external:<name>`), `schedule` (`schedule:<name>`), or `channel_activity` (any other author). Any other reactive role (including `director`) wakes only when explicitly `@mentioned`.
- **Hooks:** Existing `board_events` triggers already capture custom channel posts as `message.other` with `data.channel = "<name>"`, so `[hooks.<name>]` output pipelines work immediately.

### 3. Custom Roles (`[roles.<name>]`) — Reactive & Specialist Parity

Custom roles live under `[roles.<name>]` alongside built-in roles, inheriting `runner`, `model`, and `args` from `[roles.default]` field by field.

```toml
[roles.feedback]
kind = "reactive"               # required for custom roles: "reactive" | "specialist"
description = "Pulls and triages user feedback"
skill = "feedback"              # optional; defaults to <skills_dir>/<name>/SKILL.md
# prompt = "..."                # optional inline markdown (alone or appended to skill)
# allow = []                    # optional opt-in to gated `ab` commands
# max_turns_per_hour = 20       # reactive-only loop backstop (default 20; 0 disables)
# enabled = true

[roles.security-reviewer]
kind = "specialist"
description = "Audits diffs for auth, injection, and secret-handling issues"
write_access = false            # specialist-only; default false (true acquires worktree-write lease)
runner = "codex"
```

- **Names & typo preservation:** `^[a-z0-9][a-z0-9_-]{0,47}$` (lowercase ASCII, no `:` or `.`); at most 64 custom roles. Built-in role names (`default`, `director`, `lead`, `planner`, `plan-reviewer`, `coder`, `code-reviewer`, `tester`, `reconciler`) and reserved handles (`user`, `system`, `external`, `guide`, `schedule`, `all`, `here`, `channel`) cannot be declared as custom roles. Requiring `kind` on non-built-in `[roles.<name>]` preserves typo and 1.x migration warnings in `ab doctor` (an unknown `[roles.codre]` with no `kind` still warns instead of silently becoming a custom role). Setting `kind` on a built-in role is an error.
- **Skills outside `ab-*`:**
  - When `skill` is omitted and `prompt` is omitted, the runtime loads `<selected_skills_dir>/<name>/SKILL.md` (`.agents/skills/` in shared setup, `.autobuild/skills/` in personal setup).
  - A bare `skill` name (no `/`) resolves `<selected_skills_dir>/<skill>/SKILL.md` and may **not** start with `ab-`, keeping Autobuild's vendored/upgradable `ab-*` namespace and `.ab-pristine/` baseline completely separate (ADR 017).
  - A relative path `skill` (containing `/`) resolves under `<repo_root>` with containment checks (rejecting `..` or symlinks escaping the repository).
  - Inline `prompt` may be used alone or appended after `skill`. When enabled, at least one of a readable skill file or non-blank `prompt` is required (`ab doctor` reports missing/unreadable skills).
- **Two modes with full parity:**
  - **`kind = "reactive"` (repo-level coordinator/worker):**
    - Actor ID is `<name>`; addressable anywhere via `@<name>` (never wakes self).
    - Runs in the main checkout (`repo_root`) with `AB_ACTOR=<name>`, `AB_ROLE=<name>`, `AB_REPO_ROOT`, `AB_TURN_ID` (ADR 012/018 identity guards apply).
    - **Concurrency:** Bounded to at most **1 concurrent turn per role** via `turn:<name>` lease, and **not** counted toward `[runtime].max_concurrent_turns` (extending ADR 016). Saturated build IC slots never starve scheduled or channel-driven repo agents.
    - **Context & lifecycle:** Fresh turns receive the role skill/prompt, `## Autobuild Setup`, `## Display Timezone`, `## Role Capabilities`, `## Pending Timers`, each responder channel's description, `pinned_summary` (capped at 8 KiB) and bounded unread messages, and `## Cross-Channel Mentions / Directives` for mentions outside its responder channels. Supports interrupted-turn resume (ADR 010), mid-turn message no-loss (ADR 011), `ab build reconcile --role <name> --assume-dead`, self-timers (`ab timer set`), and `ab runner override <name>`. Failed turns post a snippet to `#escalations` mentioning `@director` (matching failed `lead` turns in ADR 009; no `[director.fallback]`).
  - **`kind = "specialist"` (per-build worker):**
    - Spawnable by Build Leads via `ab spawn <name> --prompt ...`; actor ID is `<name>:<slug>`.
    - Runs in the build's Git worktree, counts toward `[runtime].max_concurrent_turns` and the build's `turns_budget`, obeys the atomic per-`(build, role)` duplicate-spawn guard (max 1 concurrent per build unless `--force`), acquires `worktree-write:<slug>` and the worktree `flock` iff `write_access = true`, suppresses mid-turn Lead wakes while running, emits one coalesced `specialist_done` wake on terminal completion, and supports per-spawn, per-build, and repo-wide runner overrides (ADR 009).
    - Configured enabled custom specialists (name, description, read-only vs write-access) are listed in the Build Lead's prompt (`## Custom Specialists`), and enabled custom channels/reactive roles are listed in the Director's prompt (`## Custom Channels & Roles`).
- **Default-safe, configurable permissions (`allow`):**
  - Open by default (already open to all actors): read commands (`status`, `ticket list/show/search`, `build list/show`, `msg read`, `inbox`, `briefing show`, `channel list`), messaging (`msg post`), ticket management (`ticket create/update/block/unblock`), own timers (`timer set/list/cancel`), `ab verify` (in a build worktree), `ab msg pin-summary` on any channel where the actor is the configured `responder`, and PR-only `ab build update` for `write_access = true` custom specialists on their own build.
  - Gated by default (`director` / `user` unless granted via `allow` on `[roles.<name>]`):
    - `briefing` — `ab briefing set`
    - `builds` — `ab build start`, `ab build abort`, `ab build budget`, `ab build update`, `ab build reconcile`
    - `merge` — `ab merge approve`, `ab merge complete`
    - `spawn` — `ab spawn`
    - `runners` — `ab runner override`, `ab runner clear`, `ab runner list`
    - `restart` — `ab restart`
    - `timezone` — `ab timezone set`
    - `*` — grants all capabilities above.
  - Unknown capability tokens are a config error. Built-in roles cannot set `allow`.
- **Loop backstop for reactive custom roles (`max_turns_per_hour`):**
  - Default `20` (`0..=1000`, `0` disables; hot-reloads; reactive roles only).
  - Before launching a reactive custom role turn, the supervisor counts turns for `actor = <name>` started within the rolling window `max(now - 1h, window_floor_at)`, excluding operator-caused interrupted turns (`outcome_cause IN ('shutdown', 'orphaned')`) so restarts do not double-count.
  - Reaching the limit trips the role's circuit breaker in `role_circuit_breakers` (`paused = 1`), halts dispatch for that role, and posts **one** `system` escalation to `#escalations` mentioning `@director` (other mentions suppressed).
  - `director` or `user` resumes the role with `ab role resume <name>`, clearing `paused` and setting `window_floor_at = now` so the role does not immediately re-trip.

### 4. Scheduled Messages (`[schedules.<name>]`)

```toml
[schedules.check-feedback]
cron = "0 9,15 * * *"         # 5-field cron or @hourly / @daily / @weekly / @monthly
channel = "user-feedback"     # any enabled custom channel or built-in repo channel
message = "Time to check user feedback."
timezone = "America/Toronto"  # optional IANA zone; defaults to Board's display_timezone
missed = "once"               # "once" (default) | "skip" | "each"
enabled = true                # default true
```

- **Names & caps:** `^[A-Za-z0-9_-]{1,64}$`; at most 64 tables.
- **Cron syntax:** Standard 5-field cron (`minute hour dom mon dow`) plus `@hourly`, `@daily`, `@weekly`, `@monthly`, supporting `*`, `,`, `-`, `/`, 3-letter month (`JAN`–`DEC`) and weekday (`SUN`–`SAT`, `0`/`7` = Sunday) names, and standard POSIX DOM+DOW OR semantics when both are restricted. When either day field uses wildcard syntax (including `*/n`), both expanded day constraints must match.
- **Timezone & DST:**
  - Explicit `timezone` is validated case-insensitively via `chrono-tz` and stored/resolved canonically.
  - When `timezone` is omitted, the schedule evaluates in the Board's stored `display_timezone` (`board_settings`, falling back to `UTC` if unset), aligning scheduled times with Mission Control and the user's local day. Changing `display_timezone` via `ab timezone set` recomputes `next_fire_at` from `now` for schedules without an explicit zone.
  - **DST:** Spring-forward skipped wall-clock times fire once at the first valid instant after the gap; fall-back repeated wall-clock times fire once on the earliest UTC occurrence.
- **Execution & author:** On each supervisor tick (fenced by the supervisor lease, after `health_check`, paused during `when_idle` restart drains), due schedules post `message` to `channel` with author `schedule:<name>` (mentions parsed normally). A schedule targeting a channel disabled locally in `.autobuild/local.toml` is skipped without error while that channel remains disabled.
- **Durable state (`schedule_state`):**
  - Persists `(name, config_fingerprint, next_fire_at, last_fired_at, last_message_id, fire_count, updated_at)`.
  - A brand-new schedule starts from `now` (next occurrence strictly after `now`, never firing retroactively).
  - Changing `cron`, effective `timezone`, or `channel` updates `config_fingerprint` and recomputes `next_fire_at` strictly after `now`.
  - Removing a schedule or setting `enabled = false` deletes its `schedule_state` row so re-enabling later starts cleanly from `now`.
- **Missed-run policy (`missed`):**
  - `"once"` (default): if one or more occurrences were missed while `ab up` was stopped, post **one** message and advance `next_fire_at` to the next occurrence strictly after `now`.
  - `"skip"`: drop overdue occurrences and advance `next_fire_at` strictly after `now` without posting.
  - `"each"`: replay missed occurrences in chronological order, capped at **100** posts per catch-up episode; if more than 100 were missed, replay the 100 most recent in chronological order, post one `system` warning to `#escalations` naming the dropped earlier count (mentions suppressed), and advance `next_fire_at` strictly after `now` so long downtime cannot flood the Board.
- **Manual inspection & trigger:** `ab schedule list` reports configured schedules, effective zone, next/last fire time, and fire count; `ab schedule run <name>` (`director` / `user`) immediately posts the schedule's message as `schedule:<name>` without disturbing `next_fire_at`.

### 5. Phased Delivery

The design is settled as one coherent architecture so config keys, Board tables, actor grammar, and TUI views align from day one, and implemented in three incremental slices:

1. **Custom Channels** (`[channels.<name>]`, `channels.kind = 'custom'`, Board sync, `ab channel list`, TUI Channels tab, `ab doctor` validation).
2. **Custom Roles** (`[roles.<name>]` reactive + specialist parity, skill resolution, single-responder + `@mention` wake routing, `allow` capabilities, `role_circuit_breakers` + `ab role list/resume`, TUI reply indicator and live `@agent` feeds, prompt discovery blocks).
3. **Scheduled Messages** (`[schedules.<name>]`, cron + `chrono-tz` DST evaluator, `schedule_state`, missed-run policies, `ab schedule list/run`, `schedule:<name>` TUI styling).

## Consequences

- **Unified extensibility with minimal core complexity:** Recurring tasks need no bespoke prompt-runner or scheduling state machine — they reuse channels, messages, wakes, skills, Mission Control, and hooks directly.
- **Clean operational boundaries:** One responder per channel eliminates accidental broadcast ping-pong, `max_turns_per_hour` bounds explicit `@mention` loops, and `allow` keeps high-authority actions safe by default without locking out creative workflows.
- **Predictable scheduling under load:** Reactive custom roles never contend with build specialists for `max_concurrent_turns`, while custom build specialists share IC slots and worktree-write locks identically to built-in specialists.
- **Non-destructive config churn:** Removing a channel from config preserves its SQLite history; removing or disabling a schedule resets its cursor cleanly so re-enabling never replays weeks of backlog.
- **Future follow-ups deferred cleanly:** Imperative channel/role creation, channel-scoped `[hooks.<name>]` filters beyond `message.other`, and one-shot absolute `ab timer set --at` remain independent future additions that do not conflict with this model.
