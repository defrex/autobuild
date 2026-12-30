<!-- Vendored from Autobuild and three-way merged on upgrade. Put repository policy in "## Repository Customizations" at the end of ../SKILL.md; change this file only to deliberately change a default. -->

# `autobuild.toml` Reference

## Checkout role migration

Only checkout primaries can pair `role_version = 1` with `director_migration = { version = 1, project_lead = "project-lead" }`. This Project Lead keeps the separate Director launch and skips shared runner defaults. Keep private overrides in local `[director]`, including fallback. If the old primary omitted the entire roles map, the marker also carries `implicit_reviewers = true` so a local roles table still replaces the implicit Codex reviewer defaults. Local `[roles.director]` launch fields remain ignored even when the preferred name is `director`. Move other keys out of that table. Never combine local `[director]` and a renamed launch override. Local role structure blocks conversion.

The primary config lives at `autobuild.toml` (shared: repository policy, commit it) or `.autobuild/autobuild.toml` (personal: ignored, yours alone), never both; the schema is the same.
Both present is an error: Autobuild never merges them, so move the unwanted one aside.
`ab init` writes a starter file when no primary exists: `.autobuild/autobuild.toml` by default, `autobuild.toml` with `ab init --shared` or in a checkout that already vendors `.agents/skills`.
Fresh files declare eight roles. Keep the declarations you need. Each named role requires a kind and omission removes it from the roster.

A channel responder may name an existing qualified reactive instance such as `ops:west`. A bare role routes to its default. All instances of a reactive role share its runner configuration and `max_turns_per_hour`. Use `ab role resume ops` to reset that shared breaker.
In the primary, an unknown key is a warning, never an error, and many 1.x keys get a targeted migration hint.
`ab up` reloads the primary and `.autobuild/local.toml` while running; a few settings (such as adapters) apply on the next start.

The standard TOML examples are standalone 2.0 files. An explicit roster replaces the implicit roles in that checkout.

## Top Level

```toml
base_branch = "main" # the branch builds target by default
```

## `[director]`

