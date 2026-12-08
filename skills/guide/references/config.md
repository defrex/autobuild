<!-- Vendored from Autobuild and three-way merged on upgrade. Put repository policy in "## Repository Customizations" at the end of ../SKILL.md; change this file only to deliberately change a default. -->

# `autobuild.toml` Reference

`autobuild.toml` lives at the repository root and is repository policy: commit it.
`ab init` writes a starter file when none exists.
Every key is optional and has a default.
In `autobuild.toml`, an unknown key is a warning, never an error, and many 1.x keys get a targeted migration hint.
`ab up` reloads `autobuild.toml` and `.autobuild/local.toml` while running; a few settings (such as adapters) apply on the next start.

Every example below is a valid 2.0 file on its own.

## Top Level

```toml
base_branch = "main" # the branch builds target by default
```

## `[director]`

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
source = "github"            # "local" (default) | "github" | "command"
create_labels = ["autobuild"] # added to every ticket `ab ticket create` makes
ready_labels = []             # extra labels a ticket must carry to count as ready
ready_assignee = "me"         # optional: only tickets assigned to this login count as ready
intake_wake = true            # wake the Director when a ticket becomes ready
poll_interval_seconds = 30    # adapter poll interval; must be >= 5

[tickets.github]
repo = "acme/widgets" # optional; defaults to the `origin` remote
state_labels = { icebox = "icebox", ready = "ready", in_progress = "in-progress" }
```

- `state_labels` values are suffixes resolved to `autobuild:<value>`; `done` and `closed` come from the closed issue's state reason.
- `scope_label = "<label>"` limits Autobuild to the subset of an external tracker carrying that label (ignored, with a warning, for `local`).
- `create_assignee = "<login>"` assigns every created ticket.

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
Any other key (including `guide`) is warned as an unknown role and ignored.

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
- The Director's runner comes from `[director]`, not from `[roles.default]`.

## Local Overrides (`.autobuild/local.toml`)

`.autobuild/local.toml` holds personal settings for one checkout, layered over `autobuild.toml`.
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

```toml-local
[runtime]
max_concurrent_turns = 2

[ui]
tui = false

[roles.coder]
runner = "codex"

[tickets]
ready_assignee = "me"
```

- Every other key is an error, never a warning (except the warned keys below): committed policy (`base_branch`, `[tickets]` source and labels, `[tickets.github]`, `[forge]` provider, command and `merge_policy`, `[forge.github]`, `[commands]`, `[verify]`), typos, and 1.x keys.
- Tables merge key by key; a scalar or array replaces the whole value (`args = []` clears inherited args).
- A local `[roles.<name>]` with no `[roles]` in `autobuild.toml` replaces the default role map, as if written there.
- Errors and warnings from the local file name `.autobuild/local.toml`; while `ab up` runs, a bad local file keeps the last good config.
- Warned, not errors: deprecated `[ui]` keys (`enabled`, `web`, `host`, `port`) are ignored, and unknown role names are kept, as in `autobuild.toml`. `[hooks]` is reserved: accepted, warned and ignored until hook settings exist.

## Runners

| Runner | Meaning |
|---|---|
| `claude`, `codex`, `agy` | The installed CLI of that name. |
| `sh:<cmd>` | Runs `sh -lc <cmd>` for each turn. |
| `cmd:<path>` | Executes `<path>` with the configured args. |
| `sh+resume:<cmd>`, `cmd+resume:<path>` | As above, and able to resume an interrupted session. |

## Validation

- `ab init --validate` and `ab ticket validate` check the configured adapters.
- Most commands print config warnings in human mode; `ab up` logs them at startup and on reload.
- A disallowed key in `.autobuild/local.toml` fails every command that loads config, naming the key and the file.
- `tickets.source = "file"` and other non-2.0 sources are errors; see `migrate-1x.md`.