This table is for unversioned checkouts. In a generated primary edit `[roles.project-lead]` and `[roles.project-lead.fallback]` instead. See [Explicit roster](#explicit-roster).

```toml
[director]
mode = "reactive"                    # "reactive" (driven by `ab up`) | "interactive" (`ab director` in a terminal)
runner = "claude"                    # see Runners below
model = "my-model"                   # optional
args = []                            # extra runner arguments
fallback_after_seconds = 600         # liveness deadline for reactive Director turns
fallback_cooldown_seconds = 1800     # how long an automatic fallback override lasts
health_check_interval_seconds = 1800 # periodic Director health check; 0 disables

[director.fallback]                  # optional deterministic fallback for reactive Director turns
runner = "codex"
```

## `[runtime]`

```toml
[runtime]
max_concurrent_turns = 4    # concurrent specialist turns across all builds (coordinators are uncapped)
default_turns_budget = 75   # hard per-build turn budget; reaching it pauses the build
review_turns_interval = 25  # soft Director review notice every N turns; 0 disables
turn_timeout_seconds = 1800 # per-turn timeout
poll_interval_ms = 300      # supervisor poll interval
lease_ttl_seconds = 3600    # lease time-to-live
resume_interrupted = true   # resume the native session of a timed-out or interrupted turn
max_resume_chain = 3        # consecutive resumes allowed; 0 disables resume
```

## `[ui]`

```toml
[ui]
tui = true # run the terminal UI in the foreground of `ab up`
```

## `[tickets]`

Local tickets (the default) need no section at all.
A GitHub Issues tracker:

```toml
[tickets]
source = "github"            # "local" (default) | "github" | "linear" | "command"
# scope_label = "autobuild"  # default on github; "" = the whole repository; unset on local/linear/command
create_labels = ["agent-filed"] # added to every ticket `ab ticket create` makes
ready_labels = []             # extra labels a ticket must carry to count as ready
ready_assignee = "me"         # optional: only tickets assigned to this login count as ready
intake_wake = true            # wake the Director when a ticket becomes ready
poll_interval_seconds = 30    # adapter poll interval; must be >= 5

[tickets.github]
repo = "acme/widgets" # optional; defaults to the `origin` remote
state_labels = { icebox = "icebox", ready = "ready", in_progress = "in-progress" }
```

- `state_labels` values are suffixes resolved to `autobuild:<value>`; `done` and `closed` come from the closed issue's state reason.
- `scope_label = "<label>"` limits Autobuild to the subset of an external tracker carrying that label; Autobuild applies it to every ticket it creates and hides it from ticket labels.
  On `github` it defaults to `"autobuild"`, matching 1.x, so human issues without the label stay out of `triage`.
  `scope_label = ""` opts out and manages every issue in the repository.
  Whitespace-only values are rejected; `local` ignores the key with a warning.
- `ab ticket validate` (also `ab doctor`) warns, read-only, when a GitHub repository still has 1.x's `autobuild:doing` label while `in_progress` is `autobuild:in-progress`.
  Either set `state_labels = { in_progress = "doing" }` to keep 1.x's label, or relabel open issues to `autobuild:in-progress`.
- `create_assignee = "<login>"` assigns every created ticket.

A Linear team:

```toml
[tickets]
source = "linear"
ready_assignee = "me"         # "me" or a Linear display name; emails are refused

[tickets.linear]
team_key = "ENG"              # required; ids read ENG-42
state_map = { in_progress = "Doing", icebox = "Later" } # optional overrides
```

- Export `LINEAR_API_KEY` (a Linear personal API key) in the environment; it never goes in config.
- Statuses map to Linear workflow state types by default: `triage` ↔ `triage`, `icebox` ↔ `backlog`, `ready` ↔ `unstarted`, `in_progress` ↔ `started`, `done` ↔ `completed`, `closed` ↔ `canceled`.
  A `state_map` value names a state (case-insensitive) or one of those six types; writes go to it and reads claim it, while every other state still reads by type.
- The team is the boundary: `scope_label` is unset on `linear`, and an explicit one limits Autobuild to issues carrying it.
- `node` (any case) cannot appear in `scope_label`, `create_labels` or `ready_labels`; `--kind node` uses a label spelled exactly `node`.
- `ab ticket validate` checks the key, the team, every `state_map` entry, labels and assignees.

Any other tracker, through your own adapter executable:

```toml
[tickets]
source = "command"
command = ["./scripts/ticket-adapter", "--stdio"]
```

## `[forge]`

Local merges (the default) need no section at all.
GitHub pull requests:

```toml
[forge]
provider = "github"         # "local" (default) | "github" | "command"
merge_policy = "director"   # "director" (default) | "human"
poll_interval_seconds = 30  # must be >= 5

[forge.github]
repo = "acme/widgets"          # optional; defaults to the `origin` remote
merge_method = "auto"          # "auto" | "merge" | "squash" | "rebase"
auto_merge = false             # request auto-merge instead of merging immediately
delete_branch_on_merge = true
ignore_bot_comments = true
```

Only humans merge PRs:

```toml
[forge]
provider = "github"
merge_policy = "human"
```

## `[commands]`

```toml
[commands]
setup = "npm ci" # runs in every new build worktree after `ab build start`
```

## `[verify]`

`ab verify` runs each command in order with `sh` in the build worktree and stops at the first failure.

```toml
[verify]
commands = [
  "npm run lint",
  "npm test",
  "./scripts/verify-if-changed.sh",
]
```

- A single `command = "<cmd>"` is also accepted; `commands` wins when both are set.
- There are no named steps, parallel groups or path filters; write a wrapper script instead (see `cookbook.md`).

## `[roles.*]`

Valid role keys are `default`, `director`, `lead`, `planner`, `plan-reviewer`, `coder`, `code-reviewer`, `tester` and `reconciler`.
Any other key (including `guide` and `tickets`) is warned as an unknown role and ignored.

```toml
[roles.default]
runner = "claude"

[roles.plan-reviewer]
runner = "codex"

[roles.code-reviewer]
runner = "codex"
model = "my-review-model"
args = ["--example-flag"]
```

- A role falls back to `[roles.default]` field by field.
- In unversioned checkouts the Director uses `[director]`. Fresh Project Leads inherit launch fields from `[roles.default]`.

## `[hooks.<name>]`

A command hook runs a shell command once per matching Board event, with the event's JSON envelope on stdin.
Hooks run only under `ab up` and are observe-only: they notify or mirror, and never block or steer the workflow.

```toml
[hooks.notify]
command = "./scripts/notify.sh"                  # required when enabled
events = ["build.merged", "message.escalations"] # globs; omit for the default filter
timeout_seconds = 30
enabled = true
```

| Key | Default | Rules |
|---|---|---|
| `command` | none | Required when enabled; must not be blank. Run as `sh -lc <command>`. |
| `events` | default filter | Non-empty array of globs; every glob must match a current event name. |
| `timeout_seconds` | `30` | `1..=3600`. On expiry: TERM, up to 2 s grace, KILL; the delivery counts as failed. |
| `enabled` | `true` | `false` is treated exactly like removing the hook (see Delivery). |

- `<name>` matches `^[A-Za-z0-9_-]{1,64}$`; at most 32 hooks.
- `url` and `secret_env` are hard errors in either file: ``url hooks are not supported yet; wrap delivery in a `command` (e.g. `curl …`) or remove the hook``.
- 1.x `timeoutSeconds` and `secretEnv` get migration hints (see Validation); other unknown hook keys follow the usual unknown-key rule.

### Events

| Event | Fires when |
|---|---|
| `message.general`, `message.intake`, `message.merges`, `message.escalations` | A message is posted in that channel. |
| `message.build` | A message is posted in the recorded ticket channel (`build` and `ticket` are set). |
| `message.other` | A message is posted in any other channel. |
| `briefing.needs_input` | The Briefing is set and a line starts with `NEEDS YOUR INPUT` or `NEEDS INPUT` (case-insensitive). |
| `briefing.updated` | The Briefing is set to anything else. |
| `briefing.cleared` | The Briefing is cleared or set blank. |
| `build.started` | A build is created. |
| `build.active`, `build.waiting`, `build.blocked`, `build.ready_to_merge`, `build.merged`, `build.aborted` | A build's status changes to that value. |
| `build.stage_changed` | A build's stage changes (a combined change emits the stage event, then the status event; a same-value update emits nothing). |
| `build.orphaned` | A Director health check finds a non-terminal build with no running turn, no pending Lead wake and no armed timer (each check; never when `health_check_interval_seconds = 0`). |
| `director.failover` | A failed reactive Director turn fails over to `[director.fallback]`. |
| `director.gave_up` | A failed Director turn has nothing left to fail over to. |

- **Default filter** (`events` omitted): `message.escalations`, `briefing.needs_input`, `build.merged`, `build.aborted`, `director.failover`, `director.gave_up`, `build.orphaned`.
- **Globs:** `*` matches any run of characters, dots included; `?` matches exactly one character; everything else is literal. `"*"` selects every event, `"build.*"` every build event.
- **Why every glob must match a current event name:** it catches typos such as `build.merge`, which would otherwise leave a hook silent forever.
  The cost is that you cannot subscribe ahead of time to a name only a newer release emits; a family glob such as `build.*` is accepted if it matches any current name, and picks up new names in that family after an upgrade.
  The Autobuild version is pinned per repository, so a committed config and its binary move together.

### Envelope

stdin carries one JSON line (envelope v1, the same for every hook), then EOF.
Every field except `seq` and `repo_root` is snapshotted in the same transaction as the change, so a later edit or deletion of the build, ticket or message never changes or drops an event.

| Field | Meaning |
|---|---|
| `v` | `1`. |
| `seq` | Journal sequence: increasing, never reused. Deduplicate on (`repo_root`, `seq`). |
| `event` | The event name. |
| `at` | Event time, UTC RFC 3339 with milliseconds. |
| `title` | A one-line summary. |
| `repo_root` | Absolute path of the main checkout. |
| `build` | `{id, slug, ticket_id, branch, target_branch}`, or `null`. |
| `ticket` | `{id, title}` (title as of the event), or `null`. |
| `data` | The event's own fields (below). |

A full envelope:

``{"v":1,"seq":4182,"event":"build.merged","at":"2026-12-08T10:00:00.000Z","title":"Build `login-fix` merged","repo_root":"/work/widgets","build":{"id":"bld_1","slug":"login-fix","ticket_id":"42","branch":"ab/login-fix","target_branch":"main"},"ticket":{"id":"42","title":"Fix login redirect"},"data":{"from":"ready_to_merge","to":"merged","stage":"review","prev_stage":"review","summary":"Ready.","blocked_reason":null}}``

`title` and `data` per source (`build` and `ticket` are `null` for briefing and Director events, and for messages outside a build channel):

| Event | `title` | `data` |
|---|---|---|
| `message.*` | ``lead:login-fix posted in #login-fix`` | ``{"message_id":7,"channel":"login-fix","thread_id":null,"author":"lead:login-fix","mentions":["director"],"created_at":"2026-12-08T10:00:00.792867787+00:00","body":"…","body_truncated":false}`` |
| `briefing.*` | `Briefing needs your input` / `Briefing updated` / `Briefing cleared` | ``{"text":"NEEDS YOUR INPUT\n1. Approve login-fix","had_text":true}`` |
| `build.started` | ``Build `login-fix` started`` | ``{"status":"active","stage":"planning","summary":"","blocked_reason":null}`` |
| `build.stage_changed` | ``Build `login-fix` stage planning → coding`` | ``{"from":"planning","to":"coding","status":"active","prev_status":"active","summary":"…"}`` |
| `build.<status>` | ``Build `login-fix` merged`` (also `aborted`, `blocked`), ``Build `login-fix` is waiting`` (also `is active`, `is ready to merge`) | ``{"from":"active","to":"waiting","stage":"coding","prev_stage":"coding","summary":"…","blocked_reason":null}`` |
| `build.orphaned` | ``Build `login-fix` looks orphaned`` | ``{"status":"active","stage":"coding","last_post_at":"2026-12-08T09:12:00.413052911+00:00","last_post_author":"lead:login-fix"}`` |
| `director.failover` | `Director failing over to its fallback runner` | ``{"turn_id":"trn_1","status":"exit 3","runner":{"runner":"claude","model":null,"args":[]},"fallback":{"runner":"codex","model":"gpt-6.1-sol","args":[]},"cooldown_seconds":1800}`` |
| `director.gave_up` | `Director gave up after failing` | ``{"turn_id":"trn_1","status":"exit 3","runner":{"runner":"codex","model":null,"args":[]},"fallback_attempt":true,"cooldown_seconds":1800,"retry_at":"2026-12-08T10:30:00.792867787+00:00"}`` |

- `body` keeps the first 65 536 characters; `body_truncated` says whether more existed.
- `mentions` is an array; `thread_id` is `null` for a top-level post.
- Only the envelope `at` is normalized to milliseconds with `Z`; timestamps inside `data` (`created_at`, `last_post_at`, `retry_at`) are copied verbatim from the Board, so parse them as general RFC 3339.

### Execution

- `sh -lc <command>` in its own process group, with the main checkout as the working directory.
- Environment: inherited from `ab up`, plus `AB_HOOK` (hook name), `AB_REPO_ROOT` and `AB_EVENT`; agent-turn variables (`AB_ACTOR`, `AB_ROLE`, `AB_BUILD`, `AB_BUILD_BRANCH`, `AB_TARGET_BRANCH`, `AB_TURN_ID`, `AB_RESUME_SESSION_ID`, `AB_RESUME_FROM_TURN_ID`, `AB_MODEL`, `AB_RUNNER`) are removed.
- stdout and stderr append to `.autobuild/hooks/<name>.log`, which is truncated at the start of a delivery once it exceeds 1 MiB. The last 1 KiB of a failed run becomes its error.
- Success is exit 0 within `timeout_seconds`. Non-zero exit, a signal, a timeout or a spawn error is a failure.
- Processes left in the group after the command exits 0 are killed. A command that daemonizes (`setsid`, double fork) escapes the group and is not supervised.

### Delivery

- **Start from now:** a new hook sees only events after it first starts; there is no backfill.
- **In order, at least once, per hook:** a hook never skips an event, and a crash or stop between exit and cursor commit redelivers it. Deduplicate on (`repo_root`, `seq`).
- **Retries:** a failed delivery retries the same event after 1 s, doubling to at most 300 s; later events wait behind it. The delay resets on success, and backoff state survives `ab up` restarts.
- **Isolation:** each hook has its own worker; a slow or failing hook never delays another hook or the workflow.
- **Config change** (`command`, `events`, `timeout_seconds`): resumes from the cursor and loses nothing. An in-flight run is cancelled and redelivered under the new config; a hook never has two deliveries in flight.
- **Remove or `enabled = false`:** the cursor is deleted once the worker has stopped.
  Re-adding before that resumes from the old cursor; re-adding after starts from now.
- **Rename:** a removal plus an add.
- Other hooks are never affected by one hook's change, removal or failure.

### Diagnostics

- Each failed attempt logs one `[ab up] hook <name>: …` line.
- After at least 5 minutes of continuous failure and at least 3 attempts, one `system` notice goes to `#escalations` per failure episode, waking the Director with reason `hook_failing`.
- The first success after a reported episode posts one recovery notice, without a Director wake.
- Both notices are `message.escalations` events themselves: a healthy hook on the default filter hears that another hook is broken.
- `ab status` shows each hook's health (see `cli.md`).

### Trust and Limits

- Same trust model as `[commands].setup` and `[verify].commands`: a committed hook runs on every checkout that runs `ab up`. Review hook changes like code.
- Hooks write nothing to the Board except their own delivery state and the two notices above; a hook's exit status and output never reach a workflow decision.
- A hook that calls `ab` acts as the user. Hooks should not write to the Board (post, update builds or tickets); this is not enforced.

## `[updates]`

Mission Control (the `ab up` TUI and live `ab ui`) checks GitHub Releases for a newer Autobuild in the background.

```toml
[updates]
check = true                   # false disables all checks
check_interval_seconds = 21600 # 6h default; 0 or 300..=604800; 0 = check once at startup only
```

- Stable binaries see newer stable releases; pre-release binaries also see newer pre-releases on their own track (`beta`, `rc`, ...).
- Both keys hot-reload from the primary and `.autobuild/local.toml` every 5s.
- `AB_NO_UPDATE_CHECK=1` (any non-empty value) disables the checker for that process.
- Results are cached per user at `$XDG_CACHE_HOME/autobuild/update-check.json` (else `~/.cache/…`, or `~/Library/Caches/…` on macOS) and shared by every repository.
- Network and cache failures are silent; headless `ab up`, `--fixture` and `--dump-frame` never check.
- What an alert leads to (deterministic upgrade, escalation and restart) is in `system.md` "Updates, Upgrade Builds and Restart".

## Local Overrides (`.autobuild/local.toml`)

`.autobuild/local.toml` holds personal settings for one checkout, layered over the primary.
It is never committed (`ab init` excludes `.autobuild/`), and build worktrees read the main checkout's file.

| Allowed | Keys |
|---|---|
| `[director]` | `mode`, `runner`, `model`, `args`, `fallback_after_seconds`, `fallback_cooldown_seconds`, `health_check_interval_seconds` |
| `[director.fallback]` | `runner`, `model`, `args` |
| `[runtime]` | `max_concurrent_turns`, `default_turns_budget`, `review_turns_interval`, `turn_timeout_seconds`, `poll_interval_ms`, `lease_ttl_seconds`, `resume_interrupted`, `max_resume_chain` |
| `[ui]` | `tui` |
| `[roles.<name>]` | `runner`, `model`, `args` |
| `[tickets]` | `ready_assignee`, `create_assignee`, `intake_wake`, `poll_interval_seconds` |
| `[forge]` | `poll_interval_seconds` |
| `[hooks.<name>]` | `command`, `events`, `timeout_seconds`, `enabled` |
| `[updates]` | `check`, `check_interval_seconds` |

```toml-local
[runtime]
max_concurrent_turns = 2

[ui]
tui = false

[roles.coder]
runner = "codex"

[tickets]
ready_assignee = "me"

[hooks.notify] # turn off a committed hook in this checkout
enabled = false

[hooks.desktop] # a personal hook
command = "./scripts/desktop-notify.sh"
```

- Every other key is an error, never a warning (except the warned keys below): primary-only settings (`base_branch`, `[tickets]` source and labels, `[tickets.github]`, `[tickets.linear]`, `[forge]` provider, command and `merge_policy`, `[forge.github]`, `[commands]`, `[verify]`), typos, and 1.x keys.
- Tables merge key by key; a scalar or array replaces the whole value (`args = []` clears inherited args, and a local `events` replaces the committed array).
- A local `[roles.<name>]` with no `[roles]` in the primary replaces the default role map, as if written there.
- A local `[hooks.<name>]` adds a personal hook or overrides a committed one key by key; `enabled = false` turns a committed hook off for this checkout.
- Errors and warnings from the local file name `.autobuild/local.toml`; while `ab up` runs, a bad local file keeps the last good config.
- Warned, not errors: deprecated `[ui]` keys (`enabled`, `web`, `host`, `port`) are ignored, and unknown role names are kept, as in the primary config.

## Runners

| Runner | Meaning |
|---|---|
| `claude`, `codex`, `agy` | The installed CLI of that name. |
| `sh:<cmd>` | Runs `sh -lc <cmd> sh <args...>` for each turn (the configured args are `$1..$N`). |
| `cmd:<path>` | Executes `<path>` with the configured args. |
| `sh+resume:<cmd>`, `cmd+resume:<path>` | As above, and able to resume an interrupted session. |

- `sh:` and `cmd:` runners get the prompt on stdin, plus `AB_MODEL` (the configured `model`, unset when none) and `AB_RUNNER` (the effective runner spec).
- Give `cmd:` an absolute path or a bare name on `PATH`; a relative path containing `/` resolves differently by platform. For a script in the repository, use `sh:exec "$AB_REPO_ROOT/scripts/<name>" "$@"`.
- Writing an adapter for another agent CLI (stream events, token usage, resume, exit codes): see `custom-runners.md`.

## Validation

- `ab doctor` reports every config error, warning and 1.x key at once (it also checks skills, runners, adapters and Git); `ab ticket validate` checks the ticket adapter alone.
- Most commands print config warnings in human mode; `ab up` logs them at startup and on reload.
- A disallowed key in `.autobuild/local.toml` fails every command that loads config, naming the key and the file.
- `tickets.source = "file"` and other non-2.0 sources are errors; see `migrate-1x.md`.
- `[hooks.<name>]` errors (either file, naming it): `invalid hook name`, ``at most 32 [hooks.<name>] tables are supported``, ``hooks.<name>.command must not be blank``, ``hooks.<name>.command is required (or set `enabled = false`)``, ``hooks.<name>.timeout_seconds must be in 1..=3600``, ``hooks.<name>.events must not be empty (omit it for the default filter, or set enabled = false)``, ``hooks.<name>.events entries must not be blank``, ``hooks.<name>.events entry `<glob>` matches no event (known events: …)``, and the `url` / `secret_env` error above.
- 1.x hook keys: ``hooks.<name>.timeoutSeconds`` (use `timeout_seconds`) and ``hooks.<name>.secretEnv`` (url hooks are not supported yet) warn in the primary config and are errors in `.autobuild/local.toml`.

### Declarative custom channels (Product)

```toml
[channels.user-feedback]
description = "Incoming user feedback"
responder = "director" # optional; "director" or a kind = "reactive" custom role
# enabled = true
```

Names use lowercase ASCII letters, digits, underscores and hyphens, start with a
letter or digit, and contain 1–64 characters. At most 64 channels may be declared,
including disabled entries. `general`, `intake`, `merges`, `escalations`, and the
`build-` prefix are reserved. All three channel keys may be overridden locally;
local config may also introduce personal channels. Invalid channel configuration
is a hard error, including for disabled entries, and is reported by `ab doctor`.

Enabled channels are provisioned by the supervisor, Service commands and standalone
TUI. Config changes hot-reload. Omitting `responder` makes a channel mention-only;
a responder never wakes itself. A responder naming a disabled reactive role stays
valid, but the channel has no active auto-responder until the role is re-enabled. Disabling or removing a channel hides it from active
lists and leaves its messages and pinned summary as read-only history. Re-enabling
it restores the same channel. Use `ab channel list --all` and `ab msg read <name>`
to inspect archived history.

### Custom roles

Product: declare custom roles alongside built-ins. Runner, model and args inherit
field by field from `roles.default`.

```toml
[roles.security-reviewer]
kind = "specialist"
description = "Reviews security boundaries"
skill = "security-reviewer"
write_access = false
# prompt = "Additional instructions"
# allow = ["spawn"]
# enabled = true
```

Names use lowercase ASCII letters, digits, underscores or hyphens, begin with a
letter or digit, and contain at most 48 characters. At most 64 custom roles are
allowed; built-in names and reserved actor handles cannot be custom roles.
Custom fields are forbidden on built-in roles.

Omitting both skill and prompt selects `<skills_dir>/<name>/SKILL.md`.
The selected directory is `.agents/skills` for shared setup or
`.autobuild/skills` for personal setup. Bare skill names cannot start with
`ab-`. A skill containing a slash is a repository-relative file path;
parent traversal and symlink escapes are rejected. A nonblank inline prompt
can stand alone or append to a readable skill. Enabled roles require at least
one usable source.

Specialists default to read-only; `write_access = true` acquires the build
write lease and worktree lock. Disabled specialists cannot be spawned.
Queued jobs retain their admitted write access across config reloads;
removed or disabled roles fail at launch, while running turns drain normally.

`allow` defaults to an empty array. Tokens are `briefing`, `builds`,
`merge`, `spawn`, `runners`, `restart`, `timezone`, or `*`.
Each grants the corresponding gated commands. Writer specialists can update
only their own build's PR linkage without a builds grant.

#### Reactive custom roles

```toml
[channels.user-feedback]
description = "Incoming user feedback"
responder = "feedback"

[roles.feedback]
kind = "reactive"
description = "Triages user feedback into tickets"
skill = "feedback"            # or prompt = "...", or both
allow = ["briefing"]          # optional Director-protected grants
max_turns_per_hour = 20       # loop backstop; default 20, 0..=1000, 0 disables
# enabled = true
```

An enabled reactive role wakes on non-self posts in channels it is the `responder`
for (users, external agents, other agents and schedules), on `@<name>` mentions in
any channel, and on its own `ab timer set` timers. `ab up` runs at most one turn per
role, in the main checkout with `AB_ACTOR` and `AB_ROLE` set to the role name. These
turns never wait for `[runtime].max_concurrent_turns`.

Each prompt carries the role's skill and prompt, `## Autobuild Setup`,
`## Display Timezone`, `## Role Capabilities` (actor, responder channels, `allow`
grants), pending timers, each responder channel's description and pinned summary
(capped at 8 KiB) with bounded unread messages, and wake-referenced messages from
other channels. A role may run `ab msg pin-summary` on its own responder channels.

Interrupted turns resume natively, mid-turn posts are never lost, and
`ab runner override <name>` applies. A failed turn posts a snippet to
`#escalations` for `@director`; there is no fallback runner.

When `max_turns_per_hour` is positive and the role has started that many turns
since `max(now - 1h, last resume)`, ignoring `shutdown`/`orphaned` interruptions,
dispatch pauses and one `@director` notice is posted to `#escalations`. The pause is
durable across reloads and restarts, and pending wakes are kept. Run
`ab role resume <name>` (`user` or `director`) to continue.

Disabling or removing a reactive role stops new routing; already pending wakes wait
until it is enabled again and running turns finish normally. `write_access` is
specialist-only.

### Scheduled messages

`[schedules.<name>]` declares recurring channel messages (64 definitions maximum;
1–64 ASCII letters, digits, underscores or hyphens). Enabled definitions require
`cron`, `channel`, and nonblank Markdown `message`:

```toml
[schedules.check-feedback]
cron = "0 9,15 * * MON-FRI"
channel = "general"
message = "@director Check feedback."
# timezone = "America/Toronto"
missed = "once"
enabled = true
```

All six fields support local overrides and hot reload. Disabled definitions may
omit required fields; supplied values still validate. Targets are declared custom
channels or built-in repo channels, never build channels. Disabling a schedule
clears its cursor; disabling its target pauses delivery while retaining backlog.
The optional IANA timezone is case insensitive; omission follows the Board display
timezone (UTC fallback). Cron, effective timezone, or channel edits reset cadence
from now. Message and missed-policy edits preserve cadence.

Cron has five fields (minute/hour/day-of-month/month/day-of-week), lists, ranges,
positive steps (`n/s` continues through the field maximum), JAN–DEC and SUN–SAT
names, and Sunday 0/7. Aliases are @hourly, @daily, @weekly, @monthly. If either
day field uses wildcard syntax (including `*/n`), both expanded day constraints
must match; when both are restricted, either may match. Spring gaps fire at the
first valid instant once; autumn folds fire at the earlier instant once.

`missed = "once"` posts once on observing an overdue cursor; `"skip"` advances
without posting; `"each"` replays the newest 100 occurrences chronologically and
escalates the exact earlier count dropped. Posts use author `schedule:<name>` and
wake responders and mentions with reason `schedule`.

## Explicit roster

New personal and shared primaries start with `role_version = 1`. They declare a reactive `project-lead` with the Director skill, an assignment-only Build Lead and six assignment-only specialists. Both reviewers run Codex. Only coder and reconciler have write access. No schedules or hooks start by default. For an existing primary use the [migration recipe](cookbook.md#migrate-an-existing-director). Set `intake_responder` there to a bare reactive role or Project Lead. The default exists only with one bare Project Lead. See [Assign Project Leads](cookbook.md#assign-project-leads).

This subset gives `shop-lead` the Director skill and the checkout as its home. It inherits the runner and clears the default arguments. The Build Lead inherits the arguments and has no bare instance. Omitted specialists stay absent.

```toml-roster
role_version = 1

[roles.default]
runner = "codex"
args = ["--verbose"]
home = "."

[roles.shop-lead]
kind = "project-lead"
skill = "director"
allow = ["briefing", "builds", "merge", "spawn", "runners", "timezone"]
args = []

[roles.lead]
kind = "build-lead"
skill = "lead"
allow = ["spawn"]
assignment_only = true
instantiable = true
```

Runner, model, arguments and home inherit independently. A skill grants no permissions. Roles default to singletons. Keep role definitions in the primary and reserve local role overrides for runner, model, arguments and Project Lead mode, fallback and timers.

## Machine-local profiles

Use `profile_version = 1`, `state_dir` and optional `[checkouts]`, `[inline]` and `[imports.<id>]`. Paths start beside the profile. Inline and standalone team files require `role_version = 1`. Standalone files resolve homes and skills beside themselves. Each import selects one team `file` or existing `checkout`. Map original names to local names in `repos`, `trackers`, `roles`, `channels`, `schedules` and `hooks`. Include dependencies explicitly. Checkout repo and tracker keys are both `default`. Keep that repo on its own checkout.

Team repos can specify `base_branch`, `commands`, `verify`, `forge` and optional `tracker`. Trackers use the tickets schema. Inline enabled entries participate automatically. Inspect `origins` in [the profile recipe](cookbook.md#preview-shop-and-private-docs-together) for primary, default, local or runtime provenance. Existing primary and local files stay in place.

## Activating a profile

Use `ab up --profile PATH` to create `board.db` directly under `state_dir`. Selected reactive agents, chats, timers, channels and hooks participate. Set `project_lead` on a tracker to route ready notices. Use a stable `namespace` for command trackers, Linear workspaces and GitHub without an explicit repo. The supervisor watches tickets and repository forges. Project Lead dispatch and schedules remain unavailable. Set a default role's `home` relative to its source. Set `assignment_only = true` to omit the default and `instantiable = true` to permit creation. A managed creator also needs `allow = ["spawn"]`. Restore a missing or replaced directory at its original path to release the hold.

The optional top-level `[runtime]` table accepts `max_concurrent_turns` (positive, default 4) and `turn_timeout_seconds` (1–2592000, default 1800). These limits reload for future launches. The concurrency limit counts standalone helpers including follow-ups. Defaults and chats have independent admission. See [plain folders](cookbook.md#delegate-work-in-plain-folders).

## Landing named changes

Check the selected checkout’s forge provider and merge_policy for each named change. Under human policy, request a human merge and wait for confirmation. The assigned Project Lead can record a confirmed landing with `ab merge complete <slug> --change <name>`.

In [Shared Shop](cookbook.md#shared-shop) the team owns repository names, setup and verify commands, tracker routing, role kinds, homes and grants. The profile owns machine paths, Board state, runtime limits and import maps. A role's `allow` grants operations such as `builds` or `merge` independently of its skill. Keep review criteria, escalation judgment and joint acceptance instructions in the skill or prompt. A relative skill path such as `instructions/coder.md` starts at the team file's directory. Setup and verification run in the selected worktree. Runner-native files such as AGENTS.md are discovered from the launch directory. A prompt may mention only roles selected from its own source. Use live messages for cross-team delegation.
